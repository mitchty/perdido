mod cluster;
mod console;
mod error;
mod lifecycle;
mod phase;
mod sim;
mod spec;
mod stats;
mod supervisor;
mod timeline;
mod ui;

use std::hash::{BuildHasher, Hasher, RandomState};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};
use color_eyre::eyre::Result;
use futures::FutureExt;
use futures::future::BoxFuture;
use tracing::{info, warn};

use cluster::{Cluster, MigrationTarget, SnapshotApi, SnapshotSupport};
use lifecycle::{Plan, SnapshotPlan};
use spec::{RUN_LABEL, VmSpec};
use stats::Stats;
use supervisor::{Policy, Summary, VmReport, supervise};

/// Whether VMs get snapshotted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum SnapshotMode {
    /// If the cluster supports it.
    Auto,
    Off,
}

/// Command line interface for hvmstress.
#[derive(Debug, Parser)]
#[command(
    name = "hvmstress",
    version,
    about = "Harvester VM chaos monkey",
    long_about = "Harvester VM chaos monkey. Every VM is created and waited on until it shows a \
login prompt, then has things done to it at random, restarting it, live migrating it when it can \
be, snapshotting it when the cluster can, and so on. Anything that restarts a VM has to see it \
come back to a login prompt, and no more than two actions in a row go by without one. That goes \
on until something breaks or the run is stopped with ctrl-c."
)]
struct Cli {
    /// Number of VMs to run at the same time, like make's and cargo's -j.
    #[arg(short = 'j', long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..))]
    jobs: u16,

    /// Stop each VM after this many actions, instead of going on until it fails
    /// or the run is stopped. Mostly for bounded test runs.
    #[arg(long, value_name = "ACTIONS", value_parser = clap::value_parser!(u32).range(1..))]
    max_actions: Option<u32>,

    /// Seed for what gets done to each VM, so a run can be replayed. It is
    /// printed at the start of every run. Timing still varies between runs.
    #[arg(long)]
    seed: Option<u64>,

    /// Who picks the node a live migration moves a VM to. By default it is a
    /// random node other than the one the VM is on, so every node gets
    /// migrated to, instead of leaving it to the scheduler.
    #[arg(long, value_enum, default_value_t = MigrationTarget::Random)]
    migration_target: MigrationTarget,

    /// Whether to snapshot VMs as one of the things done to them. In auto mode
    /// that happens if the CSI driver behind --storage-class has a
    /// VolumeSnapshotClass and the cluster can snapshot a whole VM, which is
    /// checked at the start.
    #[arg(long, value_enum, default_value_t = SnapshotMode::Auto)]
    snapshots: SnapshotMode,

    /// What takes a VM snapshot, by default Harvester's own if it is there and
    /// KubeVirt's otherwise.
    #[arg(long, value_enum)]
    snapshot_api: Option<SnapshotApi>,

    /// Snapshots kept for each VM, past that the oldest is deleted when a new
    /// one is taken, so a run that goes on for a long time doesn't fill the
    /// storage.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..))]
    max_snapshots: u32,

    /// Namespace the VMs are created in, it is created if it doesn't exist.
    #[arg(long, default_value = "default")]
    namespace: String,

    /// Give this run its own namespace, `hvm-<run id>`, instead of using
    /// --namespace. It is created for the run and left in place afterwards.
    #[arg(long, conflicts_with = "namespace")]
    run_namespace: bool,

    /// Treat a failed VM as an exception, record it and spawn a replacement
    /// instead of stopping the whole run.
    #[arg(long)]
    chaos: bool,

    /// Give up once this many VMs have failed, so a broken cluster can't spawn
    /// replacements forever.
    #[arg(long, default_value_t = 10, requires = "chaos", value_parser = clap::value_parser!(u32).range(1..))]
    max_failures: u32,

    /// Don't delete VMs, not even the ones that are fine when the run ends.
    #[arg(long)]
    keep: bool,

    /// Longest any single phase, ie booting or waiting for a login prompt, may
    /// take.
    #[arg(long, default_value_t = 900, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
    phase_timeout: u64,

    /// Each VM waits a random time below this many milliseconds before it
    /// starts, so they aren't all created at once. 0 starts them all together.
    #[arg(long, default_value_t = 500, value_name = "MILLIS")]
    start_jitter_ms: u64,

    /// How many VMs get a row in the live view, the rest are counted in a
    /// footer. By default as many as fit in the terminal when the run starts.
    #[arg(long, value_name = "ROWS", value_parser = clap::value_parser!(u16).range(1..))]
    max_rows: Option<u16>,

