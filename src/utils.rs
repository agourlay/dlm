use std::io::Write;
use std::time::Duration;

const SECS_PER_MINUTE: u64 = 60;
const SECS_PER_HOUR: u64 = 60 * SECS_PER_MINUTE;

/// `println!` without the panic when stdout is closed, as `dlm … | head` does:
/// losing the output is no reason to abort the downloads.
pub fn print_stdout(line: &str) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

/// `eprintln!` without the panic when stderr is closed.
pub fn print_stderr(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// Human readable duration for the end-of-run report, e.g. `45s`, `3m 12s`,
/// `1h 02m 03s`. Sub-second runs render as `0s`.
pub fn pretty_duration(duration: Duration) -> String {
    let total_secs = duration.as_secs();
    let hours = total_secs / SECS_PER_HOUR;
    let minutes = (total_secs % SECS_PER_HOUR) / SECS_PER_MINUTE;
    let seconds = total_secs % SECS_PER_MINUTE;
    if hours > 0 {
        format!("{hours}h {minutes:02}m {seconds:02}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use super::pretty_duration;
    use std::time::Duration;

    #[test]
    fn pretty_duration_seconds_only() {
        assert_eq!(pretty_duration(Duration::from_secs(45)), "45s");
        assert_eq!(pretty_duration(Duration::from_secs(0)), "0s");
        // sub-second runs are floored to zero rather than rendering "0.4s"
        assert_eq!(pretty_duration(Duration::from_millis(400)), "0s");
    }

    #[test]
    fn pretty_duration_minutes() {
        assert_eq!(pretty_duration(Duration::from_secs(72)), "1m 12s");
        // seconds are zero padded so consecutive runs line up in the report
        assert_eq!(pretty_duration(Duration::from_secs(65)), "1m 05s");
        assert_eq!(pretty_duration(Duration::from_secs(59 * 60)), "59m 00s");
    }

    #[test]
    fn pretty_duration_hours() {
        assert_eq!(pretty_duration(Duration::from_secs(3600)), "1h 00m 00s");
        assert_eq!(pretty_duration(Duration::from_secs(3723)), "1h 02m 03s");
        // hours are not capped at 24 - a long run stays readable
        assert_eq!(
            pretty_duration(Duration::from_secs(100 * 3600)),
            "100h 00m 00s"
        );
    }
}
