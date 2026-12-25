//! A single incomplete regional roster must never retire a manual choice.
//! Observations are shared by readiness and normal sync, but never persisted.
use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use dtek_core::models::BotPersistentState;
use parking_lot::Mutex;

// Longer than the 30-second Data API region cache. The supplier can legitimately
// keep the same snapshot ID for hours, so require separate syncs, not new IDs.
const MIN_SPACING: Duration = Duration::minutes(1);
const MAX_GAP: Duration = Duration::minutes(45);

struct Observation {
    target: String,
    first: DateTime<Utc>,
    last: DateTime<Utc>,
}

#[derive(Default)]
pub(crate) struct ObsoleteGroups(Mutex<HashMap<String, Observation>>);

impl ObsoleteGroups {
    /// A pause, removal or temporary change of target also breaks continuity
    /// when the owner restores the original choice before the next sync.
    pub(crate) fn retain_current(&self, state: &BotPersistentState) {
        self.0.lock().retain(|id, row| {
            state.subscriptions.get(id).is_some_and(|sub| {
                sub.enabled && super::interactive_sync_target(sub) == row.target
            })
        });
    }

    pub(crate) fn reset(&self, id: &str) {
        self.0.lock().remove(id);
    }

    /// Called only for a complete roster missing the requested group. Consume
    /// the pair once so concurrent syncs cannot both announce the migration.
    pub(crate) fn confirm(&self, id: &str, target: &str, now: DateTime<Utc>) -> bool {
        let mut pending = self.0.lock();
        if let Some(row) = pending.get_mut(id) {
            if now < row.last {
                pending.remove(id);
                return false;
            }
            if row.target == target && now - row.last <= MAX_GAP {
                if now - row.first >= MIN_SPACING {
                    pending.remove(id);
                    return true;
                }
                row.last = now;
                return false;
            }
        }
        pending.insert(
            id.to_owned(),
            Observation {
                target: target.to_owned(),
                first: now,
                last: now,
            },
        );
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_syncs_are_scoped_to_the_target_and_consumed_once() {
        let pending = ObsoleteGroups::default();
        let now = Utc::now();
        let check = |id, target, sec| pending.confirm(id, target, now + Duration::seconds(sec));
        assert!(!check("a", "home", 0));
        assert!(!check("a", "home", 59));
        assert!(!check("b", "home", 60));
        assert!(check("a", "home", 60));
        assert!(!check("a", "home", 60));
        assert!(!check("b", "office", 120));
        pending.reset("b");
        assert!(!check("b", "office", 180));
        assert!(!check("a", "home", 3000));
        assert!(!check("a", "home", 2999));
        assert!(!check("a", "home", 3060));
        assert!(!ObsoleteGroups::default().confirm("a", "home", now + Duration::seconds(3060)));
    }
}
