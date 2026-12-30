use std::sync::Arc;
use std::time::{Duration, Instant};

use color_eyre::eyre::Report;
use thiserror::Error;
use tracing::{Instrument, info, warn};

use crate::phase::{Action, Phase, Planner};
use crate::stats::Stats;
use crate::supervisor::VmReport;
use crate::timeline::{Timeline, human};
use crate::ui::VmView;

#[derive(Debug, Error)]
#[error("simulated failure in {0}")]
struct SimFailure(Phase);

/// Run the `index`th fake VM through the same random actions as a real one
/// without touching a cluster, so the live view and the failure policies can
/// be exercised anywhere. Every fifth VM fails at its third action.
pub async fn walk(
    index: u32,
    stats: Arc<Stats>,
    seed: u64,
    max_actions: Option<u32>,
    snapshots: bool,
) -> VmReport {
    let running = stats.vm_started();
    let view = VmView::new(format!("vm-{index:03}"));
    let name = view.name().to_owned();
    let mut timeline = Timeline::default();
    let outcome = steps(
        index,
        Planner::for_vm(seed, index, &Action::pool(snapshots)),
        max_actions,
        &view,
        &mut timeline,
        &stats,
    )
    .instrument(view.span().clone())
    .await;

    if let Some((phase, took)) = timeline.finish(Instant::now()) {
        if outcome.is_ok() {
            stats.record(phase, took);
        }
        view.span().in_scope(|| match outcome {
            Ok(()) => info!(%phase, took = %human(took), "phase complete"),
            Err(_) => warn!(%phase, took = %human(took), "phase failed"),
        });
    }
    running.end(outcome.is_err());
    // A Report remembers the span it was created in, which would keep the
    // failed vm's progress bar on screen until the run ends, so it has to be
    // made out here after the span is done with.
    VmReport {
        name,
        error: outcome.err().map(Report::new),
    }
}

/// Where a fake vm is, and the means to move it on.
struct Walk<'a> {
    index: u32,
    view: &'a VmView,
    timeline: &'a mut Timeline,
    stats: &'a Stats,
    /// Phases gone through, so each one takes a different time.
    step: usize,
    actions: u32,
}

impl Walk<'_> {
    /// Spend a while in `phase`, failing if this vm is the one meant to.
    async fn go(&mut self, phase: Phase, next: Option<Phase>) -> Result<(), SimFailure> {
        self.view.set_phase(phase, next);
        if let Some((closed, took)) = self.timeline.enter(phase, Instant::now()) {
            self.stats.record(closed, took);
            info!(phase = %closed, took = %human(took), "phase complete");
        }
        if fails(self.index, self.actions, phase) {
            return Err(SimFailure(phase));
        }
        if phase != Phase::Done {
            tokio::time::sleep(delay(self.index, self.step)).await;
        }
        self.step += 1;
        Ok(())
    }

    fn action_done(&mut self, action: Action) {
        self.actions += 1;
        self.stats.action_done();
        info!(action = %action.phase(), "action complete");
    }
}

async fn steps(
    index: u32,
    mut planner: Planner,
    max_actions: Option<u32>,
    view: &VmView,
    timeline: &mut Timeline,
    stats: &Stats,
) -> Result<(), SimFailure> {
    let mut walk = Walk {
        index,
        view,
        timeline,
        stats,
        step: 0,
        actions: 0,
    };
    walk.go(Phase::Create, Some(Phase::Boot)).await?;
    walk.go(Phase::Boot, Some(Phase::InitialLogin)).await?;
    walk.go(Phase::InitialLogin, Some(planner.next_phase(max_actions)))
        .await?;

    while !planner.finished(max_actions) {
        let action = planner.advance(max_actions, true);
        match action {
            Action::Restart => {
                walk.go(Phase::Restart, Some(Phase::VerifyLogin)).await?;
                walk.go(Phase::VerifyLogin, Some(planner.next_phase(max_actions)))
                    .await?;
            }
            Action::Migrate | Action::Snapshot => {
                walk.go(action.phase(), Some(planner.next_phase(max_actions)))
                    .await?;
            }
        }
        walk.action_done(action);
    }
    walk.go(Phase::Done, None).await
}

/// The fake vms that fail do so as they start their third action.
const FAILING_AFTER_ACTIONS: u32 = 2;

fn fails(index: u32, actions_done: u32, phase: Phase) -> bool {
    index % 5 == 4
        && actions_done == FAILING_AFTER_ACTIONS
        && matches!(phase, Phase::Restart | Phase::Migrate | Phase::Snapshot)
}

/// Spread phase durations out per VM so the bars visibly drift apart.
fn delay(index: u32, step: usize) -> Duration {
    let jitter = (u64::from(index) * 7919 + (step as u64) * 104_729) % 1_600;
    Duration::from_millis(400 + jitter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delay_is_bounded() {
        let max = (0..=u16::MAX)
            .flat_map(|index| (0..40).map(move |step| delay(u32::from(index), step)))
            .max();
        assert!(max.is_some_and(|d| d < Duration::from_millis(2_000)));
    }

    #[test]
    fn only_every_fifth_vm_fails_and_only_starting_its_third_action() {
        let failing: Vec<_> = (0..10)
            .flat_map(|index| (0..5).map(move |done| (index, done)))
            .flat_map(|(index, done)| Phase::ALL.map(move |phase| (index, done, phase)))
            .filter(|&(index, done, phase)| fails(index, done, phase))
            .collect();
        assert_eq!(
            failing,
            [
                (4, 2, Phase::Restart),
                (4, 2, Phase::Migrate),
                (4, 2, Phase::Snapshot),
                (9, 2, Phase::Restart),
                (9, 2, Phase::Migrate),
                (9, 2, Phase::Snapshot),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_capped_vm_finishes_having_done_at_least_that_many_actions() {
        let stats = Arc::new(Stats::default());
        let report = walk(0, Arc::clone(&stats), 1, Some(3), true).await;

        assert!(report.error.is_none());
        assert!(stats.actions() >= 3);
        assert!(stats.header_line().starts_with("0 vms running"));
        assert!(stats.header_line().ends_with("0 failed, 1 finished"));
    }

    #[tokio::test(start_paused = true)]
    async fn snapshots_happen_only_when_they_are_enabled() {
        let snapshots = |enabled| async move {
            let stats = Arc::new(Stats::default());
            for index in [0, 1, 2, 3] {
                walk(index, Arc::clone(&stats), 3, Some(12), enabled).await;
            }
            stats
                .phases()
                .iter()
                .any(|(phase, _)| *phase == Phase::Snapshot)
        };
        assert!(snapshots(true).await);
        assert!(!snapshots(false).await);
    }

    #[tokio::test(start_paused = true)]
    async fn the_same_seed_does_the_same_things() {
        let phases = |seed| async move {
            let stats = Arc::new(Stats::default());
            walk(0, Arc::clone(&stats), seed, Some(6), true).await;
            stats
                .phases()
                .into_iter()
                .map(|(phase, tally)| (phase, tally.count))
                .collect::<Vec<_>>()
        };
        assert_eq!(phases(7).await, phases(7).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failing_vm_is_reported_and_counted() {
        let stats = Arc::new(Stats::default());
        let report = walk(4, Arc::clone(&stats), 1, None, true).await;

        let error = report.error.map(|error| error.to_string());
        assert!(
            error.is_some_and(|error| error.starts_with("simulated failure in ")),
            "a vm that fails must say so"
        );
        assert_eq!(stats.actions(), u64::from(FAILING_AFTER_ACTIONS));
        assert!(stats.header_line().ends_with("1 failed, 0 finished"));
    }
}
