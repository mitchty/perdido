use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use color_eyre::eyre::Report;
use statecraft::{
    AsyncTryTransitionable, Recovered, State, Stateful, Transitionable, transition,
    try_recover_async, try_transition_async,
};
use tracing::{Instrument, info, warn};

use crate::cluster::{Cluster, Migration, MigrationTarget, SnapshotApi};
use crate::error::{VmError, within};
use crate::phase::{Action, Phase, Planner};
use crate::spec::VmSpec;
use crate::stats::Stats;
use crate::supervisor::VmReport;
use crate::timeline::{Timeline, human};
use crate::ui::VmView;

/// Everything shared by the VMs of one run.
#[derive(Clone)]
pub struct Plan {
    pub cluster: Cluster,
    pub spec: Arc<VmSpec>,
    pub run: Arc<str>,
    pub stats: Arc<Stats>,
    /// Longest any single phase may take.
    pub timeout: Duration,
    /// Leave VMs behind instead of deleting them once they finish.
    pub keep: bool,
    /// Actions to take on a VM before it is done, forever if not set.
    pub max_actions: Option<u32>,
    /// Seeds what is done to each VM, so a run can be replayed.
    pub seed: u64,
    /// Who picks the node a vm is live migrated to.
    pub migration_target: MigrationTarget,
    /// How to snapshot vms, `None` if the cluster can't or it was turned off.
    pub snapshots: Option<SnapshotPlan>,
}

/// How vms get snapshotted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotPlan {
    pub api: SnapshotApi,
    /// Snapshots kept per vm, once there are more the oldest goes.
    pub keep: usize,
}

impl Plan {
    /// Unique, dns safe name for the `index`th VM of the run.
    pub fn vm_name(&self, index: u32) -> String {
        format!("hvm-{}-{index:03}", self.run)
    }
}

struct Context {
    plan: Plan,
    name: String,
    view: VmView,
    timeline: Timeline,
    planner: Planner,
    /// Snapshots of this vm that still exist, oldest first.
    snapshots: VecDeque<String>,
}

impl Context {
    /// Move to `phase`, updating the live view with it and the phase `next`,
    /// and logging how long the phase before it took.
    fn enter(&mut self, phase: Phase, next: Option<Phase>) {
        self.view.set_phase(phase, next);
        if let Some((closed, took)) = self.timeline.enter(phase, Instant::now()) {
            self.plan.stats.record(closed, took);
            info!(phase = %closed, took = %human(took), "phase complete");
        }
    }

    /// Close out the last phase once the vm is done, `failed` if it ended in
    /// that phase going wrong.
    fn finish(&mut self, failed: bool) {
        let Some((phase, took)) = self.timeline.finish(Instant::now()) else {
            return;
        };
        // A phase that failed or timed out says nothing about how long the
        // phase normally takes, so it stays out of the numbers.
        if !failed {
            self.plan.stats.record(phase, took);
        }
        self.view.span().in_scope(|| {
            if failed {
                warn!(%phase, took = %human(took), "phase failed");
            } else {
                info!(%phase, took = %human(took), "phase complete");
            }
        });
    }

    /// The phase after the one the vm is in, for the live view.
    fn next_phase(&self) -> Option<Phase> {
        Some(self.planner.next_phase(self.plan.max_actions))
    }

    fn action_done(&mut self, action: Action) {
        self.plan.stats.action_done();
        info!(action = %action.phase(), "action complete");
    }

    fn finished(&self) -> bool {
        self.planner.finished(self.plan.max_actions)
    }

    /// Delete the oldest snapshots until no more than are meant to be kept
    /// are left. Failing to is only logged, they are clutter not a finding.
    async fn prune_snapshots(&mut self, snapshots: SnapshotPlan) {
        while self.snapshots.len() > snapshots.keep {
            let Some(oldest) = self.snapshots.pop_front() else {
                break;
            };
            match self
                .plan
                .cluster
                .delete_snapshot(snapshots.api, &oldest)
                .await
            {
                Ok(()) => info!(snapshot = %oldest, "deleted an old snapshot"),
                Err(error) => warn!(snapshot = %oldest, %error, "unable to delete an old snapshot"),
            }
        }
    }

