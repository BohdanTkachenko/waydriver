//! Durations as the command line writes them: `500ms`, `30s`, `5m`, `60h`.

use std::time::Duration;

/// Stands in for "forever". Far enough away to never fire, close enough that
/// adding it to a clock can't overflow.
pub const FOREVER: Duration = Duration::from_secs(100 * 365 * 24 * 3600);

pub fn parse_duration(s: &str) -> Result<Duration, String> {
    if s == "none" {
        return Ok(FOREVER);
    }
    let digits = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (number, unit) = s.split_at(digits);
    let hint = || "expected a number and a unit, like 500ms, 30s, 5m or 60h, or `none`".to_string();
    let number: u64 = number.parse().map_err(|_| hint())?;
    let ms = match unit {
        "ms" => 1,
        "s" => 1000,
        "m" => 60 * 1000,
        "h" => 3600 * 1000,
        "d" => 24 * 3600 * 1000,
        _ => return Err(hint()),
    };
    Ok(Duration::from_millis(number.saturating_mul(ms)).min(FOREVER))
}

/// Coarse age for listings.
pub fn format_age(seconds: u64) -> String {
    match seconds {
        0..=119 => format!("{seconds}s"),
        120..=7199 => format!("{}m", seconds / 60),
        7200..=172_799 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_units() {
        assert_eq!(parse_duration("500ms"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_duration("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_duration("60h"), Ok(Duration::from_secs(216_000)));
        assert_eq!(parse_duration("none"), Ok(FOREVER));
        assert_eq!(parse_duration("99999999999999999d"), Ok(FOREVER));
    }

    #[test]
    fn rejects_missing_or_unknown_units() {
        for s in ["", "5", "s", "5 s", "-5s", "5x", "1.5h"] {
            assert!(parse_duration(s).is_err(), "{s:?}");
        }
    }

    #[test]
    fn ages_are_coarse() {
        assert_eq!(format_age(5), "5s");
        assert_eq!(format_age(600), "10m");
        assert_eq!(format_age(7200), "2h");
        assert_eq!(format_age(60 * 3600), "2d");
    }
}
