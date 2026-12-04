"""Does a prefix of a .splat file actually render the whole image?

The splat renderer's level of detail is "draw the first K gaussians and stop".
That is only valid if the encoder really did sort by contribution, so this
renders several prefixes of a real sidecar and reports PSNR against the source.
A prefix that renders a partial image -- a corner, or a few blobs -- means the
ordering is wrong and distant billboards would be visibly broken.

Usage:
    python verify_lod.py <image> <image>.splat
"""

import math
import struct
import sys

import numpy as np
from PIL import Image

HEADER = "<4sHHIHHffI"
HEADER_BYTES = 32
FIELDS = 9


def read_splat(path):
    raw = open(path, "rb").read()
    magic, version, stride, count, width, height, quality, mse, _crc = struct.unpack_from(HEADER, raw, 0)
    assert magic == b"SPLT", f"not a splat file: {magic!r}"
    records = np.frombuffer(raw[HEADER_BYTES : HEADER_BYTES + count * stride], dtype=np.float16).reshape(count, FIELDS)
    return records.astype(np.float32), (width, height), quality, mse


def render(gaussians, width, height):
    """Normalized weighted average, matching fit.wgsl and the renderer."""
    ys, xs = np.mgrid[0:height, 0:width]
    xs = xs + 0.5
    ys = ys + 0.5
    numerator = np.zeros((height, width, 3), dtype=np.float64)
    denominator = np.zeros((height, width, 1), dtype=np.float64)

    # Geometry is stored normalized, so it is scaled back into this grid.
    longest = max(width, height)
    for norm_x, norm_y, log_sx, log_sy, rot, red, green, blue, opacity in gaussians:
        mean_x = norm_x * width
        mean_y = norm_y * height
        sx = min(max(math.exp(log_sx) * longest, 0.35), 64.0)
        sy = min(max(math.exp(log_sy) * longest, 0.35), 64.0)
        # Only the 3-sigma window matters; evaluating the full image per
        # gaussian would take hours for 18k of them.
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

    return numerator / np.maximum(denominator, 1e-8)


def srgb_to_linear(value):
    return np.where(value <= 0.04045, value / 12.92, ((value + 0.055) / 1.055) ** 2.4)


def main():
    image_path, splat_path = sys.argv[1], sys.argv[2]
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

    print(f"{splat_path}")
    print(f"  {len(gaussians)} gaussians, source {src_w}x{src_h}, quality {quality:.3f}")
    print(f"  encoder-reported PSNR: {10 * math.log10(1 / max(stored_mse, 1e-12)):.2f} dB")
    print()
    print("  prefix   gaussians   coverage    PSNR")

    for fraction in (0.05, 0.10, 0.25, 0.50, 1.00):
        count = max(1, int(len(gaussians) * fraction))
        rendered = render(gaussians[:count], width, height)
        mse = float(np.mean((rendered - target) ** 2))
        psnr = 10 * math.log10(1 / max(mse, 1e-12))
        # Coverage: the share of pixels any gaussian actually reaches. A
        # correctly ordered file covers the whole frame even at 5%.
        covered = float(np.mean(rendered.sum(axis=2) > 1e-6))
        print(f"  {fraction:6.0%} {count:11d} {covered:10.1%} {psnr:7.2f} dB")


if __name__ == "__main__":
    main()
