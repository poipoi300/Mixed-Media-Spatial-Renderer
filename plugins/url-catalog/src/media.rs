use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use reqwest::blocking::Client;
use reqwest::header::{HeaderName, HeaderValue, CONTENT_LENGTH, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spatial_api::{MediaStream, UrlCatalog};
use spatial_plugin_protocol::{ContentStamp, MediaFetchResult, RepresentationRole};
use spatial_sdk::{cleanup_old_cache_versions, CancelToken};
use url_catalog::{FetchError, FetchEvent, FetchOptions, FetchedCatalog, FetchedItem, MediaKind};

use crate::schema::PluginSettings;

pub const CACHE_VERSION: &str = "1";
pub const CACHE_VERSION_DIR: &str = "v1";
const FETCH_CHUNK_BYTES: usize = 64 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);

/// Directory layout owned by the plugin under `<data_dir>/cache/v<ver>/`.
#[derive(Debug, Clone)]
pub struct CachePaths {
    pub cache_root: PathBuf,
    pub version_dir: PathBuf,
    pub catalogs_dir: PathBuf,
    pub downloads_dir: PathBuf,
    pub fetched_dir: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
struct CacheMetadata {
    cache_version: String,
    config_fingerprint: String,
}

/// Ensures `<data_dir>/cache/v<CACHE_VERSION>/` exists, cleans superseded cache
/// version entries under `<data_dir>/cache/`, and writes metadata.
pub fn ensure_versioned_cache(data_dir: &Path, settings: &PluginSettings) -> Result<CachePaths> {
    let cache_root = data_dir.join("cache");
    let version_dir = cache_root.join(CACHE_VERSION_DIR);
    let downloads_dir = version_dir.join("downloads");
    let fetched_dir = version_dir.join("fetched");
    let catalogs_dir = match &settings.cache_dir {
        Some(custom) => custom.join(CACHE_VERSION_DIR).join("catalogs"),
        None => version_dir.join("catalogs"),
    };

    fs::create_dir_all(&catalogs_dir)
        .with_context(|| format!("create catalog cache dir {}", catalogs_dir.display()))?;
    fs::create_dir_all(&downloads_dir)
        .with_context(|| format!("create downloads dir {}", downloads_dir.display()))?;
    fs::create_dir_all(&fetched_dir)
        .with_context(|| format!("create fetched cache dir {}", fetched_dir.display()))?;

    let _ = cleanup_old_cache_versions(&cache_root, CACHE_VERSION_DIR)?;

    let meta = CacheMetadata {
        cache_version: CACHE_VERSION.to_owned(),
        config_fingerprint: settings.fingerprint(),
    };
    let meta_path = version_dir.join("cache-meta.json");
    publish_file(&meta_path, |file| {
        serde_json::to_writer_pretty(file, &meta)?;
        Ok(())
    })?;

    Ok(CachePaths {
        cache_root,
        version_dir,
        catalogs_dir,
        downloads_dir,
        fetched_dir,
    })
}

/// Computes a [`ContentStamp::File`] matching the host's file-fencing format.
pub fn file_stamp(path: &Path) -> std::io::Result<ContentStamp> {
    let metadata = fs::metadata(path)?;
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

/// Abstraction over `url_catalog` operations so tests can inject deterministic
/// offline implementations without touching external networks.
pub trait MediaBackend: Send + Sync + 'static {
    fn fetch_catalog(
        &self,
        catalog: &UrlCatalog,
        page_step: u32,
        options: &FetchOptions,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(FetchEvent),
    ) -> Result<FetchedCatalog, FetchError>;

    fn resolve_stream(
        &self,
        item: &FetchedItem,
        catalog_dir: &Path,
        options: &FetchOptions,
    ) -> Result<MediaStream, String>;

    fn save_media(
        &self,
        item: &FetchedItem,
        catalog_dir: &Path,
        destination: Option<&Path>,
        options: &FetchOptions,
        cancel: &AtomicBool,
    ) -> Result<PathBuf, String>;

    fn saved_copy(&self, catalog_dir: &Path, source_url: &str) -> Option<PathBuf>;
}

/// Production backend backed by the `url_catalog` crate.
#[derive(Debug, Default, Clone, Copy)]
pub struct UrlCatalogBackend;

impl MediaBackend for UrlCatalogBackend {
    fn fetch_catalog(
        &self,
        catalog: &UrlCatalog,
        page_step: u32,
        options: &FetchOptions,
        cancel: &AtomicBool,
        on_event: &mut dyn FnMut(FetchEvent),
    ) -> Result<FetchedCatalog, FetchError> {
        url_catalog::fetch_catalog_stepped(catalog, page_step, options, cancel, on_event)
    }

