"""Tests of the scene driver that need no display: isolation, scene files and checks."""

from __future__ import annotations

import json
import os
import socket
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Callable
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

from scene_driver import conditions, sandbox, wayland  # noqa: E402

try:
    import numpy as np
    from scene_driver import checks, fixtures, pixels, report, scene
except ImportError:  # `scripts/drive.py` fetches NumPy and Pillow itself
    np = None

needs_numpy = unittest.skipIf(np is None, "needs NumPy and Pillow")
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

    def test_a_program_still_being_loaded_is_waited_for(self) -> None:
        shown = Path("/proc/self/environ").read_bytes()
        with mock.patch.object(sandbox.Path, "read_bytes", side_effect=[b"", b"", shown]):
            self.assertEqual(sandbox._environment_of(os.getpid()), shown.decode(errors="replace"))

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


class ConditionTests(unittest.TestCase):
    NAMES = {
        "pointer": {"owner": "gizmo", "at": [3, 4], "name": None},
        "panels": {"typing": None},
        "len": len,
        "none": None,
    }

    def test_conditions_read_the_state(self) -> None:
        for text, value in {
            "pointer.owner == 'gizmo'": True,
            "pointer.owner != 'gizmo' or pointer.at[1] > 3": True,
            "not (1 < pointer.at[0] <= 2)": True,
            "len(pointer.at) * 2 - 1": 3,
            "pointer.name is none": True,
            "panels.typing in ['Search']": False,
            "-pointer.at[0] / 2": -1.5,
        }.items():
            with self.subTest(text):
                self.assertEqual(conditions.evaluate(text, self.NAMES), value)

    def test_a_wrong_name_says_what_there_is(self) -> None:
        with self.assertRaisesRegex(conditions.BadCondition, "no 'ownr' among at, name, owner"):
            conditions.evaluate("pointer.ownr == 1", self.NAMES)
        with self.assertRaisesRegex(conditions.BadCondition, "there is no 'pinter'"):
            conditions.evaluate("pinter.at", self.NAMES)

    def test_what_is_not_there_satisfies_nothing(self) -> None:
        names = {"videos": {"a.mp4": {"playing": True}}, "app": {}, "clicks": []}
        for text in ("not videos['b.mp4'].playing", "app.text != 'x'", "clicks[0] != 1"):
            with self.subTest(text), self.assertRaises(conditions.Missing):
                conditions.evaluate(text, names)

    def test_a_scene_file_cannot_run_code(self) -> None:
        for text in ("__import__('os').system('x')", "(lambda: 1)()", "[a for a in pointer]", "len(x=1)", "a = 1"):
            with self.subTest(text), self.assertRaises(conditions.BadCondition):
                conditions.evaluate(text, self.NAMES)


@needs_numpy
class SceneFileTests(unittest.TestCase):
    def load(self, steps: str) -> scene.Scene:
        with tempfile.NamedTemporaryFile("w", suffix=".toml") as file:
            file.write(f'title = "t"\n{steps}\n[[steps]]\ncheck = "true"\n')
            file.flush()
            return scene.load(Path(file.name))

    def test_mistakes_are_found_before_anything_starts(self) -> None:
        for steps, about in {
            "[[steps]]\nclik = 'x'": "step 1: name exactly one of",
            "[[steps]]\nclick = 'x'\nframes = 2": "click does not take frames",
            "[[steps]]\nclick = 'x'\nexpect_failure = 'y'": "click does not take expect_failure",
            "[[steps]]\nkey = 'hyper'": "there is no key hyper",
            "[[steps]]\ndrag = 'x'": "`to` a target or `by` a distance",
            "[[steps]]\nfly = 'w'": "say `until` when",
            "[[steps]]\nsettle = 'veiw'": "settle is true, or \"view\"",
            "[[steps]]\ncheck = 'true'\nexpect_failure = ' '": "needs its reason",
            "[fixture]\npictues = 3": "unknown fixture.pictues",
            "[fixture.folders]\n'../out' = 1": "not a plain folder name",
            "[fixture.folders]\n'/out' = 1": "not a plain folder name",
            "[[steps]]\nwait = 'import os'": "invalid syntax",
            "[[steps]]\ncapture = '../../out'": "not a plain name",
            "[[steps]]\ncapture = '/out'": "not a plain name",
            "size = [1, 2, 3]": "a width and a height",
            "size = 1120": "a width and a height",
            "size = [true, 700]": "a width and a height",
            "fixture = 3": "are tables",
            "[fixture]\nfolders = 3": "are tables",
            "[fixture]\npictures = 60": "different pictures",
            "[fixture]\nitems = 'many'": "whole number",
            "= 1": "Invalid",
        }.items():
            with self.subTest(steps), self.assertRaisesRegex(scene.SceneError, about):
                self.load(steps)
        with self.assertRaisesRegex(scene.SceneError, "step is a"):
            scene._scene(Path("t.toml"), {"title": "t", "steps": 3})

    def test_every_scene_in_the_repository_reads(self) -> None:
        paths = sorted((ROOT / "tests/scenes").glob("*.toml"))
        self.assertTrue(paths)
        for path in paths:
            with self.subTest(path.stem):
                self.assertTrue(scene.load(path).steps)


