//! Torrent actions available from the toolbar.

use torrentide_core::TorrentState;

/// An action requested for selected torrents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Pause an active torrent.
    Pause,
    /// Resume a paused torrent or retry a failed one.
    Resume,
}

impl Action {
    /// Returns whether this action can be requested for the given state.
    #[must_use]
    pub fn applies_to(self, state: &TorrentState) -> bool {
        // Exhaustive so that a new action or state forces a decision here.
        match (self, state) {
            (Self::Pause, TorrentState::Checking | TorrentState::Running)
            // librqbit rejects pausing a torrent in an error state, but resuming re-initializes it.
            | (Self::Resume, TorrentState::Paused | TorrentState::Failed(_)) => true,
            (Self::Pause, TorrentState::Paused | TorrentState::Failed(_))
            | (Self::Resume, TorrentState::Checking | TorrentState::Running) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_availability_depends_on_torrent_state() {
        for (state, pause, resume) in [
            (TorrentState::Checking, true, false),
            (TorrentState::Paused, false, true),
            (TorrentState::Running, true, false),
            (TorrentState::Failed("disk error".into()), false, true),
        ] {
            assert_eq!(Action::Pause.applies_to(&state), pause, "Pause: {state:?}");
            assert_eq!(
                Action::Resume.applies_to(&state),
                resume,
                "Resume: {state:?}"
            );
        }
    }
}
