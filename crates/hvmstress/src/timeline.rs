use std::time::{Duration, Instant};

use crate::phase::Phase;

/// Stopwatch for one VM that moves from phase to phase.
#[derive(Debug, Default)]
pub struct Timeline {
    entered: Option<(Phase, Instant)>,
}

impl Timeline {
    /// Start `phase` at `now`, closing the phase before it. Returns the closed
    /// phase and how long it lasted, if there was one.
    pub fn enter(&mut self, phase: Phase, now: Instant) -> Option<(Phase, Duration)> {
        self.entered
            .replace((phase, now))
            .map(|(closed, since)| (closed, now.saturating_duration_since(since)))
    }

    /// Close the current phase at `now` without starting another.
    pub fn finish(&mut self, now: Instant) -> Option<(Phase, Duration)> {
        self.entered
            .take()
            .map(|(closed, since)| (closed, now.saturating_duration_since(since)))
    }
}

/// Short human readable duration, `4.2s`, `1m09.3s` or `1h02m09s`. Tenths of
/// a second stop mattering once it is minutes, and hours show up by 3600s.
pub fn human(took: Duration) -> String {
    let secs = took.as_secs_f64();
    if secs < 60.0 {
        format!("{secs:.1}s")
    } else if secs < 3_600.0 {
        format!("{}m{:04.1}s", (secs / 60.0).floor(), secs % 60.0)
    } else {
        let whole = took.as_secs();
        format!(
            "{}h{:02}m{:02}s",
            whole / 3_600,
            whole % 3_600 / 60,
            whole % 60
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn entering_a_phase_reports_how_long_the_previous_one_took() {
        let start = Instant::now();
        let mut timeline = Timeline::default();

        assert_eq!(timeline.enter(Phase::Create, start), None);
        assert_eq!(
            timeline.enter(Phase::Boot, start + 3 * SECOND),
            Some((Phase::Create, 3 * SECOND))
        );
        assert_eq!(
            timeline.finish(start + 10 * SECOND),
            Some((Phase::Boot, 7 * SECOND))
        );
    }

    #[test]
    fn finishing_with_nothing_running_reports_nothing() {
        assert_eq!(Timeline::default().finish(Instant::now()), None);
    }

    #[test]
    fn a_clock_that_goes_backwards_counts_as_zero() {
        let start = Instant::now();
        let mut timeline = Timeline::default();
        timeline.enter(Phase::Create, start + SECOND);
        assert_eq!(
            timeline.finish(start),
            Some((Phase::Create, Duration::ZERO))
        );
    }

    #[test]
    fn durations_read_well() {
        assert_eq!(human(Duration::from_millis(4_240)), "4.2s");
        assert_eq!(human(Duration::from_millis(69_300)), "1m09.3s");
        assert_eq!(human(Duration::from_secs(600)), "10m00.0s");
        assert_eq!(human(Duration::from_secs(3_600)), "1h00m00s");
        assert_eq!(human(Duration::from_millis(3_723_900)), "1h02m03s");
        assert_eq!(human(Duration::from_secs(90_061)), "25h01m01s");
    }
}
