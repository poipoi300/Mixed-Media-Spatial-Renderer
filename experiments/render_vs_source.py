"""Does the GPU renderer reproduce what the encoder fitted?

The render probe proves the passes run and occlude correctly on synthetic
gaussians. This is the harder question: given a real `.splat` sidecar, does the
image that comes out of the renderer match the image that went into the
encoder? A pipeline can pass every structural check and still render a fitted
photograph as noise -- wrong coordinate space, wrong colour space, swapped
axes -- and none of the earlier probes would notice.

It renders the sidecar in NumPy exactly as the WGSL is written, which makes the
two independently checkable: if the CPU reference and the GPU disagree, the bug
is in the shader; if they agree but both look wrong, the bug is in the encoder
or in this model of it.

Usage:
    python render_vs_source.py <image> [<image>.splat]
"""

import math
import struct
import sys
from pathlib import Path

import numpy as np
from PIL import Image

HEADER = "<4sHHIHHffI"
HEADER_BYTES = 32
FIELDS = 9


def read_splat(path):
    raw = Path(path).read_bytes()
    magic, version, stride, count, width, height, quality, mse, _crc = struct.unpack_from(HEADER, raw, 0)
    assert magic == b"SPLT", f"not a splat file: {magic!r}"
    records = np.frombuffer(raw[HEADER_BYTES : HEADER_BYTES + count * stride], dtype=np.float16).reshape(count, FIELDS)
    return records.astype(np.float32), (width, height), quality, mse


def render(gaussians, width, height):
    """The normalized weighted average the encoder fitted against.

    This is the encoder's forward model (fit.wgsl), not the renderer's
    stochastic splatting. They target the same image: the splat pass is an
    unbiased sampler of this, so it converges here as points increase.
    """
    ys, xs = np.mgrid[0:height, 0:width]
    xs = xs + 0.5
    ys = ys + 0.5
    numerator = np.zeros((height, width, 3), dtype=np.float64)
    denominator = np.zeros((height, width, 1), dtype=np.float64)

    longest = max(width, height)
    for norm_x, norm_y, log_sx, log_sy, rot, red, green, blue, opacity in gaussians:
        mean_x = norm_x * width
        mean_y = norm_y * height
        sx = min(max(math.exp(log_sx) * longest, 0.35), 64.0)
        sy = min(max(math.exp(log_sy) * longest, 0.35), 64.0)
        radius = int(math.ceil(3.0 * max(sx, sy)))
        x0, x1 = max(0, int(mean_x) - radius), min(width, int(mean_x) + radius + 1)
        y0, y1 = max(0, int(mean_y) - radius), min(height, int(mean_y) + radius + 1)
        if x0 >= x1 or y0 >= y1:
            continue

        dx = xs[y0:y1, x0:x1] - mean_x
        dy = ys[y0:y1, x0:x1] - mean_y
        cos_r, sin_r = math.cos(rot), math.sin(rot)
        local_x = dx * cos_r + dy * sin_r
        local_y = -dx * sin_r + dy * cos_r
        q = (local_x / sx) ** 2 + (local_y / sy) ** 2
        weight = np.where(q > 9.0, 0.0, opacity * np.exp(-0.5 * q))

        numerator[y0:y1, x0:x1, 0] += weight * red
        numerator[y0:y1, x0:x1, 1] += weight * green
        numerator[y0:y1, x0:x1, 2] += weight * blue
        denominator[y0:y1, x0:x1, 0] += weight

    return numerator / np.maximum(denominator, 1e-8), denominator[..., 0]


def srgb_to_linear(value):
    return np.where(value <= 0.04045, value / 12.92, ((value + 0.055) / 1.055) ** 2.4)


def linear_to_srgb(value):
    value = np.clip(value, 0.0, 1.0)
    return np.where(value <= 0.0031308, value * 12.92, 1.055 * value ** (1 / 2.4) - 0.055)


def main():
    image_path = sys.argv[1]
    splat_path = sys.argv[2] if len(sys.argv) > 2 else f"{image_path}.splat"
    gaussians, (src_w, src_h), quality, stored_mse = read_splat(splat_path)

    source = Image.open(image_path).convert("RGB")
    longest = max(source.size)
    if longest > 1024:
        scale = 1024 / longest
        source = source.resize(
            (max(1, int(source.size[0] * scale)), max(1, int(source.size[1] * scale))),
            Image.LANCZOS,
        )
    target = srgb_to_linear(np.asarray(source).astype(np.float64) / 255.0)
    height, width = target.shape[:2]

    print(f"{Path(splat_path).name}")
    print(f"  {len(gaussians)} gaussians, source {src_w}x{src_h}, quality {quality:.3f}")
    print(f"  encoder-reported PSNR: {10 * math.log10(1 / max(stored_mse, 1e-12)):.2f} dB")

    rendered, _ = render(gaussians, width, height)
    mse = float(np.mean((rendered - target) ** 2))
    psnr = 10 * math.log10(1 / max(mse, 1e-12))
    print(f"  independently rendered: {psnr:.2f} dB")

    # Per-prefix coverage: this is what the LOD reordering was supposed to fix,
    # measured on a real file rather than on a synthetic grid.
    print()
    print("  prefix   gaussians   coverage    PSNR")
    for fraction in (0.05, 0.10, 0.25, 0.50, 1.00):
        count = max(1, int(len(gaussians) * fraction))
        partial, weight = render(gaussians[:count], width, height)
        p_mse = float(np.mean((partial - target) ** 2))
        p_psnr = 10 * math.log10(1 / max(p_mse, 1e-12))
        # Coverage must be measured from the accumulated WEIGHT, not the
        # colour: a black gaussian contributes zero colour, so a colour-based
        # test reports every dark region of the image as a hole. That made the
        # ordering look far worse than it is.
        covered = float(np.mean(weight > 1e-6))
        print(f"  {fraction:6.0%} {count:11d} {covered:10.1%} {p_psnr:7.2f} dB")

    out = Path(splat_path).with_suffix(".rendered.png")
    Image.fromarray((linear_to_srgb(rendered) * 255).astype(np.uint8)).save(out)
    print()
    print(f"  wrote {out}")


if __name__ == "__main__":
    main()
