//! Column definitions, cell values, and the first-run torrent table layout.

use std::{borrow::Cow, cmp::Ordering, fmt, time::Duration};

use torrentide_core::{
    ShareRatio, SortDirection, Table, TableSort, Torrent, TorrentState, TorrentStatus,
};

/// A stable key for identifying a column in saved layouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ColumnId(&'static str);

impl ColumnId {
    /// The torrent queue position column.
    pub const QUEUE_POSITION: Self = Self::new("queue_position");
    /// The torrent name column.
    pub const NAME: Self = Self::new("name");
    /// The torrent size column.
    pub const SIZE: Self = Self::new("size");
    /// The download progress column.
    pub const PROGRESS: Self = Self::new("progress");
    /// The download rate column.
    pub const DOWNLOAD_RATE: Self = Self::new("download_rate");
    /// The upload rate column.
    pub const UPLOAD_RATE: Self = Self::new("upload_rate");
    /// The lifetime upload ratio column.
    pub const RATIO: Self = Self::new("ratio");
    /// The accumulated seeding time column.
    pub const SEEDING_TIME: Self = Self::new("seeding_time");
    /// The torrent activity column.
    pub const STATE: Self = Self::new("state");
    /// The estimated time remaining column.
    pub const ETA: Self = Self::new("eta");
    /// The connected seeders column.
    pub const SEEDS: Self = Self::new("seeds");
    /// The connected peers column.
    pub const PEERS: Self = Self::new("peers");
    /// The timestamp when the torrent was added.
    pub const ADDED_ON: Self = Self::new("added_on");
    /// Primary tracker host name (matching `BiglyBT`'s `Tracker Name` column).
    pub const TRACKER_NAME: Self = Self::new("tracker_name");
    /// Primary tracker status label.
    pub const TRACKER_STATUS: Self = Self::new("tracker_status");
    /// Bytes downloaded and verified.
    pub const DOWNLOADED: Self = Self::new("downloaded");
    /// Lifetime bytes uploaded.
    pub const UPLOADED: Self = Self::new("uploaded");
    /// Remaining wanted bytes to download.
    pub const REMAINING: Self = Self::new("remaining");
    /// Timestamp when the torrent completed.
    pub const COMPLETED_ON: Self = Self::new("completed_on");
    /// Output folder path on disk.
    pub const SAVE_PATH: Self = Self::new("save_path");
    /// 40-character hexadecimal v1 info hash.
    pub const INFO_HASH: Self = Self::new("info_hash");
    /// Whether the torrent has the private flag set.
    pub const PRIVATE: Self = Self::new("private");
    /// Bytes downloaded during the current engine session.
    pub const SESSION_DOWNLOADED: Self = Self::new("session_downloaded");
    /// Bytes uploaded during the current engine session.
    pub const SESSION_UPLOADED: Self = Self::new("session_uploaded");
    /// Tracker-reported swarm seeder count.
    pub const SWARM_SEEDS: Self = Self::new("swarm_seeds");
    /// Tracker-reported swarm peer (leecher) count.
    pub const SWARM_PEERS: Self = Self::new("swarm_peers");

    /// Creates a key from a stable string.
    #[must_use]
    pub const fn new(key: &'static str) -> Self {
        Self(key)
    }

    /// Returns the key used in saved layouts.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

/// The edge against which a cell's contents are aligned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    /// The leading edge.
    Start,
    /// The trailing edge.
    End,
}

/// How a cell's contents are drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellKind {
    /// A text label.
    Text,
    /// A progress bar.
    Progress,
}

/// Describes a torrent table column and how it gets its values.
#[derive(Clone, Copy, Debug)]
pub struct Column {
    /// The column's persistence key.
    pub id: ColumnId,
    /// The alignment of the cell contents.
    pub align: Align,
    /// The cell presentation.
    pub kind: CellKind,
    /// The initial width in logical pixels.
    pub default_width: u16,
    /// The minimum width in logical pixels.
    pub min_width: u16,
    /// Whether the column is initially shown.
    pub default_visible: bool,
    /// Extracts the sortable cell value from a torrent.
    pub value: fn(&Torrent) -> CellValue,
}

/// The displayed torrent activity, in ascending sort order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Activity {
    /// Downloading magnet metadata.
    FetchingMetadata,
    /// Verifying local data.
    Checking,
    /// Moving downloaded files to another folder.
    Moving,
    /// Downloading an incomplete torrent or one with unknown size.
    Downloading,
    /// Sharing a complete torrent.
    Seeding,
    /// Started and waiting for a queue slot.
    Queued,
    /// Stopped by a pause.
    Paused,
    /// Stopped by an error.
    Failed,
}

