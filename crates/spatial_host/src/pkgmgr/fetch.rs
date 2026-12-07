//! Plugin sources: specifier parsing, remote tag listing, pinned sparse
//! checkouts and checked release-asset downloads.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use semver::{Version, VersionReq};
use sha2::{Digest, Sha256};
use spatial_plugin_protocol::CanonicalPluginId;
use walkdir::WalkDir;

use super::lockfile::{id_hash, MANIFEST};

const GIT_TIMEOUT: Duration = Duration::from_secs(120);
const ASSET_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_ASSET_BYTES: u64 = 1024 * 1024 * 1024;

/// A parsed install request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    pub id: CanonicalPluginId,
    pub req: VersionReq,
}

/// Parses `owner/repo[@ref]` or `owner/repo//subdir[@ref]`. A ref is a release
/// version (`1.2.0`, `v1.2.0`) or a SemVer range (`^1`).
pub fn parse_spec(raw: &str) -> Result<Spec> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("Enter a plugin as owner/repo or owner/repo//subdir");
    }
    if raw.starts_with("builtin:") {
        bail!(
            "Built-in plugins ship with the host and cannot be installed or replaced from GitHub"
        );
    }
    if raw.starts_with("path:") {
        bail!(
            "Local path plugins are registered with --path-plugin at launch; \
             the package manager only installs GitHub plugins"
        );
    }
    let (location, reference) = match raw.rsplit_once('@') {
        Some((location, reference)) if !reference.is_empty() && !location.is_empty() => {
            (location, Some(reference))
        }
        Some(_) => bail!("Missing version after `@`"),
        None => (raw, None),
    };
    let qualified = if location.starts_with("github.com/")
        || location.starts_with("https://github.com/")
        || location.starts_with("github:")
    {
        location.to_owned()
    } else {
        format!("github:{location}")
    };
    if location.ends_with("//") {
        bail!("The subdirectory after `//` must not be empty");
    }
    let id = CanonicalPluginId::parse(&qualified).map_err(|error| anyhow!("{error}"))?;
    if !matches!(id, CanonicalPluginId::GitHub { .. }) {
        bail!("Only GitHub plugins can be installed");
    }
    let req = match reference {
        None => VersionReq::STAR,
        Some(reference) => {
            let trimmed = id
                .subdir()
                .and_then(|subdir| reference.strip_prefix(&format!("{subdir}/")))
                .unwrap_or(reference);
            let bare = trimmed.strip_prefix('v').unwrap_or(trimmed);
            match Version::parse(bare) {
                Ok(version) => VersionReq::parse(&format!("={version}"))?,
                Err(_) => VersionReq::parse(trimmed).map_err(|_| {
                    anyhow!("Unknown version `{reference}`; use a release such as 1.2.0 or a range such as ^1")
                })?,
            }
        }
    };
    Ok(Spec { id, req })
}

/// One release tag of a plugin repository, resolved to its commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteTag {
    pub tag: String,
    pub sha: String,
}

/// Read access to a plugin repository, enough to resolve versions.
pub trait PluginSource: Send + Sync {
    /// Every tag of the repository with the commit it points at.
    fn tags(&self, id: &CanonicalPluginId) -> Result<Vec<RemoteTag>>;
    /// The raw `spatial-plugin.toml` of `id` at commit `sha`.
    fn manifest(&self, id: &CanonicalPluginId, sha: &str) -> Result<String>;
}

/// A plugin source that can also materialize files.
pub trait RepoFetcher: PluginSource {
    /// Checks out commit `sha` (only `id`'s subdirectory for a monorepo
    /// plugin) into `dest` without git metadata.
    fn checkout(&self, id: &CanonicalPluginId, sha: &str, dest: &Path) -> Result<()>;
    /// Downloads a release asset to `dest`, returning only when its SHA-256
    /// equals `sha256`.
    fn download_asset(&self, url: &str, dest: &Path, sha256: &str) -> Result<()>;
    /// Whether a manifest's asset URL may be used by this fetcher.
    fn accepts_asset_url(&self, url: &str) -> bool {
        url.starts_with("https://")
    }
}

#[derive(Debug, Clone)]
enum Remote {
    GitHub,
    Local(PathBuf),
}

/// Fetches through the system `git`. Production use is restricted to
/// `https://github.com`.
#[derive(Debug, Clone)]
pub struct GitFetcher {
    remote: Remote,
    cache: PathBuf,
}

impl GitFetcher {
    /// The only constructor production code uses.
    pub fn github(state: &Path) -> Self {
        Self {
            remote: Remote::GitHub,
            cache: state.join("cache").join("git"),
        }
    }

