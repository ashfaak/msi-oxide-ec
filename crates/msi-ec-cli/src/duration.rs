//! Human-friendly durations: `"90"`, `"30s"`, `"15m"`, `"2h"`, `"1h30m"`, `"1d"`.

/// Parses a human duration into whole seconds.
///
/// Grammar: either a plain integer (seconds), or one or more `<int><unit>`
/// groups with units `d`, `h`, `m`, `s` (case-insensitive), each unit used
/// at most once and in descending order (`1h30m`, not `30m1h`). Whitespace
/// around the input is ignored. Zero and overflowing values are rejected.
pub fn parse_duration(input: &str) -> Result<u64, String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("duration is empty (try e.g. 30s, 15m, 2h, 1h30m or 90)".into());
    }

    let total = if s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse::<u64>()
            .map_err(|_| format!("duration '{s}' is too large"))?
    } else {
        parse_units(s)?
    };

    if total == 0 {
        return Err(format!("duration '{s}' must be greater than zero"));
    }
    Ok(total)
}

fn parse_units(s: &str) -> Result<u64, String> {
    const UNITS: [(char, u64); 4] = [('d', 86_400), ('h', 3_600), ('m', 60), ('s', 1)];
    let invalid = || format!("invalid duration '{s}' (expected e.g. 30s, 15m, 2h, 1h30m or 90)");

    let mut total: u64 = 0;
    // Index into UNITS of the next unit allowed (enforces descending, no repeats).
    let mut next_unit = 0usize;
    let mut digits = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit = c.to_ascii_lowercase();
        let Some(pos) = UNITS.iter().position(|(u, _)| *u == unit) else {
            return Err(invalid());
        };
        if digits.is_empty() {
            return Err(invalid());
        }
        if pos < next_unit {
            return Err(format!(
                "invalid duration '{s}': units must appear once each, largest first (d, h, m, s)"
            ));
        }
        next_unit = pos + 1;
        let n: u64 = digits
            .parse()
            .map_err(|_| format!("duration '{s}' is too large"))?;
        digits.clear();
        total = n
            .checked_mul(UNITS[pos].1)
            .and_then(|v| total.checked_add(v))
            .ok_or_else(|| format!("duration '{s}' is too large"))?;
    }
    if !digits.is_empty() {
        // Trailing bare number after a unit, e.g. "1h30".
        return Err(format!(
            "invalid duration '{s}': '{digits}' is missing a unit (s, m, h or d)"
        ));
    }
    Ok(total)
}

/// Formats seconds compactly: `45s`, `15m`, `1h30m`, `2h0m5s` -> `2h5s`, `1d2h`.
pub fn format_duration(secs: u64) -> String {
    if secs == 0 {
        return "0s".into();
    }
    let parts = [
        (secs / 86_400, 'd'),
        ((secs % 86_400) / 3_600, 'h'),
        ((secs % 3_600) / 60, 'm'),
        (secs % 60, 's'),
    ];
    parts
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, u)| format!("{n}{u}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_durations() {
        let cases = [
            ("90", 90),
            ("1", 1),
            ("30s", 30),
            ("15m", 900),
            ("2h", 7_200),
            ("1h30m", 5_400),
            ("1h30m15s", 5_415),
            ("1d", 86_400),
            ("1d2h", 93_600),
            ("2H", 7_200),
            ("1H30M", 5_400),
            ("  45s  ", 45),
            ("0h5m", 300),
            ("90m", 5_400),
            ("007s", 7),
        ];
        for (input, want) in cases {
            assert_eq!(parse_duration(input), Ok(want), "{input:?}");
        }
    }

    #[test]
    fn zero_is_rejected() {
        for input in ["0", "0s", "0m", "0h0m", "000"] {
            let e = parse_duration(input).unwrap_err();
            assert!(e.contains("greater than zero"), "{input:?}: {e}");
        }
    }

    #[test]
    fn garbage_is_rejected() {
        for input in [
            "", "   ", "abc", "s", "m30", "1x", "1.5h", "-5", "+5", "1h 30m", "1h30", "30m1h",
            "1h1h", "1hh", "h1", "1 h", "5ms",
        ] {
            assert!(parse_duration(input).is_err(), "{input:?} should fail");
        }
    }

    #[test]
    fn overflow_is_rejected() {
        assert!(parse_duration("99999999999999999999999")
            .unwrap_err()
            .contains("too large"));
        assert!(parse_duration("999999999999999999d")
            .unwrap_err()
            .contains("too large"));
        assert_eq!(parse_duration(&u64::MAX.to_string()), Ok(u64::MAX));
    }

    #[test]
    fn error_messages_are_helpful() {
        assert!(parse_duration("").unwrap_err().contains("30s"));
        assert!(parse_duration("1h30")
            .unwrap_err()
            .contains("missing a unit"));
        assert!(parse_duration("30m1h")
            .unwrap_err()
            .contains("largest first"));
    }

    #[test]
    fn formatting() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(45), "45s");
        assert_eq!(format_duration(900), "15m");
        assert_eq!(format_duration(5_400), "1h30m");
        assert_eq!(format_duration(7_205), "2h5s");
        assert_eq!(format_duration(93_600), "1d2h");
        for secs in [
            1, 59, 60, 61, 3_599, 3_600, 5_415, 86_399, 86_400, 1_000_000,
        ] {
            assert_eq!(
                parse_duration(&format_duration(secs)),
                Ok(secs),
                "roundtrip {secs}"
            );
        }
    }
}
