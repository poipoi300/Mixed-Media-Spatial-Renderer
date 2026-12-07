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
- `run_conformance.py`: Stdlib-only runner exercising both Unix `SPATIAL_HOST_FD`
  and TCP `SPATIAL_HOST_ADDR` + `SPATIAL_HOST_TOKEN` (`plugin.auth`) transports.

## Usage

Run the full packaged suite (builds Go binaries into a temp directory):

```bash
python3 viewer/sdk/conformance/run_conformance.py
```

Run against any external plugin binary (Rust, Python, Go, or Lua worker):

```bash
python3 viewer/sdk/conformance/run_conformance.py \
  --plugin-cmd "/path/to/plugin --flag" \
  --plugin-dir /path/to/plugin-dir \
  --mode full
```