impl Activity {
    /// Returns the activity's display label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            // Match the familiar wording from qBittorrent's src/gui/transferlistmodel.cpp:98.
            Self::FetchingMetadata => "Downloading metadata",
            Self::Checking => "Checking",
            Self::Moving => "Moving",
            Self::Downloading => "Downloading",
            Self::Seeding => "Seeding",
            Self::Queued => "Queued",
            Self::Paused => "Paused",
            Self::Failed => "Failed",
        }
    }
}

impl From<&TorrentStatus> for Activity {
    fn from(status: &TorrentStatus) -> Self {
        match status.state {
            TorrentState::FetchingMetadata => Self::FetchingMetadata,
            TorrentState::Checking => Self::Checking,
            TorrentState::Moving => Self::Moving,
            TorrentState::Paused => Self::Paused,
            TorrentState::Queued => Self::Queued,
            TorrentState::Failed(_) => Self::Failed,
            TorrentState::Running if status.is_complete() => Self::Seeding,
            TorrentState::Running => Self::Downloading,
        }
    }
}

/// Estimated time remaining for an incomplete download, in ascending sort order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Eta {
    /// Finite estimate based on the current download rate.
    Finite(Duration),
    /// Running and incomplete, but the current download rate is zero.
    Infinite,
    /// Not applicable (complete or not running).
    None,
}

impl Eta {
    /// Computes the remaining time from `status`.
    #[must_use]
    pub fn from_status(status: &TorrentStatus) -> Self {
        if !matches!(status.state, TorrentState::Running)
            || status.size == 0
            || status.done >= status.size
        {
            return Self::None;
        }
        if status.download_rate == 0 {
            return Self::Infinite;
        }
        let remaining = status.size - status.done;
        let seconds = remaining.div_ceil(status.download_rate);
        Self::Finite(Duration::from_secs(seconds))
    }
}

/// A cell's value before formatting.
#[derive(Clone, Debug)]
pub enum CellValue {
    /// Text shown as stored and sorted case-insensitively.
    Text(String),
    /// A one-based queue position.
    Position(u64),
    /// A byte count.
    Bytes(u64),
    /// A rate in bytes per second; zero is displayed as blank.
    Rate(u64),
    /// An upload ratio, absent when the size is unknown or zero.
    Ratio(Option<ShareRatio>),
    /// Time spent running as a seed.
    Duration(Duration),
    /// Estimated time remaining for a download.
    Eta(Eta),
    /// A non-negative integer count (seeds, peers).
    Count(u32),
    /// An optional non-negative integer count (e.g. tracker-reported swarm counts).
    OptionalCount(Option<u32>),
    /// A Unix timestamp in seconds, displayed in UTC.
    Timestamp(i64),
    /// A completed fraction, clamped to 0–1 for display.
    Progress(f64),
    /// The torrent's current activity.
    State(Activity),
}

impl CellValue {
    /// The progress of `done` out of `size` bytes, where nothing is done of an unknown size.
    #[must_use]
    pub fn progress(done: u64, size: u64) -> Self {
        Self::Progress(if size == 0 { 0.0 } else { quotient(done, size) })
    }

    /// Compares cell values, using declaration order for different variants.
    #[must_use]
    pub fn compare(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => a
                .chars()
                .flat_map(char::to_lowercase)
                .cmp(b.chars().flat_map(char::to_lowercase))
                .then_with(|| a.cmp(b)),
            (Self::Bytes(a), Self::Bytes(b))
            | (Self::Rate(a), Self::Rate(b))
            | (Self::Position(a), Self::Position(b)) => a.cmp(b),
            (Self::Progress(a), Self::Progress(b)) => a.total_cmp(b),
            (Self::Ratio(a), Self::Ratio(b)) => a.cmp(b),
            (Self::Duration(a), Self::Duration(b)) => a.cmp(b),
            (Self::Eta(a), Self::Eta(b)) => a.cmp(b),
            (Self::Count(a), Self::Count(b)) => a.cmp(b),
            (Self::OptionalCount(a), Self::OptionalCount(b)) => a.cmp(b),
            (Self::Timestamp(a), Self::Timestamp(b)) => a.cmp(b),
            (Self::State(a), Self::State(b)) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }

    const fn rank(&self) -> u8 {
        match self {
            Self::Text(_) => 0,
            Self::Bytes(_) => 1,
            Self::Rate(_) => 2,
            Self::Ratio(_) => 3,
            Self::Progress(_) => 4,
            Self::State(_) => 5,
            Self::Position(_) => 6,
            Self::Duration(_) => 7,
            Self::Eta(_) => 8,
            Self::Count(_) => 9,
            Self::OptionalCount(_) => 10,
            Self::Timestamp(_) => 11,
        }
    }
}

