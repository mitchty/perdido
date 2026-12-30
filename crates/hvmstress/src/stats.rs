use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::phase::Phase;
use crate::timeline::human;

/// How long a phase took across every time any VM went through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tally {
    pub count: u32,
    pub total: Duration,
    pub min: Duration,
    pub max: Duration,
}

impl Tally {
    fn once(took: Duration) -> Self {
        Self {
            count: 1,
            total: took,
            min: took,
            max: took,
        }
    }

    fn record(&mut self, took: Duration) {
        self.count += 1;
        self.total += took;
        self.min = self.min.min(took);
        self.max = self.max.max(took);
    }

    /// Mean time, zero for a tally nothing was recorded in.
    pub fn avg(&self) -> Duration {
        self.total.checked_div(self.count).unwrap_or_default()
    }
}

/// What the whole run is up to, shared by every VM task so it survives the
/// tasks being cancelled when the run is interrupted.
#[derive(Debug, Default)]
pub struct Stats {
    actions: AtomicU64,
    running: AtomicU32,
    failed: AtomicU32,
    finished: AtomicU32,
    phases: Mutex<Vec<(Phase, Tally)>>,
}

impl Stats {
    /// Note a VM starting, it counts as running until the guard goes away.
    pub fn vm_started(self: &Arc<Self>) -> Running {
        self.running.fetch_add(1, Ordering::Relaxed);
        Running(Arc::clone(self))
    }

    /// Note that a VM got through one action.
    pub fn action_done(&self) {
        self.actions.fetch_add(1, Ordering::Relaxed);
    }

    /// Note how long a VM spent in `phase`.
    pub fn record(&self, phase: Phase, took: Duration) {
        let mut phases = self.phases.lock().unwrap_or_else(PoisonError::into_inner);
        match phases.iter_mut().find(|(seen, _)| *seen == phase) {
            Some((_, tally)) => tally.record(took),
            None => phases.push((phase, Tally::once(took))),
        }
    }

    pub fn actions(&self) -> u64 {
        self.actions.load(Ordering::Relaxed)
    }

    /// Every phase that happened at least once, in [`Phase::ALL`] order.
    pub fn phases(&self) -> Vec<(Phase, Tally)> {
        let phases = self.phases.lock().unwrap_or_else(PoisonError::into_inner);
        Phase::ALL
            .into_iter()
            .filter_map(|phase| {
                phases
                    .iter()
                    .find(|(seen, _)| *seen == phase)
                    .map(|(_, tally)| (phase, *tally))
            })
            .collect()
    }

    /// One line for the live view header.
    pub fn header_line(&self) -> String {
        format!(
            "{} vms running, {} actions done, {} failed, {} finished",
            self.running.load(Ordering::Relaxed),
            self.actions(),
            self.failed.load(Ordering::Relaxed),
            self.finished.load(Ordering::Relaxed),
        )
    }

    /// The per phase table printed at the end of a run, one line per phase.
    pub fn phase_table(&self) -> Vec<String> {
        self.phases()
            .into_iter()
            .map(|(phase, tally)| {
                format!(
                    "{:<13} n={:<5} min {:>8} avg {:>8} max {:>8}",
                    phase.name(),
                    tally.count,
                    human(tally.min),
                    human(tally.avg()),
                    human(tally.max),
                )
            })
            .collect()
    }
}

/// A VM that is running, no longer counted as such once this is dropped.
#[derive(Debug)]
pub struct Running(Arc<Stats>);

impl Running {
    /// Note how the VM ended, a VM that is just dropped, ie because the run
    /// was interrupted, is neither failed nor finished.
    pub fn end(self, failed: bool) {
        let counter = if failed {
            &self.0.failed
        } else {
            &self.0.finished
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn a_tally_tracks_count_min_avg_and_max() {
        let stats = Stats::default();
        [2, 8, 5]
            .into_iter()
            .for_each(|secs| stats.record(Phase::Boot, secs * SECOND));

        assert_eq!(
            stats.phases(),
            [(
                Phase::Boot,
                Tally {
                    count: 3,
                    total: 15 * SECOND,
                    min: 2 * SECOND,
                    max: 8 * SECOND,
                }
            )]
        );
        assert_eq!(stats.phases()[0].1.avg(), 5 * SECOND);
    }

    #[test]
    fn phases_come_back_in_the_order_vms_meet_them() {
        let stats = Stats::default();
        [Phase::Migrate, Phase::Create, Phase::Restart]
            .into_iter()
            .for_each(|phase| stats.record(phase, SECOND));

        let order: Vec<Phase> = stats.phases().into_iter().map(|(phase, _)| phase).collect();
        assert_eq!(order, [Phase::Create, Phase::Restart, Phase::Migrate]);
    }

    #[test]
    fn running_vms_are_counted_until_they_end_or_are_dropped() {
        let stats = Arc::new(Stats::default());
        let (ended, failed, dropped) = (stats.vm_started(), stats.vm_started(), stats.vm_started());
        assert_eq!(
            stats.header_line(),
            "3 vms running, 0 actions done, 0 failed, 0 finished"
        );

        ended.end(false);
        failed.end(true);
        stats.action_done();
        assert_eq!(
            stats.header_line(),
            "1 vms running, 1 actions done, 1 failed, 1 finished"
        );

        drop(dropped);
        assert_eq!(
            stats.header_line(),
            "0 vms running, 1 actions done, 1 failed, 1 finished"
        );
    }

    #[test]
    fn the_table_has_a_line_per_phase_seen() {
        let stats = Stats::default();
        stats.record(Phase::Boot, 69 * SECOND);
        let table = stats.phase_table();

        assert_eq!(table.len(), 1);
        assert!(table[0].starts_with("boot"));
        assert!(table[0].contains("1m09.0s"));
    }
}