    fn resolve_stream(
        &self,
        item: &FetchedItem,
        catalog_dir: &Path,
        options: &FetchOptions,
    ) -> Result<MediaStream, String> {
        url_catalog::resolve_stream(item, catalog_dir, options)
    }

    fn save_media(
        &self,
        item: &FetchedItem,
        catalog_dir: &Path,
        destination: Option<&Path>,
        options: &FetchOptions,
        cancel: &AtomicBool,
    ) -> Result<PathBuf, String> {
        url_catalog::save_media(item, catalog_dir, destination, options, cancel)
    }

    fn saved_copy(&self, catalog_dir: &Path, source_url: &str) -> Option<PathBuf> {
        url_catalog::saved_copy(catalog_dir, source_url)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct FetchSidecar {
    path: String,
    mime: String,
    stamp: ContentStamp,
}

/// Downloads or copies a bounded local representation into `<data_dir>/cache/v1/fetched/`
/// for opt-in enrichers, returning no cookies or credentials.
#[allow(clippy::too_many_arguments)]
pub fn fetch_bounded_copy(
    backend: &dyn MediaBackend,
    item: &FetchedItem,
    catalog_dir: &Path,
    options: &FetchOptions,
    fetched_dir: &Path,
    role: RepresentationRole,
    requested_mime: &str,
    max_bytes: u64,
    cancel: &CancelToken,
) -> Result<MediaFetchResult> {
    cancel.check()?;
    fs::create_dir_all(fetched_dir)?;

    let origin_url = item
        .stream
        .as_ref()
        .map_or(item.media_url.as_str(), |stream| stream.url.as_str());
    let key = fetch_cache_key(origin_url, role, requested_mime);
    let sidecar_path = fetched_dir.join(format!("{key}.meta.json"));

    if let Some(cached) = try_reuse_cached(&sidecar_path, fetched_dir, max_bytes) {
        return Ok(cached);
    }

    // Prefer an already-local file when the item is not streamed or has a saved copy.
    let existing_local = if item.stream.is_none() && item.path.is_file() {
        Some(item.path.clone())
    } else {
        item.stream
            .as_ref()
            .and_then(|stream| backend.saved_copy(catalog_dir, &stream.url))
            .filter(|path| path.is_file())
    };

    let (final_path, mime) = if let Some(local_path) = existing_local {
        let mime = if !requested_mime.is_empty() && requested_mime != "*/*" {
            requested_mime.to_owned()
        } else {
            mime_for_path(&local_path, item.media_kind)
        };
        let ext = extension_for_mime(&mime, Some(&local_path));
        let dest = fetched_dir.join(format!("{key}.{ext}"));
        copy_file_bounded(&local_path, &dest, max_bytes, cancel)?;
        (dest, mime)
    } else {
        let stream = backend
            .resolve_stream(item, catalog_dir, options)
            .map_err(|error| anyhow::anyhow!("resolve stream for media.fetch failed: {error}"))?;
        cancel.check()?;
        if stream.video.url.starts_with("http://") || stream.video.url.starts_with("https://") {
            download_http_bounded(
                &stream.video.url,
                &stream.video.http_headers,
                fetched_dir,
                &key,
                requested_mime,
                item.media_kind,
                max_bytes,
                cancel,
            )?
        } else {
            let local_path = PathBuf::from(&stream.video.url);
            if !local_path.is_file() {
                bail!(
                    "resolved stream path does not exist: {}",
                    local_path.display()
                );
            }
            let mime = if !requested_mime.is_empty() && requested_mime != "*/*" {
                requested_mime.to_owned()
            } else {
                mime_for_path(&local_path, item.media_kind)
            };
            let ext = extension_for_mime(&mime, Some(&local_path));
            let dest = fetched_dir.join(format!("{key}.{ext}"));
            copy_file_bounded(&local_path, &dest, max_bytes, cancel)?;
            (dest, mime)
        }
    };

    let canonical = final_path.canonicalize().unwrap_or(final_path);
    let stamp = file_stamp(&canonical)?;
    let path_str = canonical.to_string_lossy().into_owned();

    // Persist sidecar metadata containing only local path, mime, and file stamp (no credentials).
    let sidecar = FetchSidecar {
        path: path_str.clone(),
        mime: mime.clone(),
        stamp: stamp.clone(),
    };
    let _ = publish_file(&sidecar_path, |file| {
        serde_json::to_writer(file, &sidecar)?;
        Ok(())
    });

    Ok(MediaFetchResult {
        path: path_str,
        mime,
        stamp: Some(stamp),
    })
}

fn fetch_cache_key(origin_url: &str, role: RepresentationRole, requested_mime: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(origin_url.as_bytes());
    hasher.update(b"\0");
    hasher.update(format!("{role:?}").as_bytes());
    hasher.update(b"\0");
    hasher.update(requested_mime.as_bytes());
    hex::encode(&hasher.finalize()[..16])
}

fn try_reuse_cached(
    sidecar_path: &Path,
    fetched_dir: &Path,
    max_bytes: u64,
) -> Option<MediaFetchResult> {
    let raw = fs::read_to_string(sidecar_path).ok()?;
    let sidecar: FetchSidecar = serde_json::from_str(&raw).ok()?;
    let cached_path = PathBuf::from(&sidecar.path);
    let canonical_dir = fetched_dir.canonicalize().ok()?;
    let canonical_file = cached_path.canonicalize().ok()?;
    if !canonical_file.starts_with(&canonical_dir) || !canonical_file.is_file() {
        return None;
    }
    let metadata = fs::metadata(&canonical_file).ok()?;
    if metadata.len() > max_bytes {
        return None;
    }
    let current_stamp = file_stamp(&canonical_file).ok()?;
    if current_stamp != sidecar.stamp {
        return None;
    }
    Some(MediaFetchResult {
        path: canonical_file.to_string_lossy().into_owned(),
        mime: sidecar.mime,
        stamp: Some(current_stamp),
    })
}

fn copy_file_bounded(
    source_path: &Path,
    dest_path: &Path,
    max_bytes: u64,
    cancel: &CancelToken,
) -> Result<()> {
    let metadata = fs::metadata(source_path)
        .with_context(|| format!("stat source file {}", source_path.display()))?;
    if metadata.len() > max_bytes {
        bail!(
            "media size ({} bytes) exceeds max_fetch_bytes limit ({max_bytes} bytes)",
            metadata.len()
        );
    }
    let mut reader = File::open(source_path)?;
    stream_to_atomic_file(&mut reader, dest_path, max_bytes, cancel)
}

#[allow(clippy::too_many_arguments)]
fn download_http_bounded(
    url: &str,
    http_headers: &[(String, String)],
    fetched_dir: &Path,
    key: &str,
    requested_mime: &str,
    media_kind: MediaKind,
    max_bytes: u64,
    cancel: &CancelToken,
) -> Result<(PathBuf, String)> {
    let client = Client::builder()
        .timeout(FETCH_TIMEOUT)
        .build()
        .context("build HTTP client for media.fetch")?;
    let mut request = client.get(url);
    for (name, value) in http_headers {
        if let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            request = request.header(header_name, header_value);
        }
    }
    let mut response = request
        .send()
        .with_context(|| format!("fetch media from {url}"))?
        .error_for_status()
        .with_context(|| format!("HTTP error fetching media from {url}"))?;

    if let Some(len) = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        if len > max_bytes {
            bail!(
                "media Content-Length ({len} bytes) exceeds max_fetch_bytes limit ({max_bytes} bytes)"
            );
        }
    }

