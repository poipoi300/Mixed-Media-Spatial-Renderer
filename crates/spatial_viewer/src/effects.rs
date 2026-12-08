//! The constrained effects an item action may ask the viewer to perform.
//!
//! A plugin never touches the machine directly: it names a typed effect and
//! this module decides whether the viewer performs it. Nothing here runs a
//! process or opens anything; [`EffectEngine::handle`] returns the
//! [`SideEffect`] to perform, a [`PendingConfirmation`] to put to the user, or
//! a refusal. That keeps every rule below testable without a window.
//!
//! The rules:
//! - `open_url` opens `http` and `https` addresses only, and only after the
//!   user has confirmed the exact address: the first time a plugin asks, and
//!   every time when the plugin is sandboxed (Luau) or its runtime is unknown.
//! - `reveal_path` and `open_path` act on a path only once it is canonical
//!   (so a symlink resolves to where it really points) and inside a root the
//!   user already trusts: the download folder, a folder added as a source, a
//!   folder the host reported, or a result the host reported for an action
//!   job that itself lies in one of those.
//! - `open_path` never opens an executable or a script, whatever its root.
//!   Only images, videos, audio and PDFs open directly; any other plain
//!   file is shown in the file browser instead.
//! - `open_sources` waits for the user's word whenever it would add a local
//!   folder or an address the user's sources do not already hold.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};

use spatial_api::{
    ActionJobState, ActionJobStatus, OpenSourcesMode, PluginRuntimeKind, SourceEntry, TypedEffect,
};

use crate::sources_store::{entry_references, SourceReference};

/// Extensions of files the OS would run, or that a shell or interpreter
/// takes as a program. Refused outright by `open_path`, in either case.
const EXECUTABLE_EXTENSIONS: [&str; 30] = [
    "exe", "bat", "cmd", "com", "msi", "ps1", "vbs", "js", "mjs", "sh", "bash", "zsh", "py", "rb",
    "pl", "app", "appimage", "desktop", "dll", "so", "dylib", "jar", "scr", "lnk", "bin", "run",
    "command", "wsf", "reg", "hta",
];

/// Extensions `open_path` hands to the default application: images, videos,
/// audio and PDF.
const OPENABLE_EXTENSIONS: [&str; 33] = [
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "avif", "tif", "tiff", "heic", "mp4", "mkv",
    "webm", "mov", "avi", "m4v", "wmv", "flv", "mpg", "mpeg", "ogv", "mp3", "flac", "wav", "ogg",
    "opus", "m4a", "aac", "wma", "aiff", "mka", "pdf", "jxl",
];

/// How many earlier source lists "back" can return to.
const SOURCE_HISTORY_DEPTH: usize = 32;
/// Longest run of an address one prompt line shows.
const PROMPT_LINE_CHARS: usize = 64;

/// `url` as it will be opened, when it names a web page: an `http` or
/// `https` address with a host. Anything else (`file:`, `javascript:`,
/// `data:`, an application's own scheme, a bare string) is refused.
pub(crate) fn validate_open_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("The link is empty.".to_owned());
    }
    if trimmed.chars().any(|character| character.is_control()) {
        return Err("The link holds control characters.".to_owned());
    }
    let parsed =
        reqwest::Url::parse(trimmed).map_err(|_| "The link is not a valid web address.")?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => return Err(format!("Links of kind \"{other}\" are not opened.")),
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("The link has no host.".to_owned());
    }
    Ok(parsed.to_string())
}

fn lowercase_extension(path: &Path) -> Option<String> {
    path.extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
}

fn is_executable_extension(path: &Path) -> bool {
    lowercase_extension(path)
        .is_some_and(|extension| EXECUTABLE_EXTENSIONS.contains(&extension.as_str()))
}

fn is_openable_extension(path: &Path) -> bool {
    lowercase_extension(path)
        .is_some_and(|extension| OPENABLE_EXTENSIONS.contains(&extension.as_str()))
}

#[cfg(unix)]
fn has_execute_bit(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn has_execute_bit(_path: &Path) -> bool {
    false
}

/// What `open_path` does with a path that passed the root check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PathDisposition {
    /// Hand the file to the default application.
    Open(PathBuf),
    /// Show it in the file browser.
    Reveal(PathBuf),
}

/// The folders (and the exact files) a plugin may point the viewer at.
#[derive(Debug, Default, Clone)]
pub(crate) struct AllowedRoots {
    download_directory: Option<PathBuf>,
    source_roots: Vec<PathBuf>,
    host_directories: Vec<PathBuf>,
    job_results: HashSet<PathBuf>,
}

impl AllowedRoots {
    pub(crate) fn set_download_directory(&mut self, directory: Option<PathBuf>) {
        self.download_directory = directory;
    }

    /// The local folders among the user's sources.
    pub(crate) fn set_source_roots(&mut self, roots: Vec<PathBuf>) {
        self.source_roots = roots;
    }

    /// Replace the download directory advertised by the connected host.
    pub(crate) fn set_host_download_directory(&mut self, directory: Option<PathBuf>) {
        self.host_directories = directory
            .into_iter()
            .filter(|path| {
                path.is_absolute()
                    && path
                        .canonicalize()
                        .is_ok_and(|canonical| canonical == *path && canonical.is_dir())
            })
            .collect();
        let directories: Vec<_> = self
            .directories()
            .filter_map(|root| root.canonicalize().ok())
            .chain(self.host_directories.iter().cloned())
            .collect();
        self.job_results
            .retain(|path| directories.iter().any(|root| path.starts_with(root)));
    }

    fn directories(&self) -> impl Iterator<Item = &PathBuf> {
        self.download_directory.iter().chain(&self.source_roots)
    }

    /// Whether canonical `path` lies in a trusted folder or is a recorded
    /// job result.
    fn contains(&self, canonical: &Path) -> bool {
        self.job_results.contains(canonical)
            || self
                .host_directories
                .iter()
                .any(|root| canonical.starts_with(root))
            || self.directories().any(|root| {
                std::fs::canonicalize(root).is_ok_and(|root| canonical.starts_with(root))
            })
    }

