//! Writes the log to a file in the viewer's state directory too, so a run
//! started without a console still leaves its warnings behind. The previous
//! run's file is kept beside it.

use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::sync::Mutex;

use bevy::log::tracing_subscriber::{self, Layer};
use bevy::log::{BoxedLayer, DEFAULT_FILTER};
use bevy::prelude::*;

use crate::catalog_session::user_state_directory;

const LOG_FILE_NAME: &str = "viewer.log";
const PREVIOUS_LOG_FILE_NAME: &str = "viewer.previous.log";

/// Bevy's default, plus passthrough's decisions, which are rare enough to
/// keep.
pub fn filter() -> String {
    format!("{DEFAULT_FILTER},desktop_windows=debug")
}

/// For `LogPlugin::custom_layer`. `None`, with a note on stderr, when the
/// file cannot be made.
pub fn layer(_app: &mut App) -> Option<BoxedLayer> {
    let Some(directory) = user_state_directory() else {
        eprintln!("cannot write the log to a file: no per-user state directory");
        return None;
    };
    let path = directory.join(LOG_FILE_NAME);
    let file = fs::create_dir_all(&directory)
        .and_then(|()| keep_previous_log(&path, &directory.join(PREVIOUS_LOG_FILE_NAME)))
        .and_then(|()| File::create(&path));
    match file {
        Ok(file) => Some(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(Mutex::new(file))
                .boxed(),
        ),
        Err(error) => {
            eprintln!("cannot write the log to {}: {error}", path.display());
            None
        }
    }
}

/// Moves the last run's log aside. Fails when it cannot be (another viewer
/// writes to it), rather than overwrite it.
fn keep_previous_log(path: &Path, previous: &Path) -> io::Result<()> {
    match fs::rename(path, previous) {
        // The first run has none.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
