//! CPU heat and thermal throttling, for `pressured status`.
//!
//! The kernel's throttle counters (`thermal_throttle/*_total_time_ms`) only go
//! up, so a lifetime total says nothing about now: 14 minutes of throttling
//! over nine days reads as alarming and is 0.1% of the time. The status line
//! samples the counters twice and reports the share of that window spent
//! throttled, next to the package temperature against TjMax and the mean clock.

use std::fs;
use std::time::{Duration, Instant};

const CPU_DIR: &str = "/sys/devices/system/cpu";

/// Throttle time so far, from the package counter on cpu0 (one package here).
fn package_throttle_ms() -> Option<u64> {
    read_u64(&format!(
        "{CPU_DIR}/cpu0/thermal_throttle/package_throttle_total_time_ms"
    ))
}

fn read_u64(path: &str) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Package temperature in millidegrees: the `x86_pkg_temp` zone, else `TCPU`.
fn package_temp_mc() -> Option<u64> {
    let mut fallback = None;
    for e in fs::read_dir("/sys/class/thermal").ok()?.flatten() {
        let p = e.path();
        let kind = fs::read_to_string(p.join("type")).unwrap_or_default();
        let temp = read_u64(&p.join("temp").to_string_lossy());
        match kind.trim() {
            "x86_pkg_temp" => return temp,
            "TCPU" => fallback = temp,
            _ => {}
        }
    }
    fallback
}

/// TjMax from coretemp's package sensor, in millidegrees.
fn tjmax_mc() -> Option<u64> {
    for e in fs::read_dir("/sys/class/hwmon").ok()?.flatten() {
        let p = e.path();
        if fs::read_to_string(p.join("name"))
            .map(|n| n.trim() == "coretemp")
            .unwrap_or(false)
        {
            return read_u64(&p.join("temp1_crit").to_string_lossy());
        }
    }
    None
}

/// Mean current clock and the highest max clock across CPUs, in kHz.
fn clocks_khz() -> Option<(u64, u64)> {
    let (mut sum, mut n, mut max) = (0u64, 0u64, 0u64);
    for e in fs::read_dir(CPU_DIR).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with("cpu")
            || !name[3..].chars().all(|c| c.is_ascii_digit())
            || name.len() == 3
        {
            continue;
        }
        let base = e.path().join("cpufreq");
        if let Some(cur) = read_u64(&base.join("scaling_cur_freq").to_string_lossy()) {
            sum += cur;
            n += 1;
        }
        if let Some(m) = read_u64(&base.join("cpuinfo_max_freq").to_string_lossy()) {
            max = max.max(m);
        }
    }
    (n > 0).then(|| (sum / n, max))
}

/// Share of a window spent throttled, from two counter readings.
fn throttled_pct(before_ms: u64, after_ms: u64, window: Duration) -> f64 {
    let w = window.as_millis().max(1) as f64;
    (after_ms.saturating_sub(before_ms) as f64 / w * 100.0).min(100.0)
}

/// One status line. Samples the throttle counter over `window`.
pub fn status_line(window: Duration) -> String {
    let Some(before) = package_throttle_ms() else {
        return "CPU heat: unknown — no thermal_throttle counters (not Intel, or a VM)".to_string();
    };
    let t0 = Instant::now();
    std::thread::sleep(window);
    let after = package_throttle_ms().unwrap_or(before);
    render(
        throttled_pct(before, after, t0.elapsed()),
        package_temp_mc(),
        tjmax_mc(),
        clocks_khz(),
    )
}

fn render(pct: f64, temp: Option<u64>, tjmax: Option<u64>, clocks: Option<(u64, u64)>) -> String {
    let heat = match (temp, tjmax) {
        (Some(t), Some(j)) => format!("{}°C of {}°C", t / 1000, j / 1000),
        (Some(t), None) => format!("{}°C", t / 1000),
        _ => "temperature unknown".to_string(),
    };
    let clock = match clocks {
        Some((cur, max)) => format!(
            ", clock {:.1} of {:.1} GHz",
            cur as f64 / 1e6,
            max as f64 / 1e6
        ),
        None => String::new(),
    };
    let (colour, verdict) = if pct >= 10.0 {
        (
            "\x1b[31m",
            format!("throttled {pct:.0}% of the last second"),
        )
    } else if pct > 0.0 {
        (
            "\x1b[33m",
            format!("throttled {pct:.0}% of the last second"),
        )
    } else {
        ("\x1b[32m", "not throttling".to_string())
    };
    format!("{colour}CPU heat: {heat}{clock} — {verdict}\x1b[0m")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttled_share_is_the_counter_delta_over_the_window() {
        assert_eq!(throttled_pct(1000, 1000, Duration::from_secs(1)), 0.0);
        assert_eq!(throttled_pct(1000, 1250, Duration::from_secs(1)), 25.0);
        // Rounding in the counters must never print over 100%.
        assert_eq!(throttled_pct(0, 1200, Duration::from_secs(1)), 100.0);
        // A counter that went backwards (reset) reads as none, not a huge number.
        assert_eq!(throttled_pct(900, 100, Duration::from_secs(1)), 0.0);
    }

    #[test]
    fn renders_temperature_clock_and_verdict() {
        let s = render(
            0.0,
            Some(71_000),
            Some(100_000),
            Some((2_500_000, 4_700_000)),
        );
        assert!(
            s.contains("71°C of 100°C")
                && s.contains("2.5 of 4.7 GHz")
                && s.contains("not throttling")
        );
        let s = render(40.0, None, None, None);
        assert!(s.contains("temperature unknown") && s.contains("throttled 40%"));
    }
}