    /// The canonical form of `raw`, if the path exists and lies in a trusted
    /// folder. A path through a symlink is judged by where it ends up.
    pub(crate) fn resolve(&self, raw: &str) -> Result<PathBuf, String> {
        if raw.trim().is_empty() || raw.contains('\0') {
            return Err("The path is empty.".to_owned());
        }
        let canonical =
            std::fs::canonicalize(raw).map_err(|_| "The path does not exist.".to_owned())?;
        if self.contains(&canonical) {
            Ok(canonical)
        } else {
            Err("The path is outside the folders the viewer may act on.".to_owned())
        }
    }

    /// Remembers the result of an action job, when it lies in a trusted
    /// folder. A result anywhere else is not recorded and cannot be shown.
    pub(crate) fn record_job_result(&mut self, raw: &str) -> Result<PathBuf, String> {
        let canonical = self.resolve_in_directories(raw)?;
        self.job_results.insert(canonical.clone());
        Ok(canonical)
    }

    fn resolve_in_directories(&self, raw: &str) -> Result<PathBuf, String> {
        let canonical =
            std::fs::canonicalize(raw).map_err(|_| "The result does not exist.".to_owned())?;
        if self
            .host_directories
            .iter()
            .any(|root| canonical.starts_with(root))
            || self.directories().any(|root| {
                std::fs::canonicalize(root).is_ok_and(|root| canonical.starts_with(root))
            })
        {
            Ok(canonical)
        } else {
            Err("The result is outside the download and source folders.".to_owned())
        }
    }

    /// Where `open_path` on `raw` leads: the file opened, or shown instead.
    pub(crate) fn plan_open(&self, raw: &str) -> Result<PathDisposition, String> {
        let canonical = self.resolve(raw)?;
        if canonical.is_dir() {
            return Ok(PathDisposition::Reveal(canonical));
        }
        if !std::fs::metadata(&canonical).is_ok_and(|metadata| metadata.is_file()) {
            return Err("Only regular files are opened.".to_owned());
        }
        // Both names are judged: a link named like a picture that leads to a
        // script is refused by where it leads, and the reverse by its name.
        // Nothing runnable is handed on, whatever its extension says.
        if is_executable_extension(Path::new(raw))
            || is_executable_extension(&canonical)
            || has_execute_bit(&canonical)
        {
            return Err("Programs and scripts are never opened.".to_owned());
        }
        if is_openable_extension(&canonical) && is_openable_extension(Path::new(raw)) {
            return Ok(PathDisposition::Open(canonical));
        }
        Ok(PathDisposition::Reveal(canonical))
    }
}

/// A change to the user's sources an `open_sources` effect asks for, applied
/// by the viewer once any confirmation is given.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SourceChange {
    pub entries: Vec<SourceEntry>,
    pub mode: OpenSourcesMode,
    pub push_history: bool,
}

/// What the viewer does once an effect passed every rule.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SideEffect {
    CopyText(String),
    OpenUrl(String),
    Reveal(PathBuf),
    Open(PathBuf),
    Toast {
        message: String,
        is_error: bool,
    },
    ApplySources(SourceChange),
    JobState {
        job_id: String,
        state: ActionJobState,
    },
}

/// A question put to the user before an effect runs.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ConfirmationKind {
    OpenUrl {
        url: String,
    },
    OpenSources {
        change: SourceChange,
        additions: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PendingConfirmation {
    pub id: u64,
    pub plugin_id: String,
    pub kind: ConfirmationKind,
}

impl PendingConfirmation {
    /// What the prompt says, one line per row, with the exact address or
    /// location in full.
    pub(crate) fn prompt_lines(&self) -> Vec<String> {
        match &self.kind {
            ConfirmationKind::OpenUrl { url } => {
                let mut lines = vec![format!("{} wants to open this link:", self.plugin_id)];
                lines.extend(wrap_chars(url, PROMPT_LINE_CHARS));
                lines
            }
            ConfirmationKind::OpenSources { additions, .. } => {
                let mut lines = vec![format!("{} wants to add to your sources:", self.plugin_id)];
                for addition in additions {
                    lines.extend(wrap_chars(addition, PROMPT_LINE_CHARS));
                }
                lines
            }
        }
    }

    pub(crate) fn title(&self) -> &'static str {
        match self.kind {
            ConfirmationKind::OpenUrl { .. } => "Open link?",
            ConfirmationKind::OpenSources { .. } => "Change sources?",
        }
    }
}

fn wrap_chars(text: &str, width: usize) -> Vec<String> {
    let characters: Vec<char> = text.chars().collect();
    characters
        .chunks(width.max(1))
        .map(|chunk| chunk.iter().collect())
        .collect()
}

/// Who asked: the plugin behind the action, its runtime when known, and the
/// sources the user holds now.
pub(crate) struct EffectContext<'a> {
    pub plugin_id: &'a str,
    pub runtime: Option<PluginRuntimeKind>,
    pub current_sources: &'a [SourceEntry],
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum EffectOutcome {
    Run(SideEffect),
    /// Waits for [`EffectEngine::answer`].
    Confirm(u64),
    Refused(String),
}

/// The earlier source lists "back" returns to, newest last.
#[derive(Debug, Default, Clone)]
pub(crate) struct SourceNavigator {
    history: Vec<Vec<SourceEntry>>,
}

impl SourceNavigator {
    pub(crate) fn can_go_back(&self) -> bool {
        !self.history.is_empty()
    }

    /// The sources after `change` is applied to `current`. With
    /// `push_history`, `current` joins the back stack, unless the change
    /// leaves it as it is.
    pub(crate) fn apply(
        &mut self,
        current: &[SourceEntry],
        change: &SourceChange,
    ) -> Vec<SourceEntry> {
        let next = match change.mode {
            OpenSourcesMode::Add => {
                let mut next = current.to_vec();
                for entry in &change.entries {
                    if !next.iter().any(|held| same_source(held, entry)) {
                        next.push(entry.clone());
                    }
                }
                next
            }
            OpenSourcesMode::Replace | OpenSourcesMode::Unknown => {
                dedupe_sources(change.entries.clone())
            }
        };
        if change.push_history && !same_sources(current, &next) {
            self.history.push(current.to_vec());
            if self.history.len() > SOURCE_HISTORY_DEPTH {
                self.history.remove(0);
            }
        }
        next
    }

