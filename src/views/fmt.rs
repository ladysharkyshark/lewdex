//! Numbers as people read them, for pages and the task status panel.

/// A size in binary units: `512 B`, `117.7 MiB`.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit + 1 < UNITS.len() {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

/// `H:MM:SS`, rounded to the second; anything not a positive number is 0.
pub fn duration_hms(secs: f64) -> String {
    let total = if secs.is_finite() && secs > 0.0 {
        secs.round() as u64
    } else {
        0
    };
    format!("{}:{:02}:{:02}", total / 3600, total / 60 % 60, total % 60)
}

pub fn bit_rate(bps: u64) -> String {
    if bps >= 1_000_000 {
        format!("{:.1} Mb/s", bps as f64 / 1e6)
    } else if bps >= 1_000 {
        format!("{:.0} kb/s", bps as f64 / 1e3)
    } else {
        format!("{bps} b/s")
    }
}

/// `v` to at most `decimals` places, without trailing zeros.
pub fn trim_num(v: f64, decimals: usize) -> String {
    let s = format!("{v:.decimals$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s
    }
}

pub fn channels(n: u32) -> String {
    match n {
        1 => "mono".into(),
        2 => "stereo".into(),
        6 => "5.1 (6 ch)".into(),
        8 => "7.1 (8 ch)".into(),
        n => format!("{n} ch"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_helpers() {
        assert_eq!(bytes(500), "500 B");
        assert_eq!(bytes(1536), "1.5 KiB");
        assert_eq!(bytes(5 << 40), "5.0 TiB");
        assert_eq!(bytes(5 << 50), "5120.0 TiB");
        assert_eq!(duration_hms(0.0), "0:00:00");
        assert_eq!(duration_hms(59.6), "0:01:00");
        assert_eq!(duration_hms(36_000.0), "10:00:00");
        assert_eq!(duration_hms(f64::NAN), "0:00:00");
        assert_eq!(bit_rate(999), "999 b/s");
        assert_eq!(bit_rate(128_000), "128 kb/s");
        assert_eq!(trim_num(24.0, 3), "24");
        assert_eq!(trim_num(23.976, 3), "23.976");
        assert_eq!(trim_num(44.1, 1), "44.1");
        assert_eq!(channels(6), "5.1 (6 ch)");
    }
}
