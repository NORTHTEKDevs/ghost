//! Consecutive identical element-lookup misses.
//!
//! An agent that retries one selector (`ghost_find` "Indexing requested",
//! again and again) used to get `"Element not found"` forever, with a
//! suggestion that still said to retry. This remembers the last miss inside
//! the session. The second identical miss, and every one after it, is the
//! point to stop and look at the screen.

/// Guidance starts on this many consecutive identical misses (the second).
pub const GUARD_AFTER: u32 = 2;

/// The last element-not-found lookup in this session, and how many times that
/// exact selector has missed in a row.
#[derive(Debug, Default)]
pub struct LookupGuard {
    key: Option<String>,
    count: u32,
}

impl LookupGuard {
    /// Record an `"Element not found"` for `key`. The same key increments;
    /// a different key starts again at 1.
    pub fn record_miss(&mut self, key: &str) -> u32 {
        if self.key.as_deref() == Some(key) {
            self.count = self.count.saturating_add(1);
        } else {
            self.key = Some(key.to_string());
            self.count = 1;
        }
        self.count
    }

    /// A success, or a failure that is not this miss, ends the streak.
    pub fn reset(&mut self) {
        self.key = None;
        self.count = 0;
    }

    pub fn count(&self) -> u32 {
        self.count
    }
}

/// The sentence appended once `count` reaches [`GUARD_AFTER`]. `None` before that.
pub fn repeated_miss_guidance(count: u32) -> Option<String> {
    if count < GUARD_AFTER {
        return None;
    }
    Some(format!(
        "Loop guard: this identical element lookup has returned \"Element not found\" {count} times in a row. \
         Do not retry the same selector. Take a screenshot (ghost_screenshot) or dump the UI tree \
         (ghost_see or ghost_snapshot), then change the selector."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_second_identical_miss_is_the_guard_and_a_different_key_restarts() {
        let mut g = LookupGuard::default();
        assert_eq!(g.record_miss("name=Indexing requested"), 1);
        assert!(repeated_miss_guidance(g.count()).is_none());
        assert_eq!(g.record_miss("name=Indexing requested"), 2);
        let hint = repeated_miss_guidance(g.count()).unwrap();
        assert!(hint.starts_with("Loop guard:"));
        assert!(hint.contains("2 times"));
        assert!(hint.contains("ghost_screenshot"));
        assert!(hint.contains("ghost_see"));
        assert!(hint.contains("ghost_snapshot"));
        assert!(hint.to_lowercase().contains("do not retry"));
        assert!(hint.to_lowercase().contains("change the selector"));
        assert!(hint.to_lowercase().contains("ui tree"));
        assert_eq!(g.record_miss("name=Indexing requested"), 3);
        assert!(repeated_miss_guidance(3).unwrap().contains("3 times"));

        assert_eq!(g.record_miss("name=Save"), 1, "a different selector is not the same loop");
        assert!(repeated_miss_guidance(g.count()).is_none());
    }

    #[test]
    fn a_reset_ends_the_streak() {
        let mut g = LookupGuard::default();
        g.record_miss("name=Indexing requested");
        g.record_miss("name=Indexing requested");
        g.reset();
        assert_eq!(g.count(), 0);
        assert_eq!(g.record_miss("name=Indexing requested"), 1);
    }
}
