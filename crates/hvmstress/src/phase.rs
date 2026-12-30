use std::fmt;

/// Steps a stress test VM goes through, used to render what a VM is doing now
/// and what it does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Create,
    Boot,
    InitialLogin,
    Restart,
    VerifyLogin,
    Migrate,
    Snapshot,
    Done,
}

impl Phase {
    /// Every phase, in the order a VM first meets them.
    pub const ALL: [Phase; 8] = [
        Phase::Create,
        Phase::Boot,
        Phase::InitialLogin,
        Phase::Restart,
        Phase::VerifyLogin,
        Phase::Migrate,
        Phase::Snapshot,
        Phase::Done,
    ];

    /// Short stable name for display.
    pub fn name(self) -> &'static str {
        match self {
            Phase::Create => "create",
            Phase::Boot => "boot",
            Phase::InitialLogin => "initial-login",
            Phase::Restart => "restart",
            Phase::VerifyLogin => "verify-login",
            Phase::Migrate => "migrate",
            Phase::Snapshot => "snapshot",
            Phase::Done => "done",
        }
    }
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Something done to a VM that is up, to see if it stays up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Stop and start the VM, it must come back to a login prompt.
    Restart,
    /// Live migrate the VM to another node. The guest keeps running and says
    /// nothing, so a later restart is what shows it is still fine.
    Migrate,
    /// Snapshot the whole VM. Like a migration the guest says nothing.
    Snapshot,
}

impl Action {
    pub const ALL: [Action; 3] = [Action::Restart, Action::Migrate, Action::Snapshot];

    /// What can be done to a VM, snapshots only if the cluster supports them.
    pub fn pool(snapshots: bool) -> Vec<Action> {
        Self::ALL
            .into_iter()
            .filter(|action| snapshots || *action != Action::Snapshot)
            .collect()
    }

    pub fn phase(self) -> Phase {
        match self {
            Action::Restart => Phase::Restart,
            Action::Migrate => Phase::Migrate,
            Action::Snapshot => Phase::Snapshot,
        }
    }

    /// Whether the guest is seen coming back to a login prompt once this is
    /// done.
    pub fn verifies_login(self) -> bool {
        match self {
            Action::Restart => true,
            Action::Migrate | Action::Snapshot => false,
        }
    }
}

/// A small seedable random number generator (splitmix64). Good enough to pick
/// what to do to a VM, and the same seed always gives the same picks.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number below `n`, 0 if `n` is 0.
    pub fn below(&mut self, n: usize) -> usize {
        u64::try_from(n)
            .ok()
            .and_then(|n| self.next_u64().checked_rem(n))
            .and_then(|picked| usize::try_from(picked).ok())
            .unwrap_or(0)
    }
}

/// How many actions in a row the guest may say nothing about before one that
/// shows it is still alive is made to come next.
const MAX_UNCHECKED: u32 = 2;

/// Decides what happens to one VM next. Actions are picked at random from
/// what the cluster supports, except that a VM never goes more than
/// [`MAX_UNCHECKED`] actions without a restart showing it is still fine, and a
/// VM that has had all the actions it is allowed ends on one.
#[derive(Debug, Clone)]
pub struct Planner {
    rng: Rng,
    pool: Vec<Action>,
    upcoming: Action,
    /// Actions since the guest was last seen coming back to a login prompt.
    unchecked: u32,
    taken: u32,
}

impl Planner {
    pub fn new(seed: u64, pool: &[Action]) -> Self {
        let mut rng = Rng::new(seed);
        let upcoming = pick(&mut rng, pool);
        Self {
            rng,
            pool: pool.to_vec(),
            upcoming,
            unchecked: 0,
            taken: 0,
        }
    }

    /// The planner for the `index`th vm of a run, every vm gets its own
    /// sequence of actions out of the one seed.
    pub fn for_vm(seed: u64, index: u32, pool: &[Action]) -> Self {
        Self::new(
            seed ^ u64::from(index).wrapping_mul(0x9E37_79B9_7F4A_7C15),
            pool,
        )
    }

