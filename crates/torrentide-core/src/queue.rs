//! Queue admission and stable selection moves.

use std::collections::HashSet;

use crate::{Queue, TorrentId};

/// Moves a selection relative to the rest of the queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueMove {
    /// Move to the front.
    Top,
    /// Move one place toward the front.
    Up,
    /// Move one place toward the back.
    Down,
    /// Move to the back.
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Intent {
    Stopped,
    Started,
    Forced,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Download,
    Seed,
    Failed,
}

impl From<&crate::TorrentStatus> for Kind {
    fn from(status: &crate::TorrentStatus) -> Self {
        use crate::TorrentState::{Checking, Failed, FetchingMetadata, Moving};

        match status.state {
            Failed(_) => Self::Failed,
            FetchingMetadata | Checking | Moving => Self::Download,
            _ if status.is_complete() => Self::Seed,
            _ => Self::Download,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    Run,
    Hold,
    Stop,
    LeaveFailed,
}

pub(crate) fn schedule(
    torrents: impl IntoIterator<Item = (Intent, Kind)>,
    settings: &Queue,
) -> Vec<Decision> {
    let (mut downloads, mut seeds, mut active) = (0, 0, 0);
    torrents
        .into_iter()
        .map(|(intent, kind)| {
            if kind == Kind::Failed {
                return Decision::LeaveFailed;
            }
            match intent {
                Intent::Stopped => return Decision::Stop,
                Intent::Forced => return Decision::Run,
                Intent::Started if !settings.enabled => return Decision::Run,
                Intent::Started => {}
            }
            let (count, limit) = if kind == Kind::Seed {
                (&mut seeds, settings.max_seeds.get())
            } else {
                (&mut downloads, settings.max_downloads.get())
            };
            if *count >= limit || active >= settings.max_active.get() {
                return Decision::Hold;
            }
            *count += 1;
            active += 1;
            Decision::Run
        })
        .collect()
}

pub(crate) fn reorder(order: &mut [TorrentId], ids: &[TorrentId], movement: QueueMove) {
    let selected: HashSet<_> = ids.iter().copied().collect();
    match movement {
        QueueMove::Top => order.sort_by_key(|id| !selected.contains(id)),
        QueueMove::Bottom => order.sort_by_key(|id| selected.contains(id)),
        QueueMove::Up => {
            for i in 1..order.len() {
                if selected.contains(&order[i]) && !selected.contains(&order[i - 1]) {
                    order.swap(i - 1, i);
                }
            }
        }
        QueueMove::Down => {
            for i in (1..order.len()).rev() {
                if selected.contains(&order[i - 1]) && !selected.contains(&order[i]) {
                    order.swap(i - 1, i);
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use super::*;
    use crate::{TorrentState, TorrentStatus};
    use Decision::{Hold, LeaveFailed, Run, Stop};
    use Intent::{Forced, Started, Stopped};
    use Kind::{Download, Failed, Seed};

    fn limits(downloads: u16, seeds: u16, active: u16) -> Queue {
        Queue {
            enabled: true,
            max_downloads: NonZeroU16::new(downloads).unwrap(),
            max_seeds: NonZeroU16::new(seeds).unwrap(),
            max_active: NonZeroU16::new(active).unwrap(),
        }
    }

    #[test]
    fn queue_limits_each_kind_in_order() {
        let inputs = [Download, Download, Seed, Seed, Seed].map(|kind| (Started, kind));
        assert_eq!(
            schedule(inputs, &limits(1, 2, 5)),
            [Run, Hold, Run, Run, Hold]
        );
    }

    #[test]
    fn queue_total_cap_can_fill_before_either_kind_cap() {
        let inputs = [Seed, Download, Download, Seed].map(|kind| (Started, kind));
        assert_eq!(schedule(inputs, &limits(2, 2, 2)), [Run, Run, Hold, Hold]);
    }

    #[test]
    fn queue_forced_and_failed_torrents_do_not_consume_slots() {
        let inputs = [
            (Forced, Download),
            (Started, Failed),
            (Stopped, Seed),
            (Started, Download),
            (Forced, Seed),
            (Started, Seed),
        ];
        assert_eq!(
            schedule(inputs, &limits(1, 1, 1)),
            [Run, LeaveFailed, Stop, Run, Run, Hold]
        );
    }

    #[test]
    fn queue_disabled_runs_every_started_torrent() {
        let mut settings = limits(1, 1, 1);
        settings.enabled = false;
        let inputs = [
            (Started, Download),
            (Started, Download),
            (Started, Seed),
            (Stopped, Download),
        ];
        assert_eq!(schedule(inputs, &settings), [Run, Run, Run, Stop]);
    }

    fn status(state: TorrentState, done: u64) -> TorrentStatus {
        TorrentStatus {
            id: TorrentId::from_info_hash([0; 20]),
            state,
            size: 10,
            done,
            name: None,
            download_rate: 0,
            upload_rate: 0,
            session_uploaded: 0,
            session_downloaded: 0,
            connected_seeds: 0,
            connected_peers: 0,
            finished: false,
            tracker: None,
            save_path: None,
            private: false,
        }
    }

    #[test]
    fn queue_all_skipped_torrent_uses_seed_slot_while_unknown_metadata_uses_download_slot() {
        let mut skipped = status(TorrentState::Running, 0);
        skipped.size = 0;
        skipped.finished = true;
        assert_eq!(Kind::from(&skipped), Seed);

        let mut pending = status(TorrentState::Paused, 0);
        pending.size = 0;
        pending.finished = false;
        assert_eq!(Kind::from(&pending), Download);
    }

    #[test]
    fn queue_checking_and_fetching_metadata_use_download_slots() {
        for state in [TorrentState::Checking, TorrentState::FetchingMetadata] {
            let inputs = [
                (Started, Kind::from(&status(state, 10))),
                (Started, Download),
            ];
            assert_eq!(schedule(inputs, &limits(1, 1, 2)), [Run, Hold]);
        }
    }

    #[test]
    fn queue_completion_moves_a_torrent_to_the_seed_pool_in_the_same_pass() {
        let mut first = status(TorrentState::Running, 9);
        let plan = |first: &TorrentStatus| {
            schedule(
                [
                    (Started, Seed),
                    (Started, Kind::from(first)),
                    (Started, Download),
                ],
                &limits(1, 1, 2),
            )
        };
        assert_eq!(plan(&first), [Run, Run, Hold]);
        first.done = 10;
        assert_eq!(plan(&first), [Run, Hold, Run]);
    }
}
