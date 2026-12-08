//! Integration tests for torrent table values, sorting, and saved column layouts.

use std::{cmp::Ordering, path::PathBuf, time::Duration};

use torrentide_core::{
    ColumnLayout, ShareRatio, SortDirection, Table, TableSort, Torrent, TorrentId, TorrentState,
    TorrentStatus, TrackerSummary,
};
use torrentide_gui::columns::{
    self, Activity, Align, CellKind, CellValue, ColumnId, Eta, Sort, TableLayout,
};

fn torrent() -> Torrent {
    Torrent {
        status: TorrentStatus {
            id: TorrentId::from_info_hash([0xab; 20]),
            name: Some("Example".into()),
            state: TorrentState::Running,
            size: 2048,
            done: 1024,
            download_rate: 4096,
            upload_rate: 256,
            session_uploaded: 1024,
            session_downloaded: 0,
            connected_seeds: 2,
            connected_peers: 5,
            finished: false,
            tracker: None,
            save_path: None,
            private: false,
        },
        uploaded: 2560,
        ratio: ShareRatio::new(2560, 2048),
        seeding_time: Duration::from_secs(90),
        queue_position: 0,
        added_at: 1_700_000_000,
        completed_at: None,
    }
}

fn cell(id: ColumnId, torrent: &Torrent) -> CellValue {
    let column = columns::builtin()
        .into_iter()
        .find(|column| column.id == id)
        .expect("built-in column exists");
    (column.value)(torrent)
}

#[test]
fn builtin_columns_have_distinct_keys_and_match_header_order() {
    use Align::{End, Start};
    use CellKind::{Progress, Text};

    let metadata: Vec<_> = columns::builtin()
        .iter()
        .map(|column| {
            (
                column.id.as_str(),
                column.align,
                column.kind,
                column.min_width,
            )
        })
        .collect();
    assert_eq!(
        metadata,
        [
            ("queue_position", End, Text, 32),
            ("name", Start, Text, 80),
            ("size", End, Text, 50),
            ("progress", Start, Progress, 60),
            ("download_rate", End, Text, 50),
            ("upload_rate", End, Text, 50),
            ("ratio", End, Text, 40),
            ("seeding_time", End, Text, 65),
            ("state", Start, Text, 60),
            ("eta", End, Text, 45),
            ("seeds", End, Text, 40),
            ("peers", End, Text, 40),
            ("added_on", End, Text, 90),
            ("tracker_name", Start, Text, 70),
            ("tracker_status", Start, Text, 70),
            ("downloaded", End, Text, 55),
            ("uploaded", End, Text, 55),
            ("remaining", End, Text, 55),
            ("completed_on", End, Text, 90),
            ("save_path", Start, Text, 90),
            ("info_hash", Start, Text, 90),
            ("private", Start, Text, 45),
            ("session_downloaded", End, Text, 55),
            ("session_uploaded", End, Text, 55),
            ("swarm_seeds", End, Text, 45),
            ("swarm_peers", End, Text, 45),
        ]
    );
}

