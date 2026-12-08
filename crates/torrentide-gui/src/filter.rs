//! State-category and text filtering for the torrent table.

use torrentide_core::Torrent;

use crate::columns::{Activity, torrent_label};

/// Category filter selected in the sidebar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StateFilter {
    /// Every torrent in the client.
    #[default]
    All,
    /// Torrents fetching metadata, checking, or actively downloading.
    Downloading,
    /// Complete torrents currently seeding.
    Seeding,
    /// Torrents transferring data right now (nonzero download or upload rate).
    Active,
    /// Paused torrents.
    Paused,
    /// Torrents waiting for a queue slot.
    Queued,
    /// Torrents stopped by an error.
    Failed,
}

impl StateFilter {
    /// Converts a Slint sidebar index into a [`StateFilter`].
    #[must_use]
    pub const fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Downloading,
            2 => Self::Seeding,
            3 => Self::Active,
            4 => Self::Paused,
            5 => Self::Queued,
            6 => Self::Failed,
            _ => Self::All,
        }
    }

    /// Returns whether `torrent` belongs to this category.
    #[must_use]
    pub fn matches(self, torrent: &Torrent) -> bool {
        let activity = Activity::from(&torrent.status);
        match self {
            Self::All => true,
            Self::Downloading => matches!(
                activity,
                Activity::FetchingMetadata | Activity::Checking | Activity::Downloading
            ),
            Self::Seeding => activity == Activity::Seeding,
            Self::Active => torrent.status.download_rate > 0 || torrent.status.upload_rate > 0,
            Self::Paused => activity == Activity::Paused,
            Self::Queued => activity == Activity::Queued,
            Self::Failed => activity == Activity::Failed,
        }
    }
}

/// Counts of torrents per sidebar category.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StateCounts {
    pub all: i32,
    pub downloading: i32,
    pub seeding: i32,
    pub active: i32,
    pub paused: i32,
    pub queued: i32,
    pub failed: i32,
}

impl StateCounts {
    /// Counts `torrents` across every sidebar category in one pass.
    #[must_use]
    pub fn of(torrents: &[Torrent]) -> Self {
        let mut counts = Self::default();
        for torrent in torrents {
            counts.all = counts.all.saturating_add(1);
            if StateFilter::Downloading.matches(torrent) {
                counts.downloading = counts.downloading.saturating_add(1);
            }
            if StateFilter::Seeding.matches(torrent) {
                counts.seeding = counts.seeding.saturating_add(1);
            }
            if StateFilter::Active.matches(torrent) {
                counts.active = counts.active.saturating_add(1);
            }
            if StateFilter::Paused.matches(torrent) {
                counts.paused = counts.paused.saturating_add(1);
            }
            if StateFilter::Queued.matches(torrent) {
                counts.queued = counts.queued.saturating_add(1);
            }
            if StateFilter::Failed.matches(torrent) {
                counts.failed = counts.failed.saturating_add(1);
            }
        }
        counts
    }
}

/// Combined sidebar category and name search filter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    pub state: StateFilter,
    pub query: String,
}

impl Filter {
    /// Returns whether `torrent` passes both the category filter and search query.
    #[must_use]
    pub fn matches(&self, torrent: &Torrent) -> bool {
        if !self.state.matches(torrent) {
            return false;
        }
        let needle = self.query.trim();
        if needle.is_empty() {
            return true;
        }
        let needle = needle.to_lowercase();
        torrent_label(torrent).to_lowercase().contains(&needle)
            || torrent.status.id.to_string().contains(&needle)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use torrentide_core::{TorrentId, TorrentState, TorrentStatus};

    use super::*;

    fn sample(byte: u8, name: &str, state: TorrentState, done: u64, rate: u64) -> Torrent {
        Torrent {
            status: TorrentStatus {
                id: TorrentId::from_info_hash([byte; 20]),
                name: Some(name.into()),
                state,
                size: 100,
                done,
                download_rate: rate,
                upload_rate: 0,
                session_uploaded: 0,
                session_downloaded: 0,
                connected_seeds: 0,
                connected_peers: 0,
                finished: false,
                tracker: None,
                save_path: None,
                private: false,
            },
            uploaded: 0,
            ratio: None,
            seeding_time: Duration::ZERO,
            queue_position: 0,
            added_at: 0,
            completed_at: None,
        }
    }

    #[test]
    fn state_counts_and_filter_match_each_category() {
        let torrents = [
            sample(1, "Ubuntu ISO", TorrentState::Running, 50, 1024),
            sample(2, "Debian ISO", TorrentState::Running, 100, 0),
            sample(3, "Fedora", TorrentState::Paused, 10, 0),
            sample(4, "Arch", TorrentState::Queued, 0, 0),
            sample(5, "Broken", TorrentState::Failed("disk".into()), 0, 0),
        ];

        assert_eq!(
            StateCounts::of(&torrents),
            StateCounts {
                all: 5,
                downloading: 1,
                seeding: 1,
                active: 1,
                paused: 1,
                queued: 1,
                failed: 1,
            }
        );

        let filter = Filter {
            state: StateFilter::All,
            query: "iso".into(),
        };
        assert!(filter.matches(&torrents[0]));
        assert!(filter.matches(&torrents[1]));
        assert!(!filter.matches(&torrents[2]));
    }
}
