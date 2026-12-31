#!/usr/bin/env python3
"""Plays scripted scenes in a real viewer on a private, invisible desk.

  python3 scripts/drive.py discover-drag            one scene of tests/scenes
  python3 scripts/drive.py path/to/scene.toml       one scene from anywhere
  python3 scripts/drive.py --all                    every scene
  python3 scripts/drive.py --repeat 3 --load 8 X    the same result under load?

Nothing it starts can reach your screen, speakers, catalogs or settings. Each
run leaves a folder with captures, a contact sheet, the viewer's state log and
summary.html. See docs/scene_driver.md.

Exit codes: 0 passed, 1 failed, 2 a mistake in a scene file or the command,
77 this machine lacks something the driver needs.
"""

from __future__ import annotations

import argparse
import contextlib
import datetime
import os
import shutil
import signal
import subprocess
import sys
from collections.abc import Iterator
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCENES = ROOT / "tests/scenes"
NEEDS = ("numpy==2.3.5", "pillow==12.0.0")
UNAVAILABLE = 77


def with_libraries() -> None:
    """Starts over under `uv` when this Python lacks NumPy or Pillow."""
    try:
        import numpy  # noqa: F401
        import PIL.ImageFont  # noqa: F401
    except ImportError:
        uv = shutil.which("uv")
        if uv is None or os.environ.get("SCENE_DRIVER_UV"):
            print(f"drive.py needs {' and '.join(NEEDS)}, or uv on PATH to fetch them", file=sys.stderr)
            raise SystemExit(UNAVAILABLE) from None
        os.environ["SCENE_DRIVER_UV"] = "1"
        needs = [part for need in NEEDS for part in ("--with", need)]
        os.execv(uv, [uv, "run", "--quiet", "--no-project", "--python", "3.12", *needs, "python", *sys.argv])


def scene_path(name: str) -> Path:
    for path in (Path(name), SCENES / f"{name}.toml", SCENES / name):
        if path.is_file():
            return path
    there = ", ".join(sorted(path.stem for path in SCENES.glob("*.toml")))
    raise ValueError(f"there is no scene {name}; there are {there}")


def build(release: bool) -> Path:
    """Builds what a scene runs and returns the folder it is in."""
    command = ["cargo", "build", "--locked", "-p", "spatial_viewer", "--no-default-features"]
    command += ["-p", "spatial_host", "-p", "spatial-plugin-dimensions"]
    subprocess.run(command + ["--release"] * release, cwd=ROOT, check=True)
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
    return (ROOT / target) / ("release" if release else "debug")


@contextlib.contextmanager
def busy(processes: int) -> Iterator[None]:
    """Keeps this many processors busy, to show that a result does not depend on speed."""
    from scene_driver.sandbox import end_with_driver

    spin = [sys.executable, "-c", "while True: pass"]
    spinning = [subprocess.Popen(spin, preexec_fn=end_with_driver) for _ in range(processes)]
    try:
        yield
    finally:
        for process in spinning:
            process.kill()
            process.wait()


def play(path: Path, folder: Path, binaries: Path, gpu: bool) -> bool:
    """Plays one scene once, leaving everything about it in `folder`."""
    from scene_driver import report, scene, viewer
    from scene_driver.sandbox import Sandbox, Stopped
    from scene_driver.wayland import Desk

    playing = scene.load(path)
    folder.mkdir(parents=True)
    print(f"\n{playing.title}\n  {folder}", flush=True)
    with Sandbox(folder, playing.size, gpu) as sandbox:
        socket = sandbox.start_compositor()
        desk = Desk(socket, playing.size)
        fixture, state = viewer.start(sandbox, playing.fixture, binaries, playing.seed, folder / "state.jsonl")
        tell = lambda line: print(line, flush=True)  # noqa: E731
        player = scene.Player(playing, desk, state, fixture, sandbox.run / "window.json", tell)
        passed = False
        try:
            state.until(lambda: "loading" in state.sections)
            played = player.play()
            sandbox.check_services()  # again, now that what they open lazily is open
            passed = played
        except Stopped as error:
            player.outcomes.append(scene.Outcome("the programs keep running", "", "failed", str(error)))
        finally:
            report.write(folder, playing, passed, player.outcomes, player.captures)
            desk.close()
    print(f"{'passed' if passed else 'FAILED'}: {folder / 'summary.html'}", flush=True)
    return passed


def stop(number: int, _frame: object) -> None:
    """Ends the run once; `timeout` signals both this process and `uv`, which passes it on."""
    signal.signal(number, signal.SIG_IGN)
    sys.exit(128 + number)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("scenes", nargs="*", metavar="SCENE", help="a name in tests/scenes, or a file")
    parser.add_argument("--all", action="store_true", help="every scene in tests/scenes")
    parser.add_argument("--repeat", type=int, default=1, metavar="N", help="play each N times; the results must agree")
    parser.add_argument("--load", type=int, default=0, metavar="N", help="keep N processors busy meanwhile")
    parser.add_argument("--binaries", type=Path, help="folder of built programs, instead of building")
    parser.add_argument("--release", action="store_true", help="build and run for release")
    parser.add_argument("--gpu", action="store_true", help="draw on the graphics card; captures then vary by machine")
    parser.add_argument("--out", type=Path, default=ROOT / "target/scenes", help="where runs go")
    args = parser.parse_args()
    try:
        paths = sorted(SCENES.glob("*.toml")) if args.all else [scene_path(name) for name in args.scenes]
    except ValueError as error:
        parser.error(str(error))
    if not paths:
        parser.error("name a scene, or --all")
    if sys.platform != "linux":
        print("drive.py needs Linux: the private desk is a headless Wayland compositor", file=sys.stderr)
        return UNAVAILABLE
    with_libraries()
    # Stopped from outside, a run still ends its processes and keeps its report.
    signal.signal(signal.SIGTERM, stop)

    from scene_driver import report
    from scene_driver.sandbox import Refused, Stopped, Unavailable
    from scene_driver.scene import SceneError, load

    try:
        for path in paths:
            load(path)
        binaries = (args.binaries or build(args.release)).resolve()
        stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
        failed = []
        for path in paths:
            folders = []
            with busy(args.load):
                for number in range(1, args.repeat + 1):
                    folder = args.out.resolve() / path.stem / (f"{stamp}-{number}" if args.repeat > 1 else stamp)
                    try:
                        passed = play(path, folder, binaries, args.gpu)
                    except Stopped as error:
                        print(f"FAILED to start: {error}", flush=True)
                        failed.append(f"{path.stem} ({folder})")
                        break
                    if not passed:
                        failed.append(f"{path.stem} ({folder})")
                    folders.append(folder)
            if len(folders) > 1:
                differences = report.differences(folders)
                for name, (share, moved, _) in report.capture_differences(folders).items():
                    place = f", taken up to {moved:.2f} units away" if moved else ""
                    print(f"  {name}: at most {share:.3%} of its pixels differ between runs{place}")
                print(f"{path.stem}: " + ("; ".join(differences) or f"the same result {len(folders)} times"))
                failed += [f"{path.stem} does not repeat"] * bool(differences)
    except SceneError as error:
        print(f"drive.py: {error}", file=sys.stderr)
        return 2
    except Unavailable as error:
        print(f"drive.py: {error}", file=sys.stderr)
        return UNAVAILABLE
    except Refused as error:
        print(f"drive.py: {error}", file=sys.stderr)
        return 1
    if failed:
        print("\nfailed: " + ", ".join(failed))
    return bool(failed)


if __name__ == "__main__":
    raise SystemExit(main())
