//! Per-torrent settings that override or add to the global [`Settings`].

use std::num::NonZeroU32;

use crate::{Ratio, Seeding, Settings, Speed};

/// A seeding goal for one torrent, relative to the global goal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Goal<T> {
    /// Follow the global goal.
    #[default]
    Global,
    /// Seed this torrent without this goal, whatever the global goal is.
    Disabled,
    /// Use this goal for this torrent instead of the global one.
    Value(T),
}

impl<T> Goal<T> {
    pub(crate) fn map<U>(self, convert: impl FnOnce(T) -> U) -> Goal<U> {
        match self {
            Self::Global => Goal::Global,
            Self::Disabled => Goal::Disabled,
            Self::Value(value) => Goal::Value(convert(value)),
        }
    }
}

impl<T: Copy> Goal<T> {
    fn resolve(self, global: Option<T>) -> Option<T> {
        match self {
            Self::Global => global,
            Self::Disabled => None,
            Self::Value(value) => Some(value),
        }
    }
}

/// Whether one torrent looks for peers on the DHT.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DhtMode {
    /// Follow the global DHT setting.
    #[default]
    Global,
    /// Use the DHT for this torrent while it is enabled globally.
    Enabled,
    /// Never use the DHT for this torrent.
    Disabled,
}

/// Settings of one torrent that differ from the global settings.
///
/// The default overrides nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TorrentOverrides {
    /// This torrent's own transfer limits, enforced in addition to the global limits.
    pub speed: Speed,
    /// The share ratio that stops seeding this torrent.
    pub ratio: Goal<Ratio>,
    /// The seeding time in minutes that stops seeding this torrent.
    pub minutes: Goal<NonZeroU32>,
    /// Whether this torrent uses the DHT.
    pub dht: DhtMode,
}

/// The settings in force for one torrent once its overrides are applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Effective {
    /// Limits for this torrent alone; the global limits still apply to all torrents together.
    pub speed: Speed,
    pub seeding: Seeding,
    pub dht: bool,
}

impl TorrentOverrides {
    /// The only place where a torrent's overrides are resolved against the global settings.
    pub(crate) fn effective(&self, settings: &Settings) -> Effective {
        Effective {
            speed: self.speed.clone(),
            seeding: Seeding {
                ratio: self.ratio.resolve(settings.seeding.ratio),
                minutes: self.minutes.resolve(settings.seeding.minutes),
            },
            // The session has no DHT to use when it is disabled globally.
            dht: settings.bittorrent.dht && self.dht != DhtMode::Disabled,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::Paths;

    fn settings(dht: bool, seeding: Seeding) -> Settings {
        let mut settings = Settings::first_run(&Paths::portable(Path::new("/portable")));
        settings.bittorrent.dht = dht;
        settings.speed.upload_limit = NonZeroU32::new(500);
        settings.seeding = seeding;
        settings
    }

    fn ratio(text: &str) -> Ratio {
        text.parse().unwrap()
    }

    #[test]
    fn cleared_overrides_follow_the_global_settings() {
        let global = Seeding {
            ratio: Some(ratio("2")),
            minutes: NonZeroU32::new(60),
        };

        let effective = TorrentOverrides::default().effective(&settings(true, global.clone()));

        assert_eq!(
            effective,
            Effective {
                speed: Speed::default(),
                seeding: global,
                dht: true,
            }
        );
    }

    #[test]
    fn values_beat_global_goals_and_disabled_goals_clear_them() {
        let global = Seeding {
            ratio: Some(ratio("2")),
            minutes: NonZeroU32::new(60),
        };
        let overrides = TorrentOverrides {
            ratio: Goal::Value(ratio("0.5")),
            minutes: Goal::Disabled,
            ..TorrentOverrides::default()
        };

        let effective = overrides.effective(&settings(true, global));

        assert_eq!(
            effective.seeding,
            Seeding {
                ratio: Some(ratio("0.5")),
                minutes: None,
            }
        );
    }

    #[test]
    fn goals_apply_without_a_global_goal() {
        let overrides = TorrentOverrides {
            minutes: Goal::Value(NonZeroU32::new(5).unwrap()),
            ..TorrentOverrides::default()
        };

        let effective = overrides.effective(&settings(true, Seeding::default()));

        assert_eq!(effective.seeding.minutes, NonZeroU32::new(5));
        assert_eq!(effective.seeding.ratio, None);
    }

    #[test]
    fn torrent_limits_are_its_own_not_the_global_ones() {
        let overrides = TorrentOverrides {
            speed: Speed {
                download_limit: NonZeroU32::new(100),
                upload_limit: None,
            },
            ..TorrentOverrides::default()
        };

        let effective = overrides.effective(&settings(true, Seeding::default()));

        assert_eq!(effective.speed, overrides.speed);
    }

    #[test]
    fn dht_override_cannot_enable_a_disabled_session_dht() {
        for (global, mode, expected) in [
            (true, DhtMode::Global, true),
            (true, DhtMode::Enabled, true),
            (true, DhtMode::Disabled, false),
            (false, DhtMode::Global, false),
            (false, DhtMode::Enabled, false),
            (false, DhtMode::Disabled, false),
        ] {
            let overrides = TorrentOverrides {
                dht: mode,
                ..TorrentOverrides::default()
            };
            assert_eq!(
                overrides
                    .effective(&settings(global, Seeding::default()))
                    .dht,
                expected,
                "global {global}, {mode:?}"
            );
        }
    }
}
