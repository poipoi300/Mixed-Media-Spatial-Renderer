"""Pictures as arrays, always scaled in linear light.

Both what a perfect viewer would show and the summary's own pictures are
resampled here, so neither makes the viewer look better or worse than it is.
"""

from __future__ import annotations

from collections.abc import Sequence
from pathlib import Path

import numpy as np
from PIL import Image

from .wayland import RawFrame

Pixels = np.ndarray  # height x width x 3, 8-bit sRGB
Linear = np.ndarray  # the same in linear light, 32-bit floats from 0 to 1

LUMA = np.array([0.2126, 0.7152, 0.0722], dtype=np.float32)


def _decoding() -> np.ndarray:
    value = np.arange(256, dtype=np.float64) / 255
    return np.where(value <= 0.04045, value / 12.92, ((value + 0.055) / 1.055) ** 2.4).astype(np.float32)


_TO_LINEAR = _decoding()


def to_linear(pixels: Pixels) -> Linear:
    return _TO_LINEAR[pixels]


def to_srgb(linear: Linear) -> Pixels:
    value = np.clip(linear, 0, 1)
    encoded = np.where(value <= 0.0031308, value * 12.92, 1.055 * value ** (1 / 2.4) - 0.055)
    return np.rint(encoded * 255).astype(np.uint8)


def from_screen(frame: RawFrame) -> Pixels:
    rows = np.frombuffer(frame.data, np.uint8).reshape(frame.height, frame.stride)
    pixels = rows[:, : frame.width * 4].reshape(frame.height, frame.width, 4)
    return pixels[:, :, :3].copy() if frame.rgb_order else pixels[:, :, 2::-1].copy()


def load(path: Path) -> Pixels:
    with Image.open(path) as image:
        return np.asarray(image.convert("RGB"))


def save(path: Path, pixels: Pixels) -> None:
    Image.fromarray(pixels).save(path, optimize=False, compress_level=4)


def resize(linear: Linear, width: int, height: int) -> Linear:
    """Lanczos in linear light."""
    size = (max(width, 1), max(height, 1))
    channels = [
        np.asarray(Image.fromarray(linear[:, :, channel]).resize(size, Image.Resampling.LANCZOS))
        for channel in range(linear.shape[2])
    ]
    return np.clip(np.stack(channels, axis=2), 0, 1)


def fit(pixels: Pixels, width: int, height: int) -> Pixels:
    """`pixels` shrunk to fit inside a box; one that fits already is untouched."""
    scale = min(width / pixels.shape[1], height / pixels.shape[0])
    if scale >= 1:
        return pixels
    return to_srgb(resize(to_linear(pixels), round(pixels.shape[1] * scale), round(pixels.shape[0] * scale)))


def homography(source: Sequence[Sequence[float]], target: Sequence[Sequence[float]]) -> np.ndarray:
    """The 3x3 matrix that takes four `source` points to four `target` points."""
    rows, values = [], []
    for (x, y), (u, v) in zip(source, target, strict=True):
        rows += [[x, y, 1, 0, 0, 0, -u * x, -u * y], [0, 0, 0, x, y, 1, -v * x, -v * y]]
        values += [u, v]
    return np.append(np.linalg.solve(np.array(rows, float), np.array(values, float)), 1).reshape(3, 3)


def box_of(corners: Sequence[Sequence[float]], width: int, height: int) -> tuple[int, int, int, int]:
    """The whole pixels around `corners`, inside the window: left, top, right, bottom."""
    points = np.array(corners, float)
    left, top = np.floor(points.min(axis=0)).astype(int)
    right, bottom = np.ceil(points.max(axis=0)).astype(int)
    return max(int(left), 0), max(int(top), 0), min(int(right), width), min(int(bottom), height)


def inside(corners: Sequence[Sequence[float]], box: tuple[int, int, int, int], inset: float = 0) -> np.ndarray:
    """Which pixels of `box` lie in a convex outline, at least `inset` from its sides."""
    left, top, right, bottom = box
    x, y = np.meshgrid(np.arange(left, right) + 0.5, np.arange(top, bottom) + 0.5)
    points = np.array(corners, float)
    following = np.roll(points, -1, axis=0)
    area = np.sum(points[:, 0] * following[:, 1] - following[:, 0] * points[:, 1])
    kept = np.ones(x.shape, bool)
    for (ax, ay), (bx, by) in zip(points, following, strict=True):
        length = float(np.hypot(bx - ax, by - ay)) or 1
        across = ((bx - ax) * (y - ay) - (by - ay) * (x - ax)) / length
        kept &= across * np.sign(area) >= inset
    return kept


def ideal(original: Pixels, corners: Sequence[Sequence[float]], box: tuple[int, int, int, int]) -> Linear:
    """What a perfect renderer shows of `original` in `box`, in linear light.

    Args:
        original: The picture in its file.
        corners: Where its corners are on screen, from the top left clockwise.
        box: The screen pixels wanted.
    """
    points = np.array(corners, float)
    sides = np.linalg.norm(points - np.roll(points, -1, axis=0), axis=1)
    height, width = original.shape[:2]
    # Shrunk first to twice its size on screen, so nothing is skipped and
    # nothing softened; the last step to the pixel grid averages 3x3 points.
    scale = min(1.0, 2 * max((sides[0] + sides[2]) / 2 / width, (sides[1] + sides[3]) / 2 / height))
    source = to_linear(original)
    if scale < 1:
        source = resize(source, round(width * scale), round(height * scale))
    height, width = source.shape[:2]
    back = homography(points, [(0, 0), (width, 0), (width, height), (0, height)])
    left, top, right, bottom = box
    total = np.zeros((bottom - top, right - left, 3), np.float32)
    offsets = (1 / 6, 1 / 2, 5 / 6)
    for down in offsets:
        for across in offsets:
            x, y = np.meshgrid(np.arange(left, right) + across, np.arange(top, bottom) + down)
            mapped = np.tensordot(back, np.stack([x, y, np.ones_like(x)]), axes=1)
            u = np.clip(mapped[0] / mapped[2] - 0.5, 0, width - 1.001)
            v = np.clip(mapped[1] / mapped[2] - 0.5, 0, height - 1.001)
            column, row = u.astype(int), v.astype(int)
            fx, fy = (u - column)[..., None], (v - row)[..., None]
            upper = source[row, column] * (1 - fx) + source[row, np.minimum(column + 1, width - 1)] * fx
            next_row = np.minimum(row + 1, height - 1)
            lower = source[next_row, column] * (1 - fx) + source[next_row, np.minimum(column + 1, width - 1)] * fx
            total += (upper * (1 - fy) + lower * fy).astype(np.float32)
    return total / len(offsets) ** 2
