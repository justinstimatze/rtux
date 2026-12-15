//! Tell the user when the kernel's OOM killer kills something in their session.
//!
//! rtux notifies on its own kills, but a kernel kill was silent: a 730MB build
//! killed inside a tmux pane left a dead pane and nothing on screen. The kernel
//! counts every kill in `memory.events` (`oom_kill`), hierarchically, so one read
//! of each user's app.slice per tick sees a kill even when the scope it happened
//! in has already gone. Only then are the scopes scanned to name it.
//!
//! One shortage can kill dozens of processes over several minutes. They are
//! collected and reported in a single notification once the kills stop.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::cgroup;
use crate::notify;

const CGROUP_BASE: &str = "/sys/fs/cgroup";

/// How long the kernel must go without another kill before the episode is reported.
const QUIET: Duration = Duration::from_secs(30);
/// How many windows the notification names before it says "and N more".
const NAMED: usize = 4;

/// The kills of one shortage, by window.
#[derive(Default)]
struct Episode {
    kills: BTreeMap<String, u64>,
    last: Option<Instant>,
}

impl Episode {
    fn add(&mut self, label: String, n: u64, now: Instant) {
        *self.kills.entry(label).or_default() += n;
        self.last = Some(now);
    }

    /// The (summary, body) to show once the kills have stopped, and reset.
    fn take_if_quiet(&mut self, now: Instant) -> Option<(String, String)> {
        if now.duration_since(self.last?) < QUIET {
            return None;
        }
        self.last = None;
        let kills = std::mem::take(&mut self.kills);
        let total: u64 = kills.values().sum();
        let mut by_count: Vec<(String, u64)> = kills.into_iter().collect();
        by_count.sort_by(|a, b| b.1.cmp(&a.1));
        let mut names: Vec<String> = by_count
            .iter()
            .take(NAMED)
            .map(|(l, n)| {
                if *n > 1 {
                    format!("{l} ({n})")
                } else {
                    l.clone()
                }
            })
            .collect();
        if by_count.len() > NAMED {
            names.push(format!("and {} more", by_count.len() - NAMED));
        }
        let what = if total == 1 {
            "1 process".to_string()
        } else {
            format!("{total} processes")
        };
        Some((
            format!("Out of memory: the kernel stopped {what}"),
            format!("In: {}. journalctl -k has the details.", names.join(", ")),
        ))
    }
}

/// `oom_kill N` from a memory.events file.
fn oom_kills(events: &str) -> u64 {
    events
        .lines()
        .find_map(|l| l.strip_prefix("oom_kill ")?.trim().parse().ok())
        .unwrap_or(0)
}

fn read_oom_kills(dir: &Path) -> u64 {
    fs::read_to_string(dir.join("memory.events")).map(|s| oom_kills(&s)).unwrap_or(0)
}

/// Every user's `user@UID.service/app.slice`.
fn app_slices() -> Vec<PathBuf> {
    let Ok(users) = fs::read_dir(PathBuf::from(CGROUP_BASE).join("user.slice")) else {
        return Vec::new();
    };
    users
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let uid = name.strip_prefix("user-")?.strip_suffix(".slice")?.to_string();
            let app = e.path().join(format!("user@{uid}.service")).join("app.slice");
            app.is_dir().then_some(app)
        })
        .collect()
}

#[derive(Default)]
pub struct OomWatch {
    slices: HashMap<PathBuf, u64>,
    scopes: HashMap<PathBuf, u64>,
    primed: bool,
    episode: Episode,
}

impl OomWatch {
    /// Call once per tick. The first call only records the counts, so kills from
    /// before the daemon started are never reported.
    pub fn tick(&mut self) {
        let mut rose = false;
        for slice in app_slices() {
            let now = read_oom_kills(&slice);
            let before = self.slices.insert(slice, now);
            rose |= self.primed && now > before.unwrap_or(0);
        }
        if rose || !self.primed {
            self.scan(self.primed);
        }
        self.primed = true;
        if let Some((summary, body)) = self.episode.take_if_quiet(Instant::now()) {
            notify::notify_session_kept(&summary, &body);
        }
    }

    fn scan(&mut self, report: bool) {
        let mut named = false;
        for slice in app_slices() {
            let Ok(children) = fs::read_dir(&slice) else { continue };
            for c in children.flatten() {
                let path = c.path();
                if !path.is_dir() {
                    continue;
                }
                let now = read_oom_kills(&path);
                let before = self.scopes.insert(path.clone(), now).unwrap_or(0);
                if report && now > before {
                    named = true;
                    let label = cgroup::proc_label(&path)
                        .unwrap_or_else(|| c.file_name().to_string_lossy().to_string());
                    eprintln!(
                        "out of memory: the kernel killed {} in {label}",
                        now - before
                    );
                    self.episode.add(label, now - before, Instant::now());
                }
            }
        }
        if report && !named {
            eprintln!("out of memory: the kernel killed a process in a window that has closed");
            self.episode
                .add("a window that has closed".to_string(), 1, Instant::now());
        }
        // Forget scopes that no longer exist, so the map stays the size of the tree.
        self.scopes.retain(|p, _| p.exists());
    }
}

#[cfg(test)]
mod tests {
    use super::{oom_kills, Episode, QUIET};
    use std::time::{Duration, Instant};

    #[test]
    fn a_burst_of_kills_makes_one_notification() {
        let t0 = Instant::now();
        let mut ep = Episode::default();
        assert!(ep.take_if_quiet(t0).is_none());
        for i in 0..61u64 {
            let now = t0 + Duration::from_secs(i);
            ep.add(format!("pane {}", i % 6), 1, now);
            assert!(ep.take_if_quiet(now).is_none());
        }
        let end = t0 + Duration::from_secs(60) + QUIET;
        let (summary, body) = ep.take_if_quiet(end).unwrap();
        assert!(summary.contains("61 processes"), "{summary}");
        assert!(
            body.contains("pane 0 (11)") && body.contains("and 2 more"),
            "{body}"
        );
        assert!(ep.take_if_quiet(end + QUIET).is_none());
    }

    #[test]
    fn reads_oom_kill_and_ignores_oom_and_group_kill() {
        let ev = "low 0\nhigh 12\nmax 0\noom 3\noom_kill 2\noom_group_kill 0\n";
        assert_eq!(oom_kills(ev), 2);
        assert_eq!(oom_kills("low 0\n"), 0);
    }
}
