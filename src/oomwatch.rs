//! Tell the user when the kernel's OOM killer kills something in their session.
//!
//! rtux notifies on its own kills, but a kernel kill was silent: a 730MB build
//! killed inside a tmux pane left a dead pane and nothing on screen. The kernel
//! counts every kill in `memory.events` (`oom_kill`), hierarchically, so one read
//! of each user's app.slice per tick sees a kill even when the scope it happened
//! in has already gone. Only then are the scopes scanned to name it.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::cgroup;
use crate::notify;

const CGROUP_BASE: &str = "/sys/fs/cgroup";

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
                    notify::notify_session(
                        "critical",
                        &format!("Out of memory: the kernel killed a process in {label}"),
                        "The system ran out of memory, and the kernel stopped one process \
                         to recover. The rest of that window kept running. The killed \
                         process is named in journalctl -k.",
                    );
                }
            }
        }
        if report && !named {
            notify::notify_session(
                "critical",
                "Out of memory: the kernel killed a process",
                "The system ran out of memory, and the kernel stopped one process to \
                 recover. The window it was in has since closed. journalctl -k names it.",
            );
        }
        // Forget scopes that no longer exist, so the map stays the size of the tree.
        self.scopes.retain(|p, _| p.exists());
    }
}

#[cfg(test)]
mod tests {
    use super::oom_kills;

    #[test]
    fn reads_oom_kill_and_ignores_oom_and_group_kill() {
        let ev = "low 0\nhigh 12\nmax 0\noom 3\noom_kill 2\noom_group_kill 0\n";
        assert_eq!(oom_kills(ev), 2);
        assert_eq!(oom_kills("low 0\n"), 0);
    }
}
