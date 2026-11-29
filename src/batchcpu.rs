//! Batch-class CPU: a background app that keeps several cores busy runs only on
//! CPU nobody interactive wants.
//!
//! The CPU weights already keep the desktop ahead (session.slice CPU PSI stays
//! under 1% while app.slice sits at 50%), but among apps a batch job and the pane
//! you're typing in get equal shares. With load 40 on 8 cores, an `ffmpeg` at
//! 284% CPU took the same slice of time as the focused agent.
//!
//! The lever is cgroup v2 `cpu.idle=1`, which schedules the scope as SCHED_IDLE
//! against its siblings: it gets CPU only when no sibling wants it. Nothing is
//! frozen, so the job keeps making progress and nothing stalls. It is reverted
//! the moment the scope gets focus or a `ctl touch`, and when the job quiets down.
//!
//! Its cost: a long build you're waiting on runs slower whenever you look away
//! from its window or pane.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::cgroup;
use crate::classify;

/// Cores of sustained use that make a scope batch-like.
const BUSY_CORES: f64 = 1.0;
/// How long it must stay that busy, unfocused and untouched, before it is idled.
const BUSY_SECS: f64 = 60.0;
/// Below this many cores for QUIET_SECS, an idled scope is handed back.
const QUIET_CORES: f64 = 0.5;
const QUIET_SECS: f64 = 60.0;
/// Re-sample every this many ticks; the focus check on idled scopes runs every tick.
const SAMPLE_EVERY: u32 = 5;

struct Sample {
    usage_usec: u64,
    at: Instant,
    /// Seconds the scope has been continuously busy (or, once idled, quiet).
    streak: f64,
}

#[derive(Default)]
pub struct BatchCpu {
    samples: HashMap<PathBuf, Sample>,
    idled: Vec<PathBuf>,
    ticks: u32,
}

fn usage_usec(path: &Path) -> Option<u64> {
    let stat = fs::read_to_string(path.join("cpu.stat")).ok()?;
    stat.lines().find_map(|l| l.strip_prefix("usage_usec ")?.trim().parse().ok())
}

fn set_idle(path: &Path, on: bool) -> std::io::Result<()> {
    fs::write(path.join("cpu.idle"), if on { "1" } else { "0" })
}

/// App scopes in every user's app.slice. System services are left alone: their
/// CPU policy belongs to their units.
fn app_scopes() -> Vec<(PathBuf, String)> {
    cgroup::list_freezable_cgroups()
        .map(|v| {
            v.into_iter()
                .filter(|(p, _, _)| p.to_string_lossy().contains("/app.slice/"))
                .map(|(p, n, _)| (p, n))
                .collect()
        })
        .unwrap_or_default()
}

/// The human is using it: focused window, the tmux pane in front of them, or a
/// recent `ctl touch` from inside it.
fn in_use(path: &Path) -> bool {
    classify::is_foreground_related(path) || crate::ipc::touched_recently(path)
}

fn label(path: &Path, name: &str) -> String {
    cgroup::proc_label(path).unwrap_or_else(|| name.to_string())
}

/// Decide from one sample interval. Returns the new streak and whether the scope
/// should change state (idle on for a busy one, idle off for a quiet idled one).
fn step(cores: f64, secs: f64, streak: f64, idled: bool) -> (f64, bool) {
    if idled {
        let s = if cores < QUIET_CORES { streak + secs } else { 0.0 };
        (s, s >= QUIET_SECS)
    } else {
        let s = if cores >= BUSY_CORES { streak + secs } else { 0.0 };
        (s, s >= BUSY_SECS)
    }
}

impl BatchCpu {
    /// Clear `cpu.idle` left on by a previous run, which would otherwise keep an
    /// app on idle CPU forever.
    pub fn release_orphans() {
        let mut n = 0;
        for (path, name) in app_scopes() {
            if cgroup::read_cgroup_u64(&path, "cpu.idle").ok() == Some(1) && set_idle(&path, false).is_ok() {
                n += 1;
                eprintln!("startup: {} back on normal CPU (left idled by a previous run)", label(&path, &name));
            }
        }
        if n > 0 {
            println!("pressured: startup released {n} idled scope(s)");
        }
    }

    pub fn tick(&mut self) {
        // Every tick: an idled scope you just switched to gets its CPU back now,
        // not on the next sample.
        self.idled.retain(|p| {
            if !p.exists() {
                return false;
            }
            if in_use(p) {
                if set_idle(p, false).is_ok() {
                    eprintln!("batch cpu: {} is in use, back on normal CPU", label(p, ""));
                }
                return false;
            }
            true
        });

        self.ticks = self.ticks.wrapping_add(1);
        if !self.ticks.is_multiple_of(SAMPLE_EVERY) {
            return;
        }
        let now = Instant::now();
        let mut seen: Vec<PathBuf> = Vec::new();
        for (path, name) in app_scopes() {
            let Some(usage) = usage_usec(&path) else { continue };
            seen.push(path.clone());
            let Some(prev) = self.samples.get_mut(&path) else {
                self.samples.insert(path, Sample { usage_usec: usage, at: now, streak: 0.0 });
                continue;
            };
            let secs = now.duration_since(prev.at).as_secs_f64();
            if secs <= 0.0 {
                continue;
            }
            let cores = usage.saturating_sub(prev.usage_usec) as f64 / 1e6 / secs;
            prev.usage_usec = usage;
            prev.at = now;
            let idled = self.idled.contains(&path);
            // In use resets the busy streak: only time spent busy while you were
            // elsewhere counts toward idling.
            if !idled && in_use(&path) {
                prev.streak = 0.0;
                continue;
            }
            let (streak, flip) = step(cores, secs, prev.streak, idled);
            prev.streak = if flip { 0.0 } else { streak };
            if !flip {
                continue;
            }
            if idled {
                if set_idle(&path, false).is_ok() {
                    eprintln!("batch cpu: {} has quieted, back on normal CPU", label(&path, &name));
                }
                self.idled.retain(|p| p != &path);
            } else if classify::hard_exempt(&name, &raw_name(&path)) {
                // The spine never lives in app.slice, but never idle it if it does.
            } else {
                match set_idle(&path, true) {
                    Ok(()) => {
                        eprintln!(
                            "batch cpu: {} used {cores:.1} cores for {BUSY_SECS:.0}s in the background, \
                             now runs on idle CPU",
                            label(&path, &name)
                        );
                        self.idled.push(path);
                    }
                    Err(e) => eprintln!("batch cpu: failed to idle {}: {e}", path.display()),
                }
            }
        }
        self.samples.retain(|p, _| seen.contains(p));
    }
}

fn raw_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idles_only_after_a_full_busy_minute() {
        let (s, flip) = step(2.8, 5.0, 50.0, false);
        assert_eq!((s, flip), (55.0, false));
        let (_, flip) = step(2.8, 5.0, 55.0, false);
        assert!(flip);
        // One quiet sample resets the streak.
        assert_eq!(step(0.3, 5.0, 55.0, false), (0.0, false));
    }

    #[test]
    fn hands_back_only_after_a_quiet_minute() {
        assert_eq!(step(0.2, 5.0, 55.0, true).1, true);
        // Still busy while idled: stays idled, streak reset.
        assert_eq!(step(3.0, 5.0, 55.0, true), (0.0, false));
        // Between the thresholds counts as busy for an idled scope.
        assert_eq!(step(0.7, 5.0, 10.0, true), (0.0, false));
    }
}
