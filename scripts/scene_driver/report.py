"""What a run leaves behind: captures, one contact sheet, one page, one JSON file."""

from __future__ import annotations

import html
import json
import math
from collections.abc import Sequence
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw, ImageFont

from . import checks, pixels
from .scene import Capture, Outcome, Scene

SHEET_WIDTH = 1800
CAPTION = 34
MARKS = {"failed": (214, 48, 40), "unexpected pass": (214, 48, 40), "expected failure": (214, 140, 20)}
SHOWN = {
    "done": ("", "#6b7280"),
    "passed": ("passed", "#15803d"),
    "failed": ("failed", "#b91c1c"),
    "expected failure": ("expected failure", "#b45309"),
    "unexpected pass": ("now passes: remove expect_failure", "#b91c1c"),
}


def _marked(name: str, capture: Capture, outcomes: Sequence[Outcome]) -> pixels.Pixels:
    """The capture with the pointer's place and a frame around whatever a failed check looked at."""
    image = Image.fromarray(capture.frames[0])
    draw = ImageDraw.Draw(image)
    if at := capture.state["pointer"]["at"]:
        x, y = at
        shape = [(0, 0), (0, 21), (5, 16), (9, 24), (13, 22), (9, 15), (15, 15)]
        arrow = [(x + right, y + down) for right, down in shape]
        draw.polygon(arrow, fill=(255, 255, 255), outline=(200, 0, 120), width=2)
    for outcome in outcomes:
        if outcome.capture == name and outcome.region and outcome.result in MARKS:
            left, top, right, bottom = outcome.region
            draw.rectangle([left - 3, top - 3, right + 2, bottom + 2], outline=MARKS[outcome.result], width=3)
    return np.asarray(image)


