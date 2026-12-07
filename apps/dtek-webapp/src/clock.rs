use chrono::{DateTime, Utc};

/// Injectable UTC clock matching .NET's `TimeProvider` for deterministic auth, TTL,
/// draft expiry, and midnight/DST tests.
pub trait Clock: Send + Sync {
    fn now_utc(&self) -> DateTime<Utc>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

#[cfg(test)]
pub mod test_clock {
    use super::*;
    use parking_lot::RwLock;

    #[derive(Debug)]
    pub struct FixedClock {
        now: RwLock<DateTime<Utc>>,
    }

    impl FixedClock {
        pub fn new(initial: DateTime<Utc>) -> Self {
            Self {
                now: RwLock::new(initial),
            }
        }

        pub fn set(&self, dt: DateTime<Utc>) {
            *self.now.write() = dt;
        }

        pub fn advance(&self, delta: chrono::Duration) {
            let mut guard = self.now.write();
            *guard += delta;
        }
    }

    impl Clock for FixedClock {
        fn now_utc(&self) -> DateTime<Utc> {
            *self.now.read()
        }
    }
}
