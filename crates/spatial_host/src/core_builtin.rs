//! Local source, file metadata, and the fallback layout.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::json;
use sha2::{Digest, Sha256};
use spatial_api::{ControlValue, ControlValues, SourceSchema};
use spatial_plugin_protocol::{
    ContentStamp, FacetValue, ItemKey, LayoutPointOutput, LayoutProjectResult, Representation,
    RepresentationAccess, RepresentationRole, SourceItem, SourceValidateResult,
};
use walkdir::WalkDir;

pub const LOCAL_FS: &str = "core.local_fs";
pub const PROBE: &str = "core.probe";
pub const GRID: &str = "core.grid";
pub const SPACING: &str = "__grid_spacing";
pub const COLUMNS: &str = "__grid_columns";

pub fn file_stamp(path: &Path) -> std::io::Result<ContentStamp> {
    stamp_from_metadata(&fs::metadata(path)?)
}

pub fn stamp_from_metadata(metadata: &fs::Metadata) -> std::io::Result<ContentStamp> {
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    };
    #[cfg(not(unix))]
    let (dev, ino) = (0, 0);
    let modified = metadata.modified()?;
    let nanos = match modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    Ok(ContentStamp::File {
        dev,
        ino,
        size: metadata.len(),
        mtime_ns: nanos.clamp(i64::MIN as i128, i64::MAX as i128) as i64,
    })
}

pub fn local_schema() -> SourceSchema {
    SourceSchema {
        plugin_id: LOCAL_FS.into(),
        alias: LOCAL_FS.into(),
        label: "Local folder".into(),
        description: "Images, videos, and file types accepted by enabled enrichers".into(),
        widgets: serde_json::from_value(json!([{
            "kind": "text", "id": "path", "label": "Folder", "value": ""
        }]))
        .expect("local source schema"),
        visible_when: BTreeMap::new(),
        numeric_presets: Default::default(),
        uses_browser_cookies: false,
    }
}

pub fn local_path(values: &ControlValues) -> Option<&str> {
    match values.get("path") {
        Some(ControlValue::Text(path)) => Some(path),
        _ => None,
    }
}

pub fn validate_local(values: &ControlValues) -> SourceValidateResult {
    let path = local_path(values)
        .and_then(|path| Path::new(path).canonicalize().ok())
        .filter(|path| path.is_dir());
    SourceValidateResult {
        valid: path.is_some(),
        error: path.is_none().then(|| "Choose an existing folder".into()),
        normalized: path.map(|path| {
            BTreeMap::from([(
                "path".into(),
                ControlValue::Text(path.to_string_lossy().into_owned()),
            )])
        }),
    }
}

pub fn source_item(path: &Path, extra_extensions: &BTreeSet<String>) -> Option<SourceItem> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    let mime = mime_for_extension(&extension);
    if extension == "json"
        || (!mime.is_some_and(builtin_extensions) && !extra_extensions.contains(&extension))
    {
        return None;
    }
    let stamp = file_stamp(path).ok()?;
    let mime = mime.unwrap_or("application/octet-stream");
    let kind = mime.split('/').next().unwrap_or("file");
    let file = path.to_str()?.to_owned();
    Some(SourceItem {
        item_key: ItemKey::file(path),
        primary_kind: kind.into(),
        status: spatial_api::PointStatus::Ready,
        local_file: Some(file.clone()),
        face_label: path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned),
        representations: vec![Representation {
            role: RepresentationRole::Primary,
            mime: mime.into(),
            access: RepresentationAccess::FilePath { path: file },
            stamp: Some(stamp),
            width: None,
            height: None,
            duration_seconds: None,
        }],
        facets: BTreeMap::from([
            (
                "std.path".into(),
                FacetValue::Text(path.to_string_lossy().into_owned()),
            ),
            ("std.media_type".into(), FacetValue::Text(kind.into())),
        ]),
        caps: vec!["origin:core.local_fs".into(), "file:local".into()],
    })
}

pub fn walk_local(
    root: &Path,
    extensions: &BTreeSet<String>,
    excluded: &BTreeSet<PathBuf>,
    cancelled: impl Fn() -> bool,
    mut visit: impl FnMut(SourceItem) -> bool,
) {
    for entry in WalkDir::new(root)
        .max_depth(128)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| !excluded.contains(entry.path()))
        .take_while(|_| !cancelled())
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        if let Some(mut item) = source_item(entry.path(), extensions) {
            item.facets.insert(
                "std.folder_root".into(),
                FacetValue::Text(root.to_string_lossy().into_owned()),
            );
            item.facets.insert(
                "std.hierarchy".into(),
                FacetValue::List(hierarchy_for_path(root, entry.path())),
            );
            if !visit(item) {
                break;
            }
        }
    }
}

