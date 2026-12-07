//! The details pane of one torrent: its own options, files and peers.

use std::{collections::HashSet, pin::Pin, str::FromStr, time::SystemTime};

use slint::SharedString;

use torrentide_core::{
    DhtMode, Goal, Peer, PieceState, SortDirection, Speed, Torrent, TorrentDetails, TorrentFile,
    TorrentId, TorrentOverrides, Tracker, TrackerState, Transport, Url,
};

use crate::columns::{self, CellValue};
use crate::preferences::{InputError, choice, choice_index, optional_text, speed_limit};
use crate::ui::{FileRow, GeneralInfo, PeerRow, TrackerRow, TrackerStatus};

const GLOBAL_GOAL: i32 = 0;
const NO_GOAL: i32 = 1;
const VALUE_GOAL: i32 = 2;
const DHT_MODES: [DhtMode; 3] = [DhtMode::Global, DhtMode::Enabled, DhtMode::Disabled];

/// The Options tab as edited, before validation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct OptionsDraft {
    pub download_limit: String,
    pub upload_limit: String,
    pub ratio_goal: i32,
    pub ratio: String,
    pub minutes_goal: i32,
    pub minutes: String,
    pub dht: i32,
}

impl From<&TorrentOverrides> for OptionsDraft {
    fn from(overrides: &TorrentOverrides) -> Self {
        Self {
            download_limit: optional_text(overrides.speed.download_limit),
            upload_limit: optional_text(overrides.speed.upload_limit),
            ratio_goal: goal_index(&overrides.ratio),
            ratio: goal_text(overrides.ratio),
            minutes_goal: goal_index(&overrides.minutes),
            minutes: goal_text(overrides.minutes),
            dht: choice_index(&DHT_MODES, &overrides.dht),
        }
    }
}

impl OptionsDraft {
    pub fn validate(&self) -> Result<TorrentOverrides, InputError> {
        Ok(TorrentOverrides {
            speed: Speed {
                download_limit: speed_limit(&self.download_limit, InputError::DownloadLimit)?,
                upload_limit: speed_limit(&self.upload_limit, InputError::UploadLimit)?,
            },
            ratio: goal(self.ratio_goal, &self.ratio, InputError::Ratio)?,
            minutes: goal(self.minutes_goal, &self.minutes, InputError::Minutes)?,
            dht: choice(&DHT_MODES, self.dht),
        })
    }
}

fn goal_index<T>(goal: &Goal<T>) -> i32 {
    match goal {
        Goal::Global => GLOBAL_GOAL,
        Goal::Disabled => NO_GOAL,
        Goal::Value(_) => VALUE_GOAL,
    }
}

fn goal_text<T: ToString>(goal: Goal<T>) -> String {
    optional_text(match goal {
        Goal::Value(value) => Some(value),
        Goal::Global | Goal::Disabled => None,
    })
}

fn goal<T: FromStr>(index: i32, text: &str, error: InputError) -> Result<Goal<T>, InputError> {
    match index {
        GLOBAL_GOAL => Ok(Goal::Global),
        NO_GOAL => Ok(Goal::Disabled),
        VALUE_GOAL => text
            .trim()
            .parse()
            .map(Goal::Value)
            .map_err(|_parse_error| error),
        _ => unreachable!("the combo box index matches a goal choice"),
    }
}

pub(super) type Fetch = dyn Fn(TorrentId) -> Pin<Box<dyn Future<Output = Option<TorrentDetails>>>>;
pub(super) type FilesWanted = dyn Fn(TorrentId, Vec<(usize, bool)>);
pub(super) type FilePriorities = dyn Fn(TorrentId, Vec<(usize, i32)>);

pub(super) struct Panel {
    pub fetch: Box<Fetch>,
    pub set_overrides: Box<dyn Fn(TorrentId, TorrentOverrides)>,
    pub set_file_wanted: Box<dyn Fn(TorrentId, usize, bool)>,
    pub set_files_wanted: Box<FilesWanted>,
    pub set_file_download_first: Box<dyn Fn(TorrentId, usize, bool)>,
    pub set_file_priorities: Box<FilePriorities>,
    pub set_trackers: Box<dyn Fn(TorrentId, Vec<Url>)>,
}

