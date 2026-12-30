use color_eyre::eyre::{Report, eyre};
use tokio::task::JoinSet;
use tracing::error;

/// How a single VM's trip through its lifecycle ended.
#[derive(Debug)]
pub struct VmReport {
    pub name: String,
    pub error: Option<Report>,
}

/// What to do when VMs fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// How many VMs run at once.
    pub count: u16,
    /// Treat a failed VM as an exception, spawn a replacement and keep going
    /// instead of stopping the whole run.
    pub chaos: bool,
    /// Chaos gives up once this many VMs have failed so a broken cluster
    /// can't spawn replacements forever.
    pub max_failures: u32,
}

/// What happened over a run, filled in as VMs finish so it is still usable if
/// the run is cut short.
#[derive(Debug, Default)]
pub struct Summary {
    pub spawned: u32,
    /// VMs that ended without a failure, which only happens when the number of
    /// cycles they run is capped.
    pub passed: u32,
    pub failed: Vec<(String, Report)>,
    /// VMs that were still running when the run stopped early.
    pub cancelled: usize,
    /// Chaos hit `max_failures`.
    pub gave_up: bool,
}

impl Summary {
    /// Names of the VMs that failed, those are the ones worth keeping around.
    pub fn failed_names(&self) -> Vec<String> {
        self.failed.iter().map(|(name, _)| name.clone()).collect()
    }
}

/// Run VMs, `spawn` is handed a unique index per VM and returns the future
/// that takes it through its lifecycle.
///
/// Keeps `policy.count` VMs running. Without chaos the first failure stops
/// everything. With chaos a failure is recorded and replaced by a new VM until
/// `policy.max_failures` is hit. Otherwise it only returns once every VM has
/// finished, which VMs with no cap on their cycles never do.
pub async fn supervise<F, Fut>(policy: &Policy, summary: &mut Summary, mut spawn: F)
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = VmReport> + Send + 'static,
{
    let mut running = JoinSet::new();
    (0..policy.count).for_each(|_| {
        running.spawn(spawn(summary.spawned));
        summary.spawned += 1;
    });

    while let Some(joined) = running.join_next().await {
        let report = joined.unwrap_or_else(|panicked| VmReport {
            name: "<panicked task>".to_owned(),
            error: Some(eyre!(panicked)),
        });

        let Some(error) = report.error else {
            summary.passed += 1;
            continue;
        };

        error!(vm = %report.name, "failed: {error:#}");
        summary.failed.push((report.name, error));

        if !policy.chaos {
            break;
        }
        if summary.failed.len() >= policy.max_failures as usize {
            summary.gave_up = true;
            break;
        }
        running.spawn(spawn(summary.spawned));
        summary.spawned += 1;
    }

    summary.cancelled = running.len();
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const FOREVER: Duration = Duration::from_secs(100_000);

    /// A VM that finishes after `after`, failing if `fails`.
    async fn vm(index: u32, after: Duration, fails: bool) -> VmReport {
        tokio::time::sleep(after).await;
        VmReport {
            name: format!("vm-{index}"),
            error: fails.then(|| eyre!("boom")),
        }
    }

    fn policy(count: u16, chaos: bool, max_failures: u32) -> Policy {
        Policy {
            count,
            chaos,
            max_failures,
        }
    }

    async fn run<F, Fut>(policy: Policy, spawn: F) -> Summary
    where
        F: FnMut(u32) -> Fut,
        Fut: Future<Output = VmReport> + Send + 'static,
    {
        let mut summary = Summary::default();
        supervise(&policy, &mut summary, spawn).await;
        summary
    }

    #[tokio::test(start_paused = true)]
    async fn everything_passing_finishes_cleanly() {
        let summary = run(policy(3, false, 10), |index| {
            vm(index, Duration::from_secs(1), false)
        })
        .await;

        assert_eq!(
            (summary.spawned, summary.passed, summary.failed.len()),
            (3, 3, 0)
        );
        assert_eq!(summary.cancelled, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn first_failure_stops_the_whole_run() {
        let summary = run(policy(3, false, 10), |index| {
            let (after, fails) = if index == 1 {
                (Duration::from_secs(1), true)
            } else {
                (FOREVER, false)
            };
            vm(index, after, fails)
        })
        .await;

        assert_eq!(summary.failed_names(), ["vm-1"]);
        assert_eq!((summary.passed, summary.cancelled), (0, 2));
        assert_eq!(summary.spawned, 3);
        assert!(!summary.gave_up);
    }

    #[tokio::test(start_paused = true)]
    async fn chaos_replaces_a_failed_vm_until_enough_pass() {
        let summary = run(policy(2, true, 10), |index| {
            vm(index, Duration::from_secs(1), index == 0)
        })
        .await;

        assert_eq!(summary.failed_names(), ["vm-0"]);
        assert_eq!((summary.passed, summary.spawned), (2, 3));
        assert!(!summary.gave_up);
    }

    #[tokio::test(start_paused = true)]
    async fn chaos_gives_up_after_max_failures() {
        let summary = run(policy(1, true, 3), |index| {
            vm(index, Duration::from_secs(1), true)
        })
        .await;

        assert_eq!((summary.passed, summary.failed.len()), (0, 3));
        assert_eq!(summary.spawned, 3);
        assert!(summary.gave_up);
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_vm_counts_as_a_failure() {
        let summary = run(policy(1, false, 10), |_| async {
            panic!("vm task blew up")
        })
        .await;

        assert_eq!(summary.failed_names(), ["<panicked task>"]);
    }
}