    /// Delete every snapshot still kept, for a vm that is going away.
    async fn delete_snapshots(&mut self) {
        let Some(snapshots) = self.plan.snapshots else {
            return;
        };
        while let Some(name) = self.snapshots.pop_front() {
            if let Err(error) = self
                .plan
                .cluster
                .delete_snapshot(snapshots.api, &name)
                .await
            {
                warn!(snapshot = %name, %error, "unable to delete a snapshot");
            }
        }
    }
}

/// A VM at a point in its lifecycle, the state decides which transitions are
/// callable so a step can't be skipped or repeated.
#[derive(Stateful)]
#[state(S)]
struct Vm<S: State> {
    ctx: Context,
    state: S,
}

#[derive(State)]
struct Pending;

#[derive(State)]
struct Created;

#[derive(State)]
struct Booted {
    uid: String,
}

/// Up, and seen at a login prompt. Every cycle starts and ends here.
#[derive(State)]
struct LoggedIn {
    uid: String,
}

#[derive(State)]
struct Restarted {
    previous_uid: String,
}

#[derive(State)]
struct Snapshotted {
    uid: String,
}

#[derive(State)]
struct Done;

/// Where every failed transition lands, the VM is left as is for inspection.
#[derive(State)]
struct Failed;

macro_rules! recover_into_failed {
    ($($state:ty),+ $(,)?) => {$(
        impl Transitionable<Failed> for Vm<$state> {
            type NextStateful = Vm<Failed>;

            fn transition(self) -> Self::NextStateful {
                Vm { ctx: self.ctx, state: Failed }
            }
        }
    )+};
}

recover_into_failed!(Pending, Created, Booted, LoggedIn, Restarted);

impl AsyncTryTransitionable<Created, Failed> for Vm<Pending> {
    type SuccessStateful = Vm<Created>;
    type FailureStateful = Vm<Failed>;
    type Error = VmError;

    async fn try_transition(mut self) -> Result<Vm<Created>, Recovered<Vm<Failed>, VmError>> {
        self.ctx.enter(Phase::Create, Some(Phase::Boot));
        let plan = &self.ctx.plan;
        let manifest = plan
            .spec
            .manifest(&self.ctx.name, plan.cluster.namespace(), &plan.run);
        try_recover_async!(
            plan.cluster.create_vm(&self.ctx.name, manifest),
            self,
            Failed
        );
        info!("created");
        // Made with the Manual run strategy so nothing starts it, or restarts
        // it after a failure, but this.
        try_recover_async!(plan.cluster.start(&self.ctx.name), self, Failed);
        info!("start requested");
        Ok(Vm {
            ctx: self.ctx,
            state: Created,
        })
    }
}

impl AsyncTryTransitionable<Booted, Failed> for Vm<Created> {
    type SuccessStateful = Vm<Booted>;
    type FailureStateful = Vm<Failed>;
    type Error = VmError;

    async fn try_transition(mut self) -> Result<Vm<Booted>, Recovered<Vm<Failed>, VmError>> {
        self.ctx.enter(Phase::Boot, Some(Phase::InitialLogin));
        let plan = &self.ctx.plan;
        let uid = try_recover_async!(
            within(
                "the vm to start running",
                plan.timeout,
                plan.cluster.wait_running(&self.ctx.name, None)
            ),
            self,
            Failed
        );
        info!(uid, "running");
        Ok(Vm {
            ctx: self.ctx,
            state: Booted { uid },
        })
    }
}

impl AsyncTryTransitionable<LoggedIn, Failed> for Vm<Booted> {
    type SuccessStateful = Vm<LoggedIn>;
    type FailureStateful = Vm<Failed>;
    type Error = VmError;

    async fn try_transition(mut self) -> Result<Vm<LoggedIn>, Recovered<Vm<Failed>, VmError>> {
        self.ctx.enter(Phase::InitialLogin, self.ctx.next_phase());
        let plan = &self.ctx.plan;
        try_recover_async!(
            within(
                "a login prompt on the console",
                plan.timeout,
                plan.cluster.wait_login(&self.ctx.name, &self.state.uid)
            ),
            self,
            Failed
        );
        info!("login prompt seen");
        Ok(Vm {
            ctx: self.ctx,
            state: LoggedIn {
                uid: self.state.uid,
            },
        })
    }
}

