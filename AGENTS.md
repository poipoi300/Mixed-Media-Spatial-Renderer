<!-- cargo-recast -->
## Live Rust development

- Run `cargo recast status --json` before editing. Use the same Git
  repository as the session owner. A separate clone has its own session.
  With no session, run the usual scoped Cargo checks.
- One owner launches the viewer from a clean `main` checkout with
  `python3 scripts/launch_viewer.py host --recast --follow main` from
  this directory. For a standalone checkout, add `--poll-remote origin`
  to fetch trusted merges every five seconds. Omit both follow and
  polling options for local edits on save.
- The launcher starts Spatial Host and runs
  `cargo recast --locked -p spatial_viewer --bin spatial_viewer`
  with the viewer's connection arguments. Only the viewer binary is
  live. Changes to linked crates such as `spatial_viewer_ui` need an
  explicit rebuild. Host and plugin updates also need a separate build.
- Edit named function and ordinary method bodies, including concrete
  trait implementations on local types. Add free helpers in existing
  modules. Pass state as an argument. New methods need a fresh
  name on a local non-generic type. Prefer full paths or function-local
  `use`. Keep host types, signatures and module boundaries stable.
- Keep state in the host and update behavior in small named functions.
  Keep field IDs stable and document defaults on accessors. Supply a
  migration or fallback for changed types and removed pages.
- Run `cargo recast check --json` in your worktree before handoff and
  again if main advances. Read the result even on failure. Correct the
  reported source or retry after an activation. Report the attempted and
  running revisions, error and suggestion if blocked.
- When safe, exercise the change with
  `cargo recast preview --timeout-ms 5000 -- ARGS`. The viewer has no
  live checkpoint. Use an isolated display, audio, data directory
  and test host. Previews share the filesystem and external services.
  Never point a preview at a user's live catalogs or saves.
- Do not start a second watcher or restart the live app on a failed
  check. Report a rebuild boundary to the session owner. Keep running
  the project's required tests before delivery.
- After a merge, confirm the running commit and PID with
  `cargo recast status --json`. Verify the behavior and relevant state
  in that same process. Keep the latest result or a bounded log.
<!-- /cargo-recast -->

Changes reach `main` through a pull request with green CI, never by a direct
push. See [Contributing](README.md#contributing).

Before handoff, run `python3 scripts/check.py`: CI's Rust checks plus Windows
clippy (name checks to run only those). In a fresh worktree it can take over ten
minutes and 20 GB of memory, so run it in the background under a memory cap. If
CI's tests fail but these pass, repeat them with `--cargo-test`.

Before handing over a change to the 3D scene, run its matching scene with
`python3 scripts/drive.py <scene>` ([scene driver](docs/scene_driver.md)) and
look at the captures.

## Input rules

- Never capture right click (`Action::Look` / `MouseButton::Right`) in UI
  panels, in-world surfaces (such as the 3D Discover gallery, live windows,
  or video controls), or plugins while the 3D scene is live. Right-drag
  camera look is built-in viewer behavior everywhere, including while
  hovering or holding left click over an interactive surface.
- One module, `spatial_viewer`'s `scene_pointer`, decides once per frame who has
  the pointer in the 3D scene. Everything else reads `ScenePointer`: never cast
  a cursor ray, read the left button or the wheel, or ask what is in front (a
  test fails on it). A new in-world surface carries a `PointerSurface`, and
  then takes the pointer from whatever is behind it.
- A frame has at most one press or release, in the order they came
  (`InputFrames`). The interface reads the mouse's buttons through
  `UiPointerInput`, and what makes input up sends it as `WindowEvent`s before
  `InputFrameSystems` (a test fails on raw reads and writes of either).
- In-world surfaces that open a context menu or run a secondary-click action
  must act on `ScenePointer::right_clicked` (a release with pointer motion below
  the look-drag threshold), never raw right-button press events.
- Only fullscreen modal overlays that pause the world (`UiInputCapture::menu_open`,
  such as the pause menu or the 2D Discover overlay) suspend right-drag camera
  look.

## Image and thumbnail quality rules

- Never degrade images through ad-hoc low-quality thumbnail paths: no box
  filters, no gamma-space Lanczos/bilinear downscales, no lossy 4:2:0 JPEG
  re-encoding or double-JPEG generation loss, no `ultra_fast` BC7 compression
  on preview/review UI tiles, and no 1-tap bilinear surface mipmaps.
- Serve unmodified originals whenever the source already fits the requested
  size. When downscaling or mipmap generation is required (oversized originals,
  video posters, or GPU mip chains), every path must be perceptually identical
  to the original: use the shared linear-light premultiplied-alpha anti-ringed
  resampler (`spatial_api::resample`), lossless encoding (`Rgba8UnormSrgb` on
  GPU, lossless PNG on disk), and linear-light anti-ringed GPU mipmaps with
  high-anisotropy trilinear sampling.
