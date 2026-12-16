//! The caller's retention period for the change log.

#[cfg(any(test, feature = "multi_org"))]
use kkt_clock::{Span, Time};
use std::num::NonZeroU32;

/// How many days a change log row is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChangeLogRetention {
    pub days: NonZeroU32,
}

impl ChangeLogRetention {
    /// The stored times are UTC seconds. An unrepresentably early cutoff
    /// leaves every row eligible to be read.
    #[cfg(any(test, feature = "multi_org"))]
    pub(crate) fn cutoff(self, now: Time) -> Option<String> {
        now.whole_seconds()
            .checked_sub(Span::days(i64::from(self.days.get())))
            .map(Time::to_text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cutoff_uses_whole_utc_seconds() {
        let retention = ChangeLogRetention {
            days: NonZeroU32::new(1).unwrap(),
        };
        let now = Time::from_text("2026-10-25T14:02:11.473Z").unwrap();
        assert_eq!(
            retention.cutoff(now).as_deref(),
            Some("2026-10-24T14:02:11Z")
        );
    }

    #[test]
    fn a_very_long_retention_keeps_every_representable_time() {
        let retention = ChangeLogRetention {
            days: NonZeroU32::MAX,
        };
        assert_eq!(retention.cutoff(Time::UNIX_EPOCH), None);
    }
}