#[test]
fn builtin_values_are_typed_and_ratio_uses_lifetime_uploads() {
    let mut torrent = torrent();
    torrent.status.tracker = Some(TrackerSummary {
        name: "tracker.example.org".into(),
        status: "Working".into(),
        seeds: Some(12),
        peers: Some(34),
    });
    torrent.status.save_path = Some(PathBuf::from("/downloads/example"));
    torrent.status.private = true;
    torrent.completed_at = Some(1_700_003_600);
    let expected = [
        CellValue::Position(1),
        CellValue::Text("Example".into()),
        CellValue::Bytes(2048),
        CellValue::Progress(0.5),
        CellValue::Rate(4096),
        CellValue::Rate(256),
        CellValue::Ratio(ShareRatio::new(5, 4)),
        CellValue::Duration(Duration::from_secs(90)),
        CellValue::State(Activity::Downloading),
        CellValue::Eta(Eta::Finite(Duration::from_secs(1))),
        CellValue::Count(2),
        CellValue::Count(5),
        CellValue::Timestamp(1_700_000_000),
        CellValue::Text("tracker.example.org".into()),
        CellValue::Text("Working".into()),
        CellValue::Bytes(1024),
        CellValue::Bytes(2560),
        CellValue::Bytes(1024),
        CellValue::Timestamp(1_700_003_600),
        CellValue::Text("/downloads/example".into()),
        CellValue::Text("ab".repeat(20)),
        CellValue::Text("Yes".into()),
        CellValue::Bytes(0),
        CellValue::Bytes(1024),
        CellValue::OptionalCount(Some(12)),
        CellValue::OptionalCount(Some(34)),
    ];
    let columns = columns::builtin();
    assert_eq!(columns.len(), expected.len());
    for (column, expected) in columns.iter().zip(expected) {
        assert_eq!(
            (column.value)(&torrent).compare(&expected),
            Ordering::Equal,
            "unexpected value in {}",
            column.id.as_str()
        );
    }
}

#[test]
fn missing_metadata_uses_hash_and_has_no_ratio_or_progress() {
    let mut torrent = torrent();
    torrent.status.name = None;
    torrent.status.size = 0;
    torrent.ratio = None;
    let expected = [
        (ColumnId::NAME, CellValue::Text("ab".repeat(20))),
        (ColumnId::RATIO, CellValue::Ratio(None)),
        (ColumnId::PROGRESS, CellValue::Progress(0.0)),
    ];
    for (id, value) in expected {
        assert_eq!(
            cell(id, &torrent).compare(&value),
            Ordering::Equal,
            "{id:?}"
        );
    }
}

#[test]
fn activity_reflects_engine_state_and_completion() {
    let cases = [
        (
            TorrentState::FetchingMetadata,
            0,
            0,
            false,
            Activity::FetchingMetadata,
            "Downloading metadata",
        ),
        (
            TorrentState::Checking,
            2,
            1,
            false,
            Activity::Checking,
            "Checking",
        ),
        (TorrentState::Paused, 2, 2, true, Activity::Paused, "Paused"),
        (
            TorrentState::Queued,
            2,
            1,
            false,
            Activity::Queued,
            "Queued",
        ),
        (
            TorrentState::Failed("disk full".into()),
            2,
            1,
            false,
            Activity::Failed,
            "Failed",
        ),
        (
            TorrentState::Running,
            2,
            1,
            false,
            Activity::Downloading,
            "Downloading",
        ),
        (
            TorrentState::Running,
            2,
            2,
            true,
            Activity::Seeding,
            "Seeding",
        ),
        (
            TorrentState::Running,
            2,
            3,
            true,
            Activity::Seeding,
            "Seeding",
        ),
        (
            TorrentState::Running,
            0,
            0,
            false,
            Activity::Downloading,
            "Downloading",
        ),
        (
            TorrentState::Running,
            0,
            0,
            true,
            Activity::Seeding,
            "Seeding",
        ),
    ];
    let mut torrent = torrent();
    for (state, size, done, finished, activity, label) in cases {
        torrent.status.state = state;
        torrent.status.size = size;
        torrent.status.done = done;
        torrent.status.finished = finished;
        let value = cell(ColumnId::STATE, &torrent);
        assert_eq!(value.compare(&CellValue::State(activity)), Ordering::Equal);
        assert_eq!(value.to_string(), label);
    }

    // All files skipped (`finished = true`, `size = 0`) displays 100.0% progress and Seeding.
    torrent.status.state = TorrentState::Running;
    torrent.status.size = 0;
    torrent.status.done = 0;
    torrent.status.finished = true;
    assert_eq!(cell(ColumnId::PROGRESS, &torrent).to_string(), "100.0%");
}

