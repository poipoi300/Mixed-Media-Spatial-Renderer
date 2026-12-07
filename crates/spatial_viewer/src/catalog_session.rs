//! Where the viewer keeps what it remembers between runs.

use std::path::PathBuf;

const SESSION_DIRECTORY_NAME: &str = "spatial_viewer";

/// Per-user directory holding everything the viewer persists between runs
/// (the last sources, arrangements, benchmark reports). `None` when the
/// platform exposes no per-user config location.
pub fn user_state_directory() -> Option<PathBuf> {
    dirs::config_local_dir().map(|directory| directory.join(SESSION_DIRECTORY_NAME))
}