    let response_mime = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "application/octet-stream")
        .map(str::to_ascii_lowercase);

    let mime = response_mime
        .or_else(|| {
            (!requested_mime.is_empty() && requested_mime != "*/*")
                .then(|| requested_mime.to_ascii_lowercase())
        })
        .unwrap_or_else(|| default_mime_for_kind(media_kind).to_owned());

    let url_path_hint = reqwest::Url::parse(url)
        .ok()
        .map(|parsed| PathBuf::from(parsed.path()));
    let ext = extension_for_mime(&mime, url_path_hint.as_deref());
    let dest = fetched_dir.join(format!("{key}.{ext}"));

    stream_to_atomic_file(&mut response, &dest, max_bytes, cancel)?;
    Ok((dest, mime))
}

fn stream_to_atomic_file(
    reader: &mut impl Read,
    dest: &Path,
    max_bytes: u64,
    cancel: &CancelToken,
) -> Result<()> {
    publish_file(dest, |file| {
        let mut buf = [0u8; FETCH_CHUNK_BYTES];
        let mut remaining = max_bytes;
        loop {
            cancel.check()?;
            let read = reader.read(&mut buf)?;
            if read == 0 {
                return Ok(());
            }
            remaining = remaining.checked_sub(read as u64).with_context(|| {
                format!("media stream exceeded max_fetch_bytes limit ({max_bytes} bytes)")
            })?;
            file.write_all(&buf[..read])?;
        }
    })
}

