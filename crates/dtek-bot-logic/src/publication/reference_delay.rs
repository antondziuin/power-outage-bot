//! Only delay the explanation, never a new schedule. Each publication target
//! must have an uninterrupted series of observations of the same problem.
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reason {
    Queued,
    Unavailable,
    MissingGroup,
}

struct Observation {
    target: String,
    group: String,
    reason: Reason,
    since: DateTime<Utc>,
    last: DateTime<Utc>,
}

#[derive(Default)]
pub(crate) struct ReferenceDelays(Mutex<HashMap<String, Observation>>);

impl ReferenceDelays {
    /// Only a subsequent observation can release the explanation. After a
    /// restart or a long gap, re-establish continuity from fresh observations.
    pub(crate) fn observe(
        &self,
        id: &str,
        target: &str,
        problem: Option<(&str, Reason)>,
        now: DateTime<Utc>,
    ) -> Option<&'static str> {
        let mut pending = self.0.lock();
        let Some((group, reason)) = problem else {
            pending.remove(id);
            return None;
        };
        let cutoff = now - Duration::minutes(45);
        pending.retain(|_, row| row.last >= cutoff);
        let new = || Observation {
            target: target.to_owned(),
            group: group.to_owned(),
            reason,
            since: now,
            last: now,
        };
        let row = pending.entry(id.to_owned()).or_insert_with(new);
        if row.target != target || row.group != group || row.reason != reason || now < row.last {
            *row = new();
        }
        row.last = now;
        let elapsed = now - row.since;
        Some(match reason {
            Reason::Queued if elapsed >= Duration::hours(3) => "queued",
            Reason::Queued => "queued_pending",
            Reason::MissingGroup if elapsed >= Duration::minutes(5) => "missing_group",
            Reason::Unavailable if elapsed >= Duration::minutes(30) => "unavailable",
            _ => "pending",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grace_is_continuous_per_target_group_and_reason() {
        let delays = ReferenceDelays::default();
        let now = Utc::now();
        let check = |id, target, group, reason, secs| {
            delays.observe(
                id,
                target,
                Some((group, reason)),
                now + Duration::seconds(secs),
            )
        };
        let queued = Reason::Queued;
        for sec in (0..10800).step_by(600).chain([10799]) {
            assert_eq!(check("q", "home", "1", queued, sec), Some("queued_pending"));
        }
        assert_eq!(check("q", "home", "1", queued, 10800), Some("queued"));
        assert_eq!(check("q", "home", "1", Reason::Unavailable, 10801), Some("pending"));
        assert_eq!(check("q", "home", "1", Reason::Unavailable, 12601), Some("unavailable"));
        let temp = Reason::Unavailable;
        let missing = Reason::MissingGroup;
        assert_eq!(check("a", "home", "1", temp, 0), Some("pending"));
        assert_eq!(check("b", "home", "1", missing, 0), Some("pending"));
        assert_eq!(check("b", "home", "1", missing, 299), Some("pending"));
        assert_eq!(check("b", "home", "1", missing, 300), Some("missing_group"));
        assert_eq!(check("a", "home", "1", temp, 1799), Some("pending"));
        assert_eq!(check("a", "home", "1", temp, 1800), Some("unavailable"));
        assert_eq!(check("a", "home", "1", missing, 1801), Some("pending"));
        assert_eq!(check("a", "office", "1", missing, 2101), Some("pending"));
        assert_eq!(check("a", "office", "2", missing, 2401), Some("pending"));
        assert_eq!(
            delays.observe("a", "office", None, now + Duration::seconds(2700)),
            None
        );
        assert_eq!(check("a", "office", "2", missing, 2701), Some("pending"));
    }
}