    /// Serves `owner/repo` from `<root>/<owner>/<repo>.git` over `file://`
    /// and accepts plain-HTTP assets, so tests run without a network.
    #[doc(hidden)]
    pub fn with_local_remotes(root: impl Into<PathBuf>, state: &Path) -> Self {
        Self {
            remote: Remote::Local(root.into()),
            cache: state.join("cache").join("git"),
        }
    }

    fn repo(id: &CanonicalPluginId) -> Result<(&str, &str)> {
        match id {
            CanonicalPluginId::GitHub { owner, repo, .. } => Ok((owner, repo)),
            _ => bail!("{id} is not a GitHub plugin"),
        }
    }

    fn url(&self, id: &CanonicalPluginId) -> Result<String> {
        let (owner, repo) = Self::repo(id)?;
        Ok(match &self.remote {
            Remote::GitHub => format!("https://github.com/{owner}/{repo}.git"),
            Remote::Local(root) => {
                format!("file://{}/{owner}/{repo}.git", root.display())
            }
        })
    }

    fn git(&self, cwd: Option<&Path>, args: &[&str]) -> Result<String> {
        let mut command = Command::new("git");
        for variable in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
        ] {
            command.env_remove(variable);
        }
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            .env(
                "GIT_ALLOW_PROTOCOL",
                match self.remote {
                    Remote::GitHub => "https",
                    Remote::Local(_) => "https:file",
                },
            )
            .args(["-c", "core.hooksPath=", "-c", "advice.detachedHead=false"])
            .args(args);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let output = output_with_timeout(command, GIT_TIMEOUT)
            .with_context(|| format!("Run git {}", args.first().copied().unwrap_or_default()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("{}", explain_git_failure(args, &stderr));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn promisor_repo(&self, repo: &Path, url: &str, bare: bool) -> Result<()> {
        fs::create_dir_all(repo)?;
        if bare {
            self.git(Some(repo), &["init", "--bare", "--quiet"])?;
        } else {
            self.git(Some(repo), &["init", "--quiet"])?;
        }
        self.git(Some(repo), &["remote", "add", "origin", url])?;
        for (key, value) in [
            ("core.repositoryformatversion", "1"),
            ("extensions.partialClone", "origin"),
            ("remote.origin.promisor", "true"),
            ("remote.origin.partialclonefilter", "blob:none"),
        ] {
            self.git(Some(repo), &["config", key, value])?;
        }
        Ok(())
    }

    fn fetch_commit(&self, repo: &Path, sha: &str) -> Result<()> {
        let filtered = [
            "fetch",
            "--quiet",
            "--depth=1",
            "--filter=blob:none",
            "origin",
            sha,
        ];
        if self.git(Some(repo), &filtered).is_ok() {
            return Ok(());
        }
        self.git(
            Some(repo),
            &["fetch", "--quiet", "--depth=1", "origin", sha],
        )
        .map(drop)
    }
}

fn explain_git_failure(args: &[&str], stderr: &str) -> String {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("could not read username")
        || lower.contains("terminal prompts disabled")
        || lower.contains("authentication failed")
        || lower.contains("repository not found")
    {
        return "The repository was not found or is private. For a private repository, sign in \
                with `gh auth login` and `gh auth setup-git` so git can authenticate without \
                prompting."
            .to_owned();
    }
    format!(
        "git {} failed: {}",
        args.first().copied().unwrap_or_default(),
        stderr.trim()
    )
}

/// Runs `command` to completion, killing it when `timeout` passes.
pub fn output_with_timeout(mut command: Command, timeout: Duration) -> Result<Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(child.stdout.take().map(|pipe| Box::new(pipe) as _));
    let stderr = drain(child.stderr.take().map(|pipe| Box::new(pipe) as _));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Timed out after {} seconds", timeout.as_secs());
        }
        thread::sleep(Duration::from_millis(20));
    };
    Ok(Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

/// Parses `git ls-remote --tags` output; an annotated tag's peeled commit
/// wins over the tag object itself.
pub fn parse_ls_remote(output: &str) -> Vec<RemoteTag> {
    let mut tags: BTreeMap<String, String> = BTreeMap::new();
    let mut peeled: BTreeMap<String, String> = BTreeMap::new();
    for line in output.lines() {
        let Some((sha, name)) = line.split_once('\t') else {
            continue;
        };
        let Some(tag) = name.strip_prefix("refs/tags/") else {
            continue;
        };
        if sha.len() != 40 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        match tag.strip_suffix("^{}") {
            Some(tag) => peeled.insert(tag.to_owned(), sha.to_ascii_lowercase()),
            None => tags.insert(tag.to_owned(), sha.to_ascii_lowercase()),
        };
    }
    tags.extend(peeled);
    tags.into_iter()
        .map(|(tag, sha)| RemoteTag { tag, sha })
        .collect()
}

fn is_commit(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl PluginSource for GitFetcher {
    fn tags(&self, id: &CanonicalPluginId) -> Result<Vec<RemoteTag>> {
        let url = self.url(id)?;
        Ok(parse_ls_remote(
            &self.git(None, &["ls-remote", "--tags", "--quiet", &url])?,
        ))
    }

    fn manifest(&self, id: &CanonicalPluginId, sha: &str) -> Result<String> {
        if !is_commit(sha) {
            bail!("Invalid commit `{sha}`");
        }
        let (owner, repo) = Self::repo(id)?;
        let cache = self
            .cache
            .join(id_hash(&CanonicalPluginId::github(owner, repo, None)?));
        if !cache.join("HEAD").exists() {
            self.promisor_repo(&cache, &self.url(id)?, true)?;
        }
        let object = format!("{sha}^{{commit}}");
        if self
            .git(Some(&cache), &["cat-file", "-e", &object])
            .is_err()
        {
            self.fetch_commit(&cache, sha)?;
        }
        let path = match id.subdir() {
            Some(subdir) => format!("{sha}:{subdir}/{MANIFEST}"),
            None => format!("{sha}:{MANIFEST}"),
        };
        self.git(Some(&cache), &["show", &path])
            .with_context(|| format!("{id} has no {MANIFEST} at {}", &sha[..12]))
    }
}

impl RepoFetcher for GitFetcher {
    fn accepts_asset_url(&self, url: &str) -> bool {
        url.starts_with("https://")
            || (matches!(self.remote, Remote::Local(_)) && url.starts_with("http://"))
    }

    fn checkout(&self, id: &CanonicalPluginId, sha: &str, dest: &Path) -> Result<()> {
        if !is_commit(sha) {
            bail!("Invalid commit `{sha}`");
        }
        self.promisor_repo(dest, &self.url(id)?, false)?;
        if let Some(subdir) = id.subdir() {
            self.git(Some(dest), &["sparse-checkout", "init", "--cone"])?;
            self.git(Some(dest), &["sparse-checkout", "set", subdir])?;
        }
        self.fetch_commit(dest, sha)?;
        self.git(Some(dest), &["checkout", "--quiet", "--detach", sha])?;
        let head = self.git(Some(dest), &["rev-parse", "HEAD"])?;
        if head.trim() != sha {
            bail!("Checked out {} instead of {sha}", head.trim());
        }
        fs::remove_dir_all(dest.join(".git")).context("Remove git metadata")?;
        verify_tree(dest)
    }

    fn download_asset(&self, url: &str, dest: &Path, sha256: &str) -> Result<()> {
        let allow_http = matches!(self.remote, Remote::Local(_));
        let scheme_ok = url.starts_with("https://") || (allow_http && url.starts_with("http://"));
        if !scheme_ok {
            bail!("Release assets must be downloaded over https: {url}");
        }
        let anonymous = download(url, None, dest);
        let actual = match anonymous {
            Ok(digest) => digest,
            Err(Rejected::Status(code @ (401 | 403 | 404))) if is_github_host(url) => {
                let token = github_token().ok_or_else(|| {
                    anyhow!(
                        "The asset answered {code}. For a private release, sign in with \
                         `gh auth login` so the host can read it."
                    )
                })?;
                download(url, Some(&token), dest).map_err(|error| anyhow!("{error}"))?
            }
            Err(error) => return Err(anyhow!("{error}")),
        };
        if !actual.eq_ignore_ascii_case(sha256) {
            let _ = fs::remove_file(dest);
            bail!("Release asset digest mismatch: expected {sha256}, downloaded {actual}");
        }
        set_executable(dest)?;
        Ok(())
    }
}

fn is_github_host(url: &str) -> bool {
    ["https://github.com/", "https://api.github.com/"]
        .iter()
        .any(|prefix| url.starts_with(prefix))
}

/// The user's GitHub token from the `gh` CLI. It is read only to download a
/// release asset and is never passed to a build or a plugin.
fn github_token() -> Option<String> {
    let mut command = Command::new("gh");
    command.args(["auth", "token"]);
    let output = output_with_timeout(command, Duration::from_secs(10)).ok()?;
    let token = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (output.status.success() && !token.is_empty()).then_some(token)
}

enum Rejected {
    Status(u16),
    Other(String),
}

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(code) => write!(f, "The asset server answered {code}"),
            Self::Other(message) => f.write_str(message),
        }
    }
}