impl fmt::Display for CellValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => f.write_str(text),
            Self::Position(position) => write!(f, "{position}"),
            Self::Bytes(bytes) => write_bytes(f, *bytes),
            Self::Rate(0) | Self::Eta(Eta::None) => Ok(()),
            Self::Rate(bytes) => Rate(*bytes).fmt(f),
            Self::Ratio(Some(ratio)) => write!(f, "{:.2}", ratio.as_f64()),
            Self::Ratio(None) | Self::OptionalCount(None) => f.write_str("—"),
            Self::Duration(elapsed) => write_duration(f, *elapsed),
            Self::Eta(Eta::Finite(remaining)) => write_duration(f, *remaining),
            Self::Eta(Eta::Infinite) => f.write_str("∞"),
            Self::Count(count) | Self::OptionalCount(Some(count)) => write!(f, "{count}"),
            Self::Timestamp(unix) => write_timestamp(f, *unix),
            Self::Progress(fraction) => {
                let fraction = fraction.clamp(0.0, 1.0);
                let mut permille = (fraction * 1000.0).trunc();
                if fraction < 1.0 {
                    // Only a complete torrent may read 100.0%, even when the product rounds up.
                    permille = permille.min(999.0);
                }
                write!(f, "{:.1}%", permille / 10.0)
            }
            Self::State(activity) => f.write_str(activity.label()),
        }
    }
}

fn write_duration(f: &mut fmt::Formatter<'_>, elapsed: Duration) -> fmt::Result {
    let seconds = elapsed.as_secs();
    let (minutes, seconds) = (seconds / 60, seconds % 60);
    let (hours, minutes) = (minutes / 60, minutes % 60);
    let (days, hours) = (hours / 24, hours % 24);
    if days > 0 {
        write!(f, "{days}d {hours}h")
    } else if hours > 0 {
        write!(f, "{hours}h {minutes}m")
    } else if minutes > 0 {
        write!(f, "{minutes}m {seconds}s")
    } else {
        write!(f, "{seconds}s")
    }
}

/// Formats a Unix timestamp in seconds as `YYYY-MM-DD HH:MM UTC` without external date crates.
pub(crate) fn format_timestamp(unix: i64) -> String {
    if unix <= 0 {
        return String::new();
    }
    let days = unix.div_euclid(86_400);
    let time = unix.rem_euclid(86_400);
    let hour = time / 3_600;
    let minute = (time % 3_600) / 60;
    // Howard Hinnant's civil-from-days algorithm (public domain).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

fn write_timestamp(f: &mut fmt::Formatter<'_>, unix: i64) -> fmt::Result {
    f.write_str(&format_timestamp(unix))
}

pub(crate) struct Rate(pub(crate) u64);

impl fmt::Display for Rate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_bytes(f, self.0)?;
        f.write_str("/s")
    }
}

fn write_bytes(f: &mut fmt::Formatter<'_>, bytes: u64) -> fmt::Result {
    const SCALES: [(u64, &str); 4] = [
        (1 << 40, "TiB"),
        (1 << 30, "GiB"),
        (1 << 20, "MiB"),
        (1 << 10, "KiB"),
    ];
    if let Some((scale, unit)) = SCALES.into_iter().find(|&(scale, _)| bytes >= scale) {
        write!(f, "{:.1} {unit}", quotient(bytes, scale))
    } else {
        write!(f, "{bytes} B")
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "GUI fractions and formatted byte counts do not require exact 64-bit precision"
)]
fn quotient(numerator: u64, denominator: u64) -> f64 {
    numerator as f64 / denominator as f64
}

pub(crate) fn torrent_label(torrent: &Torrent) -> Cow<'_, str> {
    let status = &torrent.status;
    status
        .name
        .as_deref()
        .map_or_else(|| Cow::Owned(status.id.to_string()), Cow::Borrowed)
}

