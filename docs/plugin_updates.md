# Updating bundled plugins

The official plugins under `plugins/` ship with the host as `builtin:<name>`.
A bundled plugin whose manifest declares an `update_source` can also be
updated on its own, from the GitHub releases of that repository, without
updating the viewer:

```toml
update_source = "github.com/poipoi300/Mixed-Media-Spatial-Renderer//plugins/shapes"
```

`update_source` must be a `github.com/<owner>/<repo>[//<subdir>]` repository.
Only the copy bundled with the host decides where updates come from; a
downloaded release cannot redirect it.

## How a host updates a bundled plugin

**Check updates** in **Plugins**, or resolving `builtin:<name>`, lists the
release tags of the update source (`plugins/<name>/v<semver>` for a plugin in
a subdirectory). A release is offered only when it is newer than the version
running now, supports this host API and platform, is not yanked, declares the
same plugin id, and its dependencies resolve. The plan names every new
permission, and nothing installs until it is approved.

The update keeps the plugin's `builtin:<name>` id, alias, enabled state,
settings and saved arrangements. It is installed like any GitHub plugin: the
pinned commit is fetched, the new version is started next to the running one
and checked, its data directory starts as a copy of the running version's
data, and the lockfile changes in one atomic step.

- **Rollback** returns to the previous lockfile: the earlier update, or the
  bundled copy with its own untouched data.
- **Uninstall** removes the update and returns to the bundled copy. A bundled
  plugin that was never updated cannot be uninstalled.
- When a newer viewer bundles a version at least as new as an installed
  update, the bundled copy runs and the update is ignored, so upgrading the
  viewer never downgrades a plugin.

## Releasing a plugin

Releases are cut from this repository with the **Release plugins** workflow
(`.github/workflows/release-plugins.yml`). Tags are created once and never
moved or deleted, and history is never rewritten.

1. Bump `version` in `plugins/<name>/spatial-plugin.toml` and push the commit.
2. Run **Release plugins** by hand with the tag you are about to create, such
   as `plugins/shapes/v0.2.0`. It checks that the tag matches the manifest,
   builds the plugin for Linux (`x86_64-unknown-linux-gnu`) and Windows
   (`x86_64-pc-windows-msvc`), records build provenance, and attaches the
   binaries, archives, `SHA256SUMS.txt`, `BUILD_COMMIT` and `assets.toml` to a
   draft release.
3. Copy the `[[assets]]` entries from `assets.toml` into the manifest, commit,
   tag that commit with the same tag and push the tag.
4. The tag run checks the draft's files against `SHA256SUMS.txt`, checks that
   the tagged commit descends from `BUILD_COMMIT` and differs from it only by
   pinning exactly the `[[assets]]` of `assets.toml`, publishes the release and
   checks that each pinned address resolves.

A tag whose manifest pins no assets is refused: the official plugins share
crates with the rest of the workspace, so hosts cannot build them from
source. Hosts download the pinned binary for their platform and verify its
digest, so installing an official update needs no compiler. On Windows the
binary is saved and started as `<entry>.exe`.
