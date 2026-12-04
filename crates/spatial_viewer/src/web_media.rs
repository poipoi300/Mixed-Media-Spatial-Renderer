//! Media the catalog server fetched from the web: which billboards it is
//! (some of them videos that stream), and saving copies of it, which a
//! billboard's menu offers as "Download".

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};

use bevy::prelude::*;
use bevy::winit::{EventLoopProxyWrapper, WinitUserEvent};
use spatial_api::{SpatialApiClient, WebMedia};
use spatial_viewer_ui::{DownloadDestination, DownloadSettings};

use crate::background_work::CompletedWork;
use crate::catalog_load::{pick_folder_dialog, FolderPickOutcome};
use crate::media_probe::MediaProbes;
use crate::ExplorerScene;

/// Where downloads go under the user's Downloads folder; the server adds a
/// folder per site inside it.
const DOWNLOADS_SUBFOLDER: &str = "URL catalogs";

/// The scene's web media by path, rebuilt whenever a new catalog layout
/// lands.
#[derive(Resource, Default)]
pub(crate) struct WebMediaIndex {
    folder_generation: Option<u64>,
    by_path: HashMap<PathBuf, WebMedia>,
}

impl WebMediaIndex {
    pub(crate) fn get(&self, path: &Path) -> Option<&WebMedia> {
        self.by_path.get(path)
    }
}

/// How saving one billboard's media went.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum DownloadState {
    Running,
    Saved(PathBuf),
    Failed(String),
}

/// Downloads by the path of the billboard they were started from.
#[derive(Resource, Default)]
pub(crate) struct MediaDownloads {
    states: HashMap<PathBuf, DownloadState>,
    completed: CompletedWork<(PathBuf, Result<PathBuf, String>)>,
}

impl MediaDownloads {
    pub(crate) fn state(&self, path: &Path) -> Option<&DownloadState> {
        self.states.get(path)
    }

    /// Asks the server to save the media at `path` into `directory` (the
    /// catalog cache for `None`), unless that is already under way. A
    /// download can run for as long as a whole video takes, so it gets a
    /// thread of its own rather than a decode worker.
    pub(crate) fn start(
        &mut self,
        client: SpatialApiClient,
        path: PathBuf,
        directory: Option<PathBuf>,
    ) {
        if self.states.get(&path) == Some(&DownloadState::Running) {
            return;
        }
        self.states.insert(path.clone(), DownloadState::Running);
        let completed = self.completed.clone();
        std::thread::spawn(move || {
            let directory = directory.map(|directory| directory.to_string_lossy().into_owned());
            let result = client
                .media_download(&path.to_string_lossy(), directory.as_deref())
                .map(|download| PathBuf::from(download.saved_path));
            completed.push((path, result));
        });
    }

    fn receive(&mut self) {
        for (path, result) in self.completed.drain() {
            let state = match result {
                Ok(saved) => {
                    println!("Downloaded {} to {}", path.display(), saved.display());
                    DownloadState::Saved(saved)
                }
                Err(error) => {
                    eprintln!("Download of {} failed: {error}", path.display());
                    DownloadState::Failed(error)
                }
            };
            self.states.insert(path, state);
        }
    }
}

/// The folder the server saves into for `destination`; `None` keeps copies
/// in its catalog cache.
pub(crate) fn download_directory(destination: &DownloadDestination) -> Option<PathBuf> {
    match destination {
        DownloadDestination::DownloadsFolder => dirs::download_dir()
            .or_else(|| dirs::home_dir().map(|home| home.join("Downloads")))
            .map(|downloads| downloads.join(DOWNLOADS_SUBFOLDER)),
        DownloadDestination::CatalogCache => None,
        DownloadDestination::Folder(folder) => Some(folder.clone()),
    }
}