impl AsyncTryTransitionable<Restarted, Failed> for Vm<LoggedIn> {
    type SuccessStateful = Vm<Restarted>;
    type FailureStateful = Vm<Failed>;
    type Error = VmError;

    async fn try_transition(mut self) -> Result<Vm<Restarted>, Recovered<Vm<Failed>, VmError>> {
        self.ctx.enter(Phase::Restart, Some(Phase::VerifyLogin));
        let plan = &self.ctx.plan;
        try_recover_async!(plan.cluster.restart(&self.ctx.name), self, Failed);
        info!("restart requested");
        Ok(Vm {
            ctx: self.ctx,
            state: Restarted {
                previous_uid: self.state.uid,
            },
        })
    }
}

impl AsyncTryTransitionable<LoggedIn, Failed> for Vm<Restarted> {
    type SuccessStateful = Vm<LoggedIn>;
    type FailureStateful = Vm<Failed>;
    type Error = VmError;

    async fn try_transition(mut self) -> Result<Vm<LoggedIn>, Recovered<Vm<Failed>, VmError>> {
        self.ctx.enter(Phase::VerifyLogin, self.ctx.next_phase());
        let plan = &self.ctx.plan;
        // The old instance is still around right after the restart request so
        // only a different uid counts as the VM having come back.
        let back_up = async {
            let uid = plan
                .cluster
                .wait_running(&self.ctx.name, Some(&self.state.previous_uid))
                .await?;
            plan.cluster.wait_login(&self.ctx.name, &uid).await?;
            Ok::<_, VmError>(uid)
        };
        let uid = try_recover_async!(
            within(
                "a login prompt on the console after restart",
                plan.timeout,
                back_up
            ),
            self,
            Failed
        );
        info!("login prompt seen after restart");
        Ok(Vm {
            ctx: self.ctx,
            state: LoggedIn { uid },
        })
    }
}

/// Live migrating keeps the vm instance, and so the uid, the same, the vm is
/// as logged in as before once it lands on its new node.
impl AsyncTryTransitionable<LoggedIn, Failed> for Vm<LoggedIn> {
    type SuccessStateful = Vm<LoggedIn>;
    type FailureStateful = Vm<Failed>;
    type Error = VmError;

    async fn try_transition(mut self) -> Result<Vm<LoggedIn>, Recovered<Vm<Failed>, VmError>> {
        self.ctx.enter(Phase::Migrate, self.ctx.next_phase());
        // Drawn whether or not the vm ends up migrating so the rest of the
        // run's choices don't depend on what the cluster says.
        let entropy = self.ctx.planner.roll();
        let plan = &self.ctx.plan;
        let migration = try_recover_async!(
            within(
                "the vm to live migrate",
                plan.timeout,
                plan.cluster
                    .migrate(&self.ctx.name, &plan.run, plan.migration_target, entropy)
            ),
            self,
            Failed
        );
        match migration {
            Migration::Moved { from, to } => info!(%from, %to, "migrated"),
            Migration::Skipped(why) => info!("not migrating, {why}"),
        }
        Ok(self)
    }
}

/// Snapshotting leaves the guest alone, like a migration it says nothing, so
/// [`Snapshotted`] goes straight back to [`LoggedIn`].
impl AsyncTryTransitionable<Snapshotted, Failed> for Vm<LoggedIn> {
    type SuccessStateful = Vm<Snapshotted>;
    type FailureStateful = Vm<Failed>;
    type Error = VmError;

    async fn try_transition(mut self) -> Result<Vm<Snapshotted>, Recovered<Vm<Failed>, VmError>> {
        self.ctx.enter(Phase::Snapshot, self.ctx.next_phase());
        let Some(snapshots) = self.ctx.plan.snapshots else {
            info!("not snapshotting, the cluster can't");
            return Ok(Vm {
                ctx: self.ctx,
                state: Snapshotted {
                    uid: self.state.uid,
                },
            });
        };
        let plan = &self.ctx.plan;
        let name = try_recover_async!(
            within(
                "the snapshot to be ready",
                plan.timeout,
                plan.cluster
                    .snapshot(&self.ctx.name, &plan.run, snapshots.api)
            ),
            self,
            Failed
        );
        info!(snapshot = %name, "snapshot ready");
        self.ctx.snapshots.push_back(name);
        self.ctx.prune_snapshots(snapshots).await;
        Ok(Vm {
            ctx: self.ctx,
            state: Snapshotted {
                uid: self.state.uid,
            },
        })
    }
}