@needs_numpy
@needs_numpy
class SettleTests(unittest.TestCase):
    """What a view waits for before it counts as settled."""

    def _frames_until_settled(self, videos: list[dict[str, object]]) -> int:
        state = mock.Mock(sections={
            "loading": {"quiet": True, "placed": True, "missing": 0},
            "camera": {"flying": False}, "things": [], "buttons": [],
        })  # fmt: skip
        asked = 0

        def until(holds: Callable[[], bool]) -> bool:
            nonlocal asked
            for asked, video in enumerate(videos, 1):
                state.sections["videos"] = {"clip.mp4": video}
                if holds():
                    return True
            return False

        state.until = until
        scene.Player(None, None, state, None, Path()).settle()
        return asked

    def test_a_paused_video_that_still_shows_the_moment_before_a_jump_is_waited_for(self) -> None:
        shown = {"seconds": 15.0, "playing": False, "current": True}
        late = shown | {"current": False}
        self.assertEqual(self._frames_until_settled([late] * 20 + [shown] * 20), 20 + scene.STILL_FRAMES)

    def test_a_playing_video_is_not(self) -> None:
        shown = {"seconds": 1.0, "playing": False, "current": True}
        late = {"seconds": 1.0, "playing": True, "current": False}
        self.assertEqual(self._frames_until_settled([late] * 40), self._frames_until_settled([shown] * 40))


