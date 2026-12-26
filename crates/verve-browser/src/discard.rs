//! Which background tabs let their page go ([`TabSession::discard`]), to bound what a browser
//! with many tabs holds: a discarded tab keeps its history and title and loads its page again
//! when shown.
//!
//! The few most recently hidden tabs stay live, so going back and forth between them is instant;
//! the others are discarded once they have been hidden for a while, and any tab is discarded
//! after a long time in the background. The browser asks the renderer to freeze a selected
//! candidate before discarding it, so running or explicitly held pages are not retired.
//!
//! [`TabSession::discard`]: crate::page_guest::TabSession::discard

use std::time::Duration;

/// How many background tabs keep their page live, the most recently hidden first.
pub const LIVE_HIDDEN_TABS: usize = 1;

/// Above this many eligible background tabs, request early freezing and discard confirmed
/// pages without waiting for [`DISCARD_GRACE`]. Protected pages are not subject to the cap.
pub const MAX_LIVE_HIDDEN_TABS: usize = 2;

/// How long a background tab beyond the [`LIVE_HIDDEN_TABS`] stays live once hidden.
pub const DISCARD_GRACE: Duration = Duration::from_secs(20);

/// How long any background tab stays live once hidden.
pub const DISCARD_IDLE: Duration = Duration::from_secs(3 * 60);

/// A background tab whose page could be discarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Background {
    /// The tab's place in the window's tab list.
    pub index: usize,
    /// How long it has been hidden.
    pub hidden_for: Duration,
}

/// When background tabs are discarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    /// How many background tabs stay live, the most recently hidden first.
    pub live: usize,
    /// How long a tab beyond those stays live once hidden.
    pub grace: Duration,
    /// How long any background tab stays live once hidden.
    pub idle: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            live: LIVE_HIDDEN_TABS,
            grace: DISCARD_GRACE,
            idle: DISCARD_IDLE,
        }
    }
}

impl Policy {
    /// Ranks `tabs` from the most recently hidden; ties go to the later tab in the strip.
    fn ranked(tabs: &[Background]) -> Vec<Background> {
        let mut ranked = tabs.to_vec();
        ranked.sort_by(|a, b| a.hidden_for.cmp(&b.hidden_for).then(b.index.cmp(&a.index)));
        ranked
    }

    /// How long the tab at `rank` (0 the most recently hidden) may stay hidden before it is
    /// discarded.
    fn allowance(&self, rank: usize) -> Duration {
        if rank < self.live {
            self.idle
        } else {
            self.grace.min(self.idle)
        }
    }

    /// The tabs among `tabs` to discard now, by index.
    pub fn pick(&self, tabs: &[Background]) -> Vec<usize> {
        Self::ranked(tabs)
            .into_iter()
            .enumerate()
            .filter(|(rank, tab)| tab.hidden_for >= self.allowance(*rank))
            .map(|(_, tab)| tab.index)
            .collect()
    }

    /// Like [`Self::pick`], but also immediately discards any background tab ranked at or beyond
    /// `hard_cap` (0-based from most recently hidden) so rapid switching across 10+ tabs bounds
    /// live isolates immediately without waiting for [`Self::grace`].
    pub fn pick_capped(&self, tabs: &[Background], hard_cap: usize) -> Vec<usize> {
        Self::ranked(tabs)
            .into_iter()
            .enumerate()
            .filter(|(rank, tab)| *rank >= hard_cap || tab.hidden_for >= self.allowance(*rank))
            .map(|(_, tab)| tab.index)
            .collect()
    }

    fn duplicate_deadlines(
        &self,
        tabs: &[(Background, bool)],
        hard_cap: usize,
    ) -> Vec<(Background, Duration, bool)> {
        let mut ranked = tabs.to_vec();
        ranked.sort_by(|(left, left_duplicate), (right, right_duplicate)| {
            left_duplicate
                .cmp(right_duplicate)
                .then(left.hidden_for.cmp(&right.hidden_for))
                .then(right.index.cmp(&left.index))
        });
        ranked
            .into_iter()
            .enumerate()
            .map(|(rank, (tab, duplicate))| {
                let allowance = if duplicate {
                    self.grace.min(self.idle)
                } else {
                    self.allowance(rank)
                };
                (tab, allowance, rank >= hard_cap)
            })
            .collect()
    }

    /// Picks mature candidates, evicting duplicates before ordinary tabs at the hard cap.
    /// Only ordinary tabs compete for the most-recently-hidden live slots.
    pub(crate) fn pick_duplicates_capped(
        &self,
        tabs: &[(Background, bool)],
        hard_cap: usize,
    ) -> Vec<usize> {
        self.duplicate_deadlines(tabs, hard_cap)
            .into_iter()
            .rev()
            .filter(|(tab, allowance, over_cap)| *over_cap || tab.hidden_for >= *allowance)
            .map(|(tab, _, _)| tab.index)
            .collect()
    }

    /// Returns the next strictly positive deadline, ignoring candidates already due.
    pub(crate) fn next_duplicates_due(
        &self,
        tabs: &[(Background, bool)],
        hard_cap: usize,
    ) -> Option<Duration> {
        self.duplicate_deadlines(tabs, hard_cap)
            .into_iter()
            .filter(|(tab, allowance, over_cap)| !over_cap && tab.hidden_for < *allowance)
            .map(|(tab, allowance, _)| allowance - tab.hidden_for)
            .min()
    }

