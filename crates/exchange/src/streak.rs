//! A failure that repeats on every poll is logged once, not once a poll.
//!
//! Watchers poll a venue every minute or so; an outage of an hour would
//! otherwise write sixty identical warnings. [`FailureStreak`] tells the
//! caller which failure starts a streak (log at warn), which continue it
//! (debug), and when a success ends it (info, with the count).

/// Consecutive failures of one poll (or one poll per instrument).
#[derive(Debug, Default)]
pub struct FailureStreak {
    failures: u32,
}

impl FailureStreak {
    /// Records a failure. `true` when it starts a streak: log it at warn;
    /// `false` while the streak goes on: log at debug.
    pub fn fail(&mut self) -> bool {
        self.failures = self.failures.saturating_add(1);
        self.failures == 1
    }

    /// Records a success. `Some(n)` when it ends a streak of `n` failures
    /// (log the recovery at info), `None` when nothing was failing.
    pub fn ok(&mut self) -> Option<u32> {
        let n = std::mem::take(&mut self.failures);
        (n > 0).then_some(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// warn once, then quiet; a success reports how many failed; a new
    /// outage warns again.
    #[test]
    fn warns_once_per_streak() {
        let mut s = FailureStreak::default();
        assert_eq!(s.ok(), None);
        assert!(s.fail());
        assert!(!s.fail());
        assert!(!s.fail());
        assert_eq!(s.ok(), Some(3));
        assert_eq!(s.ok(), None);
        assert!(s.fail());
    }
}
