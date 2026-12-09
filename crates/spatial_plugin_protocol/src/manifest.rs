//! Plugin manifest (`spatial-plugin.toml`), lockfile (`plugins.lock.toml`),
//! and user configuration (`plugins.toml`) schemas.

use std::collections::BTreeMap;

use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spatial_api::{
    ActionEntryKind, ActionTargetScope, CapPredicate, ControlValues, EffectKind, PluginRole,
    PluginRuntimeKind,
};
use thiserror::Error;

use crate::content::{RepresentationAccessKind, RepresentationRole, ScoreAxisPolicy};
use crate::identity::{validate_slug, CanonicalPluginId, PluginAlias};

pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
pub const LOCKFILE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error("failed to parse TOML: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("unsupported schema_version {0} (expected {MANIFEST_SCHEMA_VERSION})")]
    UnsupportedSchemaVersion(u32),
    #[error("invalid manifest field `{0}`: {1}")]
    InvalidField(&'static str, String),
}

/// Ordered content representation selector declared by an enricher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptSelector {
    pub role: RepresentationRole,
    #[serde(default)]
    pub mime: Vec<String>,
    #[serde(default)]
    pub access: Vec<RepresentationAccessKind>,
    /// Opt-in flag allowing the host to ask the owning source for a bounded
    /// local file copy (`media.fetch`) when only a `PluginStream` exists.
    #[serde(default)]
    pub fetch: bool,
    /// Optional file extensions admitted by `core.local_fs` when this plugin
    /// is enabled (lowercase without leading dot, e.g. `"pdf"`, `"mp3"`).
    #[serde(default)]
    pub extensions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceDecl {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub uses_browser_cookies: bool,
}

/// Primary compute resource class consumed by a plugin enricher.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnricherResource {
    #[default]
    Cpu,
    Gpu,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnricherDecl {
    pub id: String,
    #[serde(default)]
    pub accepts: Vec<AcceptSelector>,
    #[serde(default)]
    pub requires_facets: Vec<String>,
    #[serde(default)]
    pub provides: Vec<String>,
    /// Deterministic tie-breaker when settling `std.*` facet conflicts (higher wins).
    #[serde(default)]
    pub priority: i32,
    /// Optional cache schema version declared by the plugin; plugins own their
    /// cache fingerprinting and cleanup of superseded cache versions.
    #[serde(default)]
    pub cache_version: Option<String>,
    /// Primary resource lane used by the host scheduler (`cpu` by default).
    #[serde(default)]
    pub resources: EnricherResource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutDecl {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub score_axis: ScoreAxisPolicy,
    /// Facet dependencies used to decide when to run the layout again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facet_inputs: Option<LayoutFacetInputs>,
    /// Optional legacy control id mapping for one-time arrangement migration.
    #[serde(default)]
    pub legacy_control_map: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LayoutFacetInputs {
    /// The layout receives only these columns.
    Fixed(Vec<String>),
    /// The layout can list every column, but uses values only for its axes.
    Axes {
        controls: Vec<String>,
        #[serde(default)]
        dependencies: BTreeMap<String, Vec<String>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionDecl {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub section: String,
    #[serde(default)]
    pub kind: ActionEntryKind,
    #[serde(default)]
    pub scope: ActionTargetScope,
    #[serde(default = "default_cap_predicate")]
    pub when: CapPredicate,
    #[serde(default)]
    pub effects: Vec<EffectKind>,
    #[serde(default)]
    pub dynamic_state: bool,
}

fn default_cap_predicate() -> CapPredicate {
    CapPredicate::Always
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginPermissions {
    pub filesystem: Vec<String>,
    pub network: Vec<String>,
    pub browser_cookies: bool,
    pub gpu: bool,
    pub catalog_read: bool,
    pub subprocesses: Vec<String>,
}

impl PluginPermissions {
    /// Human-readable permission summary lines for the approval UI.
    pub fn display_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        for scope in &self.filesystem {
            out.push(format!("filesystem:{scope}"));
        }
        for net in &self.network {
            out.push(format!("network:{net}"));
        }
        if self.browser_cookies {
            out.push("browser_cookies".to_owned());
        }
        if self.catalog_read {
            out.push("catalog_read".to_owned());
        }
        if self.gpu {
            out.push("gpu".to_owned());
        }
        for proc_name in &self.subprocesses {
            out.push(format!("subprocess:{proc_name}"));
        }
        out.sort();
        out.dedup();
        out
    }

    /// Stable SHA-256 digest of the canonical permission set.
    pub fn digest(&self) -> String {
        let lines = self.display_lines();
        let mut hasher = Sha256::new();
        for line in lines {
            hasher.update(line.as_bytes());
            hasher.update(b"\n");
        }
        hex::encode(hasher.finalize())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencySpec {
    pub version: VersionReq,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAssetDecl {
    /// Target triple (e.g. `x86_64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`).
    pub target: String,
    pub url: String,
    pub sha256: String,
    /// Relative executable path inside an extracted archive, or empty for raw binaries.
    #[serde(default)]
    pub binary_path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    Get,
    Post,
}

/// Segment-boundary prefix for requests handled by a plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpRouteDecl {
    pub prefix: String,
    pub methods: Vec<HttpMethod>,
}

impl HttpRouteDecl {
    pub fn matches(&self, method: HttpMethod, path: &str) -> bool {
        self.methods.contains(&method) && http_prefix_matches(&self.prefix, path)
    }
}

pub fn http_prefix_matches(prefix: &str, path: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|tail| tail.starts_with('/'))
}

/// Literal, normalized prefixes used in manifests and upstream configuration.
pub fn valid_http_prefix(prefix: &str) -> bool {
    prefix.strip_prefix('/').is_some_and(|tail| {
        tail.split('/').all(|segment| {
            !segment.is_empty()
                && !matches!(segment, "." | "..")
                && segment.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~')
                })
        })
    })
}

const CORE_HTTP_PREFIXES: &[&str] = &[
    "/health",
    "/projection",
    "/catalog/stream",
    "/catalog/cancel",
    "/tasks",
    "/viewport",
    "/media",
    "/plugins",
    "/sources",
    "/actions",
    "/items",
];

/// Parsed and validated `spatial-plugin.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub version: Version,
    #[serde(default)]
    pub description: String,
    pub host_api: VersionReq,
    #[serde(default)]
    pub license: Option<String>,
    pub runtime: PluginRuntimeKind,
    pub entry: String,
    #[serde(default = "default_true")]
    pub default_enabled: bool,
    #[serde(default)]
    pub http_routes: Vec<HttpRouteDecl>,
    #[serde(default)]
    pub yanked: bool,
    /// Supported target platforms (`linux`, `macos`, `windows`); empty means all.
    #[serde(default)]
    pub platforms: Vec<String>,
    #[serde(default)]
    pub sources: Vec<SourceDecl>,
    #[serde(default)]
    pub enrichers: Vec<EnricherDecl>,
    #[serde(default)]
    pub layouts: Vec<LayoutDecl>,
    #[serde(default)]
    pub actions: Vec<ActionDecl>,
    #[serde(default)]
    pub permissions: PluginPermissions,
    #[serde(default)]
    pub dependencies: BTreeMap<String, DependencySpec>,
    /// Required host toolchains checked at preflight (`cargo`, `go`, `python`, `uv`, `ffmpeg`).
    #[serde(default)]
    pub requires: BTreeMap<String, String>,
    #[serde(default)]
    pub assets: Vec<ReleaseAssetDecl>,
    /// Optional plugin-defined cache schema version string.
    #[serde(default)]
    pub cache_version: Option<String>,
}

fn default_schema_version() -> u32 {
    MANIFEST_SCHEMA_VERSION
}

impl PluginManifest {
    pub fn parse_toml(raw: &str) -> Result<Self, ManifestError> {
        let mut manifest: Self = toml::from_str(raw)?;
        if manifest.name.is_empty() {
            manifest.name = manifest.id.clone();
        }
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(ManifestError::UnsupportedSchemaVersion(self.schema_version));
        }
        validate_slug(&self.id)
            .map_err(|reason| ManifestError::InvalidField("id", reason.to_owned()))?;
        if self.entry.trim().is_empty() {
            return Err(ManifestError::InvalidField(
                "entry",
                "entry path must not be empty".to_owned(),
            ));
        }
        if self.entry.contains("..") {
            return Err(ManifestError::InvalidField(
                "entry",
                "entry path must not traverse parent directories".to_owned(),
            ));
        }
        if self.runtime == PluginRuntimeKind::Unknown {
            return Err(ManifestError::InvalidField(
                "runtime",
                "expected rust, python, go, or luau".to_owned(),
            ));
        }
        for route in &self.http_routes {
            if route.methods.is_empty() || !valid_http_prefix(&route.prefix) {
                return Err(ManifestError::InvalidField(
                    "http_routes",
                    format!(
                        "expected a normalized prefix and at least one method: {:?}",
                        route.prefix
                    ),
                ));
            }
            if CORE_HTTP_PREFIXES.iter().any(|core| {
                http_prefix_matches(core, &route.prefix) || http_prefix_matches(&route.prefix, core)
            }) {
                return Err(ManifestError::InvalidField(
                    "http_routes",
                    format!("prefix {:?} overlaps a core route", route.prefix),
                ));
            }
        }
        for dep_key in self.dependencies.keys() {
            let parsed = CanonicalPluginId::parse(dep_key)
                .map_err(|err| ManifestError::InvalidField("dependencies", err.to_string()))?;
            if matches!(parsed, CanonicalPluginId::LocalPath(_)) {
                return Err(ManifestError::InvalidField(
                    "dependencies",
                    format!("transitive path dependency `{dep_key}` is forbidden"),
                ));
            }
        }
        Ok(())
    }

    /// Infers the roles this plugin implements from its manifest declarations.
    pub fn roles(&self) -> Vec<PluginRole> {
        let mut roles = Vec::new();
        if !self.sources.is_empty() {
            roles.push(PluginRole::Source);
        }
        if !self.enrichers.is_empty() {
            roles.push(PluginRole::Enricher);
        }
        if !self.layouts.is_empty() {
            roles.push(PluginRole::Layout);
        }
        if !self.actions.is_empty() {
            roles.push(PluginRole::Action);
        }
        roles
    }

    pub fn os_trusted(&self) -> bool {
        !matches!(self.runtime, PluginRuntimeKind::Luau)
    }

    pub fn supports_current_platform(&self) -> bool {
        if self.platforms.is_empty() {
            return true;
        }
        let current = std::env::consts::OS;
        self.platforms
            .iter()
            .any(|p| p.eq_ignore_ascii_case(current))
    }

    pub fn sha256_of_raw(raw: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(raw.as_bytes());
        hex::encode(hasher.finalize())
    }
}

/// One pinned plugin entry inside `plugins.lock.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedPlugin {
    pub id: CanonicalPluginId,
    pub alias: PluginAlias,
    pub version: Version,
    pub commit_sha: String,
    pub manifest_sha256: String,
    pub permissions_digest: String,
    #[serde(default)]
    pub asset_url: Option<String>,
    #[serde(default)]
    pub asset_sha256: Option<String>,
    pub build_recipe: String,
    /// Relative directory name under `plugins/` (e.g. `<id-hash>/<version>+<commit12>`).
    pub install_dir: String,
    /// Relative per-version data dir under `data/` (e.g. `<id-hash>/<version>+<commit12>`).
    pub data_dir: String,
    #[serde(default)]
    pub dependencies: Vec<CanonicalPluginId>,
    /// True when the user explicitly requested this plugin (a lockfile root).
    #[serde(default)]
    pub root: bool,
}

/// Atomic lockfile (`plugins.lock.toml` and `plugins.lock.prev.toml` for rollback).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginsLockfile {
    #[serde(default = "default_lockfile_version")]
    pub schema_version: u32,
    pub generation: u64,
    #[serde(default)]
    pub plugins: Vec<LockedPlugin>,
}