pub(super) fn general_info(torrent: Option<&Torrent>, details: &TorrentDetails) -> GeneralInfo {
    let (name, info_hash, size, downloaded, uploaded, ratio) = match torrent {
        Some(torrent) => (
            columns::torrent_label(torrent).into_owned(),
            torrent.status.id.to_string(),
            CellValue::Bytes(torrent.status.size).to_string(),
            CellValue::Bytes(torrent.status.done).to_string(),
            CellValue::Bytes(torrent.uploaded).to_string(),
            CellValue::Ratio(torrent.ratio).to_string(),
        ),
        None => (
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ),
    };
    let save_path = details
        .info
        .save_path
        .as_ref()
        .map_or_else(String::new, |path| path.to_string_lossy().into_owned());
    let pieces = match (details.info.piece_count, details.info.piece_length) {
        (Some(count), Some(length)) => {
            format!("{count} × {}", CellValue::Bytes(u64::from(length)))
        }
        _ => String::new(),
    };
    GeneralInfo {
        name: name.into(),
        info_hash: info_hash.into(),
        save_path: save_path.into(),
        visibility: if details.private { "Private" } else { "Public" }.into(),
        size: size.into(),
        downloaded: downloaded.into(),
        uploaded: uploaded.into(),
        ratio: ratio.into(),
        added_on: columns::format_timestamp(details.added_at).into(),
        completed_on: details
            .completed_at
            .map_or_else(String::new, columns::format_timestamp)
            .into(),
        pieces: pieces.into(),
        comment: details.info.comment.as_deref().unwrap_or_default().into(),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum FileSortColumn {
    #[default]
    Name,
    Size,
    Progress,
    Priority,
}

impl FileSortColumn {
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "name" => Some(Self::Name),
            "size" => Some(Self::Size),
            "progress" => Some(Self::Progress),
            "priority" => Some(Self::Priority),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileSort {
    pub column: FileSortColumn,
    pub direction: SortDirection,
}

impl Default for FileSort {
    fn default() -> Self {
        Self {
            column: FileSortColumn::Name,
            direction: SortDirection::Ascending,
        }
    }
}

impl FileSort {
    pub fn toggle(&mut self, column: FileSortColumn) {
        if self.column == column {
            self.direction = match self.direction {
                SortDirection::Ascending => SortDirection::Descending,
                SortDirection::Descending => SortDirection::Ascending,
            };
        } else {
            self.column = column;
            self.direction = SortDirection::Ascending;
        }
    }
}

pub(super) fn priority_label(priority: i32, wanted: bool) -> String {
    if !wanted {
        return "Skip".into();
    }
    match priority {
        0 => "Normal".into(),
        10 => "High".into(),
        -10 => "Low".into(),
        n if n > 0 => format!("+{n}"),
        n => n.to_string(),
    }
}

pub(super) fn sorted_files(files: &[TorrentFile], sort: FileSort) -> Vec<&TorrentFile> {
    let mut list: Vec<&TorrentFile> = files.iter().collect();
    list.sort_by(|a, b| {
        let ord = match sort.column {
            FileSortColumn::Name => a
                .path
                .to_string_lossy()
                .to_lowercase()
                .cmp(&b.path.to_string_lossy().to_lowercase()),
            FileSortColumn::Size => a.size.cmp(&b.size),
            FileSortColumn::Progress => {
                let pa = a
                    .done
                    .saturating_mul(10_000)
                    .checked_div(a.size)
                    .unwrap_or(10_000);
                let pb = b
                    .done
                    .saturating_mul(10_000)
                    .checked_div(b.size)
                    .unwrap_or(10_000);
                pa.cmp(&pb)
            }
            FileSortColumn::Priority => {
                let pa = if a.wanted { a.priority } else { i32::MIN };
                let pb = if b.wanted { b.priority } else { i32::MIN };
                pa.cmp(&pb)
            }
        };
        let ord = match sort.direction {
            SortDirection::Ascending => ord,
            SortDirection::Descending => ord.reverse(),
        };
        ord.then_with(|| a.index.cmp(&b.index))
    });
    list
}

pub(super) fn file_rows(
    files: &[TorrentFile],
    selected: &HashSet<usize>,
    sort: FileSort,
) -> Vec<FileRow> {
    sorted_files(files, sort)
        .into_iter()
        .filter_map(|file| {
            let pieces: Vec<i32> = file
                .piece_map
                .iter()
                .map(|state| match state {
                    PieceState::Missing => 0,
                    PieceState::Downloading => 1,
                    PieceState::Have => 2,
                })
                .collect();
            Some(FileRow {
                // A file beyond the Slint index range could not be toggled back.
                index: i32::try_from(file.index).ok()?,
                path: file.path.to_string_lossy().as_ref().into(),
                size: CellValue::Bytes(file.size).to_string().into(),
                progress: CellValue::progress(file.done, file.size).to_string().into(),
                wanted: file.wanted,
                download_first: file.download_first,
                priority: priority_label(file.priority, file.wanted).into(),
                selected: selected.contains(&file.index),
                pieces,
            })
        })
        .collect()
}

pub(super) fn peer_rows(peers: &[Peer]) -> Vec<PeerRow> {
    let mut peers: Vec<_> = peers.iter().collect();
    // Engines report peers in no stable order, so sort them to keep rows from jumping.
    peers.sort_by_key(|peer| peer.address);
    peers
        .into_iter()
        .map(|peer| PeerRow {
            address: peer.address.to_string().into(),
            client: peer.client.as_deref().unwrap_or_default().into(),
            transport: peer.transport.map_or("", transport_name).into(),
            downloaded: CellValue::Bytes(peer.downloaded).to_string().into(),
            uploaded: CellValue::Bytes(peer.uploaded).to_string().into(),
        })
        .collect()
}

/// The editable text of `trackers`: one URL per line.
pub(super) fn trackers_text(trackers: &[Tracker]) -> String {
    let mut text = String::new();
    for tracker in trackers {
        text.push_str(tracker.url.as_str());
        text.push('\n');
    }
    text
}

/// Rows for `trackers` as of `now`, which the next announce times count down from.
pub(super) fn tracker_rows(trackers: &[Tracker], now: SystemTime) -> Vec<TrackerRow> {
    fn count(count: Option<impl ToString>) -> SharedString {
        count.map_or_default(|count| count.to_string()).into()
    }
    trackers
        .iter()
        .map(|tracker| {
            let (status, message, seeders, leechers, peers) = match &tracker.state {
                TrackerState::NotContacted => (TrackerStatus::NotContacted, None, None, None, None),
                TrackerState::Stopped => (TrackerStatus::Stopped, None, None, None, None),
                TrackerState::Updating => (TrackerStatus::Updating, None, None, None, None),
                TrackerState::Working {
                    seeders,
                    leechers,
                    peers,
                    warning,
                } => (
                    TrackerStatus::Working,
                    warning.as_deref(),
                    *seeders,
                    *leechers,
                    Some(*peers),
                ),
                TrackerState::Rejected(reason) => (
                    TrackerStatus::Rejected,
                    Some(reason.as_str()),
                    None,
                    None,
                    None,
                ),
                TrackerState::Failed(error) => (
                    TrackerStatus::Failed,
                    Some(error.as_str()),
                    None,
                    None,
                    None,
                ),
            };
            let next_announce = tracker
                .next_announce
                .and_then(|due| due.duration_since(now).ok())
                .map_or_default(|wait| CellValue::Duration(wait).to_string());
            TrackerRow {
                url: tracker.url.as_str().into(),
                status,
                message: message.unwrap_or_default().into(),
                seeders: count(seeders),
                leechers: count(leechers),
                peers: count(peers),
                next_announce: next_announce.into(),
            }
        })
        .collect()
}

const fn transport_name(transport: Transport) -> &'static str {
    match transport {
        Transport::Tcp => "TCP",
        Transport::Utp => "uTP",
        Transport::Socks => "SOCKS",
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;

    fn overrides() -> TorrentOverrides {
        TorrentOverrides {
            speed: Speed {
                download_limit: NonZeroU32::new(64),
                upload_limit: None,
            },
            ratio: Goal::Value("1.5".parse().unwrap()),
            minutes: Goal::Disabled,
            dht: DhtMode::Disabled,
        }
    }

    #[test]
    fn a_draft_of_overrides_validates_back_to_them() {
        let overrides = overrides();

        assert_eq!(
            OptionsDraft::from(&overrides).validate().ok(),
            Some(overrides)
        );
    }

    #[test]
    fn the_default_draft_overrides_nothing() {
        assert_eq!(
            OptionsDraft::default().validate().ok(),
            Some(TorrentOverrides::default())
        );
    }

    #[test]
    fn a_goal_value_is_only_parsed_when_chosen() {
        let mut draft = OptionsDraft {
            ratio: "not a ratio".into(),
            ..OptionsDraft::default()
        };
        assert_eq!(
            draft.validate().ok().map(|overrides| overrides.ratio),
            Some(Goal::Global)
        );

        draft.ratio_goal = VALUE_GOAL;

        assert!(matches!(draft.validate(), Err(InputError::Ratio)));
    }

    #[test]
    fn peers_are_listed_by_address() {
        let peer = |address: &str| Peer {
            address: address.parse().unwrap(),
            client: None,
            transport: Some(Transport::Tcp),
            downloaded: 2048,
            uploaded: 0,
        };

        let rows = peer_rows(&[peer("10.0.0.2:1"), peer("10.0.0.1:2")]);

        let addresses: Vec<_> = rows.iter().map(|row| row.address.as_str()).collect();
        assert_eq!(addresses, ["10.0.0.1:2", "10.0.0.2:1"]);
        assert_eq!(rows[0].downloaded.as_str(), "2.0 KiB");
        assert_eq!(rows[0].transport.as_str(), "TCP");
    }

    #[test]
    fn a_working_tracker_shows_its_counts_and_when_it_announces_next() {
        let now = SystemTime::UNIX_EPOCH;
        let tracker = Tracker {
            url: "udp://tracker.example:6969".parse().unwrap(),
            state: TrackerState::Working {
                seeders: Some(3),
                leechers: None,
                peers: 2,
                warning: Some("slow down".into()),
            },
            next_announce: Some(now + std::time::Duration::from_secs(90)),
        };

        let rows = tracker_rows(&[tracker], now);

        assert_eq!(rows[0].status, TrackerStatus::Working);
        assert_eq!(rows[0].message.as_str(), "slow down");
        assert_eq!(rows[0].seeders.as_str(), "3");
        assert_eq!(rows[0].leechers.as_str(), "");
        assert_eq!(rows[0].peers.as_str(), "2");
        assert_eq!(rows[0].next_announce.as_str(), "1m 30s");
    }

    #[test]
    fn a_failed_tracker_shows_why_and_no_counts() {
        let tracker = Tracker {
            url: "http://tracker.example/announce".parse().unwrap(),
            state: TrackerState::Failed("connection refused".into()),
            next_announce: None,
        };

        let rows = tracker_rows(&[tracker], SystemTime::UNIX_EPOCH);

        assert_eq!(rows[0].status, TrackerStatus::Failed);
        assert_eq!(rows[0].message.as_str(), "connection refused");
        assert_eq!(rows[0].peers.as_str(), "");
        assert_eq!(rows[0].next_announce.as_str(), "");
    }

    #[test]
    fn a_stopped_tracker_shows_stopped_and_no_counts() {
        let tracker = Tracker {
            url: "http://tracker.example/announce".parse().unwrap(),
            state: TrackerState::Stopped,
            next_announce: None,
        };

        let rows = tracker_rows(&[tracker], SystemTime::UNIX_EPOCH);

        assert_eq!(rows[0].status, TrackerStatus::Stopped);
        assert_eq!(rows[0].message.as_str(), "");
        assert_eq!(rows[0].peers.as_str(), "");
        assert_eq!(rows[0].next_announce.as_str(), "");
    }
}