    /// The sources "back" returns to, leaving the stack one shorter.
    pub(crate) fn back(&mut self) -> Option<Vec<SourceEntry>> {
        self.history.pop()
    }

    #[cfg(test)]
    pub(crate) fn depth(&self) -> usize {
        self.history.len()
    }
}

fn same_source(left: &SourceEntry, right: &SourceEntry) -> bool {
    left.plugin_id == right.plugin_id && left.config == right.config
}

pub(crate) fn same_sources(left: &[SourceEntry], right: &[SourceEntry]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| same_source(left, right))
}

fn dedupe_sources(entries: Vec<SourceEntry>) -> Vec<SourceEntry> {
    let mut kept: Vec<SourceEntry> = Vec::with_capacity(entries.len());
    for entry in entries {
        if !kept.iter().any(|held| same_source(held, &entry)) {
            kept.push(entry);
        }
    }
    kept
}

/// Decides what each typed effect does.
#[derive(Debug, Default)]
pub(crate) struct EffectEngine {
    pub(crate) roots: AllowedRoots,
    pub(crate) navigator: SourceNavigator,
    confirmed_url_plugins: HashSet<String>,
    /// Locations the user confirmed adding, so a plugin asking again for the
    /// same ones is not asked again.
    approved_references: HashSet<SourceReference>,
    pending: VecDeque<PendingConfirmation>,
    next_id: u64,
}

impl EffectEngine {
    /// Whether `open_url` from this plugin needs the user's word now.
    fn url_needs_confirmation(&self, plugin_id: &str, runtime: Option<PluginRuntimeKind>) -> bool {
        match runtime {
            Some(PluginRuntimeKind::Luau) | Some(PluginRuntimeKind::Unknown) | None => true,
            Some(_) => !self.confirmed_url_plugins.contains(plugin_id),
        }
    }

