//! The streamed videos a user saved, recorded in each catalog's folder so a
//! later fetch shows the saved copy and playback reads it instead of the web.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

const SAVED_FILE_NAME: &str = "saved.json";

/// Saves within one process write the record one at a time.
static RECORD_LOCK: Mutex<()> = Mutex::new(());

/// Saved copies by the stream URL they were saved from.
#[derive(Default, Serialize, Deserialize)]
struct SavedCopies {
    copies: BTreeMap<String, PathBuf>,
}

fn read(catalog_directory: &Path) -> SavedCopies {
    fs::read_to_string(catalog_directory.join(SAVED_FILE_NAME))
        .ok()
        .and_then(|contents| serde_json::from_str(&contents).ok())
        .unwrap_or_default()
}

/// The saved copy of the video streamed from `source_url`, while it still
/// exists.
pub(crate) fn saved_copy(catalog_directory: &Path, source_url: &str) -> Option<PathBuf> {
    read(catalog_directory)
        .copies
        .remove(source_url)
        .filter(|path| path.is_file())
}

/// Records that the video streamed from `source_url` is saved at `path`.
pub(crate) fn remember_saved(
    catalog_directory: &Path,
    source_url: &str,
    path: &Path,
) -> std::io::Result<()> {
    let _guard = RECORD_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut saved = read(catalog_directory);
    saved.copies.insert(source_url.to_owned(), path.to_owned());
    let contents = serde_json::to_string_pretty(&saved).map_err(std::io::Error::other)?;
    let record = catalog_directory.join(SAVED_FILE_NAME);
    let staging = record.with_extension("json.saving");
    fs::write(&staging, contents)?;
    fs::rename(&staging, &record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_copy_is_found_until_its_file_is_gone() {
        let directory = tempfile::tempdir().unwrap();
        let video = directory.path().join("clip.mp4");
        fs::write(&video, b"video").unwrap();
        remember_saved(directory.path(), "https://example.com/watch?v=1", &video).unwrap();

        assert_eq!(
            saved_copy(directory.path(), "https://example.com/watch?v=1"),
            Some(video.clone())
        );
        assert_eq!(
            saved_copy(directory.path(), "https://example.com/other"),
            None
        );
        fs::remove_file(&video).unwrap();
        assert_eq!(
            saved_copy(directory.path(), "https://example.com/watch?v=1"),
            None
        );
    }
}