/// Keeps the web media index, and which paths the probes resolve through
/// the server, in step with the scene's catalog.
pub(crate) fn sync_web_media(
    scene: Res<ExplorerScene>,
    mut index: ResMut<WebMediaIndex>,
    mut probes: ResMut<MediaProbes>,
) {
    if index.folder_generation == Some(scene.folder_generation) {
        return;
    }
    index.folder_generation = Some(scene.folder_generation);
    index.by_path = scene
        .projection
        .points
        .iter()
        .filter_map(|point| Some((PathBuf::from(&point.path), point.web.clone()?)))
        .collect();
    let streamed: HashSet<PathBuf> = index
        .by_path
        .iter()
        .filter(|(_, web)| web.streamed)
        .map(|(path, _)| path.clone())
        .collect();
    probes.set_streamed(scene.client.clone(), streamed);
}

pub(crate) fn receive_media_downloads(mut downloads: ResMut<MediaDownloads>) {
    downloads.receive();
}

fn apply_download_folder_outcome(settings: &mut DownloadSettings, outcome: FolderPickOutcome) {
    match outcome {
        FolderPickOutcome::Selected(folder) => {
            settings.destination = DownloadDestination::Folder(PathBuf::from(folder));
            settings.dialog_error = None;
        }
        FolderPickOutcome::Cancelled => {
            settings.dialog_error = None;
        }
        FolderPickOutcome::Unavailable(message) => {
            settings.dialog_error = Some(message);
        }
    }
}

/// Opens a folder dialog when the settings screen's "Choose folder" is
/// pressed, and makes the folder picked the download destination.
pub(crate) fn choose_download_folder(
    mut settings: ResMut<DownloadSettings>,
    mut dialog: Local<Option<Receiver<FolderPickOutcome>>>,
    proxy: Option<Res<EventLoopProxyWrapper>>,
) {
    if settings.choose_folder_requested {
        settings.choose_folder_requested = false;
        if dialog.is_none() {
            let initial = download_directory(&settings.destination)
                .map(|directory| directory.to_string_lossy().into_owned());
            let wake_proxy = proxy.as_deref().map(|proxy| (**proxy).clone());
            let (sender, receiver) = channel();
            std::thread::spawn(move || {
                let _ = sender.send(pick_folder_dialog(initial.as_deref()));
                if let Some(wake_proxy) = wake_proxy {
                    let _ = wake_proxy.send_event(WinitUserEvent::WakeUp);
                }
            });
            *dialog = Some(receiver);
        }
    }
    let Some(receiver) = dialog.as_ref() else {
        return;
    };
    match receiver.try_recv() {
        Ok(outcome) => {
            *dialog = None;
            apply_download_folder_outcome(&mut settings, outcome);
        }
        Err(TryRecvError::Empty) => {}
        Err(TryRecvError::Disconnected) => {
            *dialog = None;
            settings.dialog_error = Some("Folder dialog failed.".to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_go_to_a_folder_of_their_own_unless_kept_in_the_cache() {
        assert_eq!(download_directory(&DownloadDestination::CatalogCache), None);
        let chosen = PathBuf::from("E:/saved");
        assert_eq!(
            download_directory(&DownloadDestination::Folder(chosen.clone())),
            Some(chosen)
        );
        let downloads = download_directory(&DownloadDestination::DownloadsFolder);
        assert!(downloads.is_some_and(|folder| folder.ends_with(DOWNLOADS_SUBFOLDER)));
    }

    #[test]
    fn unavailable_folder_dialog_surfaces_error_and_keeps_destination() {
        let mut settings = DownloadSettings {
            destination: DownloadDestination::CatalogCache,
            choose_folder_requested: false,
            dialog_error: None,
        };
        apply_download_folder_outcome(
            &mut settings,
            FolderPickOutcome::Unavailable("No desktop file-chooser portal available.".to_owned()),
        );
        assert_eq!(settings.destination, DownloadDestination::CatalogCache);
        assert!(settings
            .summary()
            .contains("Downloads save to the catalog cache"));
        assert!(settings
            .summary()
            .contains("No desktop file-chooser portal available."));

        apply_download_folder_outcome(
            &mut settings,
            FolderPickOutcome::Selected("/tmp/downloads".to_owned()),
        );
        assert_eq!(
            settings.destination,
            DownloadDestination::Folder(PathBuf::from("/tmp/downloads"))
        );
        assert_eq!(settings.dialog_error, None);
    }
}