fn default_lockfile_version() -> u32 {
    LOCKFILE_SCHEMA_VERSION
}

impl Default for PluginsLockfile {
    fn default() -> Self {
        Self {
            schema_version: LOCKFILE_SCHEMA_VERSION,
            generation: 0,
            plugins: Vec::new(),
        }
    }
}

impl PluginsLockfile {
    pub fn find(&self, id: &CanonicalPluginId) -> Option<&LockedPlugin> {
        self.plugins.iter().find(|entry| &entry.id == id)
    }

    pub fn to_toml_string(&self) -> Result<String, toml::ser::Error> {
        toml::to_string_pretty(self)
    }

    pub fn from_toml_str(raw: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(raw)
    }
}

/// User-level plugin preferences & tombstones stored in `plugins.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginUserConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub settings: ControlValues,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginsConfig {
    /// Keyed by canonical plugin id string (`builtin:shapes`, `github.com/...`, `path:...`).
    #[serde(default)]
    pub plugins: BTreeMap<String, PluginUserConfig>,
    /// Stable host-assigned alias mapping keyed by canonical plugin id string.
    #[serde(default)]
    pub aliases: BTreeMap<String, PluginAlias>,
}

impl PluginsConfig {
    pub fn is_enabled(&self, id: &CanonicalPluginId, manifest: &PluginManifest) -> bool {
        self.plugins
            .get(&id.to_string())
            .and_then(|cfg| cfg.enabled)
            .unwrap_or(manifest.default_enabled)
    }