    /// How long until the next tab among `tabs` is due to be discarded, if any is: when the
    /// window should look again.
    pub fn next_due(&self, tabs: &[Background]) -> Option<Duration> {
        Self::ranked(tabs)
            .into_iter()
            .enumerate()
            .map(|(rank, tab)| self.allowance(rank).saturating_sub(tab.hidden_for))
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(index: usize, secs: u64) -> Background {
        Background {
            index,
            hidden_for: Duration::from_secs(secs),
        }
    }

    #[test]
    fn keeps_the_most_recently_hidden_tabs_live() {
        let policy = Policy::default();
        // Five background tabs, hidden 10 s to 5 min ago.
        let tabs = [
            tab(1, 300),
            tab(2, 200),
            tab(3, 120),
            tab(4, 30),
            tab(5, 10),
        ];
        let mut picked = policy.pick(&tabs);
        picked.sort_unstable();
        // Tab 5 is the single most recent background tab kept live; others past grace go.
        assert_eq!(picked, vec![1, 2, 3, 4]);
    }

    #[test]
    fn waits_for_the_grace_before_discarding() {
        let policy = Policy::default();
        let tabs = [tab(1, 19), tab(2, 10)];
        assert!(policy.pick(&tabs).is_empty());
        assert_eq!(policy.next_due(&tabs), Some(Duration::from_secs(1)));
    }

    #[test]
    fn discards_even_recent_tabs_after_the_idle_time() {
        let policy = Policy::default();
        let tabs = [tab(1, 4 * 60), tab(2, 10)];
        assert_eq!(policy.pick(&tabs), vec![1]);
        assert_eq!(
            policy.next_due(&[tab(2, 10)]),
            Some(DISCARD_IDLE - Duration::from_secs(10))
        );
    }

    #[test]
    fn tabs_hidden_together_keep_the_later_ones() {
        let policy = Policy::default();
        // Tabs opened in the background at start-up are hidden for about as long.
        let tabs = [tab(1, 21), tab(2, 21), tab(3, 21), tab(4, 21)];
        let mut picked = policy.pick(&tabs);
        picked.sort_unstable();
        assert_eq!(picked, vec![1, 2, 3]);
    }

    #[test]
    fn nothing_to_do_without_background_tabs() {
        let policy = Policy::default();
        assert!(policy.pick(&[]).is_empty());
        assert_eq!(policy.next_due(&[]), None);
    }

    #[test]
    fn hard_cap_discards_excess_tabs_immediately_on_rapid_switching() {
        let policy = Policy::default();
        // 5 tabs all hidden within the last 10s (well under DISCARD_GRACE=20s).
        let tabs = [tab(1, 10), tab(2, 8), tab(3, 6), tab(4, 4), tab(5, 2)];
        let mut picked = policy.pick_capped(&tabs, MAX_LIVE_HIDDEN_TABS);
        picked.sort_unstable();
        // Only the 2 most recently hidden tabs (4 and 5) survive; older excess tabs go at once.
        assert_eq!(picked, vec![1, 2, 3]);
    }

    #[test]
    fn duplicates_do_not_consume_normal_live_slots() {
        let policy = Policy::default();
        let tabs = [(tab(1, 25), false), (tab(2, 21), true), (tab(3, 30), false)];
        assert_eq!(policy.pick_duplicates_capped(&tabs, 3), vec![2, 3]);
        assert_eq!(
            policy.next_duplicates_due(&tabs, 3),
            Some(Duration::from_secs(155))
        );
    }

    #[test]
    fn cap_evicts_duplicates_before_older_normal_tabs() {
        let policy = Policy::default();
        let tabs = [(tab(1, 10), false), (tab(2, 9), false), (tab(3, 1), true)];
        assert_eq!(policy.pick_duplicates_capped(&tabs, 2), vec![3]);
        assert_eq!(policy.pick_duplicates_capped(&tabs, 1), vec![3, 1]);
        assert_eq!(policy.pick_duplicates_capped(&tabs, 0), vec![3, 1, 2]);
    }

    #[test]
    fn next_duplicate_deadline_ignores_mature_and_capped_candidates() {
        let policy = Policy::default();
        let tabs = [(tab(1, 180), false), (tab(2, 19), true), (tab(3, 20), true)];
        assert_eq!(policy.pick_duplicates_capped(&tabs, 3), vec![3, 1]);
        assert_eq!(
            policy.next_duplicates_due(&tabs, 3),
            Some(Duration::from_secs(1))
        );
        assert_eq!(policy.next_duplicates_due(&tabs, 1), None);
        assert_eq!(policy.next_duplicates_due(&[], 0), None);
    }

    #[test]
    fn duplicate_ties_keep_later_tabs_and_idle_bounds_grace() {
        let policy = Policy {
            live: 1,
            grace: Duration::from_secs(30),
            idle: Duration::from_secs(10),
        };
        let tabs = [(tab(1, 9), true), (tab(2, 9), true)];
        assert_eq!(policy.pick_duplicates_capped(&tabs, 1), vec![1]);
        assert_eq!(
            policy.next_duplicates_due(&tabs, 1),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            policy.pick_duplicates_capped(&[(tab(1, 10), true)], 1),
            vec![1]
        );
    }
}
