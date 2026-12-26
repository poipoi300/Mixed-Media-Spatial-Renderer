"""Tests of the scene driver that need no display: isolation, scene files and checks."""

from __future__ import annotations

import os
import socket
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

from scene_driver import sandbox, wayland  # noqa: E402

needs_linux = unittest.skipUnless(sys.platform == "linux", "the private desk is Linux only")


@needs_linux
class IsolationTests(unittest.TestCase):
    """Whatever would let a run reach the user's session is refused."""

    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory(dir="/tmp")
        self.addCleanup(folder.cleanup)
        self.run_folder, self.runtime = Path(folder.name) / "run", Path(folder.name) / "rt"
        self.runtime.mkdir(mode=0o700)
        for name in ("home/.config", "home/.local/share", "home/.cache"):
            (self.run_folder / name).mkdir(parents=True)
        self.environment = {"PATH": "/usr/bin"} | sandbox.expected(self.run_folder, self.runtime)

    def listen(self, path: Path) -> None:
        """Stands in for a compositor, which this process then is."""
        listener = socket.socket(socket.AF_UNIX)
        self.addCleanup(listener.close)
        listener.bind(str(path))
        listener.listen()

    def check(self, compositor: int | None = None, **changes: str | None) -> None:
        environment = self.environment | changes
        kept = {name: value for name, value in environment.items() if value is not None}
        with mock.patch.object(sandbox, "Connection", _Answering):
            sandbox.check(kept, self.run_folder, self.runtime, compositor)

    def assert_refused(self, about: str, compositor: int | None = None, **changes: str | None) -> None:
        with self.assertRaisesRegex(sandbox.Refused, about):
            self.check(compositor, **changes)

    def test_a_private_desk_is_accepted(self) -> None:
        self.check(WLR_BACKENDS="headless")
        self.listen(self.runtime / "wayland-1")
        self.check(os.getpid(), WAYLAND_DISPLAY="wayland-1")

    def test_every_way_to_the_session_is_refused(self) -> None:
        for name in sandbox.FORBIDDEN:
            with self.subTest(name):
                self.assert_refused(f"{name} is set", WLR_BACKENDS="headless", **{name: "x"})

    def test_sound_buses_and_settings_must_point_into_the_sandbox(self) -> None:
        for name in sandbox.REQUIRED:
            for value in (None, "/run/user/1000/pulse/native"):
                with self.subTest(name, value=value):
                    self.assert_refused(name, WLR_BACKENDS="headless", **{name: value})

    def test_the_compositor_must_be_headless_and_ours(self) -> None:
        self.assert_refused("stay headless")
        self.assert_refused("before there is", WLR_BACKENDS="headless", WAYLAND_DISPLAY="wayland-1")
        self.listen(self.runtime / "wayland-1")
        self.assert_refused("not the private compositor", os.getpid() + 1, WAYLAND_DISPLAY="wayland-1")
        self.assert_refused("not a socket name", os.getpid(), WAYLAND_DISPLAY="/run/user/1000/wayland-1")
        self.assert_refused("not a socket name", os.getpid())

    def test_a_socket_that_leads_elsewhere_is_refused(self) -> None:
        elsewhere = self.run_folder / "wayland-0"
        self.listen(elsewhere)
        (self.runtime / "wayland-1").symlink_to(elsewhere)
        self.assert_refused("not the private compositor's socket", os.getpid(), WAYLAND_DISPLAY="wayland-1")

    def test_folders_that_lead_out_are_refused(self) -> None:
        (self.run_folder / "home/.config").rmdir()
        (self.run_folder / "home/.config").symlink_to(Path.home())
        self.assert_refused("leads out of the sandbox", WLR_BACKENDS="headless")

    def test_a_runtime_folder_others_can_enter_is_refused(self) -> None:
        self.runtime.chmod(0o755)
        self.assert_refused("only this user can enter", WLR_BACKENDS="headless")

    def test_the_sessions_own_runtime_folder_is_refused(self) -> None:
        with mock.patch.dict(os.environ, {"XDG_RUNTIME_DIR": str(self.runtime)}):
            self.assert_refused("session's own runtime folder", WLR_BACKENDS="headless")

    def test_a_running_process_is_checked_by_what_it_got(self) -> None:
        with self.assertRaisesRegex(sandbox.Refused, "is not isolated"):
            sandbox.check_running(os.getpid(), self.run_folder, self.runtime)

    def test_a_program_that_ended_is_said_to_have(self) -> None:
        gone = subprocess.Popen(["true"])
        gone.wait()
        with self.assertRaises(sandbox.Stopped):
            sandbox.check_running(gone.pid, self.run_folder, self.runtime)

    def test_a_compositor_that_ended_is_said_to_have(self) -> None:
        with socket.socket(socket.AF_UNIX) as listener:
            listener.bind(str(self.runtime / "wayland-1"))
        with self.assertRaisesRegex(sandbox.Stopped, "gone"):
            wayland.Connection(self.runtime / "wayland-1")
        ours, theirs = socket.socketpair()
        self.addCleanup(ours.close)
        connection = wayland.Connection.__new__(wayland.Connection)
        connection.socket = ours
        theirs.close()
        with self.assertRaisesRegex(sandbox.Stopped, "gone"):
            connection.send(1, 0, 2)

    def test_nothing_starts_without_the_private_compositor(self) -> None:
        logs = self.run_folder / "scene/run"
        logs.mkdir(parents=True)
        with mock.patch.object(sandbox, "software_vulkan", return_value=Path("/driver.json")):
            with sandbox.Sandbox(logs, (640, 480)) as desk:
                kept = desk.runtime, desk.run
                with self.assertRaisesRegex(sandbox.Refused, "no private compositor"):
                    desk.start("viewer", ["true"])
                hostile = {"DISPLAY": ":0", "WAYLAND_DISPLAY": "wayland-0", "NIRI_SOCKET": "/x", "HOME": "/x"}
                with mock.patch.dict(os.environ, hostile):
                    environment = desk.environment()
        self.assertFalse({"DISPLAY", "WAYLAND_DISPLAY", "NIRI_SOCKET"} & set(environment))
        self.assertNotEqual(environment["HOME"], "/x")
        self.assertFalse(any(folder.exists() for folder in kept))


    def test_a_confined_process_writes_only_in_its_folders(self) -> None:
        rules = sandbox.write_only_in([self.run_folder, Path("/dev")])
        if rules is None:
            self.skipTest("this kernel has no Landlock")
        self.addCleanup(os.close, rules)
        inside, outside = self.run_folder / "inside", self.runtime / "outside"
        kept = self.runtime / "kept"
        kept.write_text("as it was")
        empty = self.runtime / "empty"
        empty.mkdir()
        script = (
            f"echo x > {inside}; echo x > {outside}; echo x > {kept}; rm {kept}; mv {kept} {inside}.2;"
            f"mkdir {outside}.d; rmdir {empty}; grep NoNewPrivs /proc/self/status > {inside}"
        )
        service = sandbox.Service(
            "sh", ["/bin/sh", "-c", script], self.environment, self.run_folder / "log", self.run_folder, rules
        )
        service.process.wait(timeout=30)
        service.stop()
        self.assertEqual(sorted(self.runtime.iterdir()), [empty, kept])
        self.assertEqual(kept.read_text(), "as it was")
        self.assertEqual(inside.read_text().split(), ["NoNewPrivs:", "1"])


class _Answering:
    """A Wayland connection only as far as asking who is at the other end."""

    def __init__(self, path: Path):
        self.socket = socket.socket(socket.AF_UNIX)
        self.socket.connect(str(path))

    peer = sandbox.Connection.peer

    def close(self) -> None:
        self.socket.close()


if __name__ == "__main__":
    unittest.main()
