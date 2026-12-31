"""Makes everything a scene shows: the same files from the same seed."""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import subprocess
import sys
from collections.abc import Mapping
from dataclasses import dataclass, field
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw, ImageFont

from .pixels import to_srgb
from .sandbox import Sandbox, Unavailable

NAMES = (
    "harbour lantern meadow orchard glacier market tundra violin saffron quarry "
    "willow canyon beacon velvet copper island juniper kettle marble nectar "
    "pepper ribbon summit thistle"
).split()
SHAPES = ((1200, 900), (900, 1200), (1280, 720), (1000, 1000))
# Discover hides what is smaller than its default filter.
WAITING_SHAPES = ((2048, 1536), (1536, 2048), (1600, 1600))


@dataclass
class Fixture:
    """What was made, by the names a scene uses."""

    catalog: Path
    items: int
    originals: dict[str, Path] = field(default_factory=dict)
    """Each picture's file: a catalog picture's by its file name, a waiting one's by its name."""
    waiting: dict[str, str] = field(default_factory=dict)
    """The digest of each picture waiting in Discover, by its name."""


def picture(name: str, seed: int, size: tuple[int, int]) -> Image.Image:
    """A picture that can be told from the others and has fine detail.

    Broad colour shows a wrong picture or a tint, and the lines and small
    print show blur, at any size.
    """
    width, height = size
    random = np.random.default_rng([seed, *name.encode()])
    x, y = np.meshgrid(np.linspace(0, 1, width, dtype=np.float32), np.linspace(0, 1, height, dtype=np.float32))
    first, second, third = random.uniform(0.02, 0.75, (3, 3)).astype(np.float32)
    field_ = first * (1 - x[..., None]) + second * x[..., None]
    field_ = field_ * (1 - y[..., None]) + third * y[..., None]
    for _ in range(6):
        across, down = random.uniform(3, 22, 2)
        wave = np.sin(2 * np.pi * (across * x + down * y + random.uniform()))
        field_ += (wave[..., None] * random.uniform(0.01, 0.07, 3)).astype(np.float32)
    image = Image.fromarray(to_srgb(field_))
    draw = ImageDraw.Draw(image)
    unit = min(size)
    for step in range(1, 9):
        # Rings, whose edges run in every direction.
        reach = unit * step / 18
        box = [width / 2 - reach, height * 0.42 - reach, width / 2 + reach, height * 0.42 + reach]
        draw.ellipse(box, outline=(250, 250, 245) if step % 2 else (12, 14, 20), width=3)
    band = [0, height * 0.74, width, height * 0.93]
    draw.rectangle(band, fill=(14, 16, 22))
    draw.text((width / 2, height * 0.805), name, (250, 250, 245), ImageFont.load_default(unit // 9), anchor="mm")
    small = " ".join(random.permutation(NAMES)[:9])
    draw.text((width / 2, height * 0.895), small, (225, 225, 220), ImageFont.load_default(unit // 34), anchor="mm")
    return image


def _video(path: Path, seed: int, seconds: int) -> None:
    """A silent clip whose every frame differs, so a stuck one shows."""
    ffmpeg = shutil.which("ffmpeg")
    if ffmpeg is None:
        raise Unavailable("ffmpeg is not on PATH, and this scene has videos")
    hue = seed * 47 % 360
    pattern = f"testsrc2=size=960x540:rate=30:duration={seconds},hue=h={hue}"
    command = [ffmpeg, "-v", "error", "-y", "-f", "lavfi", "-i", pattern, "-an"]
    # One thread, or the encoder's output depends on the number of cores.
    command += ["-c:v", "mpeg4", "-q:v", "3", "-threads", "1", "-fflags", "+bitexact", "-flags", "+bitexact"]
    subprocess.run([*command, str(path)], check=True, stdin=subprocess.DEVNULL)


def make_catalog(sandbox: Sandbox, asked: Mapping[str, object], seed: int) -> Fixture:
    """Writes the catalog a scene's `[fixture]` table asks for.

    Raises:
        ValueError: The table asks for something that cannot be made.
    """
    pictures, videos = int(asked.get("pictures", 0)), int(asked.get("videos", 0))
    folders: Mapping[str, int] = asked.get("folders", {})
    items = int(asked.get("items", 0))
    total = pictures + sum(folders.values())
    if total > len(NAMES):
        raise ValueError(f"a scene has at most {len(NAMES)} different pictures; use `items` for a large catalog")
    catalog = sandbox.run / "catalog"
    catalog.mkdir()
    names = iter(NAMES)
    fixture = Fixture(catalog, total + videos)
    places = [""] * pictures + [folder for folder, count in folders.items() for _ in range(count)]
    for index, folder in enumerate(places):
        name = next(names)
        path = catalog / folder / f"{name}.png"
        path.parent.mkdir(exist_ok=True)
        picture(name, seed, SHAPES[index % len(SHAPES)]).save(path, compress_level=1)
        fixture.originals[path.name] = path
    for index in range(videos):
        path = catalog / f"clip-{index + 1}.mp4"
        _video(path, seed + index, int(asked.get("seconds", 20)))
    if items > fixture.items:
        _fill(fixture, items)
    # Pictures date from one moment, in the order they were made.
    for index, path in enumerate(sorted(catalog.rglob("*.*"))[:1000]):
        os.utime(path, (1_700_000_000 + index * 60, 1_700_000_000 + index * 60))
    return fixture


def _fill(fixture: Fixture, items: int) -> None:
    """Grows the catalog with small pictures, each under many names.

    They are links to a few files, so 40,000 items take seconds and
    megabytes to make while the viewer still loads each on its own.
    """
    sources = []
    for index in range(min(48, items)):
        path = fixture.catalog / f"small-{index:02}.jpg"
        width, height = SHAPES[index % len(SHAPES)]
        image = picture(NAMES[index % len(NAMES)], 1000 + index, (width // 2, height // 2))
        image.save(path, quality=92, subsampling=0)
        sources.append(path)
        fixture.items += 1
    limit = os.pathconf(fixture.catalog, "PC_LINK_MAX")
    for number in range(items - fixture.items):
        source = sources[number % len(sources)]
        folder = fixture.catalog / f"set-{number // 1000:02}"
        folder.mkdir(exist_ok=True)
        target = folder / f"item-{number:05}.jpg"
        if number // len(sources) < limit - 2:
            os.link(source, target)
        else:
            shutil.copyfile(source, target)
        fixture.originals[target.name] = source
    fixture.items = items


# What the viewer needs before it offers Discover: a plugin that says it can
# search. It answers, finds nothing and never leaves the sandbox.
_CRAWLER = """#!{python}
import sys
sys.path.insert(0, {sdk!r})
from spatial_plugin import Plugin

plugin = Plugin(capabilities=["image_crawler"])


@plugin.method("crawler.schema")
def schema(*_):
    return {{"fields": []}}


@plugin.method("crawler.validate")
def validate(*_):
    return {{"valid": True}}


plugin.run()
"""


def make_crawler(sandbox: Sandbox, sdk: Path) -> Path:
    folder = sandbox.run / "plugins" / "fixture-crawler"
    folder.mkdir(parents=True)
    worker = folder / "worker"
    worker.write_text(_CRAWLER.format(python=sys.executable, sdk=str(sdk)))
    worker.chmod(0o755)
    (folder / "spatial-plugin.toml").write_text(
        'schema_version = 1\nid = "fixture-crawler"\nname = "Fixture images"\nversion = "1.0.0"\n'
        'host_api = "^1"\nruntime = "rust"\nentry = "worker"\n'
    )
    return folder


def _difference_hash(path: Path) -> int:
    grey = np.asarray(Image.open(path).convert("L").resize((9, 8), Image.Resampling.BOX), np.int16)
    bits = (grey[:, :-1] > grey[:, 1:]).ravel()
    return int("".join("1" if bit else "0" for bit in bits), 2)


def stage_review(sandbox: Sandbox, fixture: Fixture, count: int, state: Path, seed: int) -> None:
    """Puts pictures in Discover's Review as though a search had found them."""
    pending = state / "discovery" / "pending"
    pending.mkdir(parents=True)
    for index, name in enumerate(NAMES[-count:] if count else ()):
        shape = WAITING_SHAPES[index % len(WAITING_SHAPES)]
        path = sandbox.run / "tmp" / f"{name}.png"
        picture(name, seed + 1, shape).save(path, compress_level=1)
        content = path.read_bytes()
        digest = hashlib.sha256(content).hexdigest()
        hashed = _difference_hash(path)
        kept = pending / f"{digest}.png"
        path.rename(kept)
        item = {
            "digest": digest,
            "source_url": f"https://fixture.invalid/{name}.png",
            "plugin_id": "fixture-crawler",
            "width": shape[0],
            "height": shape[1],
            "format": "png",
            "bytes": len(content),
            "staged_seq": index + 1,
            "dhash": hashed,
        }
        (pending / f"{digest}.json").write_text(json.dumps(item))
        fixture.waiting[name] = digest
        fixture.originals[name] = kept