    /// Take the upcoming action, and decide the one after it. A vm that may
    /// take `max_actions` actions is made to restart once it has had them.
    ///
    /// `can_migrate` is whether a migration is possible right now. The
    /// upcoming action was chosen a step ago, when there may have been
    /// another node that has gone since, so it is chosen again if it can no
    /// longer be done, and a migration is only an option for the one after
    /// it if it can be done now.
    pub fn advance(&mut self, max_actions: Option<u32>, can_migrate: bool) -> Action {
        if !can_migrate && self.upcoming == Action::Migrate {
            self.upcoming = self.choose(can_migrate);
        }
        let taken = self.upcoming;
        self.taken += 1;
        self.unchecked = if taken.verifies_login() {
            0
        } else {
            self.unchecked + 1
        };
        let had_enough = max_actions.is_some_and(|max| self.taken >= max);
        self.upcoming = if self.unchecked >= MAX_UNCHECKED || (had_enough && self.unchecked > 0) {
            Action::Restart
        } else {
            self.choose(can_migrate)
        };
        taken
    }

    /// A random one of the actions that can be done now.
    fn choose(&mut self, can_migrate: bool) -> Action {
        let options: Vec<Action> = self
            .pool
            .iter()
            .copied()
            .filter(|action| can_migrate || *action != Action::Migrate)
            .collect();
        pick(&mut self.rng, &options)
    }

    /// Random numbers for choices made while carrying an action out, drawn
    /// from the same seeded sequence so a run can still be replayed.
    pub fn roll(&mut self) -> u64 {
        self.rng.next_u64()
    }

    /// Whether a vm that may take `max_actions` actions has had enough. It
    /// isn't until the last of them has been checked.
    pub fn finished(&self, max_actions: Option<u32>) -> bool {
        max_actions.is_some_and(|max| self.taken >= max) && self.unchecked == 0
    }

    /// The phase that follows the current action, for showing what is next.
    pub fn next_phase(&self, max_actions: Option<u32>) -> Phase {
        if self.finished(max_actions) {
            Phase::Done
        } else {
            self.upcoming.phase()
        }
    }
}

