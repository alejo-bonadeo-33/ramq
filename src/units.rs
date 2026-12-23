//! Sizes such as `800M` and durations such as `20m`, in and out.

use crate::admission::Millis;

pub const KIB: u64 = 1 << 10;
pub const MIB: u64 = 1 << 20;
pub const GIB: u64 = 1 << 30;
pub const TIB: u64 = 1 << 40;

/// Parses `800M`, `4G`, `1.5G` or a plain number of bytes. Units are binary.
pub fn parse_size(text: &str) -> Result<u64, String> {
    let s = text.trim();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (number, unit) = s.split_at(split);
    let scale = match unit.to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => KIB,
        "M" | "MB" | "MIB" => MIB,
        "G" | "GB" | "GIB" => GIB,
        "T" | "TB" | "TIB" => TIB,
        _ => return Err(format!("`{text}` is not a size; write it as 800M or 4G")),
    };
    let bytes = if let Ok(whole) = number.parse::<u64>() {
        whole.checked_mul(scale)
    } else {
        match number.parse::<f64>() {
            Ok(n) if n.is_finite() => {
                let bytes = n * scale as f64;
                (bytes < u64::MAX as f64).then_some(bytes.round() as u64)
            }
            _ => return Err(format!("`{text}` is not a size; write it as 800M or 4G")),
        }
    };
    bytes.ok_or_else(|| format!("`{text}` is too large"))
}

/// Parses `90s`, `20m`, `2h`, `1m30s` or `0`.
pub fn parse_duration(text: &str) -> Result<Millis, String> {
    let s = text.trim();
    if s == "0" {
        return Ok(0);
    }
    let bad = || format!("`{text}` is not a duration; write it as 90s, 20m, 2h or 1m30s");
    if s.is_empty() {
        return Err(bad());
    }
    let mut total: Millis = 0;
    let mut rest = s;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit()).ok_or_else(bad)?;
        let count: u64 = rest[..digits].parse().map_err(|_| bad())?;
        rest = &rest[digits..];
        let unit = rest
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(rest.len());
        let scale = match &rest[..unit] {
            "ms" => 1,
            "s" => 1000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => return Err(bad()),
        };
        total = count
            .checked_mul(scale)
            .and_then(|ms| total.checked_add(ms))
            .ok_or_else(|| format!("`{text}` is too long"))?;
        rest = &rest[unit..];
    }
    Ok(total)
}

/// `4.0G`, `650M`, `12K`. Rounds down, so a printed limit is never above the real one.
pub fn fmt_size(bytes: u64) -> String {
    if bytes >= GIB {
        let tenths = u128::from(bytes) * 10 / u128::from(GIB);
        format!("{}.{}G", tenths / 10, tenths % 10)
    } else if bytes >= MIB {
        format!("{}M", bytes / MIB)
    } else if bytes >= KIB {
        format!("{}K", bytes / KIB)
    } else {
        format!("{bytes}B")
    }
}

/// As [`fmt_size`] but rounding up, for a figure to claim from.
pub fn fmt_size_up(bytes: u64) -> String {
    if bytes >= GIB {
        let tenths = (u128::from(bytes) * 10).div_ceil(u128::from(GIB));
        format!("{}.{}G", tenths / 10, tenths % 10)
    } else if bytes >= MIB {
        format!("{}M", bytes.div_ceil(MIB))
    } else if bytes >= KIB {
        format!("{}K", bytes.div_ceil(KIB))
    } else {
        format!("{bytes}B")
    }
}

/// A size as `--mem` takes it, rounded up: `8G`, `1536M`.
pub fn fmt_arg(bytes: u64) -> String {
    if bytes >= GIB && bytes.is_multiple_of(GIB) {
        format!("{}G", bytes / GIB)
    } else {
        format!("{}M", bytes.div_ceil(MIB).max(1))
    }
}

/// `40s`, `9m12s`, `2h5m`.
pub fn fmt_duration(ms: Millis) -> String {
    if ms == 0 {
        return "0s".into();
    }
    if ms < 100 {
        return format!("{ms}ms");
    }
    if ms < 1000 {
        return format!("0.{}s", ms / 100);
    }
    let secs = ms / 1000;
    match (secs / 3600, secs % 3600 / 60, secs % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, 0) => format!("{m}m"),
        (0, m, s) => format!("{m}m{s}s"),
        (h, 0, _) => format!("{h}h"),
        (h, m, _) => format!("{h}h{m}m"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("4G"), Ok(4_294_967_296));
        assert_eq!(parse_size("800M"), Ok(800 * MIB));
        assert_eq!(parse_size("1.5G"), Ok(GIB + GIB / 2));
        assert_eq!(parse_size("512k"), Ok(512 * KIB));
        assert_eq!(parse_size("2GiB"), Ok(2 * GIB));
        assert_eq!(parse_size("1048576"), Ok(MIB));
        for bad in ["", "G", "4X", "-1G", "4 G G", "1e3G", "99999999999999T"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
        assert_eq!(fmt_size(4 * GIB), "4.0G");
        assert_eq!(fmt_size(GIB * 31 / 10), "3.0G");
        assert_eq!(fmt_size(GIB * 31 / 10 + MIB), "3.1G");
        assert_eq!(fmt_size(650 * MIB), "650M");
        assert_eq!(fmt_size(0), "0B");
        assert_eq!(fmt_size_up(4 * GIB), "4.0G");
        assert_eq!(fmt_size_up(4 * GIB + 1), "4.1G");
        assert_eq!(fmt_size_up(650 * MIB + 1), "651M");
        assert_eq!(fmt_size_up(0), "0B");
        assert_eq!(fmt_arg(8 * GIB), "8G");
        assert_eq!(fmt_arg(GIB + GIB / 2), "1536M");
        assert_eq!(fmt_arg(200 * MIB + 1), "201M");
        assert_eq!(parse_size(&fmt_arg(3 * GIB + 5)), Ok(3 * GIB + MIB));
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("0"), Ok(0));
        assert_eq!(parse_duration("20m"), Ok(1_200_000));
        assert_eq!(parse_duration("1m40s"), Ok(100_000));
        assert_eq!(parse_duration("2h"), Ok(7_200_000));
        assert_eq!(parse_duration("500ms"), Ok(500));
        for bad in [
            "",
            "20",
            "m",
            "20x",
            "1.5h",
            "-5m",
            "5m3",
            "999999999999999999d",
        ] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
        assert_eq!(fmt_duration(100_000), "1m40s");
        assert_eq!(fmt_duration(552_000), "9m12s");
        assert_eq!(fmt_duration(1_200_000), "20m");
        assert_eq!(fmt_duration(40_000), "40s");
        assert_eq!(fmt_duration(7_500_000), "2h5m");
        assert_eq!(fmt_duration(300), "0.3s");
        assert_eq!(fmt_duration(7), "7ms");
        assert_eq!(parse_duration(&fmt_duration(7)), Ok(7));
        assert_eq!(fmt_duration(0), "0s");
    }
}
