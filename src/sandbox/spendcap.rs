//! Spend caps for the intent loop (REPLAY `intent_loop`).
//!
//! A run may carry a ceiling on model tokens (weighted: cache reads count a
//! tenth) and on model turns; each intent carries its own ceiling too. Part
//! of the run's ceiling is held back so the stages after the intent loop
//! (DERIVE DRY, PROVE) are never starved, and a new intent session is only
//! opened when what is left above that hold-back covers what an intent
//! usually costs in this run.
//!
//! Written for SkillBridge from the rules above (see PROVENANCE in NOTICE).

/// Share of a capped run held back for the later stages, in percent.
pub const HOLD_BACK_PCT: u64 = 20;
/// The hold-back never drops below these (on a capped dimension).
pub const HOLD_BACK_MIN_TOKENS: u64 = 60_000;
pub const HOLD_BACK_MIN_TURNS: u64 = 20;
/// Assumed cost of one intent before any intent of the run has finished.
pub const FIRST_GUESS_TOKENS: u64 = 60_000;
pub const FIRST_GUESS_TURNS: u64 = 8;
/// The hold-back share is clamped to this.
const MAX_HOLD_BACK_PCT: u64 = 90;

/// Ceilings on tokens and turns; `None` is no ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Allowance {
    pub tokens: Option<u64>,
    pub turns: Option<u64>,
}

impl Allowance {
    /// From configuration numbers, where 0 means "no ceiling".
    pub fn of(tokens: u64, turns: u64) -> Allowance {
        let ceil = |n: u64| (n > 0).then_some(n);
        Allowance { tokens: ceil(tokens), turns: ceil(turns) }
    }

    /// No ceiling on either dimension.
    pub fn is_open(&self) -> bool {
        self.tokens.is_none() && self.turns.is_none()
    }

    /// The turn ceiling as a count of steps (no ceiling: `usize::MAX`).
    pub fn turn_steps(&self) -> usize {
        self.turns.map_or(usize::MAX, |t| usize::try_from(t).unwrap_or(usize::MAX))
    }
}

/// Tokens and turns actually used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tally {
    pub tokens: u64,
    pub turns: u64,
}

impl Tally {
    pub fn add(&mut self, other: Tally) {
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.turns = self.turns.saturating_add(other.turns);
    }
}

/// Weighted tokens of one Claude Code session: cache reads at a tenth.
pub fn session_tokens(u: &crate::sandbox::claude_code::Usage) -> u64 {
    u.input + u.output + u.cache_create + u.cache_read / 10
}

/// How much of `ceiling` is held back: `pct` percent of it (of each whole
/// hundred), raised to `floor`, never above the ceiling itself. Nothing is
/// held back on a dimension with no ceiling.
fn hold_back_of(ceiling: Option<u64>, pct: u64, floor: u64) -> u64 {
    match ceiling {
        None => 0,
        Some(c) => {
            let share = (c / 100) * pct.min(MAX_HOLD_BACK_PCT);
            share.max(floor).min(c)
        }
    }
}

/// The amounts a run with `total` ceilings keeps for the later stages.
pub fn held_back(total: Allowance, pct: u64) -> Tally {
    Tally { tokens: hold_back_of(total.tokens, pct, HOLD_BACK_MIN_TOKENS), turns: hold_back_of(total.turns, pct, HOLD_BACK_MIN_TURNS) }
}

