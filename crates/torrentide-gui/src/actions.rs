//! Torrent actions available from the toolbar.

use torrentide_core::{QueueMove, RemoveMode, TorrentState};

/// An action requested for selected torrents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Pause an active torrent.
    Pause,
    /// Resume a paused torrent or retry a failed one.
    Resume,
    /// Start a torrent outside the queue limits.
    ForceStart,
    /// Re-verify local files against metadata hashes.
    Recheck,
    /// Move the selection in the queue.
    Move(QueueMove),
    /// Remove the torrent, keeping or deleting its downloaded files.
    Remove(RemoveMode),
}

impl Action {
    /// Returns whether this action can be requested for the given state.
    #[must_use]
    pub fn applies_to(self, state: &TorrentState) -> bool {
        use TorrentState::{Checking, Failed, FetchingMetadata, Moving, Paused, Queued, Running};

        // Exhaustive so that a new action or state forces a decision here. librqbit rejects
        // pausing a torrent in an error state, but resuming re-initializes it.
        match (self, state) {
            (_, Moving)
            | (Self::Pause, Paused | Failed(_))
            | (Self::Resume, FetchingMetadata | Checking | Running | Queued)
            | (Self::Recheck, FetchingMetadata | Checking) => false,
            (Self::Pause, FetchingMetadata | Checking | Running | Queued)
            | (Self::Resume, Paused | Failed(_))
            | (Self::Recheck, Paused | Queued | Running | Failed(_))
            | (Self::ForceStart | Self::Move(_) | Self::Remove(_), _) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_availability_depends_on_torrent_state() {
        for (state, pause, resume) in [
            (TorrentState::FetchingMetadata, true, false),
            (TorrentState::Checking, true, false),
            (TorrentState::Paused, false, true),
            (TorrentState::Queued, true, false),
            (TorrentState::Running, true, false),
            (TorrentState::Failed("disk error".into()), false, true),
        ] {
            assert_eq!(Action::Pause.applies_to(&state), pause, "Pause: {state:?}");
            assert_eq!(
                Action::Resume.applies_to(&state),
                resume,
                "Resume: {state:?}"
            );
            for mode in [RemoveMode::KeepFiles, RemoveMode::DeleteFiles] {
                assert!(
                    Action::Remove(mode).applies_to(&state),
                    "Remove {mode:?}: {state:?}"
                );
            }
        }
    }
}
