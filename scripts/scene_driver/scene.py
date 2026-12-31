"""Reads a scene file and plays it."""

from __future__ import annotations

import json
import math
import re
import time
import tomllib
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path

from . import checks, conditions, pixels
from .fixtures import NAMES, Fixture
from .viewer import CLOCK_STEP_MS, State
from .wayland import KEYS, Desk, keys_for

Corners = Sequence[Sequence[float]]

DEFAULT_SIZE = (1120, 700)
# Frames a press is held and the pointer rests. Input reaches the viewer
# between two frames, so after two it has drawn at least one with it. That is
# far below its click-and-hold time (0.35 s of its own clock).
HELD_FRAMES = 2
# Past the viewer's double-click time (0.5 s of its clock), so two clicks on
# one place stay two clicks.
APART_FRAMES = 500 // CLOCK_STEP_MS + 2
NEAR_PIXELS = 12
# Frames in a row that must be alike before a view counts as settled.
STILL_FRAMES = 5
# How long the viewer's own animations may take, in frames.
DEFAULT_FRAMES = 600

# What a step does, by the key that names it, and what else it may say.
STEPS = {
    "move": {"at", "force"},
    "click": {"at", "button", "force"},
    "double_click": {"at", "force"},
    "press": {"at", "button", "force"},
    "release": set(),
    "drag": {"at", "to", "by", "frames", "hold", "button", "force"},
    "wheel": {"on", "at"},
    "look": {"from", "frames", "until"},
    "fly": {"until", "frames"},
    "key": set(),
    "type": set(),
    "wait": {"frames"},
    "settle": set(),
    "remember": set(),
    "capture": {"frames"},
    "check": set(),
    "reachable": {"at"},
    "sharp": {"in"},
    "readable": {"in"},
    "whole": {"margin"},
    "unchanged": {"within", "ignoring"},
    "changed": {"within", "ignoring"},
    "steady": {"within"},
}
# Names that become files and folders.
PLAIN_NAME = re.compile(r"\w[\w -]*")
CHECKS = {"check", "reachable", "sharp", "readable", "whole", "unchanged", "changed", "steady"}
EVERY_STEP = {"why"}
FIXTURE = {
    "pictures", "videos", "seconds", "folders", "items", "review", "window", "theme", "camera",
    "settings",
}  # fmt: skip


class SceneError(ValueError):
    """The scene file asks for something the driver does not know."""


@dataclass(frozen=True)
class Step:
    """One `[[steps]]` table."""

    kind: str
    value: object
    options: Mapping[str, object]
    why: str
    expect_failure: str | None

    def __str__(self) -> str:
        value = self.value if isinstance(self.value, str) else json.dumps(self.value)
        more = "".join(f", {name} {option}" for name, option in self.options.items())
        return f"{self.kind.replace('_', ' ')} {value}{more}" if value != "true" else self.kind + more


@dataclass(frozen=True)
class Scene:
    """A scene file."""

    name: str
    title: str
    size: tuple[int, int]
    seed: int
    fixture: Mapping[str, object]
    steps: tuple[Step, ...]


def load(path: Path) -> Scene:
    """Reads a scene file.

    Raises:
        SceneError: Naming the step and what is wrong with it.
    """
    try:
        return _scene(path, tomllib.loads(path.read_text()))
    except (tomllib.TOMLDecodeError, conditions.BadCondition) as error:
        raise SceneError(f"{path.name}: {error}") from error