impl Transitionable<LoggedIn> for Vm<Snapshotted> {
    type NextStateful = Vm<LoggedIn>;

    fn transition(self) -> Vm<LoggedIn> {
        Vm {
            ctx: self.ctx,
            state: LoggedIn {
                uid: self.state.uid,
            },
        }
    }
}

impl AsyncTryTransitionable<Done, Failed> for Vm<LoggedIn> {
    type SuccessStateful = Vm<Done>;
    type FailureStateful = Vm<Failed>;
    type Error = VmError;

    async fn try_transition(mut self) -> Result<Vm<Done>, Recovered<Vm<Failed>, VmError>> {
        self.ctx.enter(Phase::Done, None);
        if !self.ctx.plan.keep {
            self.ctx.delete_snapshots().await;
            try_recover_async!(
                self.ctx.plan.cluster.delete_vm(&self.ctx.name),
                self,
                Failed
            );
        }
        info!("finished");
        Ok(Vm {
            ctx: self.ctx,
            state: Done,
        })
    }
}

/// Do whatever the planner says is next to a VM that is up. Either way it
/// ends up back at [`LoggedIn`], a restart having seen it come back to a login
/// prompt.
async fn act(mut vm: Vm<LoggedIn>) -> Result<Vm<LoggedIn>, Recovered<Vm<Failed>, VmError>> {
    // Asked fresh every time, nodes may have come online or gone since the
    // last action and a migration with nowhere to go is a wasted turn.
    let can_migrate = vm.ctx.plan.cluster.can_migrate(&vm.ctx.name).await;
    let action = vm.ctx.planner.advance(vm.ctx.plan.max_actions, can_migrate);
    let mut vm = match action {
        Action::Restart => {
            let restarted = try_transition_async!(vm, Restarted, Failed)?;
            try_transition_async!(restarted, LoggedIn, Failed)?
        }
        Action::Migrate => try_transition_async!(vm, LoggedIn, Failed)?,
        Action::Snapshot => {
            let snapshotted = try_transition_async!(vm, Snapshotted, Failed)?;
            transition!(snapshotted, LoggedIn)
        }
    };
    vm.ctx.action_done(action);
    Ok(vm)
}

async fn drive(vm: Vm<Pending>) -> Result<Vm<Done>, Recovered<Vm<Failed>, VmError>> {
    let vm = try_transition_async!(vm, Created, Failed)?;
    let vm = try_transition_async!(vm, Booted, Failed)?;
    let mut vm = try_transition_async!(vm, LoggedIn, Failed)?;
    while !vm.ctx.finished() {
        vm = act(vm).await?;
    }
    try_transition_async!(vm, Done, Failed)
}

/// Run the `index`th VM of the run, doing one thing after another to it until
/// it fails, the run is stopped, or it has had as many actions as it is
/// allowed.
pub async fn run(plan: Plan, index: u32) -> VmReport {
    let name = plan.vm_name(index);
    let running = plan.stats.vm_started();
    let view = VmView::new(name.clone());
    let span = view.span().clone();
    let planner = Planner::for_vm(plan.seed, index, &Action::pool(plan.snapshots.is_some()));
    let vm = Vm {
        ctx: Context {
            plan,
            name: name.clone(),
            view,
            timeline: Timeline::default(),
            planner,
            snapshots: VecDeque::new(),
        },
        state: Pending,
    };

    let (error, mut ctx) = match drive(vm).instrument(span).await {
        Ok(done) => (None, done.ctx),
        Err(recovered) => (Some(recovered.error), recovered.stateful.ctx),
    };
    ctx.finish(error.is_some());
    running.end(error.is_some());
    // Dropping the context ends the vm's span and with it its progress bar.
    drop(ctx);

    // The Report has to be built out here, a Report made inside the vm's span
    // keeps that span, and so its progress bar, alive for as long as it exists.
    let error = error.map(|error| Report::new(error).wrap_err(format!("vm {name} failed")));
    VmReport { name, error }
}