/// The lower of two optional ceilings.
fn tighter(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

/// One run's book of what it may spend and what it spent.
#[derive(Debug, Clone)]
pub struct SpendBook {
    total: Allowance,
    per_intent: Allowance,
    hold_back_pct: u64,
    used: Tally,
    finished_intents: u64,
    finished_cost: Tally,
}

impl SpendBook {
    pub fn new(total: Allowance, per_intent: Allowance, hold_back_pct: u64) -> SpendBook {
        SpendBook { total, per_intent, hold_back_pct, used: Tally::default(), finished_intents: 0, finished_cost: Tally::default() }
    }

    /// Charge one session (or v1 batch) to the run.
    pub fn charge(&mut self, t: Tally) {
        self.used.add(t);
    }

    /// Close one intent with what all its sessions cost (feeds the guess).
    pub fn close_intent(&mut self, t: Tally) {
        self.finished_intents += 1;
        self.finished_cost.add(t);
    }

    /// What the next intent should cost: the mean of this run's finished
    /// intents, or the first guess, clipped to the per-intent ceiling.
    pub fn expected_intent(&self) -> Tally {
        let mean = match std::num::NonZeroU64::new(self.finished_intents) {
            None => Tally { tokens: FIRST_GUESS_TOKENS, turns: FIRST_GUESS_TURNS },
            Some(n) => Tally { tokens: self.finished_cost.tokens / n, turns: self.finished_cost.turns / n },
        };
        Tally { tokens: self.per_intent.tokens.map_or(mean.tokens, |c| mean.tokens.min(c)), turns: self.per_intent.turns.map_or(mean.turns, |c| mean.turns.min(c)) }
    }

    /// The ceilings for one more intent session, or None when the run has
    /// reached its hold-back or what is above it can't cover an intent.
    pub fn next_allowance(&self) -> Option<Allowance> {
        if self.total.is_open() {
            return Some(self.per_intent);
        }
        let keep = held_back(self.total, self.hold_back_pct);
        let left = |ceiling: Option<u64>, used: u64| ceiling.map(|c| c.saturating_sub(used));
        let (tok_left, turn_left) = (left(self.total.tokens, self.used.tokens), left(self.total.turns, self.used.turns));
        if tok_left.is_some_and(|l| l <= keep.tokens) || turn_left.is_some_and(|l| l <= keep.turns) {
            return None;
        }
        let spare = Allowance { tokens: tok_left.map(|l| l - keep.tokens), turns: turn_left.map(|l| l - keep.turns) };
        let want = self.expected_intent();
        if spare.tokens.is_some_and(|s| s < want.tokens) || spare.turns.is_some_and(|s| s < want.turns) {
            return None;
        }
        Some(Allowance { tokens: tighter(self.per_intent.tokens, spare.tokens), turns: tighter(self.per_intent.turns, spare.turns) })
    }

    /// One log line on the run's spend.
    pub fn summary(&self) -> String {
        let show = |c: Option<u64>| c.map_or_else(|| "no cap".to_string(), |n| n.to_string());
        format!(
            "used {} weighted tokens / {} turns of {} / {} ({} intent(s) done, reserve {}%)",
            self.used.tokens,
            self.used.turns,
            show(self.total.tokens),
            show(self.total.turns),
            self.finished_intents,
            self.hold_back_pct
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ceilings_and_hold_back() {
        let run = Allowance::of(1_000_000, 0);
        assert_eq!(run.turns, None);
        assert_eq!(held_back(run, 20), Tally { tokens: 200_000, turns: 0 });
        assert_eq!(held_back(Allowance::of(100_000, 50), 20), Tally { tokens: 60_000, turns: 20 }, "floors");
        assert_eq!(held_back(Allowance::of(30_000, 10), 20), Tally { tokens: 30_000, turns: 10 }, "never above the ceiling");
        assert_eq!(held_back(Allowance::of(1_000, 0), 95).tokens, 1_000);
        assert_eq!(Allowance::of(0, 14).turn_steps(), 14);
        assert_eq!(Allowance::of(0, 0).turn_steps(), usize::MAX);
    }

    #[test]
    fn an_open_run_gives_each_intent_its_own_ceiling() {
        let b = SpendBook::new(Allowance::of(0, 0), Allowance::of(0, 14), 20);
        assert_eq!(b.next_allowance(), Some(Allowance::of(0, 14)));
    }

    #[test]
    fn a_capped_run_stops_at_its_hold_back() {
        let run = Allowance::of(1_000_000, 0);
        let mut b = SpendBook::new(run, Allowance::of(0, 14), 20);
        assert_eq!(b.next_allowance(), Some(Allowance { tokens: Some(800_000), turns: Some(14) }));
        b.charge(Tally { tokens: 700_000, turns: 80 });
        assert!(b.next_allowance().is_some(), "300k left, 200k held back, 60k guess: one more");
        b.charge(Tally { tokens: 50_000, turns: 8 });
        assert!(b.next_allowance().is_none(), "50k above the hold-back can't cover a 60k intent");
        b.charge(Tally { tokens: 60_000, turns: 8 });
        assert!(b.next_allowance().is_none(), "190k left is inside the 200k hold-back");
    }

    #[test]
    fn the_guess_follows_finished_intents() {
        let mut b = SpendBook::new(Allowance::of(1_000_000, 0), Allowance::of(0, 14), 20);
        b.close_intent(Tally { tokens: 120_000, turns: 20 });
        assert_eq!(b.expected_intent(), Tally { tokens: 120_000, turns: 14 }, "clipped to the per-intent ceiling");
        b.charge(Tally { tokens: 690_000, turns: 1 });
        assert!(b.next_allowance().is_none(), "110k above the hold-back can't cover a 120k intent");
        assert!(b.summary().contains("690000 weighted tokens"));
        assert!(b.summary().contains("of 1000000 / no cap"));
        let u = crate::sandbox::claude_code::Usage { input: 100, cache_read: 1000, cache_create: 10, output: 5 };
        assert_eq!(session_tokens(&u), 215);
    }
}