def _scene(path: Path, raw: Mapping[str, object]) -> Scene:
    fixture, steps, size = raw.get("fixture", {}), raw.get("steps", []), raw.get("size", list(DEFAULT_SIZE))
    if not isinstance(fixture, dict) or not isinstance(fixture.get("folders", {}), dict):
        raise SceneError(f"{path.name}: `fixture` and its `folders` are tables")
    if not isinstance(steps, list) or not all(isinstance(table, dict) for table in steps):
        raise SceneError(f"{path.name}: each step is a [[steps]] table")
    unknown = set(raw) - {"title", "size", "seed", "fixture", "steps"}
    unknown |= {f"fixture.{key}" for key in set(fixture) - FIXTURE}
    if unknown:
        raise SceneError(f"{path.name}: unknown {', '.join(sorted(unknown))}")
    if "title" not in raw:
        raise SceneError(f"{path.name}: it needs a title")
    sides = [side for side in size if type(side) is int and 64 <= side <= 8192] if isinstance(size, list) else []
    if len(sides) != 2 or sides != size:
        raise SceneError(f"{path.name}: size is a width and a height in pixels, not {size}")
    folders = fixture.get("folders", {})
    for folder in folders:
        if not PLAIN_NAME.fullmatch(folder):
            raise SceneError(f"{path.name}: {folder!r} is not a plain folder name")
    counts = {key: fixture.get(key, 0) for key in ("pictures", "videos", "seconds", "items", "review")} | folders
    wrong = [key for key, count in counts.items() if type(count) is not int or count < 0]
    if wrong:
        raise SceneError(f"{path.name}: {', '.join(wrong)} must be a whole number")
    if fixture.get("pictures", 0) + sum(folders.values()) + fixture.get("review", 0) > len(NAMES):
        raise SceneError(f"{path.name}: there are {len(NAMES)} different pictures; `items` makes a large catalog")
    steps = tuple(_step(path.name, number, table) for number, table in enumerate(steps, 1))
    if not any(step.kind in CHECKS for step in steps):
        raise SceneError(f"{path.name}: a scene without a check proves nothing")
    return Scene(path.stem, raw["title"], tuple(size), raw.get("seed", 1), fixture, steps)


def _step(scene: str, number: int, table: Mapping[str, object]) -> Step:
    where = f"{scene}, step {number}"
    kinds = [key for key in table if key in STEPS]
    if len(kinds) != 1:
        raise SceneError(f"{where}: name exactly one of {', '.join(STEPS)}; it has {', '.join(table)}")
    kind = kinds[0]
    allowed = STEPS[kind] | EVERY_STEP | ({"expect_failure"} if kind in CHECKS else set())
    options = {key: value for key, value in table.items() if key != kind}
    unknown = set(options) - allowed
    if unknown:
        raise SceneError(f"{where}: {kind} does not take {', '.join(sorted(unknown))}")
    if kind in ("wait", "check"):
        conditions.parse(str(table[kind]))
    if kind in ("capture", "remember") and not PLAIN_NAME.fullmatch(str(table[kind])):
        raise SceneError(f"{where}: {table[kind]!r} is not a plain name")
    if kind == "settle" and table[kind] not in (True, "view"):
        raise SceneError(f"{where}: settle is true, or \"view\" to wait for no more than what is in view")
    if "until" in options:
        conditions.parse(str(options["until"]))
    if kind in ("key", "fly"):
        missing = [key for key in str(table[kind]).split("+") if key not in KEYS]
        if missing:
            raise SceneError(f"{where}: there is no key {', '.join(missing)}")
    if kind == "drag" and ("to" in options) == ("by" in options):
        raise SceneError(f"{where}: a drag goes `to` a target or `by` a distance")
    if kind == "fly" and not {"until", "frames"} & set(options):
        raise SceneError(f"{where}: say `until` when or for how many `frames` to fly")
    why, expected = str(options.pop("why", "")), options.pop("expect_failure", None)
    if expected is not None and not str(expected).strip():
        raise SceneError(f"{where}: an expected failure needs its reason")
    return Step(kind, table[kind], options, why, expected)


@dataclass
class Outcome:
    """How one step went."""

    step: str
    why: str
    result: str
    """`done` for an action, else `passed`, `failed`, `expected failure` or `unexpected pass`."""
    says: str = ""
    reason: str = ""
    frame: int = 0
    region: tuple[int, int, int, int] | None = None
    capture: str | None = None


@dataclass
class Capture:
    """A picture, or several frames in a row, with the state they show."""

    frames: list[pixels.Pixels]
    state: dict[str, object]


class StepFailed(RuntimeError):
    """An action could not be carried out, so the steps after it mean nothing."""