    /// Skip the cluster and run simulated VMs through the same cycle, every
    /// fifth one failing, mostly to exercise the live view and failure handling.
    /// Like make's -n, nothing real happens.
    #[arg(short = 'n', long)]
    dry_run: bool,

    #[command(flatten)]
    spec: VmSpec,
}

type Spawn = Box<dyn FnMut(u32) -> BoxFuture<'static, VmReport> + Send>;

/// Short id every VM of this run is labelled with.
fn run_id() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    format!("{secs:x}")
}

/// What is wrong with the arguments that clap itself has no way to know, `None`
/// if nothing is. A dry run never makes a VM so the VM spec doesn't matter.
fn spec_problem(cli: &Cli) -> Option<String> {
    let unset = cli.spec.unset();
    if cli.dry_run || unset.is_empty() {
        return None;
    }
    Some(format!(
        "{} must be set, there is nothing it could default to that would work on your cluster",
        unset.join(" and ")
    ))
}

/// The namespace the VMs of run `run` go in.
fn target_namespace(cli: &Cli, run: &str) -> String {
    if cli.run_namespace {
        format!("hvm-{run}")
    } else {
        cli.namespace.clone()
    }
}

/// A random pause below `max`, `entropy` picks where in that range, no pause
/// at all if `max` is under a millisecond.
fn jitter_from(max: Duration, entropy: u64) -> Duration {
    let millis = u64::try_from(max.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(entropy.checked_rem(millis).unwrap_or(0))
}

/// A random number. The std hasher is seeded randomly for every
/// `RandomState`, which is plenty of entropy for spreading out requests and
/// picking a seed.
fn random_u64() -> u64 {
    RandomState::new().build_hasher().finish()
}

/// A random pause below `max`.
fn jitter(max: Duration) -> Duration {
    jitter_from(max, random_u64())
}

/// Work out how vms are snapshotted, `None` if they aren't. A dry run has no
/// cluster to ask so it pretends snapshots work.
async fn snapshot_plan(cli: &Cli, cluster: Option<&Cluster>) -> Option<SnapshotPlan> {
    if cli.snapshots == SnapshotMode::Off {
        info!("snapshots are turned off");
        return None;
    }
    let cluster = cluster?;
    match cluster
        .detect_snapshots(&cli.spec.storage_class, cli.snapshot_api)
        .await
    {
        SnapshotSupport::Available { api, class, driver } => {
            info!(
                ?api,
                %class,
                %driver,
                storage_class = %cli.spec.storage_class,
                "snapshots work here, adding them to what gets done to the vms"
            );
            Some(SnapshotPlan {
                api,
                keep: usize::try_from(cli.max_snapshots).unwrap_or(usize::MAX),
            })
        }
        SnapshotSupport::Unavailable(why) => {
            warn!("not snapshotting the vms, {why}");
            None
        }
    }
}

fn spawner(
    cli: &Cli,
    cluster: Option<&Cluster>,
    run: &str,
    stats: &Arc<Stats>,
    seed: u64,
    snapshots: Option<SnapshotPlan>,
) -> Spawn {
    let stats = Arc::clone(stats);
    let max_actions = cli.max_actions;
    let sim_snapshots = cli.snapshots == SnapshotMode::Auto;
    let start: Box<dyn Fn(u32) -> BoxFuture<'static, VmReport> + Send> = match cluster {
        None => Box::new(move |index| {
            sim::walk(index, Arc::clone(&stats), seed, max_actions, sim_snapshots).boxed()
        }),
        Some(cluster) => {
            let plan = Plan {
                cluster: cluster.clone(),
                spec: Arc::new(cli.spec.clone()),
                run: run.into(),
                stats,
                timeout: Duration::from_secs(cli.phase_timeout),
                keep: cli.keep,
                max_actions,
                seed,
                migration_target: cli.migration_target,
                snapshots,
            };
            Box::new(move |index| lifecycle::run(plan.clone(), index).boxed())
        }
    };

    // So N custom resources don't all hit the apiserver in the same instant.
    let stagger = Duration::from_millis(cli.start_jitter_ms);
    Box::new(move |index| {
        let pause = jitter(stagger);
        let vm = start(index);
        async move {
            tokio::time::sleep(pause).await;
            vm.await
        }
        .boxed()
    })
}

