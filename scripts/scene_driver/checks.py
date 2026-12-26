"""Checks of what the screen shows, against what it should show.

Each returns a `Finding`: whether it holds, the numbers it went by, and for a
picture check the region it looked at. Thresholds are set by the tests in
`tests/test_scene_driver.py`, which feed each check a good and a bad picture.
"""

from __future__ import annotations

from collections.abc import Sequence
from dataclasses import dataclass

import numpy as np

from .pixels import LUMA, Pixels, box_of, ideal, inside, to_linear, to_srgb

Corners = Sequence[Sequence[float]]

# How alike the shown and the ideal picture must be, and how much of the
# ideal one's fine detail must be there. Another picture of the fixtures is at
# most 0.90 alike, and one drawn from half as many pixels as it covers keeps
# 0.72 to 0.76 of its detail.
MIN_LIKENESS = 0.95
MIN_SHARPNESS = 0.8
# Past this there is detail the original does not have: aliasing or ringing.
MAX_SHARPNESS = 1.2
# A picture whose pixels stray less than this from grey has no colours to compare.
GREY = 0.01
# Pixels around an ignored region that belong to it, such as its shadow.
IGNORED_RIM = 4
# WCAG's ratio for normal text.
MIN_CONTRAST = 4.5
# Colour steps (of 255) below which two pixels are the same to the eye.
SAME_STEPS = 3
# The share of a region that may still differ, for a stray edge pixel.
MAX_CHANGED = 0.0005
# The share that must differ for something to have visibly moved.
MIN_MOVED = 0.01


@dataclass(frozen=True)
class Finding:
    """What one check found."""

    holds: bool
    says: str
    region: tuple[int, int, int, int] | None = None


def _luminance(pixels: Pixels) -> np.ndarray:
    return to_linear(pixels) @ LUMA


def _detail(picture: np.ndarray, kept: np.ndarray) -> float:
    """The energy of the steps between neighbouring pixels, both inside `kept`."""
    across = np.diff(picture, axis=1)[kept[:, 1:] & kept[:, :-1]]
    down = np.diff(picture, axis=0)[kept[1:] & kept[:-1]]
    return float(np.sum(across**2) + np.sum(down**2))


def _offset(wanted: Pixels, got: Pixels, kept: Pixels) -> tuple[float, float]:
    """How far `got` is drawn from where `wanted` is, when that is under a pixel or so.

    Fine lines a fraction of a pixel aside look the same but compare badly.
    """
    down, across = np.gradient(wanted)
    slopes = np.stack([across[kept], down[kept], wanted[kept], np.ones(kept.sum())], axis=1)
    (x, y, contrast, _), *_ = np.linalg.lstsq(slopes, got[kept], rcond=None)
    if contrast <= 0:
        return 0.0, 0.0
    return float(-x / contrast), float(-y / contrast)


def _colour_likeness(wanted: Pixels, got: Pixels) -> float:
    """1 when every pixel leans to the same colour, by as much relative to the others."""
    leans = [pixels - (pixels @ LUMA)[:, None] for pixels in (wanted, got)]
    if float(np.sqrt(np.mean(leans[0] ** 2))) < GREY:
        return 1.0  # nothing to go by
    scale = float(np.sqrt(np.sum(leans[0] ** 2) * np.sum(leans[1] ** 2)))
    return float(np.sum(leans[0] * leans[1])) / scale if scale else 0.0


def matches_original(shown: Pixels, original: Pixels, corners: Corners) -> Finding:
    """The right picture is there, as sharp as its file allows at this size."""
    height, width = shown.shape[:2]
    box = box_of(corners, width, height)
    left, top, right, bottom = box
    if right - left < 8 or bottom - top < 8:
        return Finding(False, f"only {max(right - left, 0)}x{max(bottom - top, 0)} pixels of it show")
    # Its rim is blended with what lies behind it.
    kept = inside(corners, box, inset=2)
    if kept.sum() < 64:
        return Finding(False, "too little of it shows to judge", box)
    # Compared as the eye sees them: in encoded, not linear, luminance.
    region = shown[top:bottom, left:right]
    got = region @ LUMA
    dx = dy = 0.0
    for _ in range(3):  # each step finds what the one before left over
        perfect = to_srgb(ideal(original, [(x + dx, y + dy) for x, y in corners], box))
        wanted = perfect @ LUMA
        right_by, down_by = _offset(wanted, got, kept)
        dx, dy = (min(max(value, -1), 1) for value in (dx + right_by, dy + down_by))
    a, b = wanted[kept] - wanted[kept].mean(), got[kept] - got[kept].mean()
    scale = float(np.sqrt(np.sum(a * a) * np.sum(b * b)))
    likeness = float(np.sum(a * b)) / scale if scale else 0.0
    colour = _colour_likeness(perfect[kept], region[kept])
    # Detail is compared at the shown picture's own contrast, so tone mapping
    # or a tint does not count as blur.
    spread = float(np.sqrt(np.sum(b * b) / np.sum(a * a))) if np.any(a) else 1.0
    sharpness = float(np.sqrt(_detail(got, kept) / (_detail(wanted, kept) or 1))) / (spread or 1)
    holds = min(likeness, colour) >= MIN_LIKENESS and MIN_SHARPNESS <= sharpness <= MAX_SHARPNESS
    says = (
        f"likeness {likeness:.3f} and of its colours {colour:.3f} (at least {MIN_LIKENESS}), "
        f"sharpness {sharpness:.2f} of the original's ({MIN_SHARPNESS} to {MAX_SHARPNESS})"
    )
    return Finding(holds, says, box)


