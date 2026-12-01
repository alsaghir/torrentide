//! Lifetime share ratios and seeding goal comparisons.

use std::{cmp::Ordering, num::NonZeroU64, time::Duration};

use crate::Seeding;

/// Lifetime uploaded bytes relative to the torrent's wanted size.
#[derive(Clone, Copy, Debug)]
pub struct ShareRatio {
    uploaded: u64,
    size: NonZeroU64,
}

impl ShareRatio {
    /// Returns the share ratio, or `None` when the wanted size is zero or unknown.
    #[must_use]
    pub fn new(uploaded: u64, size: u64) -> Option<Self> {
        Some(Self {
            uploaded,
            size: NonZeroU64::new(size)?,
        })
    }

    /// Returns an approximation suitable for display.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "Only display uses floating point"
    )]
    pub fn as_f64(self) -> f64 {
        self.uploaded as f64 / self.size.get() as f64
    }
}

impl PartialEq for ShareRatio {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for ShareRatio {}

impl PartialOrd for ShareRatio {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ShareRatio {
    fn cmp(&self, other: &Self) -> Ordering {
        (u128::from(self.uploaded) * u128::from(other.size.get()))
            .cmp(&(u128::from(other.uploaded) * u128::from(self.size.get())))
    }
}

pub(crate) fn goal_reached(limits: &Seeding, ratio: Option<ShareRatio>, elapsed: Duration) -> bool {
    limits.ratio.is_some_and(|limit| {
        ShareRatio::new(u64::from(limit.hundredths()), 100)
            .zip(ratio)
            .is_some_and(|(limit, ratio)| ratio >= limit)
    }) || limits
        .minutes
        .is_some_and(|minutes| elapsed >= Duration::from_secs(u64::from(minutes.get()) * 60))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;

    #[test]
    fn either_goal_can_trigger_at_the_exact_threshold() {
        let limits = Seeding {
            ratio: Some("0.33".parse().unwrap()),
            minutes: Some(NonZeroU32::MIN),
        };
        assert!(!goal_reached(
            &limits,
            ShareRatio::new(32, 99),
            Duration::from_millis(59_999)
        ));
        assert!(goal_reached(
            &limits,
            ShareRatio::new(33, 100),
            Duration::ZERO
        ));
        assert!(goal_reached(
            &limits,
            ShareRatio::new(u64::MAX, 0),
            Duration::from_secs(60)
        ));
        assert!(!goal_reached(
            &limits,
            ShareRatio::new(u64::MAX, 0),
            Duration::ZERO
        ));
    }

    #[test]
    fn an_unset_goal_is_unlimited() {
        assert!(!goal_reached(
            &Seeding::default(),
            ShareRatio::new(u64::MAX, 1),
            Duration::MAX
        ));
    }
}