const BUILTIN: &[Column] = &[
    Column {
        id: ColumnId::QUEUE_POSITION,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 48,
        min_width: 32,
        default_visible: true,
        value: |torrent| CellValue::Position(u64::from(torrent.queue_position) + 1),
    },
    Column {
        id: ColumnId::NAME,
        align: Align::Start,
        kind: CellKind::Text,
        default_width: 300,
        min_width: 80,
        default_visible: true,
        value: |torrent| CellValue::Text(torrent_label(torrent).into_owned()),
    },
    Column {
        id: ColumnId::SIZE,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 90,
        min_width: 50,
        default_visible: true,
        value: |torrent| CellValue::Bytes(torrent.status.size),
    },
    Column {
        id: ColumnId::PROGRESS,
        align: Align::Start,
        kind: CellKind::Progress,
        default_width: 160,
        min_width: 60,
        default_visible: true,
        value: |torrent| {
            if torrent.status.is_complete() {
                CellValue::Progress(1.0)
            } else {
                let TorrentStatus { size, done, .. } = torrent.status;
                CellValue::progress(done, size)
            }
        },
    },
    Column {
        id: ColumnId::DOWNLOAD_RATE,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 90,
        min_width: 50,
        default_visible: true,
        value: |torrent| CellValue::Rate(torrent.status.download_rate),
    },
    Column {
        id: ColumnId::UPLOAD_RATE,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 90,
        min_width: 50,
        default_visible: true,
        value: |torrent| CellValue::Rate(torrent.status.upload_rate),
    },
    Column {
        id: ColumnId::RATIO,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 70,
        min_width: 40,
        default_visible: false,
        value: |torrent| CellValue::Ratio(torrent.ratio),
    },
    Column {
        id: ColumnId::SEEDING_TIME,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 105,
        min_width: 65,
        default_visible: false,
        value: |torrent| CellValue::Duration(torrent.seeding_time),
    },
    Column {
        id: ColumnId::STATE,
        align: Align::Start,
        kind: CellKind::Text,
        default_width: 100,
        min_width: 60,
        default_visible: true,
        value: |torrent| CellValue::State(Activity::from(&torrent.status)),
    },
    Column {
        id: ColumnId::ETA,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 75,
        min_width: 45,
        default_visible: false,
        value: |torrent| CellValue::Eta(Eta::from_status(&torrent.status)),
    },
    Column {
        id: ColumnId::SEEDS,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 60,
        min_width: 40,
        default_visible: false,
        value: |torrent| CellValue::Count(torrent.status.connected_seeds),
    },
    Column {
        id: ColumnId::PEERS,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 60,
        min_width: 40,
        default_visible: false,
        value: |torrent| CellValue::Count(torrent.status.connected_peers),
    },
    Column {
        id: ColumnId::ADDED_ON,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 140,
        min_width: 90,
        default_visible: false,
        value: |torrent| CellValue::Timestamp(torrent.added_at),
    },
    Column {
        id: ColumnId::TRACKER_NAME,
        align: Align::Start,
        kind: CellKind::Text,
        default_width: 130,
        min_width: 70,
        default_visible: false,
        value: |torrent| {
            CellValue::Text(
                torrent
                    .status
                    .tracker
                    .as_ref()
                    .map_or_default(|t| t.name.clone()),
            )
        },
    },
    Column {
        id: ColumnId::TRACKER_STATUS,
        align: Align::Start,
        kind: CellKind::Text,
        default_width: 120,
        min_width: 70,
        default_visible: false,
        value: |torrent| {
            CellValue::Text(
                torrent
                    .status
                    .tracker
                    .as_ref()
                    .map_or_default(|t| t.status.clone()),
            )
        },
    },
    Column {
        id: ColumnId::DOWNLOADED,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 95,
        min_width: 55,
        default_visible: false,
        value: |torrent| CellValue::Bytes(torrent.status.done),
    },
    Column {
        id: ColumnId::UPLOADED,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 95,
        min_width: 55,
        default_visible: false,
        value: |torrent| CellValue::Bytes(torrent.uploaded),
    },
    Column {
        id: ColumnId::REMAINING,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 95,
        min_width: 55,
        default_visible: false,
        value: |torrent| CellValue::Bytes(torrent.status.size.saturating_sub(torrent.status.done)),
    },
    Column {
        id: ColumnId::COMPLETED_ON,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 140,
        min_width: 90,
        default_visible: false,
        value: |torrent| CellValue::Timestamp(torrent.completed_at.unwrap_or(0)),
    },
    Column {
        id: ColumnId::SAVE_PATH,
        align: Align::Start,
        kind: CellKind::Text,
        default_width: 200,
        min_width: 90,
        default_visible: false,
        value: |torrent| {
            CellValue::Text(
                torrent
                    .status
                    .save_path
                    .as_ref()
                    .map_or_default(|p| p.to_string_lossy().into_owned()),
            )
        },
    },
    Column {
        id: ColumnId::INFO_HASH,
        align: Align::Start,
        kind: CellKind::Text,
        default_width: 180,
        min_width: 90,
        default_visible: false,
        value: |torrent| CellValue::Text(torrent.status.id.to_string()),
    },
    Column {
        id: ColumnId::PRIVATE,
        align: Align::Start,
        kind: CellKind::Text,
        default_width: 65,
        min_width: 45,
        default_visible: false,
        value: |torrent| {
            CellValue::Text(if torrent.status.private { "Yes" } else { "No" }.to_owned())
        },
    },
    Column {
        id: ColumnId::SESSION_DOWNLOADED,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 95,
        min_width: 55,
        default_visible: false,
        value: |torrent| CellValue::Bytes(torrent.status.session_downloaded),
    },
    Column {
        id: ColumnId::SESSION_UPLOADED,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 95,
        min_width: 55,
        default_visible: false,
        value: |torrent| CellValue::Bytes(torrent.status.session_uploaded),
    },
    Column {
        id: ColumnId::SWARM_SEEDS,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 85,
        min_width: 45,
        default_visible: false,
        value: |torrent| {
            CellValue::OptionalCount(torrent.status.tracker.as_ref().and_then(|t| t.seeds))
        },
    },
    Column {
        id: ColumnId::SWARM_PEERS,
        align: Align::End,
        kind: CellKind::Text,
        default_width: 85,
        min_width: 45,
        default_visible: false,
        value: |torrent| {
            CellValue::OptionalCount(torrent.status.tracker.as_ref().and_then(|t| t.peers))
        },
    },
];

