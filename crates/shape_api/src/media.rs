//! Finding the media files a shape arranges: under the folder roots, and
//! fetched from URL catalogs.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use url_catalog::{FetchedItem, MediaKind};

const IMAGE_EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "bmp", "webp", "gif"];
const VIDEO_EXTENSIONS: [&str; 6] = ["mp4", "webm", "mov", "mkv", "m4v", "avi"];
/// Bounds a walk over an unexpectedly deep or large tree, so a mistyped root
/// cannot hang the server.
const MAX_FILES: usize = 200_000;
const MAX_DEPTH: usize = 24;
/// The level a file directly inside its root, or its first subfolder, has.
const TOP_LEVEL: &str = "(top level)";

/// A file fetched for a URL catalog, as the media requests need it.
#[derive(Debug, PartialEq)]
pub struct WebItem {
    pub item: FetchedItem,
    /// The folder of the catalog it was fetched for.
    pub catalog_directory: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaFile {
    pub path: PathBuf,
    pub is_video: bool,
    /// Where the file came from, widest first, for the Folders shape: its
    /// root, first subfolder and the rest of its folder path, or its URL
    /// catalog, start page and the page it was found on.
    pub levels: [String; 3],
    /// Set for a file fetched for a URL catalog.
    pub web: Option<Arc<WebItem>>,
}

impl MediaFile {
    pub fn fetched(item: &FetchedItem, catalog_directory: &Path) -> Self {
        Self {
            path: item.path.clone(),
            is_video: item.media_kind == MediaKind::Video,
            levels: [
                item.hierarchy.catalog.clone(),
                item.hierarchy.page.clone(),
                item.hierarchy.linked_page.clone(),
            ],
            web: Some(Arc::new(WebItem {
                item: item.clone(),
                catalog_directory: catalog_directory.to_owned(),
            })),
        }
    }
}

/// A file's levels below `root`.
fn folder_levels(root: &Path, file: &Path) -> [String; 3] {
    let root_label = root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.display().to_string());
    let folders: Vec<String> = file
        .strip_prefix(root)
        .ok()
        .and_then(Path::parent)
        .map(|relative| {
            relative
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    let section = folders
        .first()
        .cloned()
        .unwrap_or_else(|| TOP_LEVEL.to_owned());
    let subsection = if folders.len() > 1 {
        folders[1..].join("/")
    } else {
        TOP_LEVEL.to_owned()
    };
    [root_label, section, subsection]
}

/// Every image and video under `roots`, in a stable order.
///
/// Sorting matters: the layout assigns files to slots by position, so an
/// unsorted walk would reshuffle the scene on every reload and make the
/// Randomize button's seed meaningless.
pub fn collect_media(roots: &[String]) -> Vec<MediaFile> {
    let mut files = Vec::new();
    for root in roots {
        let root = Path::new(root);
        walk(root, root, 0, &mut files);
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    // Overlapping roots find a file twice; it keeps the first root's levels.
    files.dedup_by(|later, earlier| later.path == earlier.path);
    files
}

fn walk(root: &Path, directory: &Path, depth: usize, files: &mut Vec<MediaFile>) {
    if depth > MAX_DEPTH || files.len() >= MAX_FILES {
        return;
    }
    if directory.is_file() {
        push_media(root, directory, files);
        return;
    }
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        if files.len() >= MAX_FILES {
            return;
        }
        let path = entry.path();
        match entry.file_type() {
            // Symlinks are not followed: a link back up the tree would
            // otherwise walk forever despite the depth bound.
            Ok(file_type) if file_type.is_dir() => walk(root, &path, depth + 1, files),
            Ok(file_type) if file_type.is_file() => push_media(root, &path, files),
            _ => {}
        }
    }
}

fn push_media(root: &Path, path: &Path, files: &mut Vec<MediaFile>) {
    let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
        return;
    };
    let extension = extension.to_ascii_lowercase();
    let is_video = VIDEO_EXTENSIONS.contains(&extension.as_str());
    if !is_video && !IMAGE_EXTENSIONS.contains(&extension.as_str()) {
        return;
    }
    files.push(MediaFile {
        path: path.to_path_buf(),
        is_video,
        levels: folder_levels(root, path),
        web: None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_root() -> PathBuf {
        let root = std::env::temp_dir().join(format!("shape_api_media_{}", std::process::id()));
        let nested = root.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        for name in ["b.png", "a.JPG", "notes.txt", "clip.mp4"] {
            std::fs::write(root.join(name), b"x").unwrap();
        }
        std::fs::write(nested.join("c.webp"), b"x").unwrap();
        root
    }

    #[test]
    fn collects_media_recursively_in_a_stable_order_and_skips_other_files() {
        let root = fixture_root();

        let files = collect_media(&[root.to_string_lossy().into_owned()]);
        let names: Vec<String> = files
            .iter()
            .map(|file| {
                file.path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();

        assert_eq!(names, vec!["a.JPG", "b.png", "clip.mp4", "c.webp"]);
        assert!(
            files
                .iter()
                .find(|f| f.path.ends_with("clip.mp4"))
                .unwrap()
                .is_video
        );
        assert!(
            !files
                .iter()
                .find(|f| f.path.ends_with("b.png"))
                .unwrap()
                .is_video
        );
        // A second walk must agree, or a reload would reshuffle the scene.
        assert_eq!(collect_media(&[root.to_string_lossy().into_owned()]), files);

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn files_are_leveled_by_root_first_subfolder_and_the_rest() {
        let root = Path::new("E:/media/shoots");
        let levels = |file: &str| folder_levels(root, &root.join(file));
        assert_eq!(levels("a.png"), ["shoots", TOP_LEVEL, TOP_LEVEL]);
        assert_eq!(levels("2024/a.png"), ["shoots", "2024", TOP_LEVEL]);
        assert_eq!(
            levels("2024/may/beach/a.png"),
            ["shoots", "2024", "may/beach"]
        );
    }

    #[test]
    fn a_missing_root_yields_nothing_rather_than_failing() {
        assert!(collect_media(&["Z:/definitely/not/here".to_owned()]).is_empty());
        assert!(collect_media(&[]).is_empty());
    }
}
