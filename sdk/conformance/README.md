# Cross-Language Plugin Conformance Suite

Shared golden wire fixtures, minimal packaged example plugins, and a reusable
conformance runner for out-of-process Mixed-Media-Spatial-Renderer plugins.

## Contents

- `fixtures/golden_frames.json`: Golden length-prefixed JSON-RPC 2.0 and binary
  attachment frames matching `spatial_plugin_protocol` byte-for-byte.
- `fixtures/images/`: Synthetic minimal JPEG files (`exif_camera.jpg` and
  `no_exif.jpg`).
- `examples/python-exif/`: Minimal Python EXIF camera model enricher using
  `spatial-plugin-sdk` and Python stdlib only.
- `examples/python-conformance/`: Full Python conformance plugin (enricher,
  layout with binary attachments, cancellation, and poison crash hook).
- `examples/go-aspect/`: Minimal Go aspect-ratio enricher using `spatialplugin`.
- `examples/go-conformance/`: Full Go conformance plugin (enricher, layout with
  binary attachments, cancellation, and poison crash hook).
- `examples/luau-warm-score/`: Minimal sandboxed Luau enricher fixture.
- `examples/rust-conformance/`: Standalone Cargo package covering enrichment,
  binary layout attachments, cancellation, and the poison crash hook.
- `run_conformance.py`: Stdlib-only runner exercising both Unix `SPATIAL_HOST_FD`
  and TCP `SPATIAL_HOST_ADDR` + `SPATIAL_HOST_TOKEN` (`plugin.auth`) transports.
  It also loads one plugin per runtime in `spatial_host` and checks that the
  fixture images appear in a completed catalog stream.

## Usage

From the renderer repository root, run the packaged Python, Go, Luau, and Rust
suite with Python 3.12+, Go, and Cargo. The runner builds and stages plugins in
a temporary directory.

```bash
python3 sdk/conformance/run_conformance.py
```

Pass `--host-bin /path/to/spatial_host` or set `SPATIAL_HOST_BIN` to reuse a host
binary without rebuilding. Otherwise the runner runs
`cargo build --locked --bin spatial_host` into the workspace target directory
(honoring `CARGO_TARGET_DIR`) so the binary stays current. Use `--transport tcp`
on systems without Unix file descriptor passing.

Run against any external plugin binary (Rust, Python, Go, or Luau worker):

```bash
python3 sdk/conformance/run_conformance.py \
  --plugin-cmd "/path/to/plugin --flag" \
  --plugin-dir /path/to/plugin-dir \
  --mode full
```