#[test]
fn formats_cell_values_for_display() {
    let cases = [
        (CellValue::Bytes(0), "0 B"),
        (CellValue::Bytes(999), "999 B"),
        (CellValue::Bytes(1023), "1023 B"),
        (CellValue::Bytes(1024), "1.0 KiB"),
        (CellValue::Bytes(1 << 20), "1.0 MiB"),
        (CellValue::Bytes(3 << 19), "1.5 MiB"),
        (CellValue::Bytes(2 << 30), "2.0 GiB"),
        (CellValue::Bytes(1 << 40), "1.0 TiB"),
        (CellValue::Bytes(1 << 50), "1024.0 TiB"),
        (CellValue::Rate(0), ""),
        (CellValue::Rate(3 << 19), "1.5 MiB/s"),
        (CellValue::Ratio(ShareRatio::new(0, 1)), "0.00"),
        (CellValue::Ratio(ShareRatio::new(5, 4)), "1.25"),
        (CellValue::Ratio(None), "—"),
        (CellValue::Duration(Duration::ZERO), "0s"),
        (CellValue::Duration(Duration::from_secs(90)), "1m 30s"),
        (CellValue::Duration(Duration::from_mins(65)), "1h 5m"),
        (CellValue::Duration(Duration::from_hours(25)), "1d 1h"),
        (CellValue::Progress(-0.2), "0.0%"),
        (CellValue::Progress(0.5), "50.0%"),
        (CellValue::Progress(0.99999), "99.9%"),
        (CellValue::Progress(1.0), "100.0%"),
        (CellValue::Progress(1.2), "100.0%"),
        (CellValue::Text("Some text".into()), "Some text"),
    ];
    for (value, label) in cases {
        assert_eq!(value.to_string(), label, "{value:?}");
    }
}

#[test]
fn sorts_text_case_insensitively_with_case_sensitive_ties() {
    let mut values: Vec<_> = ["gamma", "a", "Beta", "alpha", "A"]
        .map(|text| CellValue::Text(text.into()))
        .into();
    values.sort_by(CellValue::compare);
    assert_eq!(
        values.iter().map(ToString::to_string).collect::<Vec<_>>(),
        ["A", "a", "alpha", "Beta", "gamma"]
    );
    assert_eq!(values[0].compare(&values[1]), Ordering::Less);
}

#[test]
fn orders_numbers_activities_and_mixed_variants() {
    let ascending = [
        CellValue::Text("last".into()),
        CellValue::Bytes(999),
        CellValue::Bytes(1024),
        CellValue::Rate(999),
        CellValue::Rate(1024),
        CellValue::Ratio(None),
        CellValue::Ratio(ShareRatio::new(0, 1)),
        CellValue::Ratio(ShareRatio::new(1, 1000)),
        CellValue::Progress(0.9),
        CellValue::Progress(1.0),
        CellValue::State(Activity::FetchingMetadata),
        CellValue::State(Activity::Checking),
        CellValue::State(Activity::Downloading),
        CellValue::State(Activity::Seeding),
        CellValue::State(Activity::Paused),
        CellValue::State(Activity::Failed),
        CellValue::Duration(Duration::from_secs(59)),
        CellValue::Duration(Duration::from_secs(60)),
    ];
    for pair in ascending.windows(2) {
        assert_eq!(pair[0].compare(&pair[1]), Ordering::Less, "{pair:?}");
        assert_eq!(pair[1].compare(&pair[0]), Ordering::Greater, "{pair:?}");
    }
}