def readable(shown: Pixels, corners: Corners) -> Finding:
    """Text in a region stands out from what is behind it."""
    height, width = shown.shape[:2]
    box = box_of(corners, width, height)
    left, top, right, bottom = box
    kept = inside(corners, box, inset=2)
    if kept.sum() < 64:
        return Finding(False, "too little of it shows to judge", box)
    light = np.sort(_luminance(shown[top:bottom, left:right])[kept])
    behind = float(np.median(light))
    # Strokes cover little of a label, so the text is the far end of its
    # pixels: past 2% at either side, whichever is further from the middle.
    low, high = float(light[int(len(light) * 0.02)]), float(light[int(len(light) * 0.98)])
    ratios = [(max(end, behind) + 0.05) / (min(end, behind) + 0.05) for end in (low, high)]
    ratio = max(ratios)
    return Finding(ratio >= MIN_CONTRAST, f"contrast {ratio:.1f}:1 (at least {MIN_CONTRAST}:1)", box)


def whole(corners: Corners, size: tuple[int, int], margin: float = 0) -> Finding:
    """Nothing of an outline is cut off by the window's edge."""
    points = np.array(corners, float)
    low, high = points.min(axis=0), points.max(axis=0)
    over = [low[0] - margin, low[1] - margin, size[0] - margin - high[0], size[1] - margin - high[1]]
    names = ("left", "top", "right", "bottom")
    cut = [f"{-room:.0f} px past the {name}" for room, name in zip(over, names, strict=True) if room < 0]
    return Finding(not cut, ", ".join(cut) or f"{min(over):.0f} px from the nearest edge")


def _changed(before: Pixels, after: Pixels, steps: int) -> np.ndarray:
    return np.abs(before.astype(np.int16) - after).max(axis=2) > steps


def _compared(before: Pixels, within: Corners | None, ignoring: Sequence[Corners]) -> np.ndarray:
    """Which pixels a comparison is about."""
    height, width = before.shape[:2]
    full = (0, 0, width, height)
    kept = np.ones((height, width), bool) if within is None else inside(within, full)
    for corners in ignoring:
        kept &= ~inside(corners, full, inset=-IGNORED_RIM)
    return kept


def unchanged(
    before: Pixels,
    after: Pixels,
    within: Corners | None = None,
    ignoring: Sequence[Corners] = (),
) -> Finding:
    """Two pictures are the same, but for regions allowed to differ."""
    if before.shape != after.shape:
        return Finding(False, "the pictures differ in size")
    kept = _compared(before, within, ignoring)
    if not kept.any():
        return Finding(False, "nothing is left to compare")
    changed = _changed(before, after, SAME_STEPS) & kept
    share = float(changed.sum() / kept.sum())
    region = None
    if changed.any():
        rows, columns = np.nonzero(changed)
        region = (int(columns.min()), int(rows.min()), int(columns.max()) + 1, int(rows.max()) + 1)
    return Finding(share <= MAX_CHANGED, f"{share:.3%} of it changed (at most {MAX_CHANGED:.2%})", region)


def changed(
    before: Pixels, after: Pixels, within: Corners | None = None, ignoring: Sequence[Corners] = ()
) -> Finding:
    """Something there moved, as a playing video does."""
    kept = _compared(before, within, ignoring)
    share = float((_changed(before, after, SAME_STEPS * 4) & kept).sum() / max(kept.sum(), 1))
    return Finding(share >= MIN_MOVED, f"{share:.2%} of it changed (at least {MIN_MOVED:.0%})")


def steady(frames: Sequence[Pixels], within: Corners | None = None) -> Finding:
    """No pixel blinks: leaves its value and comes back within three frames.

    Movement passes, since a moving edge does not return, and so does a fade.
    """
    if len(frames) < 3:
        return Finding(False, f"flicker needs three frames or more, not {len(frames)}")
    height, width = frames[0].shape[:2]
    kept = np.ones((height, width), bool) if within is None else inside(within, (0, 0, width, height))
    worst, at, region = 0.0, 0, None
    for index in range(1, len(frames) - 1):
        before, frame, after = frames[index - 1 : index + 2]
        blinked = (
            _changed(before, frame, SAME_STEPS * 4)
            & _changed(frame, after, SAME_STEPS * 4)
            & ~_changed(before, after, SAME_STEPS)
            & kept
        )
        share = float(blinked.sum() / kept.sum())
        if share > worst:
            rows, columns = np.nonzero(blinked)
            region = (int(columns.min()), int(rows.min()), int(columns.max()) + 1, int(rows.max()) + 1)
            worst, at = share, index
    says = f"{worst:.3%} of it blinked" + (f" in frame {at + 1} of {len(frames)}" if worst else "")
    return Finding(worst <= MAX_CHANGED, f"{says} (at most {MAX_CHANGED:.2%})", region)
