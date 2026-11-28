//! Human-readable formatting helpers.

/// Formats a duration in nanoseconds as a compact human string, e.g. `1d 2h 3m`, `4m 5s`, `850ms`.
pub fn duration(ns: i64) -> String {
    if ns < 0 {
        return format!("-{}", duration(ns.saturating_neg()));
    }
    let ms = ns / 1_000_000;
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    let s = ms / 1_000;
    let (d, h, m, sec) = (s / 86_400, (s % 86_400) / 3_600, (s % 3_600) / 60, s % 60);
    match (d, h, m) {
        (0, 0, 0) => format!("{sec}s"),
        (0, 0, _) => format!("{m}m {sec}s"),
        (0, _, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h {m}m"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_durations() {
        const S: i64 = 1_000_000_000;
        assert_eq!(duration(850_000_000), "850ms");
        assert_eq!(duration(5 * S), "5s");
        assert_eq!(duration(4 * 60 * S + 5 * S), "4m 5s");
        assert_eq!(duration(2 * 3600 * S + 3 * 60 * S + 9 * S), "2h 3m");
        assert_eq!(duration(86_400 * S + 2 * 3600 * S + 3 * 60 * S), "1d 2h 3m");
        assert_eq!(duration(-5 * S), "-5s");
    }
}