fn publish_file(dest: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    static NEXT_STAGING_FILE: AtomicU64 = AtomicU64::new(0);

    let parent = dest
        .parent()
        .context("Cache file has no parent directory")?;
    let (path, mut file) = loop {
        let index = NEXT_STAGING_FILE.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".fetch-{}-{index}.tmp", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => break (path, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error).context("Create cache staging file"),
        }
    };

    let written = write(&mut file).and_then(|()| file.sync_all().map_err(Into::into));
    drop(file);
    let published = written.and_then(|()| {
        fs::rename(&path, dest).with_context(|| format!("Publish cache file {}", dest.display()))
    });
    if published.is_err() {
        let _ = fs::remove_file(path);
    }
    published
}

pub fn default_mime_for_kind(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "image/jpeg",
        MediaKind::Video => "video/mp4",
    }
}

pub fn mime_for_path(path: &Path, fallback_kind: MediaKind) -> String {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    let detected = match ext.as_deref() {
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("png") => Some("image/png"),
        Some("webp") => Some("image/webp"),
        Some("gif") => Some("image/gif"),
        Some("bmp") => Some("image/bmp"),
        Some("avif") => Some("image/avif"),
        Some("mp4" | "m4v") => Some("video/mp4"),
        Some("webm") => Some("video/webm"),
        Some("mkv") => Some("video/x-matroska"),
        Some("mov") => Some("video/quicktime"),
        Some("ogv") => Some("video/ogg"),
        _ => None,
    };
    detected
        .unwrap_or_else(|| default_mime_for_kind(fallback_kind))
        .to_owned()
}

fn extension_for_mime(mime: &str, hint_path: Option<&Path>) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        "image/avif" => "avif",
        "video/mp4" | "video/x-m4v" => "mp4",
        "video/webm" => "webm",
        "video/x-matroska" => "mkv",
        "video/quicktime" => "mov",
        _ => match hint_path
            .and_then(|p| p.extension())
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("jpg" | "jpeg") => "jpg",
            Some("png") => "png",
            Some("webp") => "webp",
            Some("gif") => "gif",
            Some("mp4" | "m4v") => "mp4",
            Some("webm") => "webm",
            Some("mkv") => "mkv",
            Some("mov") => "mov",
            _ => "bin",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn an_oversized_fetch_does_not_remove_another_fetchs_staging_file() {
        struct PausedReader<'a> {
            started: Option<mpsc::Sender<()>>,
            resume: mpsc::Receiver<()>,
            bytes: Cursor<&'a [u8]>,
        }

        impl Read for PausedReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if let Some(started) = self.started.take() {
                    started.send(()).unwrap();
                    self.resume.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                self.bytes.read(buf)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("shared.mp4");
        let (started, ready) = mpsc::channel();
        let (resume, pause) = mpsc::channel();
        let bytes = b"video-ok";
        thread::scope(|scope| {
            let good = scope.spawn(|| {
                stream_to_atomic_file(
                    &mut PausedReader {
                        started: Some(started),
                        resume: pause,
                        bytes: Cursor::new(bytes),
                    },
                    &dest,
                    bytes.len() as u64,
                    &CancelToken::default(),
                )
            });
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
            let too_large = stream_to_atomic_file(
                &mut Cursor::new(b"video-too-long"),
                &dest,
                bytes.len() as u64,
                &CancelToken::default(),
            );
            resume.send(()).unwrap();
            assert!(too_large
                .unwrap_err()
                .to_string()
                .contains("max_fetch_bytes"));
            good.join().unwrap().unwrap();
        });
        assert_eq!(fs::read(dest).unwrap(), bytes);
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }
}