class CheckTests(unittest.TestCase):
    """Each check accepts a good picture and refuses the fault it is for."""

    CORNERS = [(60.3, 40.2), (412.6, 61.9), (405.1, 330.4), (71.8, 309.7)]
    SIZE = (480, 360)

    @classmethod
    def setUpClass(cls) -> None:
        cls.original = np.asarray(fixtures.picture("harbour", 1, (1200, 900)))
        cls.other = np.asarray(fixtures.picture("lantern", 1, (1200, 900)))

    def shown(self, original: pixels.Pixels) -> pixels.Pixels:
        """A perfect viewer's screen with the picture at `CORNERS`."""
        width, height = self.SIZE
        full = (0, 0, width, height)
        screen = np.full((height, width, 3), 0.1, np.float32)
        kept = pixels.inside(self.CORNERS, full)
        screen[kept] = pixels.ideal(original, self.CORNERS, full)[kept]
        return pixels.to_srgb(screen)

    def test_the_right_sharp_picture_passes(self) -> None:
        finding = checks.matches_original(self.shown(self.original), self.original, self.CORNERS)
        self.assertTrue(finding.holds, finding.says)

    def test_another_picture_does_not(self) -> None:
        finding = checks.matches_original(self.shown(self.other), self.original, self.CORNERS)
        self.assertFalse(finding.holds, finding.says)

    def test_the_right_picture_in_other_colours_does_not(self) -> None:
        finding = checks.matches_original(self.shown(self.original[..., ::-1]), self.original, self.CORNERS)
        self.assertFalse(finding.holds, finding.says)

    def test_a_blurred_picture_does_not(self) -> None:
        small = pixels.to_srgb(pixels.resize(pixels.to_linear(self.original), 160, 120))
        blurred = pixels.to_srgb(pixels.resize(pixels.to_linear(small), 1200, 900))
        finding = checks.matches_original(self.shown(blurred), self.original, self.CORNERS)
        self.assertFalse(finding.holds, finding.says)

    def test_a_picture_that_skips_pixels_does_not(self) -> None:
        # Drawn from the full picture without shrinking it: aliasing.
        width, height = self.SIZE
        back = pixels.homography(self.CORNERS, [(0, 0), (1200, 0), (1200, 900), (0, 900)])
        x, y = np.meshgrid(np.arange(width) + 0.5, np.arange(height) + 0.5)
        mapped = np.tensordot(back, np.stack([x, y, np.ones_like(x)]), axes=1)
        column = np.clip(mapped[0] / mapped[2], 0, 1199).astype(int)
        row = np.clip(mapped[1] / mapped[2], 0, 899).astype(int)
        finding = checks.matches_original(self.original[row, column], self.original, self.CORNERS)
        self.assertFalse(finding.holds, finding.says)

    def test_faint_text_is_not_readable(self) -> None:
        from PIL import Image, ImageDraw, ImageFont

        corners = [(10, 10), (190, 10), (190, 50), (10, 50)]
        for colour, holds in (((235, 235, 230), True), ((62, 66, 74), False)):
            image = Image.new("RGB", (200, 60), (30, 32, 38))
            ImageDraw.Draw(image).text((100, 30), "Discover", colour, ImageFont.load_default(18), anchor="mm")
            finding = checks.readable(np.asarray(image), corners)
            self.assertEqual(finding.holds, holds, finding.says)

    def test_what_the_window_cuts_off_is_not_whole(self) -> None:
        self.assertTrue(checks.whole(self.CORNERS, self.SIZE).holds)
        finding = checks.whole(self.CORNERS, (400, 360))
        self.assertFalse(finding.holds)
        self.assertIn("past the right", finding.says)
        self.assertFalse(checks.whole(self.CORNERS, self.SIZE, margin=50).holds)

    def test_a_change_is_found_where_it_is_and_only_where_it_counts(self) -> None:
        before = self.shown(self.original)
        after = before.copy()
        after[100:120, 200:230] ^= 0x40
        finding = checks.unchanged(before, after)
        self.assertFalse(finding.holds)
        self.assertEqual(finding.region, (200, 100, 230, 120))
        patch = [(200, 100), (230, 100), (230, 120), (200, 120)]
        self.assertTrue(checks.unchanged(before, after, ignoring=[patch]).holds)
        self.assertTrue(checks.unchanged(before, before + 1).holds, "a step of one is not seen")
        self.assertTrue(checks.changed(before, after, patch).holds)
        self.assertFalse(checks.changed(before, after).holds, "a patch is no playing video")
        self.assertFalse(checks.changed(before, after, self.CORNERS, [patch]).holds, "nor is what is ignored")

    def test_a_blink_is_flicker_and_movement_is_not(self) -> None:
        still = self.shown(self.original)
        blink = still.copy()
        blink[50:90, 100:200] = 0
        self.assertFalse(checks.steady([still, still, blink, still]).holds)
        self.assertTrue(checks.steady([still, still, blink, blink]).holds, "a change that stays")
        self.assertTrue(checks.steady([still] * 4).holds)
        self.assertFalse(checks.steady([still, blink]).holds, "two frames cannot show a blink")
        dark = np.zeros((40, 200, 3), np.uint8)
        steps = []
        for step in range(5):
            frame = dark.copy()
            frame[:, step * 20 : step * 20 + 60] = 200
            steps.append(frame)
        self.assertTrue(checks.steady(steps).holds, "a moving bar")

    def test_runs_agree_when_their_results_and_captures_do(self) -> None:
        with tempfile.TemporaryDirectory() as folder:

            def run(name: str, screen: pixels.Pixels, at: float = 0, result: str = "passed") -> Path:
                captures = Path(folder) / name / "captures"
                captures.mkdir(parents=True)
                fixtures.Image.fromarray(screen).save(captures / "view-01.png")
                pose = {"at": [at, 0, 0], "yaw": 0, "pitch": 0, "roll": 0}
                record = {"steps": [{"step": "check", "result": result}], "poses": {"view": pose}}
                (captures.parent / "summary.json").write_text(json.dumps(record))
                return captures.parent

            here = self.shown(self.original)
            first, empty = run("first", here), np.full_like(here, 90)
            for name, other, about in (
                ("same", run("same", here), ""),
                ("missing", run("missing", empty), "% of capture view-01 differs"),
                ("a-frame-on", run("a-frame-on", empty, at=0.1), ""),
                ("elsewhere", run("elsewhere", empty, at=2), "was taken 2.00 units"),
                ("failed", run("failed", here, result="failed"), "passed in run 1, failed in run 2"),
            ):
                with self.subTest(name):
                    found = "; ".join(report.differences([first, other]))
                    self.assertEqual(bool(found), bool(about), found)
                    self.assertIn(about, found)

    def test_fixtures_are_the_same_every_time(self) -> None:
        again = np.asarray(fixtures.picture("harbour", 1, (1200, 900)))
        self.assertTrue(np.array_equal(self.original, again))


if __name__ == "__main__":
    unittest.main()