#[test]
fn first_run_shows_builtin_columns_at_their_default_widths() {
    let layout = TableLayout::new(&columns::builtin());
    let entries: Vec<_> = layout
        .columns
        .iter()
        .map(|column| (column.id, column.width, column.visible))
        .collect();
    assert_eq!(
        entries,
        [
            (ColumnId::QUEUE_POSITION, 48.0, true),
            (ColumnId::NAME, 300.0, true),
            (ColumnId::SIZE, 90.0, true),
            (ColumnId::PROGRESS, 160.0, true),
            (ColumnId::DOWNLOAD_RATE, 90.0, true),
            (ColumnId::UPLOAD_RATE, 90.0, true),
            (ColumnId::RATIO, 70.0, false),
            (ColumnId::SEEDING_TIME, 105.0, false),
            (ColumnId::STATE, 100.0, true),
            (ColumnId::ETA, 75.0, false),
            (ColumnId::SEEDS, 60.0, false),
            (ColumnId::PEERS, 60.0, false),
            (ColumnId::ADDED_ON, 140.0, false),
            (ColumnId::TRACKER_NAME, 130.0, false),
            (ColumnId::TRACKER_STATUS, 120.0, false),
            (ColumnId::DOWNLOADED, 95.0, false),
            (ColumnId::UPLOADED, 95.0, false),
            (ColumnId::REMAINING, 95.0, false),
            (ColumnId::COMPLETED_ON, 140.0, false),
            (ColumnId::SAVE_PATH, 200.0, false),
            (ColumnId::INFO_HASH, 180.0, false),
            (ColumnId::PRIVATE, 65.0, false),
            (ColumnId::SESSION_DOWNLOADED, 95.0, false),
            (ColumnId::SESSION_UPLOADED, 95.0, false),
            (ColumnId::SWARM_SEEDS, 85.0, false),
            (ColumnId::SWARM_PEERS, 85.0, false),
        ]
    );
    assert_eq!(
        layout.sort,
        Sort {
            column: ColumnId::NAME,
            direction: SortDirection::Ascending,
        }
    );
}

#[test]
fn saved_sort_requires_a_registered_column_but_keeps_hidden_sort() {
    let mut columns = columns::builtin();
    let mut saved = Table {
        sort: Some(TableSort {
            column: "size".into(),
            direction: SortDirection::Descending,
        }),
        ..Table::default()
    };
    assert_eq!(
        TableLayout::with_saved(&columns, &saved).sort,
        Sort {
            column: ColumnId::SIZE,
            direction: SortDirection::Descending,
        }
    );

    columns
        .iter_mut()
        .find(|column| column.id == ColumnId::SIZE)
        .expect("size column exists")
        .default_visible = false;
    let default = TableLayout::new(&columns).sort;
    assert_eq!(
        TableLayout::with_saved(&columns, &saved).sort.column,
        ColumnId::SIZE
    );

    saved.sort.as_mut().unwrap().column = "unknown".into();
    assert_eq!(TableLayout::with_saved(&columns, &saved).sort, default);
}

#[test]
fn saved_columns_drop_unknowns_append_defaults_clamp_width_and_show_name() {
    let columns = columns::builtin();
    let saved = Table {
        columns: vec![
            ColumnLayout {
                id: "size".into(),
                width: 105.5,
                visible: false,
            },
            ColumnLayout {
                id: "retired".into(),
                width: 90.0,
                visible: true,
            },
            ColumnLayout {
                id: "name".into(),
                width: -1.0,
                visible: false,
            },
            ColumnLayout {
                id: "size".into(),
                width: 500.0,
                visible: true,
            },
        ],
        ..Table::default()
    };
    let layout = TableLayout::with_saved(&columns, &saved);
    assert_eq!(layout.columns.len(), columns.len());
    assert_eq!(layout.columns[0].id, ColumnId::SIZE);
    assert_eq!(layout.columns[0].width.to_bits(), 105.5_f32.to_bits());
    assert!(!layout.columns[0].visible);
    assert_eq!(layout.columns[1].id, ColumnId::NAME);
    assert_eq!(
        layout.columns[1].width.to_bits(),
        f32::from(columns[1].min_width).to_bits()
    );
    assert!(layout.columns[1].visible);
    let mut defaults = TableLayout::new(&columns).columns;
    defaults.retain(|entry| !matches!(entry.id, ColumnId::NAME | ColumnId::SIZE));
    assert_eq!(layout.columns[2..], defaults);
}