pub fn hierarchy_for_path(root: &Path, file: &Path) -> Vec<String> {
    let source = root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| root.display().to_string());
    let mut parts: Vec<String> = file
        .strip_prefix(root)
        .ok()
        .and_then(Path::parent)
        .into_iter()
        .flat_map(Path::components)
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    if parts.is_empty() {
        vec![source]
    } else if parts.len() == 1 {
        vec![source, parts.remove(0)]
    } else {
        let section = parts.remove(0);
        vec![source, section, parts.join("/")]
    }
}

pub fn mime_for_extension(extension: &str) -> Option<&'static str> {
    Some(match extension {
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "gif" => "image/gif",
        "jpeg" | "jpg" => "image/jpeg",
        "png" => "image/png",
        "tif" | "tiff" => "image/tiff",
        "webp" => "image/webp",
        "avi" => "video/x-msvideo",
        "m4v" | "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "ogv" => "video/ogg",
        "webm" => "video/webm",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "opus" => "audio/opus",
        "wav" => "audio/wav",
        "csv" => "text/csv",
        "htm" | "html" => "text/html",
        "json" => "application/json",
        "md" | "markdown" => "text/markdown",
        "txt" => "text/plain",
        "pdf" => "application/pdf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => return None,
    })
}

pub fn builtin_extensions(mime: &str) -> bool {
    mime.starts_with("image/") || mime.starts_with("video/")
}

pub fn probe_file(
    repr: &Representation,
    cache: &Path,
) -> (BTreeMap<String, FacetValue>, Vec<Representation>) {
    probe_file_cancellable(repr, cache, || false)
}

pub(crate) fn probe_file_cancellable(
    repr: &Representation,
    cache: &Path,
    cancelled: impl Fn() -> bool,
) -> (BTreeMap<String, FacetValue>, Vec<Representation>) {
    let RepresentationAccess::FilePath { path } = &repr.access else {
        return Default::default();
    };
    let path = Path::new(path);
    let mut facets = BTreeMap::new();
    let mut representations = Vec::new();
    if let Ok(created) =
        fs::metadata(path).and_then(|metadata| metadata.created().or_else(|_| metadata.modified()))
    {
        if let Ok(duration) = created.duration_since(UNIX_EPOCH) {
            facets.insert(
                "std.created_at".into(),
                FacetValue::Float(duration.as_secs_f64()),
            );
        }
    }
    if repr.mime.starts_with("image/") {
        if let Ok(size) = imagesize::size(path) {
            facets.insert("std.width".into(), FacetValue::Int(size.width as i64));
            facets.insert("std.height".into(), FacetValue::Int(size.height as i64));
        }
    } else if repr.mime.starts_with("video/") || repr.mime.starts_with("audio/") {
        if let Some(metadata) = av_metadata(path, &cancelled) {
            facets.extend(metadata);
        }
        if repr.mime.starts_with("video/") && !cancelled() {
            if let Some(poster) = video_poster(path, cache, &cancelled) {
                representations.push(poster);
            }
        }
    }
    (facets, representations)
}

fn av_metadata(path: &Path, cancelled: &impl Fn() -> bool) -> Option<BTreeMap<String, FacetValue>> {
    let mut child = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-show_entries",
            "stream=width,height:format=duration",
            "-select_streams",
            "V:0",
            "-of",
            "json",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if !cancelled() && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let mut facets = BTreeMap::new();
    if let Some(duration) = report["format"]["duration"]
        .as_str()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
    {
        facets.insert("std.duration_s".into(), FacetValue::Float(duration));
    }
    if let Some(stream) = report["streams"].get(0) {
        for (field, facet) in [("width", "std.width"), ("height", "std.height")] {
            if let Some(size) = stream[field].as_i64().filter(|size| *size > 0) {
                facets.insert(facet.into(), FacetValue::Int(size));
            }
        }
    }
    Some(facets)
}

fn video_poster(
    path: &Path,
    cache: &Path,
    cancelled: &impl Fn() -> bool,
) -> Option<Representation> {
    let stamp = file_stamp(path).ok()?;
    let fingerprint = serde_json::to_vec(&(path, &stamp)).ok()?;
    let key = hex::encode(Sha256::digest(fingerprint));
    fs::create_dir_all(cache).ok()?;
    let poster = cache.join(format!("{key}.jpg"));
    if !poster.is_file() {
        let temp = tempfile::Builder::new()
            .suffix(".jpg")
            .tempfile_in(cache)
            .ok()?;
        let mut child = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-protocol_whitelist",
                "file",
                "-i",
            ])
            .arg(path)
            .args([
                "-frames:v",
                "1",
                "-vf",
                "scale=512:512:force_original_aspect_ratio=decrease",
            ])
            .arg(temp.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(None) if !cancelled() && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(20))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
        if file_stamp(path).ok().as_ref() != Some(&stamp) {
            return None;
        }
        temp.persist(&poster).ok()?;
    }
    let size = imagesize::size(&poster).ok()?;
    Some(Representation {
        role: RepresentationRole::Poster,
        mime: "image/jpeg".into(),
        stamp: file_stamp(&poster).ok(),
        access: RepresentationAccess::FilePath {
            path: poster.to_str()?.into(),
        },
        width: u32::try_from(size.width).ok(),
        height: u32::try_from(size.height).ok(),
        duration_seconds: None,
    })
}

