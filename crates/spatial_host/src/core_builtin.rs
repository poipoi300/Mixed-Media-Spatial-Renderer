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
    if !mime.is_some_and(builtin_extensions) && !extra_extensions.contains(&extension) {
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
        facets: BTreeMap::from([(
            "std.path".into(),
            FacetValue::Text(path.to_string_lossy().into_owned()),
        )]),
        caps: vec!["origin:core.local_fs".into(), "file:local".into()],
    })
}

pub fn walk_local(
    root: &Path,
    extensions: &BTreeSet<String>,
    mut visit: impl FnMut(SourceItem) -> bool,
) {
    for entry in WalkDir::new(root)
        .max_depth(128)
        .sort_by_file_name()
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        if let Some(item) = source_item(entry.path(), extensions) {
            if !visit(item) {
                break;
            }
        }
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
        "txt" => "text/plain",
        "pdf" => "application/pdf",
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
    let RepresentationAccess::FilePath { path } = &repr.access else {
        return Default::default();
    };
    let path = Path::new(path);
    let mut facets = BTreeMap::new();
    let mut representations = Vec::new();
    if let Ok(created) = fs::metadata(path).and_then(|metadata| metadata.created()) {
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
            let mut decorated = repr.clone();
            decorated.role = RepresentationRole::Poster;
            decorated.width = u32::try_from(size.width).ok();
            decorated.height = u32::try_from(size.height).ok();
            representations.push(decorated);
        }
    } else if repr.mime.starts_with("video/") {
        if let Some(poster) = video_poster(path, cache) {
            representations.push(poster);
        }
    }
    (facets, representations)
}

fn video_poster(path: &Path, cache: &Path) -> Option<Representation> {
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
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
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

pub fn canonical_roots(paths: impl IntoIterator<Item = String>) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    paths
        .into_iter()
        .filter_map(|path| Path::new(&path).canonicalize().ok())
        .filter(|path| path.is_dir() && seen.insert(path.clone()))
        .collect()
}