/// Resolves on the first request to stop, ctrl-c or SIGTERM.
async fn stop_requested() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let Ok(mut terminate) = signal(SignalKind::terminate()) else {
            warn!("unable to listen for SIGTERM, only ctrl-c will stop the run cleanly");
            tokio::signal::ctrl_c().await.ok();
            return;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await.ok();
    }
}

/// Delete everything the run left on the cluster except the failed vms, which
/// are kept to look at. A second ctrl-c gives up on the cleanup. Returns
/// whether every vm was dealt with.
async fn cleanup(cluster: &Cluster, run: &str, summary: &Summary, interrupted: bool) -> bool {
    if interrupted {
        info!("stopping, deleting the vms of this run, ctrl-c again to give up on that");
    }
    let keep = summary.failed_names();
    let sweep = tokio::select! {
        sweep = cluster.sweep(run, &keep) => sweep,
        () = stop_requested() => {
            warn!("interrupted again, giving up on cleanup");
            return false;
        }
    };
    if sweep.deleted > 0 {
        info!(
            deleted = sweep.deleted,
            "deleted vms left over from the run"
        );
    }
    sweep.failed == 0
}

/// What the report says about the run besides how its vms did.
struct RunFacts<'a> {
    namespace: &'a str,
    run: &'a str,
    seed: u64,
    /// How long the vms were being put through their paces.
    ran: Duration,
    interrupted: bool,
}

/// Print how the run went to stdout, the live view is gone by now.
fn report(summary: &Summary, stats: &Stats, cli: &Cli, facts: &RunFacts) {
    let RunFacts {
        namespace,
        run,
        seed,
        ran,
        interrupted,
    } = *facts;
    println!(
        "hvmstress run {run} (seed {seed}) ran for {}: {} vms started, {} actions done, {} failed, {} finished, {} cancelled",
        ui::elapsed_text(ran),
        summary.spawned,
        stats.actions(),
        summary.failed.len(),
        summary.passed,
        summary.cancelled
    );
    if interrupted {
        println!("stopped by an interrupt");
    }
    if summary.gave_up {
        println!("gave up after {} failures", summary.failed.len());
    }
    summary
        .failed
        .iter()
        .for_each(|(name, error)| println!("  {name}: {error:#}"));

    let table = stats.phase_table();
    if !table.is_empty() {
        println!("how long each phase took, across every vm:");
        table.iter().for_each(|line| println!("  {line}"));
    }
    if !summary.failed.is_empty() && !cli.dry_run {
        println!(
            "failed vms were left in place, see: kubectl get vm -n {namespace} -l {RUN_LABEL}={run}"
        );
    }
}