fn pick(rng: &mut Rng, pool: &[Action]) -> Action {
    pool.get(rng.below(pool.len()))
        .copied()
        .unwrap_or(Action::Restart)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Vec<Action> {
        Action::pool(true)
    }

    fn sequence(planner: &mut Planner, len: usize) -> Vec<Action> {
        (0..len).map(|_| planner.advance(None, true)).collect()
    }

    #[test]
    fn rng_matches_the_splitmix64_reference_output() {
        let mut rng = Rng::new(0);
        assert_eq!(rng.next_u64(), 0xE220_A839_7B1D_CDAF);
    }

    #[test]
    fn below_stays_below_and_copes_with_nothing() {
        let mut rng = Rng::new(7);
        assert!((0..1_000).all(|_| rng.below(3) < 3));
        assert_eq!(rng.below(0), 0);
    }

    #[test]
    fn the_same_seed_picks_the_same_actions() {
        let first = sequence(&mut Planner::new(42, &full()), 64);
        let again = sequence(&mut Planner::new(42, &full()), 64);
        assert_eq!(first, again);
    }

    #[test]
    fn different_vms_of_a_run_get_different_sequences() {
        let one = sequence(&mut Planner::for_vm(42, 0, &full()), 64);
        let two = sequence(&mut Planner::for_vm(42, 1, &full()), 64);
        assert_ne!(one, two);
    }

    #[test]
    fn every_kind_of_action_gets_picked() {
        let picked = sequence(&mut Planner::new(1, &full()), 300);
        assert!(Action::ALL.iter().all(|action| picked.contains(action)));
    }

    #[test]
    fn snapshots_are_only_picked_when_the_cluster_supports_them() {
        let without = sequence(&mut Planner::new(1, &Action::pool(false)), 300);
        assert!(!without.contains(&Action::Snapshot));
        assert!(without.contains(&Action::Migrate));

        let with = sequence(&mut Planner::new(1, &Action::pool(true)), 300);
        assert!(with.contains(&Action::Snapshot));
    }

    #[test]
    fn a_snapshot_can_follow_a_login_and_a_migration() {
        let picked = sequence(&mut Planner::new(5, &full()), 600);
        let after = |before: Action| {
            picked
                .windows(2)
                .any(|pair| pair[0] == before && pair[1] == Action::Snapshot)
        };
        assert!(after(Action::Restart), "a snapshot after a restart");
        assert!(after(Action::Migrate), "a snapshot after a migration");
    }

    #[test]
    fn a_migration_can_follow_a_snapshot_and_another_migration() {
        let picked = sequence(&mut Planner::new(5, &full()), 600);
        let after = |before: Action| {
            picked
                .windows(2)
                .any(|pair| pair[0] == before && pair[1] == Action::Migrate)
        };
        assert!(after(Action::Snapshot));
        assert!(after(Action::Migrate));
    }

    #[test]
    fn a_vm_never_goes_long_without_a_restart() {
        let picked = sequence(&mut Planner::new(9, &full()), 2_000);
        let longest = picked
            .split(|action| action.verifies_login())
            .map(<[Action]>::len)
            .max()
            .unwrap_or(0);
        assert!(longest <= usize::try_from(MAX_UNCHECKED).unwrap_or(usize::MAX));
        assert_eq!(longest, 2, "two unchecked actions in a row do happen");
    }

    #[test]
    fn without_a_cap_a_vm_is_never_finished() {
        let mut planner = Planner::new(5, &full());
        assert!((0..100).all(|_| {
            planner.advance(None, true);
            !planner.finished(None)
        }));
    }

    #[test]
    fn a_capped_vm_is_only_finished_once_the_last_action_is_checked() {
        for seed in 0..50 {
            let mut planner = Planner::new(seed, &full());
            let mut taken = Vec::new();
            while !planner.finished(Some(3)) {
                taken.push(planner.advance(Some(3), true));
                assert!(taken.len() <= 5, "a capped vm must finish promptly");
            }
            assert!(taken.len() >= 3);
            assert_eq!(taken.last(), Some(&Action::Restart));
            assert_eq!(planner.next_phase(Some(3)), Phase::Done);
        }
    }

    #[test]
    fn what_is_next_is_the_upcoming_action_until_finished() {
        let planner = Planner::new(2, &full());
        assert_eq!(planner.next_phase(Some(5)), planner.upcoming.phase());
        assert_eq!(planner.next_phase(None), planner.upcoming.phase());
    }

    #[test]
    fn upcoming_is_what_advance_then_takes() {
        let mut planner = Planner::new(3, &full());
        (0..50).for_each(|_| {
            let upcoming = planner.upcoming;
            assert_eq!(planner.advance(None, true), upcoming);
        });
    }

    #[test]
    fn nothing_migrates_while_a_migration_isnt_possible() {
        for seed in 0..50 {
            let mut planner = Planner::new(seed, &full());
            let picked: Vec<Action> = (0..200).map(|_| planner.advance(None, false)).collect();
            assert!(!picked.contains(&Action::Migrate), "seed {seed}");
            assert!(picked.contains(&Action::Snapshot));
            assert!(picked.contains(&Action::Restart));
        }
    }

    #[test]
    fn what_was_chosen_a_step_ago_is_chosen_again_if_it_became_impossible() {
        // Find a planner whose next action is a migration, then have the
        // other node go away before it is taken.
        let mut planner = (0..)
            .map(|seed| Planner::new(seed, &full()))
            .find(|planner| planner.upcoming == Action::Migrate)
            .expect("some seed starts with a migration");
        assert_ne!(planner.advance(None, false), Action::Migrate);
    }

    #[test]
    fn migrations_come_back_once_a_node_does() {
        let mut planner = Planner::new(11, &full());
        let during: Vec<Action> = (0..100).map(|_| planner.advance(None, false)).collect();
        assert!(!during.contains(&Action::Migrate));
        let after: Vec<Action> = (0..100).map(|_| planner.advance(None, true)).collect();
        assert!(after.contains(&Action::Migrate));
    }

    #[test]
    fn names_are_unique() {
        let mut names: Vec<_> = Phase::ALL.map(Phase::name).to_vec();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total);
    }
}
