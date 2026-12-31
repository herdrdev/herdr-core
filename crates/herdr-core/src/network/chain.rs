//! The shared network protocol, plus the clock and naming helpers only core needs.

pub use herdr_net::*;
use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 100 years; keeps `clock() + secs` well within JS `Number.MAX_SAFE_INTEGER` (2^53 - 1).
pub const MAX_DURATION_SECS: u64 = 3_155_760_000;
const MAX_SAFE_INT: u64 = 9_007_199_254_740_991;

fn invalid_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

pub fn clock() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

pub fn valid_member_name(name: &str) -> bool {
    crate::addr::check_name(name).is_ok()
}

pub fn parse_duration(raw: &str) -> io::Result<u64> {
    let s = raw.trim();
    let digits = s.trim_end_matches(['s', 'm', 'h', 'd']);
    let factor = match &s[digits.len()..] {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => 0,
    };
    if !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && factor > 0
        && let Some(secs) = digits.parse::<u64>().ok().and_then(|qty| qty.checked_mul(factor))
        && secs > 0
    {
        if secs > MAX_DURATION_SECS || clock().saturating_add(secs) > MAX_SAFE_INT {
            return Err(invalid_data(format!("duration {raw:?} exceeds maximum allowed (100 years)")));
        }
        return Ok(secs);
    }
    Err(invalid_data(format!("invalid duration {raw:?}: use a positive number followed by s, m, h, or d")))
}

pub async fn until_expiry(deadline: Option<u64>, now: u64) {
    if let Some(expiry) = deadline {
        // Short sleep slices also bound wall-clock drift after host suspend/resume.
        tokio::time::sleep(Duration::from_secs(expiry.saturating_sub(now).min(30))).await;
    } else {
        std::future::pending().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_names_and_durations() {
        for good in ["laptop", "office-desktop", "box_1.2", "0host", "t0", "t3po"] {
            assert!(valid_member_name(good), "{good}");
        }
        for bad in ["", "Laptop", "-bad", ".bad", "t1", "t9z", "t1b", "a/b", &"a".repeat(33)] {
            assert!(!valid_member_name(bad), "{bad}");
        }
        assert_eq!(parse_duration("60s").unwrap(), 60);
        assert_eq!(parse_duration("30m").unwrap(), 1800);
        assert_eq!(parse_duration("2h").unwrap(), 7200);
        assert_eq!(parse_duration("7d").unwrap(), 604_800);
        assert_eq!(parse_duration("36525d").unwrap(), MAX_DURATION_SECS);
        let over_err = parse_duration("36526d").unwrap_err().to_string();
        assert!(over_err.contains("exceeds maximum"), "{over_err}");
        for bad in ["", "0s", "30", "-5m", "+5m", "10w", "30mm", "3155760001s", "999999999999999999d"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }
}