#[tokio::main]
async fn main() -> Result<ExitCode> {
    color_eyre::install()?;
    let cli = Cli::parse();
    if let Some(problem) = spec_problem(&cli) {
        Cli::command()
            .error(ErrorKind::MissingRequiredArgument, problem)
            .exit();
    }
    ui::init(cli.max_rows)?;

    let run = run_id();
    let namespace = target_namespace(&cli, &run);
    let policy = Policy {
        count: cli.jobs,
        chaos: cli.chaos,
        max_failures: cli.max_failures,
    };
    let cluster = if cli.dry_run {
        None
    } else {
        Some(Cluster::connect(&namespace).await?)
    };

    let snapshots = snapshot_plan(&cli, cluster.as_ref()).await;
    let seed = cli.seed.unwrap_or_else(random_u64);
    info!(
        seed,
        run, "replay what gets done to the vms with --seed {seed}"
    );
    let stats = Arc::new(Stats::default());
    let header = ui::header()?;
    let refresher = ui::keep_header_current(header.clone(), Arc::clone(&stats));
    let mut summary = Summary::default();
    let started = Instant::now();
    let interrupted = tokio::select! {
        () = supervise(&policy, &mut summary, spawner(&cli, cluster.as_ref(), &run, &stats, seed, snapshots)) => false,
        () = stop_requested() => true,
    };
    let ran = started.elapsed();
    refresher.abort();
    refresher.await.ok();
    // Gone before cleanup so its messages aren't fighting a progress bar.
    drop(header);
    if interrupted {
        // supervise never got to count the vms it was dropped on.
        let finished = summary.passed as usize + summary.failed.len();
        summary.cancelled = (summary.spawned as usize).saturating_sub(finished);
    }

    let cleaned = match &cluster {
        Some(cluster) if !cli.keep => cleanup(cluster, &run, &summary, interrupted).await,
        _ => true,
    };
    if !cleaned {
        println!(
            "vms may have been left behind, delete them with: kubectl delete vm -n {namespace} -l {RUN_LABEL}={run}"
        );
    }

    let facts = RunFacts {
        namespace: &namespace,
        run: &run,
        seed,
        ran,
        interrupted,
    };
    report(&summary, &stats, &cli, &facts);
    // The report above already says what went wrong, an eyre error on top of
    // it would just be noise for what is an expected test outcome. Being
    // interrupted is how a run is meant to end so it isn't one on its own.
    Ok(
        if summary.gave_up || !summary.failed.is_empty() || !cleaned {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_is_well_formed() {
        Cli::command().debug_assert();
    }

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("hvmstress").chain(args.iter().copied()))
            .expect("these args must parse")
    }

    #[test]
    fn a_real_run_with_the_placeholder_defaults_is_refused() {
        let problem = spec_problem(&parse(&[])).expect("placeholders must be a problem");
        assert!(problem.contains("--storage-class"), "{problem}");
        assert!(problem.contains("--image"), "{problem}");
    }

    #[test]
    fn the_problem_names_only_what_is_still_unset() {
        let problem = spec_problem(&parse(&["--storage-class", "fast"]))
            .expect("an unset image must be a problem");
        assert!(problem.contains("--image"), "{problem}");
        assert!(!problem.contains("--storage-class"), "{problem}");
    }

    #[test]
    fn a_run_with_both_set_is_fine() {
        let cli = parse(&["--storage-class", "fast", "--image", "default/ubuntu"]);
        assert_eq!(spec_problem(&cli), None);
    }

    #[test]
    fn a_dry_run_needs_neither_since_it_never_makes_a_vm() {
        assert_eq!(spec_problem(&parse(&["--dry-run"])), None);
    }

    #[test]
    fn defaults_to_one_vm_that_goes_on_until_stopped_and_stops_the_run_on_failure() {
        let cli = Cli::try_parse_from(["hvmstress"]).expect("no args must parse");
        assert_eq!((cli.jobs, cli.namespace.as_str()), (1, "default"));
        assert!(!cli.chaos && !cli.keep && !cli.dry_run);
        assert_eq!(
            (cli.phase_timeout, cli.max_actions, cli.seed),
            (900, None, None)
        );
    }

    #[test]
    fn actions_can_be_capped_but_not_to_nothing() {
        let capped = Cli::try_parse_from(["hvmstress", "--max-actions", "3"])
            .expect("an action cap must parse");
        assert_eq!(capped.max_actions, Some(3));
        assert!(Cli::try_parse_from(["hvmstress", "--max-actions", "0"]).is_err());
    }

    #[test]
    fn migrations_pick_a_random_node_unless_the_scheduler_is_asked_to() {
        let default = Cli::try_parse_from(["hvmstress"]).expect("no args must parse");
        assert_eq!(default.migration_target, MigrationTarget::Random);

        let scheduler = Cli::try_parse_from(["hvmstress", "--migration-target", "scheduler"])
            .expect("the scheduler must be a valid choice");
        assert_eq!(scheduler.migration_target, MigrationTarget::Scheduler);
        assert!(Cli::try_parse_from(["hvmstress", "--migration-target", "bogus"]).is_err());
    }

    #[test]
    fn snapshots_are_automatic_and_a_few_are_kept_per_vm() {
        let default = Cli::try_parse_from(["hvmstress"]).expect("no args must parse");
        assert_eq!(default.snapshots, SnapshotMode::Auto);
        assert_eq!((default.snapshot_api, default.max_snapshots), (None, 3));

        let off = Cli::try_parse_from(["hvmstress", "--snapshots", "off"]).expect("off must parse");
        assert_eq!(off.snapshots, SnapshotMode::Off);

        let kubevirt = Cli::try_parse_from(["hvmstress", "--snapshot-api", "kubevirt"])
            .expect("a snapshot api must parse");
        assert_eq!(kubevirt.snapshot_api, Some(SnapshotApi::Kubevirt));
        assert!(Cli::try_parse_from(["hvmstress", "--max-snapshots", "0"]).is_err());
    }

    #[test]
    fn a_seed_can_be_given_to_replay_a_run() {
        let cli = Cli::try_parse_from(["hvmstress", "--seed", "18446744073709551615"])
            .expect("a seed must parse");
        assert_eq!(cli.seed, Some(u64::MAX));
    }

    #[test]
    fn vms_go_in_the_named_namespace_unless_the_run_gets_its_own() {
        let named = Cli::try_parse_from(["hvmstress", "--namespace", "stress"])
            .expect("a namespace must parse");
        assert_eq!(target_namespace(&named, "abc"), "stress");

        let own = Cli::try_parse_from(["hvmstress", "--run-namespace"])
            .expect("a run namespace must parse");
        assert_eq!(target_namespace(&own, "abc"), "hvm-abc");
    }

    #[test]
    fn a_run_namespace_and_a_named_one_conflict() {
        assert!(
            Cli::try_parse_from(["hvmstress", "--run-namespace", "--namespace", "stress"]).is_err()
        );
    }

    #[test]
    fn jitter_stays_below_the_maximum() {
        let max = Duration::from_millis(500);
        assert_eq!(jitter_from(max, 1_234), Duration::from_millis(234));
        assert_eq!(
            jitter_from(max, u64::MAX).as_millis(),
            u128::from(u64::MAX % 500)
        );
        assert!((0..256).all(|_| jitter(max) < max));
    }

    #[test]
    fn jitter_is_not_the_same_every_time() {
        let max = Duration::from_millis(500);
        let first = jitter(max);
        assert!((0..64).any(|_| jitter(max) != first));
    }

    #[test]
    fn no_jitter_without_a_maximum() {
        assert_eq!(jitter_from(Duration::ZERO, 99), Duration::ZERO);
        assert_eq!(jitter(Duration::ZERO), Duration::ZERO);
        assert_eq!(jitter(Duration::from_micros(900)), Duration::ZERO);
    }

    #[test]
    fn jitter_defaults_to_half_a_second() {
        let cli = Cli::try_parse_from(["hvmstress"]).expect("no args must parse");
        assert_eq!(cli.start_jitter_ms, 500);
    }

    #[test]
    fn rows_are_left_to_the_terminal_unless_asked_for() {
        let cli = Cli::try_parse_from(["hvmstress"]).expect("no args must parse");
        assert_eq!(cli.max_rows, None);
        let cli = Cli::try_parse_from(["hvmstress", "--max-rows", "8"]).expect("rows must parse");
        assert_eq!(cli.max_rows, Some(8));
        assert!(Cli::try_parse_from(["hvmstress", "--max-rows", "0"]).is_err());
    }

    #[test]
    fn rejects_zero_vms() {
        assert!(Cli::try_parse_from(["hvmstress", "-j", "0"]).is_err());
        assert!(Cli::try_parse_from(["hvmstress", "--jobs", "0"]).is_err());
    }

    #[test]
    fn jobs_is_spelled_the_way_make_and_cargo_spell_it() {
        for args in [["-j", "4"], ["--jobs", "4"], ["--jobs=4", ""], ["-j4", ""]] {
            let args: Vec<&str> = args.into_iter().filter(|arg| !arg.is_empty()).collect();
            assert_eq!(parse(&args).jobs, 4, "{args:?}");
        }
    }

    #[test]
    fn n_is_a_dry_run_like_make_and_no_longer_a_count() {
        assert!(parse(&["-n"]).dry_run);
        assert!(parse(&["--dry-run"]).dry_run);
        assert!(!parse(&[]).dry_run);
        // Muscle memory for the old -n COUNT mustn't quietly do something
        // else, the number is left over and that is an error.
        assert!(Cli::try_parse_from(["hvmstress", "-n", "4"]).is_err());
        assert!(Cli::try_parse_from(["hvmstress", "-n4"]).is_err());
        assert!(Cli::try_parse_from(["hvmstress", "--count", "4"]).is_err());
    }

    #[test]
    fn n_and_j_go_together_the_way_they_do_for_make() {
        let cli = parse(&["-n", "-j", "8"]);
        assert!(cli.dry_run);
        assert_eq!(cli.jobs, 8);
        let cli = parse(&["-nj", "3"]);
        assert!(cli.dry_run);
        assert_eq!(cli.jobs, 3);
    }

    #[test]
    fn chaos_takes_a_failure_cap() {
        let cli = Cli::try_parse_from(["hvmstress", "--chaos", "--max-failures", "3"])
            .expect("chaos with a cap must parse");
        assert!(cli.chaos);
        assert_eq!(cli.max_failures, 3);
    }

    #[test]
    fn failure_cap_without_chaos_is_an_error() {
        assert!(Cli::try_parse_from(["hvmstress", "--max-failures", "3"]).is_err());
    }

    #[test]
    fn run_ids_make_dns_safe_vm_names() {
        let name = format!("hvm-{}-{:03}", run_id(), u32::MAX);
        assert!(name.len() <= 63);
        assert!(
            name.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        );
    }
}