fn download(url: &str, token: Option<&str>, dest: &Path) -> Result<String, Rejected> {
    let other =
        |error: &dyn std::fmt::Display| Rejected::Other(format!("Download failed: {error}"));
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(ASSET_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into();
    let mut request = agent.get(url).header("Accept", "application/octet-stream");
    if let Some(token) = token {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    let response = request.call().map_err(|error| other(&error))?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(Rejected::Status(status));
    }
    let mut reader = response.into_body().into_reader().take(MAX_ASSET_BYTES + 1);
    let mut file = fs::File::create(dest).map_err(|error| other(&error))?;
    let mut hasher = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = reader.read(&mut buffer).map_err(|error| other(&error))?;
        if count == 0 {
            break;
        }
        size += count as u64;
        if size > MAX_ASSET_BYTES {
            let _ = fs::remove_file(dest);
            return Err(Rejected::Other("The release asset is too large".to_owned()));
        }
        hasher.update(&buffer[..count]);
        file.write_all(&buffer[..count])
            .map_err(|error| other(&error))?;
    }
    file.sync_all().map_err(|error| other(&error))?;
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<()> {
    Ok(())
}

/// Resolves `.` and `..` without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Rejects a checkout in which a symbolic link leaves the tree.
pub fn verify_tree(root: &Path) -> Result<()> {
    let root = normalize(root);
    for entry in WalkDir::new(&root).follow_links(false) {
        let entry = entry?;
        if !entry.path_is_symlink() {
            continue;
        }
        let target = fs::read_link(entry.path())?;
        let parent = entry.path().parent().unwrap_or(&root);
        let resolved = if target.is_absolute() {
            normalize(&target)
        } else {
            normalize(&parent.join(&target))
        };
        if !resolved.starts_with(&root) {
            bail!(
                "{} is a symbolic link that leaves the plugin ({})",
                entry
                    .path()
                    .strip_prefix(&root)
                    .unwrap_or(entry.path())
                    .display(),
                target.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(raw: &str) -> Spec {
        parse_spec(raw).unwrap()
    }

    #[test]
    fn specs_name_repositories_subdirectories_and_versions() {
        let plain = spec("Owner/Repo");
        assert_eq!(plain.id.to_string(), "github.com/owner/repo");
        assert_eq!(plain.req, VersionReq::STAR);
        let sub = spec("owner/repo//tools/one@v1.2.3");
        assert_eq!(sub.id.to_string(), "github.com/owner/repo//tools/one");
        assert_eq!(sub.req, VersionReq::parse("=1.2.3").unwrap());
        assert_eq!(
            spec("owner/repo@1.2.3").req,
            VersionReq::parse("=1.2.3").unwrap()
        );
        assert_eq!(spec("owner/repo@^1").req, VersionReq::parse("^1").unwrap());
        assert_eq!(
            spec("owner/repo//tools/one@tools/one/v2.0.0").req,
            VersionReq::parse("=2.0.0").unwrap()
        );
        assert_eq!(
            spec("https://github.com/o/r.git@1.0.0").id.to_string(),
            "github.com/o/r"
        );
    }

    #[test]
    fn unsafe_or_unsupported_specs_are_refused_with_a_reason() {
        for (raw, needle) in [
            ("", "Enter a plugin"),
            ("builtin:shapes", "Built-in plugins"),
            ("path:/tmp/x", "--path-plugin"),
            ("owner", "owner/repo"),
            ("owner/repo//../escape", "subdirectory"),
            ("owner/repo//a/.git/b", "subdirectory"),
            ("owner/repo//a//b", "subdirectory"),
            ("owner/repo//", "subdirectory"),
            ("owner/repo@", "Missing version"),
            ("owner/repo@banana", "Unknown version"),
        ] {
            let error = parse_spec(raw).unwrap_err().to_string();
            assert!(error.contains(needle), "{raw}: {error}");
        }
    }

    #[test]
    fn ls_remote_prefers_the_peeled_commit_of_annotated_tags() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let c = "c".repeat(40);
        let output = format!(
            "{a}\trefs/tags/v1.0.0\n{b}\trefs/tags/v2.0.0\n{c}\trefs/tags/v2.0.0^{{}}\njunk\n{a}\trefs/heads/main\n"
        );
        assert_eq!(
            parse_ls_remote(&output),
            vec![
                RemoteTag {
                    tag: "v1.0.0".into(),
                    sha: a
                },
                RemoteTag {
                    tag: "v2.0.0".into(),
                    sha: c
                },
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_links_may_not_leave_the_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("plugin");
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::write(root.join("lib/real"), "x").unwrap();
        std::os::unix::fs::symlink("lib/real", root.join("inside")).unwrap();
        std::os::unix::fs::symlink("../real", root.join("lib/up-but-inside")).unwrap();
        verify_tree(&root).unwrap();
        std::os::unix::fs::symlink("../../etc/passwd", root.join("lib/out")).unwrap();
        assert!(verify_tree(&root)
            .unwrap_err()
            .to_string()
            .contains("leaves the plugin"));
        fs::remove_file(root.join("lib/out")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", root.join("abs")).unwrap();
        assert!(verify_tree(&root).is_err());
    }
}