pub fn number(values: &ControlValues, key: &str, default: f64) -> f64 {
    match values.get(key) {
        Some(ControlValue::Number(value)) if value.is_finite() => *value,
        _ => default,
    }
}

pub fn grid(ids: &[u64], values: &ControlValues, offset: usize) -> LayoutProjectResult {
    let columns = number(values, COLUMNS, 12.0).clamp(1.0, 512.0) as usize;
    let spacing = number(values, SPACING, 1.2).clamp(1.0, 10.0) as f32;
    LayoutProjectResult {
        frame_id: format!("{GRID}:{columns}:{spacing}"),
        summary: format!("{} items", ids.len()),
        points: ids
            .iter()
            .enumerate()
            .map(|(index, &item_id)| {
                let index = index + offset.min(usize::MAX - ids.len());
                LayoutPointOutput {
                    item_id,
                    position: [
                        (index % columns) as f32 * spacing,
                        (index / columns) as f32 * spacing,
                        0.0,
                    ],
                    group: None,
                    coordinate_labels: [None, None, None],
                    mutable_position: true,
                }
            })
            .collect(),
        ..Default::default()
    }
}

pub fn grid_section(values: &ControlValues) -> serde_json::Value {
    json!({
        "id": "__grid_controls", "label": "Grid", "children": [
            {"kind": "slider", "id": SPACING, "label": "Spacing", "minimum": 1.0,
             "maximum": 10.0, "step": 0.1, "value": number(values, SPACING, 1.2).clamp(1.0, 10.0),
             "submits": true, "persist": "view"},
            {"kind": "slider", "id": COLUMNS, "label": "Columns", "minimum": 1.0,
             "maximum": 512.0, "step": 1.0, "value": number(values, COLUMNS, 12.0).clamp(1.0, 512.0).floor(),
             "submits": true, "persist": "view"}
        ]
    })
}

pub fn legacy_url_cache() -> Option<PathBuf> {
    spatial_plugin_url_catalog::media::legacy_cache_dir()
        .canonicalize()
        .ok()
}

pub fn canonical_roots(paths: impl IntoIterator<Item = String>) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    paths
        .into_iter()
        .filter_map(|path| Path::new(&path).canonicalize().ok())
        .filter(|path| path.is_dir() && seen.insert(path.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_walk_skips_data_files_and_owned_subtrees() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let plot = root.join("separate-source");
        let cache = root.join("managed-cache");
        for folder in [&plot, &cache] {
            fs::create_dir(folder).unwrap();
            fs::write(folder.join("hidden.png"), b"image").unwrap();
        }
        fs::write(root.join("one.png"), b"image").unwrap();
        fs::write(root.join("data.json"), b"{}").unwrap();
        let mut files = Vec::new();
        walk_local(
            &root,
            &BTreeSet::from(["json".to_owned()]),
            &BTreeSet::from([plot, cache]),
            || false,
            |item| {
                files.push(item.face_label.unwrap());
                true
            },
        );
        assert_eq!(files, ["one.png"]);
    }

    #[test]
    fn hierarchy_matches_three_level_folder_layout() {
        let root = Path::new("/media/library");
        assert_eq!(
            hierarchy_for_path(root, Path::new("/media/library/top.png")),
            vec!["library"]
        );
        assert_eq!(
            hierarchy_for_path(root, Path::new("/media/library/a/one.png")),
            vec!["library", "a"]
        );
        assert_eq!(
            hierarchy_for_path(root, Path::new("/media/library/a/b/c/deep.png")),
            vec!["library", "a", "b/c"]
        );
    }

    #[test]
    fn mime_covers_common_plugin_extensions_without_admitting_by_default() {
        for (ext, expected) in [
            ("json", "application/json"),
            ("mp3", "audio/mpeg"),
            ("wav", "audio/wav"),
            ("flac", "audio/flac"),
            ("md", "text/markdown"),
            ("pdf", "application/pdf"),
        ] {
            let mime = mime_for_extension(ext).expect("known mime");
            assert_eq!(mime, expected);
            assert!(!builtin_extensions(mime));
        }
    }
}
