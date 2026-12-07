//! File relocation, subfolder resolution, and piece-map sampling for `RqbitEngine`.

use std::{
    fs, io,
    ops::Range,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use librqbit::{
    AddTorrent, AddTorrentOptions, ManagedTorrent, PieceState as RqbitPieceState, Session,
};
use torrentide_core::{BoxError, EngineError, PieceState};

/// Maximum segments in a per-file piece progress bar.
pub(crate) const MAX_PIECE_BUCKETS: usize = 32;

pub(crate) struct SavedTorrent {
    pub torrent_bytes: Vec<u8>,
    pub output_folder: PathBuf,
    pub relative_paths: Vec<PathBuf>,
    pub only_files: Option<Vec<usize>>,
    pub trackers: Vec<String>,
    pub was_paused: bool,
    pub dht_enabled: bool,
}

impl SavedTorrent {
    pub(crate) fn capture(torrent: &ManagedTorrent) -> Result<Self, EngineError> {
        let (torrent_bytes, relative_paths) = torrent
            .with_metadata(|metadata| {
                let paths = metadata
                    .file_infos
                    .iter()
                    .map(|file| file.relative_filename.clone())
                    .collect();
                (metadata.torrent_bytes.to_vec(), paths)
            })
            .map_err(backend)?;
        Ok(Self {
            torrent_bytes,
            output_folder: torrent.output_folder().to_path_buf(),
            relative_paths,
            only_files: torrent.only_files(),
            trackers: torrent
                .shared()
                .trackers()
                .into_iter()
                .map(Into::into)
                .collect(),
            was_paused: torrent.is_paused(),
            dht_enabled: torrent.shared().is_dht_enabled(),
        })
    }

    pub(crate) async fn restore(
        self,
        session: &Arc<Session>,
        output_folder: String,
    ) -> Result<(), EngineError> {
        let options = AddTorrentOptions {
            paused: self.was_paused,
            output_folder: Some(output_folder),
            overwrite: true,
            only_files: self.only_files,
            trackers: Some(self.trackers),
            disable_dht: !self.dht_enabled,
            ..AddTorrentOptions::default()
        };
        session
            .add_torrent(AddTorrent::from_bytes(self.torrent_bytes), Some(options))
            .await
            .map_err(backend)?;
        Ok(())
    }
}

pub(crate) fn utf8_folder(path: &Path) -> Result<String, EngineError> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        backend(format!(
            "librqbit needs a UTF-8 save path: {}",
            path.display()
        ))
    })
}

pub(crate) fn same_directory(first: &Path, second: &Path) -> bool {
    if first == second {
        return true;
    }
    matches!(
        (fs::canonicalize(first), fs::canonicalize(second)),
        (Ok(a), Ok(b)) if a == b
    )
}

pub(crate) fn subfolder_for_info<B: AsRef<[u8]>>(
    base: &Path,
    create_subfolder: bool,
    info: &librqbit::ValidatedTorrentMetaV1Info<B>,
    fallback_name: Option<&str>,
) -> PathBuf {
    if !create_subfolder || info.iter_file_details().take(2).count() < 2 {
        return base.to_path_buf();
    }
    let name = info
        .name()
        .map(std::borrow::Cow::into_owned)
        .filter(|name| !name.is_empty())
        .or_else(|| {
            fallback_name
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        });
    let Some(name) = name else {
        return base.to_path_buf();
    };
    let candidate = Path::new(&name);
    let valid = !candidate.as_os_str().is_empty()
        && candidate
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    if valid {
        base.join(candidate)
    } else {
        base.to_path_buf()
    }
}

pub(crate) fn downsample_pieces(
    pieces: Option<&[RqbitPieceState]>,
    range: Range<u32>,
    max_buckets: usize,
) -> Vec<PieceState> {
    let Some(pieces) = pieces else {
        return Vec::new();
    };
    let start = range.start as usize;
    let end = (range.end as usize).min(pieces.len());
    if start >= end || max_buckets == 0 {
        return Vec::new();
    }
    let slice = &pieces[start..end];
    let buckets = slice.len().min(max_buckets);
    let mut result = Vec::with_capacity(buckets);
    for bucket in 0..buckets {
        let from = bucket * slice.len() / buckets;
        let to = ((bucket + 1) * slice.len() / buckets).max(from + 1);
        let window = &slice[from..to];
        let mut have = 0usize;
        let mut downloading = false;
        for &state in window {
            match state {
                RqbitPieceState::Have => have += 1,
                RqbitPieceState::Downloading => downloading = true,
                RqbitPieceState::Missing => {}
            }
        }
        let state = if downloading {
            PieceState::Downloading
        } else if have * 2 >= window.len() {
            PieceState::Have
        } else {
            PieceState::Missing
        };
        result.push(state);
    }
    result
}

pub(crate) fn move_torrent_files(
    source: &Path,
    destination: &Path,
    relative_paths: &[PathBuf],
) -> io::Result<()> {
    fs::create_dir_all(destination)?;
    for rel in relative_paths {
        let from = source.join(rel);
        if !from.exists() {
            continue;
        }
        let to = destination.join(rel);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Err(error) = fs::rename(&from, &to) {
            if error.kind() == io::ErrorKind::CrossesDevices {
                fs::copy(&from, &to)?;
                fs::remove_file(&from)?;
            } else {
                return Err(error);
            }
        }
        // Clean up empty subdirectories strictly inside `source`, never `source` itself.
        let mut dir = from.parent();
        while let Some(current) = dir {
            if current == source || !current.starts_with(source) {
                break;
            }
            if fs::remove_dir(current).is_err() {
                break;
            }
            dir = current.parent();
        }
    }
    Ok(())
}

fn backend(error: impl Into<BoxError>) -> EngineError {
    EngineError::Backend(error.into())
}