/// Returns the built-in torrent columns in their initial display order.
#[must_use]
pub fn builtin() -> Vec<Column> {
    BUILTIN.to_vec()
}

/// The active sort column and direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sort {
    /// The column whose values determine row order.
    pub column: ColumnId,
    /// The order in which the values are compared.
    pub direction: SortDirection,
}

impl From<Sort> for TableSort {
    fn from(sort: Sort) -> Self {
        Self {
            column: sort.column.as_str().to_owned(),
            direction: sort.direction,
        }
    }
}

/// The width and visibility of a column in the table.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColumnLayout {
    /// The column this entry applies to.
    pub id: ColumnId,
    /// The width in logical pixels.
    pub width: f32,
    /// Whether the column is shown.
    pub visible: bool,
}

impl From<ColumnLayout> for torrentide_core::ColumnLayout {
    fn from(entry: ColumnLayout) -> Self {
        Self {
            id: entry.id.as_str().to_owned(),
            width: entry.width,
            visible: entry.visible,
        }
    }
}

impl Column {
    pub(crate) fn clamp_width(self, width: f32) -> f32 {
        if width.is_finite() {
            width.max(f32::from(self.min_width))
        } else {
            f32::from(self.default_width.max(self.min_width))
        }
    }
}

/// The table's column order, widths, visibility, and sort.
#[derive(Clone, Debug, PartialEq)]
pub struct TableLayout {
    /// Layout entries in display order, including hidden columns.
    pub columns: Vec<ColumnLayout>,
    /// The active row sort.
    pub sort: Sort,
}

impl TableLayout {
    /// Builds the first-run layout from registry defaults, sorted by Name ascending.
    #[must_use]
    pub fn new(columns: &[Column]) -> Self {
        Self {
            columns: columns.iter().map(default_layout).collect(),
            sort: Sort {
                column: ColumnId::NAME,
                direction: SortDirection::Ascending,
            },
        }
    }

    /// Reconciles saved settings with the registry, retaining the sort even if its column is hidden.
    #[must_use]
    pub fn with_saved(columns: &[Column], saved: &Table) -> Self {
        let defaults = Self::new(columns);
        let mut entries = Vec::with_capacity(columns.len());
        for entry in &saved.columns {
            if let Some(column) = columns.iter().find(|column| column.id.as_str() == entry.id)
                && !entries
                    .iter()
                    .any(|known: &ColumnLayout| known.id == column.id)
            {
                entries.push(ColumnLayout {
                    id: column.id,
                    width: column.clamp_width(entry.width),
                    visible: entry.visible || column.id == ColumnId::NAME,
                });
            }
        }
        for entry in defaults.columns {
            if !entries.iter().any(|known| known.id == entry.id) {
                entries.push(entry);
            }
        }
        let sort = saved.sort.as_ref().and_then(|saved| {
            entries
                .iter()
                .find(|entry| entry.id.as_str() == saved.column)
                .map(|entry| Sort {
                    column: entry.id,
                    direction: saved.direction,
                })
        });
        Self {
            columns: entries,
            sort: sort.unwrap_or(defaults.sort),
        }
    }
}

fn default_layout(column: &Column) -> ColumnLayout {
    ColumnLayout {
        id: column.id,
        width: f32::from(column.default_width.max(column.min_width)),
        visible: column.default_visible || column.id == ColumnId::NAME,
    }
}