@dataclass
class Player:
    """Plays a scene's steps on a desk and keeps what they find."""

    scene: Scene
    desk: Desk
    state: State
    fixture: Fixture
    window_log: Path
    tell: Callable[[str], None] = print
    outcomes: list[Outcome] = field(default_factory=list)
    captures: dict[str, Capture] = field(default_factory=dict)
    remembered: dict[str, dict[str, object]] = field(default_factory=dict)
    held: str | None = None
    clicked: tuple[int, tuple[float, float]] = (-APART_FRAMES, (0, 0))
    """The frame and place of the last release."""

    # What a condition can name.

    def _names(self) -> dict[str, object]:
        sections = self.state.sections
        return {
            **self.remembered,
            **sections,
            "app": json.loads(self.window_log.read_text()) if self.window_log.exists() else {},
            "thing": self._thing,
            "shown": lambda name: self._find(name) is not None,
            "distance": lambda a, b: math.dist(a, b),
            "center": self._center,
            "tilt": self._tilt,
            "len": len, "abs": abs, "min": min, "max": max,
            "true": True, "false": False, "none": None,
        }  # fmt: skip

    def holds(self, condition: str) -> bool:
        return bool(conditions.evaluate(condition, self._names()))

    def _holds_yet(self, condition: str) -> bool:
        """As `holds`, but what is not there yet does not hold yet."""
        try:
            return self.holds(condition)
        except conditions.Missing:
            return False

    def _comes_to_hold(self, condition: str, frames: int | None) -> None:
        if not self.state.until(lambda: self._holds_yet(condition), frames):
            raise StepFailed(f"it never came to be; {self._explain(condition)}")

    def _alias(self, name: str) -> str:
        """The viewer's own name for what a scene calls by its short one.

        A waiting picture is known by its digest, and a folder by the whole
        path of folders it is in.
        """
        kind, _, of = name.partition(":")
        waiting, slash, part = of.partition("/")
        if waiting in self.fixture.waiting:
            return f"{kind}:{self.fixture.waiting[waiting]}{slash}{part}"
        if kind.startswith("folder"):
            things = [thing["name"] for thing in self.state.sections.get("things", [])]
            return next((full for full in things if full in (name, f"{kind}:catalog / {of}")), name)
        return name

    def _thing(self, name: str, then: Mapping[str, object] | None = None) -> dict[str, object]:
        """What the viewer says of a thing, now or in a remembered state."""
        wanted = self._alias(name)
        things = (self.state.sections if then is None else then).get("things", [])
        found = next((thing for thing in things if thing["name"] == wanted), None)
        if found is None:
            raise conditions.Missing(f"there is no {name}")
        return found

    def _center(self, name: str) -> list[float]:
        """Where the middle of a thing or button is on screen."""
        return [sum(places) / 4 for places in zip(*self._placed(name), strict=True)]

    def _tilt(self, name: str) -> float:
        """How far a thing leans on screen, in degrees: the slope of a line from its left side to its right."""
        (ax, ay), (bx, by), (cx, cy), (dx, dy) = self._placed(name)
        return math.degrees(math.atan2(by + cy - ay - dy, bx + cx - ax - dx))

    def _button(self, name: str) -> dict[str, object] | None:
        def plain(text: str) -> str:
            return "".join(text.split()).casefold()  # headings are l e t t e r - s p a c e d

        wanted = plain(self._alias(name))
        buttons = self.state.sections.get("buttons", [])
        exact = [button for button in buttons if wanted in (plain(button["name"]), plain(button["label"]))]
        loose = [button for button in buttons if plain(button["label"]).startswith(wanted)]
        return next(iter(exact or loose), None)

    def _pressed_button(self, name: str) -> dict[str, object] | None:
        """The button a name stands for, unless it is a thing in the world."""
        try:
            self._thing(name)
        except conditions.Missing:
            return self._button(name.removeprefix("button:"))
        return None

    def _find(self, name: str) -> Corners | None:
        """The corners of a thing, or of something to press, by name."""
        if name.startswith("gizmo:"):
            tip = (self.state.sections.get("gizmo") or {}).get(name[6:])
            return [tip] * 4 if tip else None
        try:
            return self._thing(name)["corners"]
        except conditions.Missing:
            button = self._button(name.removeprefix("button:"))
            return button["corners"] if button else None

    def _placed(self, name: str) -> Corners:
        corners = self._find(name)
        if corners is None:
            raise conditions.Missing(f"there is no {name}")
        return corners

    def _corners(self, target: object) -> Corners:
        if not isinstance(target, str):
            return [target] * 4
        corners = self._find(target)
        if corners is None:
            things = sorted({thing["name"] for thing in self.state.sections.get("things", [])})
            buttons = [button["label"] or button["name"] for button in self.state.sections.get("buttons", [])]
            raise StepFailed(f"{target} is not on screen; there is {', '.join(things)}; to press: {', '.join(buttons)}")
        return corners

    def _point(self, target: object, at: Sequence[float] = (0.5, 0.5)) -> tuple[float, float]:
        """A place in a target: `at` runs from its top left (0, 0) to its bottom right (1, 1)."""
        corners = self._corners(target)
        if all(corner == corners[0] for corner in corners):
            return corners[0][0], corners[0][1]
        placed = pixels.homography([(0, 0), (1, 0), (1, 1), (0, 1)], corners) @ [at[0], at[1], 1]
        return float(placed[0] / placed[2]), float(placed[1] / placed[2])

    # Actions.

    def _rest(self, target: object, options: Mapping[str, object]) -> None:
        """Rests the pointer on a target, whatever is in front of it there."""
        x, y = self._point(target, options.get("at", (0.5, 0.5)))
        self.desk.move(x, y)
        self._arrives(x, y)
        self.state.advance(HELD_FRAMES)

    def _arrives(self, x: float, y: float) -> None:
        """Waits until the viewer has the pointer here."""
        width, height = self.scene.size
        if not (0 <= x < width and 0 <= y < height):
            raise StepFailed(f"{x:.0f}, {y:.0f} is off the screen")

        def arrived() -> bool:
            return math.dist(self._pointer_at(), (x, y)) < 1.5

        if not self.state.until(arrived, DEFAULT_FRAMES):
            raise StepFailed(f"the pointer is at {self._pointer_at()}, not {x:.0f}, {y:.0f}")

    def _covering(self, target: object) -> str | None:
        """What takes a press instead of the thing the pointer was moved to."""
        pointer = self.state.sections["pointer"]
        if not isinstance(target, str):
            return None
        # A tile takes the press for the picture in it.
        pressed = re.sub("^tile-picture:", "tile:", target)
        button = None if target.startswith("gizmo:") else self._pressed_button(pressed)
        if button:
            if button["hovered"]:
                return None
            others = [other for other in self.state.sections["buttons"] if other["hovered"]]
            covering = [other["label"] or other["name"] for other in others]
            return covering[0] if covering else pointer["name"] or pointer["owner"]
        reached = self._alias(target) in (pointer["name"], pointer["owner"])
        return None if reached else pointer["name"] or pointer["owner"]

    def move(self, target: object, options: Mapping[str, object]) -> None:
        """Rests the pointer on a target, which must be what the viewer has there."""
        self._rest(target, options)
        covering = None if options.get("force") else self._covering(target)
        if covering:
            raise StepFailed(f"{target} is covered: the pointer is on {covering}")

    def press(self, button: str = "left", again: bool = False) -> None:
        """Presses a button; `again` makes it the second half of a double click."""
        frame, place = self.clicked
        if not again and math.dist(place, self._pointer_at()) < NEAR_PIXELS:
            self.state.advance(max(0, frame + APART_FRAMES - self.state.frame))
        self._hold(button, True)
        self.held = button

    def release(self) -> None:
        if self.held:
            self._hold(self.held, False)
            self.held = None
        self.clicked = self.state.frame, self._pointer_at()

    def _hold(self, button: str, down: bool) -> None:
        """Presses or lets go of a button, and waits until the viewer has drawn with that."""
        self.desk.button(button, down)

        def told() -> bool:
            return (button.capitalize() in self.state.sections["pointer"]["held"]) == down

        if not self.state.until(told, DEFAULT_FRAMES):
            raise StepFailed(f"the viewer never saw the {button} button go {'down' if down else 'up'}")
        self.state.advance(HELD_FRAMES)

    def _pointer_at(self) -> tuple[float, float]:
        return tuple(self.state.sections["pointer"]["at"] or (math.inf, math.inf))

    def _glide(self, start: Sequence[float], end: Sequence[float], frames: int) -> None:
        """Moves the pointer in a straight line, a step per frame."""
        for step in range(1, frames + 1):
            share = step / frames
            self.desk.move(*(a + (b - a) * share for a, b in zip(start, end, strict=True)))
            self.state.advance(1)

    def do(self, step: Step) -> None:
        """Carries out an action.

        Raises:
            StepFailed: It could not be.
        """
        options, value = step.options, step.value
        match step.kind:
            case "move":
                self.move(value, options)
            case "click":
                self.move(value, options)
                self.press(options.get("button", "left"))
                self.release()
            case "double_click":
                self.move(value, options)
                for again in (False, True):
                    self.press(again=again)
                    self.release()
            case "press":
                self.move(value, options)
                self.press(options.get("button", "left"))
            case "release":
                self.release()
            case "drag":
                self.move(value, options)
                start = self._point(value, options.get("at", (0.5, 0.5)))
                if "to" in options:
                    end = self._point(options["to"])
                else:
                    end = [a + b for a, b in zip(start, options["by"], strict=True)]
                self.press(options.get("button", "left"))
                self._glide(start, end, options.get("frames", 12))
                self._arrives(*end)
                self.state.advance(HELD_FRAMES)
                if not options.get("hold"):
                    self.release()
            case "wheel":
                if "on" in options:
                    self.move(options["on"], options)
                for _ in range(abs(value)):
                    self.desk.wheel(int(math.copysign(1, value)))
                    self.state.advance(2)
            case "look":
                self._look(value, options)
            case "fly":
                self._fly(str(value), options)
            case "key":
                codes = [KEYS[key] for key in str(value).split("+")]
                for code in codes:
                    self.desk.key(code, True)
                self.state.advance(HELD_FRAMES)
                for code in reversed(codes):
                    self.desk.key(code, False)
                self.state.advance(HELD_FRAMES)
            case "type":
                for character in str(value):
                    code, shifted = keys_for(character)
                    if shifted:
                        self.desk.key(KEYS["shift"], True)
                    self.desk.key(code, True)
                    self.state.advance(1)
                    self.desk.key(code, False)
                    if shifted:
                        self.desk.key(KEYS["shift"], False)
                    self.state.advance(1)
            case "wait":
                self._comes_to_hold(str(value), options.get("frames"))
            case "settle":
                self.settle(only_view=value == "view")
            case "remember":
                self.remembered[str(value)] = dict(self.state.sections)
            case "capture":
                self.capture(str(value), options.get("frames", 1))

    def _look(self, by: Sequence[float], options: Mapping[str, object]) -> None:
        """Turns the view with a right-button drag, from wherever the pointer is.

        The distance is covered in `frames`, or again and again `until`
        something holds.
        """
        if "from" in options:
            self.move(options["from"], {"force": True})
        frames = options.get("frames", 10)
        condition = options.get("until")
        self._hold("right", True)
        try:
            for _ in range(DEFAULT_FRAMES if condition else frames):
                if condition and self._holds_yet(str(condition)):
                    break
                self.desk.nudge(by[0] / frames, by[1] / frames)
                self.state.advance(1)
            else:
                if condition:
                    raise StepFailed(f"it never came to be; {self._explain(str(condition))}")
            self.state.advance(HELD_FRAMES)
        finally:
            self._hold("right", False)

    def _fly(self, keys: str, options: Mapping[str, object]) -> None:
        codes = [KEYS[key] for key in keys.split("+")]
        for code in codes:
            self.desk.key(code, True)
        try:
            if "until" in options:
                self._comes_to_hold(str(options["until"]), options.get("frames", DEFAULT_FRAMES))
            else:
                self.state.advance(options["frames"])
        finally:
            for code in reversed(codes):
                self.desk.key(code, False)
        self.state.advance(HELD_FRAMES)

    def settle(self, only_view: bool = False) -> None:
        """Waits until everything has loaded and nothing moves any more.

        A paused video has settled once its picture is the one for its time.
        `only_view` leaves out what is still loading for later: pictures out
        of view, and sharper copies of those in view.
        """
        still = 0
        last = None

        def settled() -> bool:
            nonlocal still, last
            sections = self.state.sections
            loading = sections["loading"]
            loaded = loading["missing"] == 0 if only_view else loading["quiet"]
            decoded = all(video["playing"] or video["current"] for video in sections["videos"].values())
            ready = loading["placed"] and loaded and decoded and not sections["camera"]["flying"]
            view = [sections["camera"], sections["things"], sections["buttons"]]
            still = still + 1 if ready and view == last else 0
            last = view
            return still >= STILL_FRAMES

        if not self.state.until(settled):
            late = {name: self.state.sections[name] for name in ("loading", "videos")}
            raise StepFailed(f"the view never settled: {late}")

    def capture(self, name: str, count: int = 1) -> None:
        # The frame on screen may be one the viewer drew before its last
        # state, so a copy is always of a frame shown from here on.
        frames = [self.desk.copy(fresh=True) for _ in range(count + 1)][1:]
        self.state.advance(1)
        shown = [pixels.from_screen(frame) for frame in frames]
        self.captures[name] = Capture(shown, dict(self.state.sections))

    # Checks.

    def _explain(self, condition: str) -> str:
        """The sections a condition names, as they are."""
        named = [name for name in self.state.sections if name in condition and name not in ("things", "buttons")]
        facts = {name: self.state.sections[name] for name in named}
        if "app" in condition:
            facts["app"] = self._names()["app"]
        says = [f"{name} is {json.dumps(value)}" for name, value in facts.items()]
        try:
            self.holds(condition)
        except conditions.Missing as error:
            says.insert(0, str(error))
        return ", ".join(says)

    def _shown(self, name: str | None, corners_of: str | None) -> tuple[Capture, Corners | None]:
        if name is None:
            name = f"step-{len(self.outcomes) + 1}"
            self.capture(name)
        if name not in self.captures:
            raise StepFailed(f"there is no capture {name}")
        capture = self.captures[name]
        if corners_of is None:
            return capture, None
        # Where it was when the picture was taken.
        now, self.state.sections = self.state.sections, capture.state
        try:
            return capture, self._corners(corners_of)
        finally:
            self.state.sections = now

    def find_out(self, step: Step) -> tuple[checks.Finding, str | None]:
        """Carries out a check: what it found, and in which capture."""
        options, value = step.options, step.value
        match step.kind:
            case "check":
                return checks.Finding(self.holds(str(value)), self._explain(str(value))), None
            case "reachable":
                self._rest(value, options)
                covering = self._covering(value)
                return checks.Finding(not covering, f"{covering or value} takes a press there"), None
            case "whole":
                corners = self._corners(value)
                return checks.whole(corners, self.scene.size, options.get("margin", 0)), None
            case "unchanged" | "changed":
                before, after = value
                first, within = self._shown(before, options.get("within"))
                second, _ = self._shown(after, None)
                ignoring = [
                    corners
                    for name in options.get("ignoring", [])
                    for capture in (before, after)
                    if (corners := self._corners_in(capture, name))
                ]
                compare = checks.unchanged if step.kind == "unchanged" else checks.changed
                return compare(first.frames[0], second.frames[0], within, ignoring), after
            case "steady":
                capture, within = self._shown(str(value), options.get("within"))
                return checks.steady(capture.frames, within), str(value)
        name = options.get("in") or f"step-{len(self.outcomes) + 1}"
        if name not in self.captures:
            self.capture(name)
        capture, corners = self._shown(name, str(value))
        if step.kind == "readable":
            return checks.readable(capture.frames[0], corners), name
        original = self.fixture.originals.get(str(value).partition(":")[2])
        if original is None:
            raise StepFailed(f"{value} has no original to compare with")
        return checks.matches_original(capture.frames[0], pixels.load(original), corners), name

    def _corners_in(self, capture: str, name: str) -> Corners | None:
        now, self.state.sections = self.state.sections, self.captures[capture].state
        try:
            return self._find(name)
        finally:
            self.state.sections = now

    def play(self) -> bool:
        """Plays every step; whether the scene passed."""
        for number, step in enumerate(self.scene.steps, 1):
            started = time.monotonic()
            finding, capture = None, None
            try:
                if step.kind in CHECKS:
                    finding, capture = self.find_out(step)
                else:
                    self.do(step)
                    capture = str(step.value) if step.kind == "capture" else None
            except (StepFailed, conditions.BadCondition) as error:
                self._keep(Outcome(str(step), step.why, "failed", str(error), frame=self.state.frame), number, started)
                self.capture("where-it-stopped")
                self.outcomes[-1].capture = "where-it-stopped"
                return False
            result = "done"
            if finding:
                names = {
                    (True, False): "passed",
                    (False, False): "failed",
                    (False, True): "expected failure",
                    (True, True): "unexpected pass",
                }
                result = names[finding.holds, step.expect_failure is not None]
            outcome = Outcome(str(step), step.why, result, finding.says if finding else "", step.expect_failure or "")
            outcome.frame, outcome.capture = self.state.frame, capture
            outcome.region = finding.region if finding else None
            self._keep(outcome, number, started)
        return all(outcome.result in ("done", "passed", "expected failure") for outcome in self.outcomes)

    def _keep(self, outcome: Outcome, number: int, started: float) -> None:
        self.outcomes.append(outcome)
        says = f": {outcome.says}" if outcome.says else ""
        took = time.monotonic() - started
        self.tell(f"{number:3}/{len(self.scene.steps)} {outcome.result:<16} {outcome.step}{says} [{took:.1f} s]")