    pub fn set_enabled(&mut self, id: &CanonicalPluginId, enabled: bool) {
        self.plugins.entry(id.to_string()).or_default().enabled = Some(enabled);
    }

    pub fn settings_for(&self, id: &CanonicalPluginId) -> ControlValues {
        self.plugins
            .get(&id.to_string())
            .map(|cfg| cfg.settings.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_luau_scorer_manifest() {
        let raw = r#"
id = "warm-score"
version = "0.1.0"
runtime = "luau"
entry = "main.lua"
host_api = "^1"

[[enrichers]]
id = "warm"
accepts = [{ role = "thumbnail", mime = ["image/*"] }, { role = "primary", mime = ["image/*"] }]
requires_facets = ["std.width", "std.height"]
provides = ["score:warm"]
"#;
        let manifest = PluginManifest::parse_toml(raw).unwrap();
        assert_eq!(manifest.id, "warm-score");
        assert_eq!(manifest.roles(), vec![PluginRole::Enricher]);
        assert!(!manifest.os_trusted());
        assert_eq!(manifest.enrichers[0].accepts.len(), 2);
    }

    #[test]
    fn rejects_transitive_path_dependencies_and_parent_traversal_entry() {
        let bad_dep = r#"
id = "demo"
version = "0.1.0"
runtime = "rust"
entry = "bin/demo"
host_api = "^1"
[dependencies]
"path:/tmp/other" = { version = "^1" }
"#;
        assert!(PluginManifest::parse_toml(bad_dep).is_err());

        let bad_entry = r#"
id = "demo"
version = "0.1.0"
runtime = "luau"
entry = "../escape.lua"
host_api = "^1"
"#;
        assert!(PluginManifest::parse_toml(bad_entry).is_err());
    }
}
