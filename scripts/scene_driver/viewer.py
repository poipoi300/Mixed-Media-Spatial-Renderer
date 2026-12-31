"""Starts a host and a viewer in the sandbox, and follows what the viewer says it shows."""

from __future__ import annotations

import json
import shlex
import sys
import time
from collections.abc import Callable, Mapping
from pathlib import Path

from .fixtures import Fixture, make_catalog, make_crawler, stage_review
from .sandbox import Sandbox, Service, Stopped

ROOT = Path(__file__).resolve().parents[2]
# How far the viewer's clock moves per frame: a 60 Hz screen's step.
CLOCK_STEP_MS = 16
# Seconds without a new frame, or with a loader standing still, after which
# something is stuck. Far above what the slowest machine needs for one frame.
STUCK_SECONDS = 180


class Stuck(Stopped):
    """The viewer stopped drawing."""


class State:
    """The viewer's state log, followed as it is written."""

    def __init__(self, path: Path, services: list[Service]):
        self.path, self.services = path, services
        self.sections: dict[str, object] = {}
        self.frame = 0
        self._file = None
        self._partial = b""

    def _read(self) -> bool:
        """Takes in the lines written since the last call."""
        if self._file is None:
            if not self.path.exists():
                return False
            self._file = self.path.open("rb")
        *lines, self._partial = (self._partial + self._file.read()).split(b"\n")
        for line in lines:
            sections = json.loads(line)
            self.frame = sections["frame"]
            self.sections.update(sections)
        return bool(lines)

    def next_frame(self) -> None:
        """Waits for the next frame, however long the machine takes to draw it."""
        deadline = time.monotonic() + STUCK_SECONDS
        while not self._read():
            for service in self.services:
                service.require_alive()
            if time.monotonic() > deadline:
                raise Stuck(f"no frame in {STUCK_SECONDS} s; the last was {self.frame}")
            time.sleep(0.002)

    def advance(self, frames: int) -> None:
        """Waits until `frames` more frames were drawn from now on."""
        self._read()
        target = self.frame + frames
        while self.frame < target:
            self.next_frame()

    def until(self, holds: Callable[[], bool], frames: int | None = None) -> bool:
        """Waits for a condition; whether it came to hold.

        Args:
            holds: The condition, asked after every frame.
            frames: Give up after this many, for what the viewer's own clock
                drives. Without it, for loading and starting programs, wait
                as long as anything but the frame number still changes.
        """
        self._read()
        start, quiet_since = self.frame, time.monotonic()
        while not holds():
            if frames is not None and self.frame - start >= frames:
                return False
            before = {name: value for name, value in self.sections.items() if name not in ("frame", "time")}
            self.next_frame()
            if any(self.sections.get(name) != value for name, value in before.items()):
                quiet_since = time.monotonic()
            if frames is None and time.monotonic() - quiet_since > STUCK_SECONDS:
                return False
        return True


def start(
    sandbox: Sandbox,
    asked: Mapping[str, object],
    binaries: Path,
    seed: int,
    state_log: Path,
) -> tuple[Fixture, State]:
    """Makes the scene's fixtures and starts its host and viewer.

    Args:
        sandbox: Where everything lives; its compositor must be running.
        asked: The scene file's `[fixture]` table.
        binaries: The folder with `spatial_viewer`, `spatial_host` and the
            bundled plugins' workers.
        seed: What every fixture is made from.
        state_log: Where the viewer writes what it shows.
    """
    fixture = make_catalog(sandbox, asked, seed)
    host_state = sandbox.run / "host"
    host_state.mkdir()
    grouped = bool(asked.get("folders"))
    plugins = {"dimensions": grouped, "embeddings": False, "url-catalog": False, "shapes": False}
    (host_state / "plugins.toml").write_text(
        "".join(f'[plugins."builtin:{name}"]\nenabled = {str(on).lower()}\n' for name, on in plugins.items())
    )
    token = sandbox.run / "token"
    command: list[str | Path] = [binaries / "spatial_host", "--port", "0", "--state-dir", host_state]
    command += ["--plugins-dir", ROOT / "plugins", "--write-token-file", token]
    review = int(asked.get("review", 0))
    if review:
        stage_review(sandbox, fixture, review, host_state, seed)
        command += ["--path-plugin", make_crawler(sandbox, ROOT / "sdk/python/src")]
    host = sandbox.start("host", command)
    address = _address(host)

    config = sandbox.run / "home/.config/spatial_viewer"
    config.mkdir()
    sources = [{"plugin_id": "core.local_fs", "entry_id": "source-1", "config": {"path": str(fixture.catalog)}}]
    (config / "last_sources.json").write_text(json.dumps(sources))
    if "theme" in asked:
        (config / "theme.json").write_text(json.dumps(asked["theme"]))
    if "settings" in asked:
        (config / "media_settings.json").write_text(json.dumps(asked["settings"]))
    if "window" in asked:
        _install_window(sandbox, str(asked["window"]))

    command = [binaries / "spatial_viewer", "--api", address, "--api-token-file", token]
    command += ["--state-log", state_log, "--clock-step", str(CLOCK_STEP_MS), "--scenery-time", "30"]
    command += ["--limit", str(max(fixture.items, 1000))]
    if grouped:
        layout = {"__layout": "dimensions::dimensions", "dimensions::x_axis": "std.hierarchy"}
        layout |= {"dimensions::y_axis": "none", "dimensions::z_axis": "none"}
        command += [part for control in layout.items() for part in ("--control", "=".join(control))]
    if "camera" in asked:
        command += ["--camera", str(asked["camera"])]
    viewer = sandbox.start("viewer", command)
    return fixture, State(state_log, [host, viewer])


def _address(host: Service) -> str:
    """The address the host printed once it listened."""
    deadline = time.monotonic() + STUCK_SECONDS
    while time.monotonic() < deadline:
        host.require_alive()
        for word in host.tail(100).split():
            if word.startswith("http://127.0.0.1:"):
                return word.rstrip("/.,")
        time.sleep(0.01)
    raise Stuck(f"the host did not say where it listens:\n{host.tail()}")


def _install_window(sandbox: Sandbox, title: str) -> None:
    """Puts the fixture application on the sandbox's PATH as `fixture-window`."""
    launcher = sandbox.run / "bin/fixture-window"
    scripts, log, python, name = (
        shlex.quote(str(part)) for part in (ROOT / "scripts", sandbox.run / "window.json", sys.executable, title)
    )
    launcher.write_text(
        "#!/bin/sh\n"
        f"export PYTHONPATH={scripts} PYTHONDONTWRITEBYTECODE=1 FIXTURE_LOG={log}\n"
        f"exec {python} -m scene_driver.fixture_window {name}\n"
    )
    launcher.chmod(0o755)