def contact_sheet(path: Path, captures: dict[str, Capture], outcomes: Sequence[Outcome]) -> None:
    """Every capture side by side, in the order they were taken."""
    if not captures:
        return
    columns = min(len(captures), 3)
    width = SHEET_WIDTH // columns
    tiles = [
        (name, pixels.fit(_marked(name, capture, outcomes), width - 8, SHEET_WIDTH))
        for name, capture in captures.items()
    ]
    width = max(tile.shape[1] for _, tile in tiles) + 8
    height = max(tile.shape[0] for _, tile in tiles) + CAPTION + 8
    rows = -(-len(tiles) // columns)
    sheet = Image.new("RGB", (width * columns, height * rows), (24, 26, 30))
    draw = ImageDraw.Draw(sheet)
    font = ImageFont.load_default(20)
    for place, (name, tile) in enumerate(tiles):
        x, y = place % columns * width + 4, place // columns * height
        draw.text((x + 4, y + CAPTION / 2), f"{place + 1}. {name}", (235, 235, 230), font, anchor="lm")
        sheet.paste(Image.fromarray(tile), (x, y + CAPTION))
    sheet.save(path)


def write(folder: Path, scene: Scene, passed: bool, outcomes: Sequence[Outcome], captures: dict[str, Capture]) -> None:
    """Fills a run's folder. `summary.html` is the page to open."""
    pictures = folder / "captures"
    pictures.mkdir(exist_ok=True)
    for name, capture in captures.items():
        for number, frame in enumerate(capture.frames):
            suffix = f"-{number + 1:02}" if len(capture.frames) > 1 else ""
            pixels.save(pictures / f"{name}{suffix}.png", frame)
    contact_sheet(folder / "contact-sheet.png", captures, outcomes)
    record = {
        "scene": scene.name,
        "passed": passed,
        "steps": [vars(outcome) for outcome in outcomes],
        "poses": {name: capture.state["camera"] for name, capture in captures.items()},
    }
    (folder / "summary.json").write_text(json.dumps(record, indent=1))
    (folder / "summary.html").write_text(_page(scene, passed, outcomes, bool(captures)))


def _page(scene: Scene, passed: bool, outcomes: Sequence[Outcome], sheet: bool) -> str:
    rows = []
    for number, outcome in enumerate(outcomes, 1):
        word, colour = SHOWN[outcome.result]
        notes = [f"<small>{html.escape(note)}</small>" for note in (outcome.why, outcome.says, outcome.reason) if note]
        rows.append(
            f"<tr><td>{number}<td style='color:{colour};white-space:nowrap'>{word}"
            f"<td>{html.escape(outcome.step)}{'<br>'.join(['', *notes])}"
        )
    left = len(scene.steps) - len(outcomes)
    if left:
        rows.append(f"<tr><td><td><td>{left} more steps were not reached")
    expected = sum(outcome.result == "expected failure" for outcome in outcomes)
    verdict = "Passed" if passed else "Failed"
    if passed and expected:
        verdict += f", with {expected} expected failure{'s' if expected > 1 else ''}"
    picture = "<img src='contact-sheet.png' alt='Every capture, in order'>" if sheet else ""
    return f"""<!doctype html>
<html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width">
<title>{html.escape(scene.title)}</title>
<style>
:root {{ color-scheme: light dark }}
body {{ font: 15px/1.45 system-ui, sans-serif; margin: 1.5rem auto; max-width: 1240px; padding: 0 1rem }}
h1 {{ font-size: 1.3rem; margin: 0 }}
.verdict {{ color: {"#15803d" if passed else "#b91c1c"}; font-weight: 600; margin: .2rem 0 1rem }}
img {{ max-width: 100%; height: auto }}
table {{ border-collapse: collapse; width: 100%; margin: 1rem 0 }}
td {{ border-top: 1px solid #8884; padding: .35rem .6rem; vertical-align: top; overflow-wrap: anywhere }}
small {{ opacity: .75 }}
</style>
<h1>{html.escape(scene.title)}</h1>
<p class="verdict">{verdict}</p>
{picture}
<table>{"".join(rows)}</table>
<p><a href="captures/">Captures at full size</a>, <a href="state.jsonl">state log</a>,
<a href="viewer.log">viewer log</a>, <a href="host.log">host log</a></p>
"""


# Of a capture's pixels, between runs that took it from the same place. More
# means that something is missing.
MOST_DIFFERENT = 0.05
# How far apart, in world units and radians, runs may take the same capture.
# Keys reach the viewer between two of its frames, so a flight may last one
# frame more or less.
MOST_MOVED, MOST_TURNED = 0.5, 0.05


def differences(folders: Sequence[Path]) -> list[str]:
    """How the results of repeated runs differ; nothing when they agree.

    Results must be the same step for step, and captures nearly so: a playing
    video may be a moment further. From another place all fine lines differ,
    so there only the distance counts.
    """
    records = [json.loads((folder / "summary.json").read_text()) for folder in folders]
    found = []
    first = records[0]
    for number, record in enumerate(records[1:], 2):
        ours = [(step["step"], step["result"]) for step in first["steps"]]
        theirs = [(step["step"], step["result"]) for step in record["steps"]]
        for place, (one, other) in enumerate(zip(ours, theirs, strict=False), 1):
            if one != other:
                found.append(f"step {place} ({one[0]}): {one[1]} in run 1, {other[1]} in run {number}")
        if len(ours) != len(theirs):
            found.append(f"run 1 reached step {len(ours)}, run {number} step {len(theirs)}")
    for name, (share, moved, turned) in capture_differences(folders).items():
        if moved > MOST_MOVED or turned > MOST_TURNED:
            found.append(f"capture {name} was taken {moved:.2f} units and {turned:.2f} radians away")
        elif share > MOST_DIFFERENT and max(moved, turned) < 0.001:
            found.append(f"{share:.1%} of capture {name} differs")
    return found


def capture_differences(folders: Sequence[Path]) -> dict[str, tuple[float, float, float]]:
    """By capture: the largest share of pixels that differ from the first run, and the camera's distance and turn."""
    poses = [json.loads((folder / "summary.json").read_text())["poses"] for folder in folders]
    differences: dict[str, tuple[float, float, float]] = {}
    for path in sorted((folders[0] / "captures").glob("*.png")):
        first = pixels.load(path)
        name = path.stem if path.stem in poses[0] else path.stem.rpartition("-")[0]  # one frame of several
        found = [(0.0, 0.0, 0.0)]
        for folder, pose in zip(folders[1:], poses[1:], strict=True):
            other = folder / "captures" / path.name
            if other.exists():
                changed = np.abs(first.astype(np.int16) - pixels.load(other)).max(axis=2) > checks.SAME_STEPS
                here, there = poses[0][name], pose[name]
                angles = [here[angle] - there[angle] for angle in ("yaw", "pitch", "roll")]
                turned = max(abs(math.remainder(angle, math.tau)) for angle in angles)
                found.append((float(changed.mean()), math.dist(here["at"], there["at"]), turned))
        share, moved, turned = (max(values) for values in zip(*found, strict=True))
        differences[path.stem] = (share, moved, turned)
    return differences