    fn queue(&mut self, plugin_id: &str, kind: ConfirmationKind) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.pending.push_back(PendingConfirmation {
            id,
            plugin_id: plugin_id.to_owned(),
            kind,
        });
        id
    }

    /// The oldest confirmation waiting for an answer.
    pub(crate) fn next_confirmation(&self) -> Option<&PendingConfirmation> {
        self.pending.front()
    }

    #[cfg(test)]
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// The user's answer to confirmation `id`. `Allow` yields what the
    /// confirmation held back.
    pub(crate) fn answer(&mut self, id: u64, allow: bool) -> Option<SideEffect> {
        let at = self.pending.iter().position(|pending| pending.id == id)?;
        let pending = self.pending.remove(at)?;
        if !allow {
            return None;
        }
        match pending.kind {
            ConfirmationKind::OpenUrl { url } => {
                self.confirmed_url_plugins.insert(pending.plugin_id);
                Some(SideEffect::OpenUrl(url))
            }
            ConfirmationKind::OpenSources { change, .. } => {
                for entry in &change.entries {
                    self.approved_references.extend(entry_references(entry));
                }
                Some(SideEffect::ApplySources(change))
            }
        }
    }

    /// What `effect` from `context` leads to.
    pub(crate) fn handle(
        &mut self,
        context: &EffectContext<'_>,
        effect: TypedEffect,
    ) -> EffectOutcome {
        match effect {
            TypedEffect::CopyText { text } => EffectOutcome::Run(SideEffect::CopyText(text)),
            TypedEffect::Toast { message, is_error } => {
                EffectOutcome::Run(SideEffect::Toast { message, is_error })
            }
            TypedEffect::OpenUrl { url } => match validate_open_url(&url) {
                Ok(url) => {
                    if self.url_needs_confirmation(context.plugin_id, context.runtime) {
                        EffectOutcome::Confirm(
                            self.queue(context.plugin_id, ConfirmationKind::OpenUrl { url }),
                        )
                    } else {
                        EffectOutcome::Run(SideEffect::OpenUrl(url))
                    }
                }
                Err(reason) => EffectOutcome::Refused(reason),
            },
            TypedEffect::RevealPath { path } => match self.roots.resolve(&path) {
                Ok(path) => EffectOutcome::Run(SideEffect::Reveal(path)),
                Err(reason) => EffectOutcome::Refused(reason),
            },
            TypedEffect::OpenPath { path } => match self.roots.plan_open(&path) {
                Ok(PathDisposition::Open(path)) => EffectOutcome::Run(SideEffect::Open(path)),
                Ok(PathDisposition::Reveal(path)) => EffectOutcome::Run(SideEffect::Reveal(path)),
                Err(reason) => EffectOutcome::Refused(reason),
            },
            TypedEffect::OpenSources {
                entries,
                mode,
                push_history,
            } => {
                if entries.is_empty() && mode != OpenSourcesMode::Replace {
                    return EffectOutcome::Refused("The action named no sources.".to_owned());
                }
                let change = SourceChange {
                    entries,
                    mode,
                    push_history,
                };
                let additions = self.unapproved_references(context.current_sources, &change);
                if additions.is_empty() {
                    EffectOutcome::Run(SideEffect::ApplySources(change))
                } else {
                    EffectOutcome::Confirm(self.queue(
                        context.plugin_id,
                        ConfirmationKind::OpenSources { change, additions },
                    ))
                }
            }
            TypedEffect::SetActionState { job_id, mut state } => {
                if let Some(result) = state.result_path.clone() {
                    if state.status == ActionJobStatus::Completed {
                        if let Err(reason) = self.roots.record_job_result(&result) {
                            state.result_path = None;
                            state.detail = Some(reason);
                        }
                    } else {
                        state.result_path = None;
                    }
                }
                EffectOutcome::Run(SideEffect::JobState { job_id, state })
            }
            TypedEffect::Unknown => {
                EffectOutcome::Refused("The viewer does not know this effect.".to_owned())
            }
        }
    }

    /// The local folders and addresses `change` would add that neither the
    /// user's sources, nor the earlier lists "back" reaches, nor an earlier
    /// confirmation already hold.
    fn unapproved_references(&self, current: &[SourceEntry], change: &SourceChange) -> Vec<String> {
        let mut known: HashSet<SourceReference> = self.approved_references.clone();
        for entry in current
            .iter()
            .chain(self.navigator.history.iter().flatten())
        {
            known.extend(entry_references(entry));
        }
        let mut additions: Vec<String> = Vec::new();
        for entry in &change.entries {
            for reference in entry_references(entry) {
                if !known.contains(&reference) && !additions.contains(&reference.describe()) {
                    additions.push(reference.describe());
                }
            }
        }
        additions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spatial_api::{ControlValue, ControlValues};
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    /// A scratch folder removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "spatial-viewer-effects-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).expect("scratch folder");
            Self(std::fs::canonicalize(path).expect("canonical scratch folder"))
        }

        fn file(&self, relative: &str) -> PathBuf {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("parent folder");
            }
            std::fs::write(&path, b"x").expect("scratch file");
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn context<'a>(
        runtime: Option<PluginRuntimeKind>,
        sources: &'a [SourceEntry],
    ) -> EffectContext<'a> {
        EffectContext {
            plugin_id: "example.plugin",
            runtime,
            current_sources: sources,
        }
    }

    fn engine_with_download(scratch: &Scratch) -> EffectEngine {
        let mut engine = EffectEngine::default();
        engine
            .roots
            .set_download_directory(Some(scratch.0.join("downloads")));
        std::fs::create_dir_all(scratch.0.join("downloads")).expect("downloads");
        engine
    }

    fn local(path: &str) -> SourceEntry {
        SourceEntry {
            plugin_id: "core.local_fs".to_owned(),
            entry_id: String::new(),
            config: ControlValues::from([("path".to_owned(), ControlValue::Text(path.to_owned()))]),
        }
    }

    fn page(url: &str) -> SourceEntry {
        SourceEntry {
            plugin_id: "builtin:url-catalog".to_owned(),
            entry_id: String::new(),
            config: ControlValues::from([("url".to_owned(), ControlValue::Text(url.to_owned()))]),
        }
    }

    #[test]
    fn reveal_allows_a_canonical_catalog_download_and_rejects_traversal() {
        let temp = Scratch::new();
        let downloads = temp.0.join("downloads");
        std::fs::create_dir(&downloads).unwrap();
        let media = downloads.join("image.png");
        std::fs::write(&media, b"image").unwrap();
        std::fs::write(temp.0.join("secret"), b"secret").unwrap();

        let mut roots = AllowedRoots::default();
        roots.set_host_download_directory(Some(downloads.canonicalize().unwrap()));
        assert_eq!(
            roots.record_job_result(media.to_str().unwrap()).unwrap(),
            media.canonicalize().unwrap()
        );
        assert!(roots
            .resolve(downloads.join("../secret").to_str().unwrap())
            .is_err());
        roots.set_host_download_directory(None);
        assert!(roots.resolve(media.to_str().unwrap()).is_err());
    }

    #[test]
    fn only_http_and_https_links_are_opened() {
        assert_eq!(
            validate_open_url(" https://example.com/a b ").as_deref(),
            Ok("https://example.com/a%20b")
        );
        assert!(validate_open_url("http://example.com").is_ok());
        for refused in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<b>x</b>",
            "xdg-open:something",
            "custom://foo",
            "ftp://example.com/file",
            "",
            "   ",
            "example.com",
            "https://",
            "https://exa\nmple.com",
        ] {
            assert!(
                validate_open_url(refused).is_err(),
                "{refused:?} must be refused"
            );
        }
    }

    #[test]
    fn a_first_link_from_a_native_plugin_asks_once_then_goes_ahead() {
        let mut engine = EffectEngine::default();
        let runtime = Some(PluginRuntimeKind::Rust);
        let open = || TypedEffect::OpenUrl {
            url: "https://example.com/page".to_owned(),
        };
        let EffectOutcome::Confirm(id) = engine.handle(&context(runtime, &[]), open()) else {
            panic!("the first link asks");
        };
        let prompt = engine
            .next_confirmation()
            .expect("prompt waits")
            .prompt_lines();
        assert!(prompt
            .iter()
            .any(|line| line.contains("https://example.com/page")));
        assert_eq!(
            engine.answer(id, true),
            Some(SideEffect::OpenUrl("https://example.com/page".to_owned()))
        );
        assert_eq!(
            engine.handle(&context(runtime, &[]), open()),
            EffectOutcome::Run(SideEffect::OpenUrl("https://example.com/page".to_owned()))
        );
    }

    #[test]
    fn a_declined_link_is_not_opened_and_is_asked_again() {
        let mut engine = EffectEngine::default();
        let runtime = Some(PluginRuntimeKind::Python);
        let open = || TypedEffect::OpenUrl {
            url: "https://example.com".to_owned(),
        };
        let EffectOutcome::Confirm(id) = engine.handle(&context(runtime, &[]), open()) else {
            panic!("asks");
        };
        assert_eq!(engine.answer(id, false), None);
        assert!(matches!(
            engine.handle(&context(runtime, &[]), open()),
            EffectOutcome::Confirm(_)
        ));
    }

    #[test]
    fn links_from_sandboxed_or_unknown_plugins_always_ask() {
        for runtime in [
            Some(PluginRuntimeKind::Luau),
            Some(PluginRuntimeKind::Unknown),
            None,
        ] {
            let mut engine = EffectEngine::default();
            for _ in 0..3 {
                let outcome = engine.handle(
                    &context(runtime, &[]),
                    TypedEffect::OpenUrl {
                        url: "https://example.com".to_owned(),
                    },
                );
                let EffectOutcome::Confirm(id) = outcome else {
                    panic!("{runtime:?} must be asked every time");
                };
                assert!(engine.answer(id, true).is_some());
            }
        }
    }

    #[test]
    fn refused_links_never_reach_the_prompt() {
        let mut engine = EffectEngine::default();
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "xdg-open:x",
            "custom://foo",
        ] {
            let outcome = engine.handle(
                &context(Some(PluginRuntimeKind::Rust), &[]),
                TypedEffect::OpenUrl {
                    url: url.to_owned(),
                },
            );
            assert!(matches!(outcome, EffectOutcome::Refused(_)), "{url}");
        }
        assert!(!engine.has_pending());
    }

    #[test]
    fn open_path_opens_media_in_an_allowed_root() {
        let scratch = Scratch::new();
        let engine = engine_with_download(&scratch);
        let picture = scratch.file("downloads/site/a.PNG");
        let outcome = engine.roots.plan_open(&picture.to_string_lossy());
        assert_eq!(outcome, Ok(PathDisposition::Open(picture)));
        for name in ["clip.mp4", "song.flac", "doc.pdf"] {
            let path = scratch.file(&format!("downloads/{name}"));
            assert_eq!(
                engine.roots.plan_open(&path.to_string_lossy()),
                Ok(PathDisposition::Open(path))
            );
        }
    }

    #[test]
    fn open_path_never_opens_programs_or_scripts() {
        let scratch = Scratch::new();
        let engine = engine_with_download(&scratch);
        for name in [
            "a.exe",
            "a.sh",
            "a.py",
            "a.desktop",
            "a.AppImage",
            "a.BAT",
            "a.cmd",
            "a.ps1",
            "a.jar",
            "a.lnk",
            "a.dll",
            "a.so",
            "a.js",
            "a.vbs",
            "a.msi",
            "a.scr",
            "a.rb",
            "a.pl",
            "a.zsh",
            "a.bash",
            "a.dylib",
            "a.app",
            "a.com",
            "a.mjs",
        ] {
            let path = scratch.file(&format!("downloads/{name}"));
            assert!(
                engine.roots.plan_open(&path.to_string_lossy()).is_err(),
                "{name} must be refused"
            );
        }
    }

    #[test]
    fn other_plain_files_fall_back_to_the_file_browser() {
        let scratch = Scratch::new();
        let engine = engine_with_download(&scratch);
        for name in ["notes.txt", "data.json", "archive.zip", "noextension"] {
            let path = scratch.file(&format!("downloads/{name}"));
            assert_eq!(
                engine.roots.plan_open(&path.to_string_lossy()),
                Ok(PathDisposition::Reveal(path)),
                "{name}"
            );
        }
        let folder = scratch.0.join("downloads/folder");
        std::fs::create_dir_all(&folder).expect("folder");
        assert_eq!(
            engine.roots.plan_open(&folder.to_string_lossy()),
            Ok(PathDisposition::Reveal(folder))
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_executable_file_without_a_known_extension_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = Scratch::new();
        let engine = engine_with_download(&scratch);
        let tool = scratch.file("downloads/tool");
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert!(engine.roots.plan_open(&tool.to_string_lossy()).is_err());
        let picture = scratch.file("downloads/picture.png");
        std::fs::set_permissions(&picture, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        assert_eq!(
            engine.roots.plan_open(&picture.to_string_lossy()),
            Err("Programs and scripts are never opened.".to_owned()),
            "an executable mode bit is judged before the media extension"
        );
        std::fs::set_permissions(&picture, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        assert_eq!(
            engine.roots.plan_open(&picture.to_string_lossy()),
            Ok(PathDisposition::Open(picture))
        );
    }

    #[cfg(unix)]
    #[test]
    fn special_files_are_never_handed_on() {
        let scratch = Scratch::new();
        let engine = engine_with_download(&scratch);
        let socket = scratch.0.join("downloads/picture.png");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("socket");
        assert_eq!(
            engine.roots.plan_open(&socket.to_string_lossy()),
            Err("Only regular files are opened.".to_owned())
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_cannot_escape_the_allowed_roots() {
        use std::os::unix::fs::symlink;
        let scratch = Scratch::new();
        let engine = engine_with_download(&scratch);
        let outside = scratch.file("outside/secret.png");
        symlink(&outside, scratch.0.join("downloads/link.png")).expect("symlink");
        let link = scratch.0.join("downloads/link.png");
        assert!(engine.roots.plan_open(&link.to_string_lossy()).is_err());
        assert!(engine.roots.resolve(&link.to_string_lossy()).is_err());
        let script = scratch.file("outside/run.sh");
        symlink(&script, scratch.0.join("downloads/pretty.png")).expect("symlink");
        let pretty = scratch.0.join("downloads/pretty.png");
        assert!(engine.roots.plan_open(&pretty.to_string_lossy()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_inside_the_root_to_a_script_in_the_root_is_still_refused() {
        use std::os::unix::fs::symlink;
        let scratch = Scratch::new();
        let engine = engine_with_download(&scratch);
        let script = scratch.file("downloads/run.sh");
        symlink(&script, scratch.0.join("downloads/pretty.png")).expect("symlink");
        let pretty = scratch.0.join("downloads/pretty.png");
        assert!(engine.roots.plan_open(&pretty.to_string_lossy()).is_err());
    }

    #[test]
    fn reveal_refuses_missing_and_outside_paths() {
        let scratch = Scratch::new();
        let mut engine = engine_with_download(&scratch);
        let inside = scratch.file("downloads/a.txt");
        let outside = scratch.file("elsewhere/b.txt");
        let ctx = context(Some(PluginRuntimeKind::Rust), &[]);
        assert_eq!(
            engine.handle(
                &ctx,
                TypedEffect::RevealPath {
                    path: inside.to_string_lossy().into_owned()
                }
            ),
            EffectOutcome::Run(SideEffect::Reveal(inside.clone()))
        );
        for path in [
            outside.to_string_lossy().into_owned(),
            scratch
                .0
                .join("downloads/missing.txt")
                .to_string_lossy()
                .into_owned(),
            "/etc/passwd".to_owned(),
            String::new(),
            scratch
                .0
                .join("downloads/../elsewhere/b.txt")
                .to_string_lossy()
                .into_owned(),
        ] {
            assert!(
                matches!(
                    engine.handle(&ctx, TypedEffect::RevealPath { path: path.clone() }),
                    EffectOutcome::Refused(_)
                ),
                "{path:?} must be refused"
            );
        }
    }

    #[test]
    fn a_folder_the_user_added_as_a_source_is_an_allowed_root() {
        let scratch = Scratch::new();
        let mut engine = EffectEngine::default();
        let path = scratch.file("library/a.png");
        assert!(engine.roots.resolve(&path.to_string_lossy()).is_err());
        engine
            .roots
            .set_source_roots(vec![scratch.0.join("library")]);
        assert_eq!(engine.roots.resolve(&path.to_string_lossy()), Ok(path));
    }

    #[test]
    fn a_folder_the_host_reported_is_an_allowed_root() {
        let scratch = Scratch::new();
        let mut engine = EffectEngine::default();
        let path = scratch.file("host-cache/a.json");
        assert!(engine.roots.resolve(&path.to_string_lossy()).is_err());
        engine
            .roots
            .set_host_download_directory(Some(scratch.0.join("host-cache")));
        assert_eq!(engine.roots.resolve(&path.to_string_lossy()), Ok(path));
    }

    #[test]
    fn a_job_result_is_recorded_only_inside_a_trusted_folder() {
        let scratch = Scratch::new();
        let mut engine = engine_with_download(&scratch);
        let saved = scratch.file("downloads/site/video.mp4");
        let stray = scratch.file("elsewhere/video.mp4");
        let ctx = context(Some(PluginRuntimeKind::Rust), &[]);
        let state = |path: &Path| ActionJobState {
            status: ActionJobStatus::Completed,
            label: None,
            detail: None,
            result_path: Some(path.to_string_lossy().into_owned()),
            progress: None,
        };
        let EffectOutcome::Run(SideEffect::JobState { state: kept, .. }) = engine.handle(
            &ctx,
            TypedEffect::SetActionState {
                job_id: "1".to_owned(),
                state: state(&saved),
            },
        ) else {
            panic!("state runs");
        };
        assert_eq!(kept.result_path, Some(saved.to_string_lossy().into_owned()));
        let EffectOutcome::Run(SideEffect::JobState { state: dropped, .. }) = engine.handle(
            &ctx,
            TypedEffect::SetActionState {
                job_id: "2".to_owned(),
                state: state(&stray),
            },
        ) else {
            panic!("state runs");
        };
        assert_eq!(dropped.result_path, None);
        assert!(dropped.detail.is_some());
    }

    #[test]
    fn a_running_job_cannot_smuggle_in_a_result_path() {
        let scratch = Scratch::new();
        let mut engine = engine_with_download(&scratch);
        let saved = scratch.file("downloads/a.mp4");
        let EffectOutcome::Run(SideEffect::JobState { state, .. }) = engine.handle(
            &context(Some(PluginRuntimeKind::Rust), &[]),
            TypedEffect::SetActionState {
                job_id: "1".to_owned(),
                state: ActionJobState {
                    status: ActionJobStatus::Running,
                    label: Some("Saving...".to_owned()),
                    detail: None,
                    result_path: Some(saved.to_string_lossy().into_owned()),
                    progress: Some(0.5),
                },
            },
        ) else {
            panic!("state runs");
        };
        assert_eq!(state.result_path, None);
    }

    #[test]
    fn adding_a_new_folder_or_address_asks_and_known_ones_do_not() {
        let mut engine = EffectEngine::default();
        let current = vec![local("/data/one"), page("https://example.com/a")];
        let ctx_sources = current.clone();
        let ctx = context(Some(PluginRuntimeKind::Rust), &ctx_sources);

        let known = TypedEffect::OpenSources {
            entries: vec![page("https://example.com/a")],
            mode: OpenSourcesMode::Replace,
            push_history: true,
        };
        assert!(matches!(
            engine.handle(&ctx, known),
            EffectOutcome::Run(SideEffect::ApplySources(_))
        ));

        let new_folder = TypedEffect::OpenSources {
            entries: vec![local("/data/two")],
            mode: OpenSourcesMode::Add,
            push_history: false,
        };
        let EffectOutcome::Confirm(id) = engine.handle(&ctx, new_folder.clone()) else {
            panic!("a new folder asks");
        };
        let prompt = engine.next_confirmation().expect("prompt").prompt_lines();
        assert!(prompt.iter().any(|line| line.contains("/data/two")));
        assert!(matches!(
            engine.answer(id, true),
            Some(SideEffect::ApplySources(_))
        ));
        // Confirmed once: not asked about the same folder again.
        assert!(matches!(
            engine.handle(&ctx, new_folder),
            EffectOutcome::Run(SideEffect::ApplySources(_))
        ));

        let new_page = TypedEffect::OpenSources {
            entries: vec![page("https://other.example/x")],
            mode: OpenSourcesMode::Replace,
            push_history: true,
        };
        assert!(matches!(
            engine.handle(&ctx, new_page),
            EffectOutcome::Confirm(_)
        ));
    }

    fn with_key(key: &str, value: &str) -> SourceEntry {
        SourceEntry {
            plugin_id: "example.plugin".to_owned(),
            entry_id: String::new(),
            config: ControlValues::from([(key.to_owned(), ControlValue::Text(value.to_owned()))]),
        }
    }

    fn replace_with(entry: SourceEntry) -> TypedEffect {
        TypedEffect::OpenSources {
            entries: vec![entry],
            mode: OpenSourcesMode::Replace,
            push_history: true,
        }
    }

    fn scratch_folder(scratch: &Scratch, name: &str) -> PathBuf {
        let path = scratch.0.join(name);
        std::fs::create_dir_all(&path).expect("scratch folder");
        path
    }

    fn joined(paths: &[&Path]) -> String {
        std::env::join_paths(paths)
            .expect("joinable paths")
            .to_string_lossy()
            .into_owned()
    }

    fn asks(engine: &mut EffectEngine, current: &[SourceEntry], effect: TypedEffect) -> bool {
        match engine.handle(&context(Some(PluginRuntimeKind::Rust), current), effect) {
            EffectOutcome::Confirm(_) => true,
            EffectOutcome::Run(SideEffect::ApplySources(_)) => false,
            other => panic!("unexpected outcome {other:?}"),
        }
    }

    #[test]
    fn every_root_key_a_plugin_can_read_is_confirmed_when_new() {
        let scratch = Scratch::new();
        let approved = scratch_folder(&scratch, "approved");
        let fresh = scratch_folder(&scratch, "fresh");
        let current = vec![local(approved.to_str().unwrap())];
        for key in ["path", "root", "local_root"] {
            let mut engine = EffectEngine::default();
            assert!(
                asks(
                    &mut engine,
                    &current,
                    replace_with(with_key(key, fresh.to_str().unwrap()))
                ),
                "{key}"
            );
            let prompt = engine.next_confirmation().unwrap().prompt_lines();
            assert!(prompt.iter().any(|line| line.contains("fresh")), "{key}");
            let mut engine = EffectEngine::default();
            assert!(
                !asks(
                    &mut engine,
                    &current,
                    replace_with(with_key(key, approved.to_str().unwrap()))
                ),
                "{key} already approved"
            );
        }
    }

    #[test]
    fn os_path_lists_are_confirmed_for_each_new_folder() {
        let scratch = Scratch::new();
        let approved = scratch_folder(&scratch, "approved");
        let fresh = scratch_folder(&scratch, "fresh");
        let current = vec![local(approved.to_str().unwrap())];
        for key in ["roots", "local_roots"] {
            let mut engine = EffectEngine::default();
            let mixed = joined(&[&approved, &fresh]);
            assert!(
                asks(&mut engine, &current, replace_with(with_key(key, &mixed))),
                "{key}"
            );
            let prompt = engine
                .next_confirmation()
                .unwrap()
                .prompt_lines()
                .join("\n");
            assert!(prompt.contains("fresh"), "{key}");
            assert!(!prompt.contains("approved"), "{key}");
            let mut engine = EffectEngine::default();
            let known = joined(&[&approved]);
            assert!(
                !asks(&mut engine, &current, replace_with(with_key(key, &known))),
                "{key}"
            );
        }
    }

    #[test]
    fn dot_segments_and_missing_folders_cannot_hide_a_new_location() {
        let scratch = Scratch::new();
        let approved = scratch_folder(&scratch, "approved");
        let current = vec![local(approved.to_str().unwrap())];
        let mut engine = EffectEngine::default();
        let sibling = format!("{}/../elsewhere", approved.display());
        assert!(asks(
            &mut engine,
            &current,
            replace_with(with_key("local_root", &sibling))
        ));
        let mut engine = EffectEngine::default();
        let not_yet = format!("{}/not/yet/created/../there", approved.display());
        assert!(asks(
            &mut engine,
            &current,
            replace_with(with_key("root", &not_yet))
        ));
        let Some(ConfirmationKind::OpenSources { additions, .. }) =
            engine.next_confirmation().map(|pending| &pending.kind)
        else {
            panic!("asks about sources");
        };
        let resolved = approved.join("not/yet/there");
        assert_eq!(additions, &[format!("folder {}", resolved.display())]);
        let same = format!("{}/./sub/../", approved.display());
        let mut engine = EffectEngine::default();
        assert!(!asks(
            &mut engine,
            &current,
            replace_with(with_key("path", &same))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_new_folder_is_confirmed_and_a_link_to_a_known_one_is_not() {
        let scratch = Scratch::new();
        let approved = scratch_folder(&scratch, "approved");
        let fresh = scratch_folder(&scratch, "fresh");
        let to_fresh = scratch.0.join("to_fresh");
        let to_approved = scratch.0.join("to_approved");
        std::os::unix::fs::symlink(&fresh, &to_fresh).expect("link");
        std::os::unix::fs::symlink(&approved, &to_approved).expect("link");
        let current = vec![local(approved.to_str().unwrap())];
        for key in ["path", "local_root", "roots"] {
            let mut engine = EffectEngine::default();
            assert!(
                asks(
                    &mut engine,
                    &current,
                    replace_with(with_key(key, to_fresh.to_str().unwrap()))
                ),
                "{key}"
            );
            let prompt = engine
                .next_confirmation()
                .unwrap()
                .prompt_lines()
                .join("\n");
            assert!(
                prompt.contains("fresh") && !prompt.contains("to_fresh"),
                "{prompt}"
            );
            let mut engine = EffectEngine::default();
            assert!(
                !asks(
                    &mut engine,
                    &current,
                    replace_with(with_key(key, to_approved.to_str().unwrap()))
                ),
                "{key}"
            );
        }
    }

    #[test]
    fn a_new_address_in_a_list_key_is_confirmed() {
        let current = vec![page("https://example.com/a")];
        let mut engine = EffectEngine::default();
        assert!(!asks(
            &mut engine,
            &current,
            replace_with(with_key("urls", "https://example.com/a"))
        ));
        let mixed = "https://example.com/a, https://other.example/b".to_owned();
        assert!(asks(
            &mut engine,
            &current,
            replace_with(with_key("urls", &mixed))
        ));
        let prompt = engine
            .next_confirmation()
            .unwrap()
            .prompt_lines()
            .join("\n");
        assert!(prompt.contains("other.example") && !prompt.contains("example.com/a"));
    }

    #[test]
    fn sources_without_locations_need_no_confirmation() {
        let mut engine = EffectEngine::default();
        let neutral = SourceEntry {
            plugin_id: "example.plugin".to_owned(),
            entry_id: String::new(),
            config: ControlValues::from([("depth".to_owned(), ControlValue::Number(2.0))]),
        };
        let outcome = engine.handle(
            &context(Some(PluginRuntimeKind::Rust), &[]),
            TypedEffect::OpenSources {
                entries: vec![neutral],
                mode: OpenSourcesMode::Replace,
                push_history: false,
            },
        );
        assert!(matches!(
            outcome,
            EffectOutcome::Run(SideEffect::ApplySources(_))
        ));
    }

    #[test]
    fn declining_a_source_change_changes_nothing() {
        let mut engine = EffectEngine::default();
        let EffectOutcome::Confirm(id) = engine.handle(
            &context(Some(PluginRuntimeKind::Luau), &[]),
            TypedEffect::OpenSources {
                entries: vec![local("/data/secret")],
                mode: OpenSourcesMode::Replace,
                push_history: true,
            },
        ) else {
            panic!("asks");
        };
        assert_eq!(engine.answer(id, false), None);
        assert!(!engine.has_pending());
        assert_eq!(engine.navigator.depth(), 0);
    }

    #[test]
    fn the_back_stack_returns_to_earlier_sources() {
        let mut navigator = SourceNavigator::default();
        let first = vec![page("https://example.com/1")];
        let second = vec![page("https://example.com/2")];
        let third = vec![page("https://example.com/3")];

        let after_first = navigator.apply(
            &first,
            &SourceChange {
                entries: second.clone(),
                mode: OpenSourcesMode::Replace,
                push_history: true,
            },
        );
        assert_eq!(after_first, second);
        let after_second = navigator.apply(
            &second,
            &SourceChange {
                entries: third.clone(),
                mode: OpenSourcesMode::Add,
                push_history: true,
            },
        );
        assert_eq!(after_second.len(), 2);
        assert_eq!(navigator.depth(), 2);
        assert_eq!(navigator.back(), Some(second));
        assert_eq!(navigator.back(), Some(first));
        assert_eq!(navigator.back(), None);
    }

    #[test]
    fn a_change_without_history_or_without_effect_pushes_nothing() {
        let mut navigator = SourceNavigator::default();
        let current = vec![page("https://example.com/1")];
        navigator.apply(
            &current,
            &SourceChange {
                entries: vec![page("https://example.com/2")],
                mode: OpenSourcesMode::Replace,
                push_history: false,
            },
        );
        assert_eq!(navigator.depth(), 0);
        let same = navigator.apply(
            &current,
            &SourceChange {
                entries: current.clone(),
                mode: OpenSourcesMode::Replace,
                push_history: true,
            },
        );
        assert_eq!(same, current);
        assert_eq!(
            navigator.depth(),
            0,
            "a change that changes nothing is not history"
        );
    }

    #[test]
    fn adding_sources_skips_duplicates_and_replacing_dedupes() {
        let mut navigator = SourceNavigator::default();
        let current = vec![page("https://example.com/1")];
        let added = navigator.apply(
            &current,
            &SourceChange {
                entries: vec![page("https://example.com/1"), page("https://example.com/2")],
                mode: OpenSourcesMode::Add,
                push_history: false,
            },
        );
        assert_eq!(added.len(), 2);
        let replaced = navigator.apply(
            &current,
            &SourceChange {
                entries: vec![page("https://example.com/9"), page("https://example.com/9")],
                mode: OpenSourcesMode::Replace,
                push_history: false,
            },
        );
        assert_eq!(replaced.len(), 1);
    }

    #[test]
    fn going_back_returns_without_asking_and_a_confirmed_address_is_not_asked_again() {
        let mut engine = EffectEngine::default();
        let first = vec![local("/data/one")];
        let ctx = context(Some(PluginRuntimeKind::Rust), &first);
        let open_page = || TypedEffect::OpenSources {
            entries: vec![page("https://example.com")],
            mode: OpenSourcesMode::Replace,
            push_history: true,
        };
        let EffectOutcome::Confirm(id) = engine.handle(&ctx, open_page()) else {
            panic!("a new address asks");
        };
        let Some(SideEffect::ApplySources(change)) = engine.answer(id, true) else {
            panic!("confirmed");
        };
        let now = engine.navigator.apply(&first, &change);
        assert_eq!(now, vec![page("https://example.com")]);

        // Going back is the user's own step and asks nothing.
        assert_eq!(engine.navigator.back(), Some(first.clone()));

        // The same address from the same plugin was confirmed; the user's
        // sources are the first folder again.
        let outcome = engine.handle(&context(Some(PluginRuntimeKind::Rust), &first), open_page());
        assert!(matches!(outcome, EffectOutcome::Run(_)));
    }

    #[test]
    fn plain_effects_run_and_unknown_effects_are_refused() {
        let mut engine = EffectEngine::default();
        let ctx = context(Some(PluginRuntimeKind::Rust), &[]);
        assert_eq!(
            engine.handle(
                &ctx,
                TypedEffect::CopyText {
                    text: "abc".to_owned()
                }
            ),
            EffectOutcome::Run(SideEffect::CopyText("abc".to_owned()))
        );
        assert_eq!(
            engine.handle(
                &ctx,
                TypedEffect::Toast {
                    message: "Saved".to_owned(),
                    is_error: false
                }
            ),
            EffectOutcome::Run(SideEffect::Toast {
                message: "Saved".to_owned(),
                is_error: false
            })
        );
        assert!(matches!(
            engine.handle(&ctx, TypedEffect::Unknown),
            EffectOutcome::Refused(_)
        ));
    }

    // Elsewhere the filesystem itself drops a trailing space.
    #[cfg(unix)]
    #[test]
    fn a_folder_differing_only_by_a_trailing_space_is_still_asked_about() {
        let scratch = Scratch::new();
        let images = scratch.0.join("images").to_string_lossy().into_owned();
        let spaced = format!("{images} ");
        std::fs::create_dir_all(&images).expect("approved folder");
        // Whether or not the other folder is there yet.
        for exists in [false, true] {
            if exists {
                std::fs::create_dir_all(&spaced).expect("spaced folder");
            }
            let mut engine = EffectEngine::default();
            let current = vec![local(&images)];
            let outcome = engine.handle(
                &context(Some(PluginRuntimeKind::Rust), &current),
                TypedEffect::OpenSources {
                    entries: vec![local(&spaced)],
                    mode: OpenSourcesMode::Replace,
                    push_history: true,
                },
            );
            assert!(matches!(outcome, EffectOutcome::Confirm(_)), "{outcome:?}");
        }
    }
}
