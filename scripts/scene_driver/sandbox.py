"""A desk of its own for a scripted run: display, sound, folders and settings.

Nothing here can reach the user's screen, speakers, catalogs or settings. The
environment is built from nothing rather than cleaned, `check` refuses to
start anything that could reach outside it, `check_running` looks at what
each started process really got, and where the kernel has Landlock, it lets
none of them change a file anywhere else.
"""

from __future__ import annotations

import ctypes
import os
import shutil
import signal
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Mapping, Sequence
from pathlib import Path

from .wayland import Connection, Stopped

# Passed on because they say where tools and libraries are, not whose desk
# this is.
KEPT = (
    "PATH",
    "LD_LIBRARY_PATH",
    "LIBGL_DRIVERS_PATH",
    "GBM_BACKENDS_PATH",
    "XKB_CONFIG_ROOT",
    "FONTCONFIG_FILE",
    "FONTCONFIG_PATH",
    "FFMPEG",
    "RUST_BACKTRACE",
    "RUST_LOG",
)
# Each of these leads to a running desktop, its sound or its services.
FORBIDDEN = (
    "DISPLAY",
    "WAYLAND_SOCKET",
    "NIRI_SOCKET",
    "SWAYSOCK",
    "I3SOCK",
    "HYPRLAND_INSTANCE_SIGNATURE",
    "PIPEWIRE_REMOTE",
    "PULSE_COOKIE",
    "XAUTHORITY",
    "SPATIAL_API_TOKEN",
    "SPATIAL_API_TOKEN_FILE",
)
# What sound libraries, buses and settings must be pointed at. `{run}` is the
# sandbox and `{runtime}` its runtime folder.
REQUIRED = {
    "XDG_RUNTIME_DIR": "{runtime}",
    "PIPEWIRE_RUNTIME_DIR": "{runtime}/no-pipewire",
    "PULSE_SERVER": "/dev/null",
    "PULSE_RUNTIME_PATH": "{runtime}/no-pulse",
    "ALSA_CONFIG_PATH": "/dev/null",
    "DBUS_SESSION_BUS_ADDRESS": "disabled:",
    "DBUS_SYSTEM_BUS_ADDRESS": "disabled:",
    "HOME": "{run}/home",
    "XDG_CONFIG_HOME": "{run}/home/.config",
    "XDG_DATA_HOME": "{run}/home/.local/share",
    "XDG_STATE_HOME": "{run}/home/.local/state",
    "XDG_CACHE_HOME": "{run}/home/.cache",
    "TMPDIR": "{run}/tmp",
}
LOG_LIMIT = 64 * 1024 * 1024
SOFTWARE_VULKAN = ("/usr/share/vulkan/icd.d", "/etc/vulkan/icd.d")


# Every shape a program can ask for (cursor-shape-v1), and the old default.
CURSORS = (
    "default context-menu help pointer progress wait cell crosshair text vertical-text alias copy move "
    "no-drop not-allowed grab grabbing e-resize n-resize ne-resize nw-resize s-resize se-resize sw-resize "
    "w-resize ew-resize ns-resize nesw-resize nwse-resize col-resize row-resize all-scroll zoom-in zoom-out "
    "left_ptr"
).split()


def hide_pointer(folder: Path) -> dict[str, str]:
    """Makes a cursor theme of transparent pixels, and the variables that choose it.

    The compositor draws the pointer into every screen copy, where it would
    cover what a check compares. Reports mark its place instead.
    """
    cursors = folder / "invisible/cursors"
    cursors.mkdir(parents=True)
    (folder / "invisible/index.theme").write_text("[Icon Theme]\nName=invisible\n")
    image = struct.pack("<9I", 36, 0xFFFD0002, 24, 1, 1, 1, 0, 0, 0) + bytes(4)
    header = b"Xcur" + struct.pack("<3I", 16, 0x10000, 1) + struct.pack("<3I", 0xFFFD0002, 24, 28)
    for name in CURSORS:
        (cursors / name).write_bytes(header + image)
    return {"XCURSOR_PATH": str(folder), "XCURSOR_THEME": "invisible", "XCURSOR_SIZE": "24"}


class Refused(RuntimeError):
    """Something could have reached the user's own session."""


class Unavailable(RuntimeError):
    """This machine lacks a tool the driver needs."""


def expected(run: Path, runtime: Path) -> dict[str, str]:
    """The values `REQUIRED` stands for in one sandbox."""
    return {name: value.format(run=run, runtime=runtime) for name, value in REQUIRED.items()}


def check(environment: Mapping[str, str], run: Path, runtime: Path, compositor: int | None) -> None:
    """Refuses an environment from which the user's session is reachable.

    Args:
        environment: What a process is about to be started with.
        run: The sandbox's folder.
        runtime: Its runtime folder, where its sockets are.
        compositor: The process id of the private compositor, or nothing for
            starting that compositor itself.

    Raises:
        Refused: Naming everything that is wrong.
    """
    wrong = [f"{name} is set" for name in FORBIDDEN if name in environment]
    for name, value in expected(run, runtime).items():
        if environment.get(name) != value:
            wrong.append(f"{name} is {environment.get(name)!r}, not {value!r}")
    status = os.lstat(runtime)
    if not stat.S_ISDIR(status.st_mode) or status.st_uid != os.getuid() or status.st_mode & 0o077:
        wrong.append(f"{runtime} is not a folder only this user can enter")
    real_runtime = os.environ.get("XDG_RUNTIME_DIR")
    if real_runtime and os.path.realpath(real_runtime) == os.path.realpath(runtime):
        wrong.append(f"{runtime} is the session's own runtime folder")
    if os.path.realpath(run) == os.path.realpath(Path.home()):
        wrong.append(f"{run} is the user's home folder")
    for name in ("home", "home/.config", "home/.local/share", "home/.cache"):
        inside = run / name
        if inside.is_symlink() or not inside.resolve().is_relative_to(run.resolve()):
            wrong.append(f"{inside} leads out of the sandbox")
    display = environment.get("WAYLAND_DISPLAY")
    if compositor is None:
        if display is not None:
            wrong.append("WAYLAND_DISPLAY is set before there is a private compositor")
        if environment.get("WLR_BACKENDS") != "headless":
            wrong.append("the compositor is not told to stay headless")
    elif not display or Path(display).name != display:
        wrong.append(f"WAYLAND_DISPLAY is {display!r}, not a socket name")
    else:
        path = runtime / display
        if path.is_symlink() or not path.exists():
            wrong.append(f"{path} is not the private compositor's socket")
        else:
            connection = Connection(path)
            peer = connection.peer
            connection.close()
            if peer != compositor:
                wrong.append(f"process {peer} answers at {path}, not the private compositor {compositor}")
    if wrong:
        raise Refused("refusing to start: " + "; ".join(wrong))


def _environment_of(pid: int) -> str:
    """What a process was started with.

    The kernel shows nothing for a program it is still loading, which on a busy
    machine can take a while, nor for one that has ended.
    """
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if raw := Path(f"/proc/{pid}/environ").read_bytes():
            return raw.decode(errors="replace")
        if Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()[0] in "ZX":
            break
        time.sleep(0.005)
    raise Stopped(f"process {pid} has ended or never got going")


def check_running(pid: int, run: Path, runtime: Path) -> None:
    """Refuses to go on when a started process can reach outside the sandbox."""
    try:
        raw = _environment_of(pid)
        files = list(Path(f"/proc/{pid}/fd").iterdir())
    except OSError as error:  # it has just ended
        raise Stopped(f"process {pid} cannot be checked: {error}") from error
    got = dict(entry.split("=", 1) for entry in raw.split("\0") if "=" in entry)
    wrong = [f"{name} is set" for name in FORBIDDEN if name in got]
    wrong += [
        f"{name} is {got.get(name)!r}" for name, value in expected(run, runtime).items() if got.get(name) != value
    ]
    for entry in files:
        try:
            target = os.readlink(entry)
        except OSError:  # closed since it was listed
            continue
        if target.startswith(("/dev/snd/", "/dev/input/")):
            wrong.append(f"it opened {target}")
    if wrong:
        raise Refused(f"process {pid} is not isolated: " + "; ".join(wrong))


# Loaded before any fork, where it could deadlock.
_LIBC = ctypes.CDLL(None, use_errno=True) if sys.platform == "linux" else None
_PR_SET_PDEATHSIG, _PR_SET_NO_NEW_PRIVS = 1, 38
# Landlock's system calls have these numbers on every architecture.
_CREATE_RULESET, _ADD_RULE, _RESTRICT_SELF = 444, 445, 446
_LANDLOCK_PATH = 1
# Writing, truncating, and making, moving or removing any kind of file. The
# third version of Landlock (Linux 6.2) is the first to know them all.
_WRITES = 1 << 1 | sum(1 << bit for bit in range(4, 15))
_FILE_WRITES = 1 << 1 | 1 << 14


def _syscall(number: int, *arguments: object) -> int:
    wide = [ctypes.c_long(argument) if isinstance(argument, int) else argument for argument in arguments]
    return _LIBC.syscall(ctypes.c_long(number), *wide)


def _prctl(option: int, value: int) -> int:
    return _LIBC.prctl(option, *(ctypes.c_ulong(argument) for argument in (value, 0, 0, 0)))


def end_with_driver() -> None:
    """Has the kernel end this process with the driver, even when that is killed."""
    _prctl(_PR_SET_PDEATHSIG, signal.SIGTERM)


def write_only_in(folders: Sequence[Path]) -> int | None:
    """Rules under which a process can change files in these folders only.

    Returns:
        The rules' file descriptor, or nothing where the kernel has no
        Landlock; the environment is then all that keeps writes inside.
    """
    if _syscall(_CREATE_RULESET, None, 0, 1) < 3:
        return None
    rules = _syscall(_CREATE_RULESET, struct.pack("=Q", _WRITES), 8, 0)
    if rules < 0:
        raise Refused(f"the kernel refused the write rules: {os.strerror(ctypes.get_errno())}")
    for folder in folders:
        place = os.open(folder, os.O_PATH | os.O_CLOEXEC)
        rule = struct.pack("=Qi", _WRITES if folder.is_dir() else _FILE_WRITES, place)
        failed = _syscall(_ADD_RULE, rules, _LANDLOCK_PATH, rule, 0)
        os.close(place)
        if failed:
            raise Refused(f"the kernel refused a write rule: {os.strerror(ctypes.get_errno())}")
    return rules


def _confine(rules: int | None) -> None:
    """Runs in a new process before its program, which cannot undo any of it."""
    end_with_driver()
    # No setuid helper such as pkexec, which would ask on the real desktop.
    confined = not _prctl(_PR_SET_NO_NEW_PRIVS, 1)
    if rules is not None:
        confined = confined and not _syscall(_RESTRICT_SELF, rules, 0)
    if not confined:
        raise OSError(ctypes.get_errno(), "the process could not be confined")


class Service:
    """A process of the run with a bounded log, ended by its process group."""

    def __init__(
        self,
        name: str,
        command: Sequence[str | Path],
        environment: Mapping[str, str],
        log: Path,
        cwd: Path,
        rules: int | None = None,
    ):
        self.name, self.log = name, log
        self.process = subprocess.Popen(
            [str(part) for part in command],
            env=dict(environment),
            cwd=cwd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            preexec_fn=lambda: _confine(rules),
        )
        self._reader = threading.Thread(target=self._keep_log, daemon=True)
        self._reader.start()

    def _keep_log(self) -> None:
        # The log is bounded here and not with `ulimit -f`, which would also
        # bound the files software Vulkan allocates its memory from.
        written = 0
        with self.log.open("wb") as log:
            while chunk := self.process.stdout.read1(1 << 16):
                if written < LOG_LIMIT:
                    log.write(chunk[: LOG_LIMIT - written])
                    log.flush()
                written += len(chunk)

    @property
    def alive(self) -> bool:
        return self.process.poll() is None

    def tail(self, lines: int = 20) -> str:
        if not self.log.exists():
            return ""
        return "\n".join(self.log.read_text(errors="replace").splitlines()[-lines:])

    def require_alive(self) -> None:
        if not self.alive:
            self._reader.join(timeout=5)
            raise Stopped(f"{self.name} ended with {self.process.returncode}:\n{self.tail()}")

    def stop(self) -> None:
        for number in (signal.SIGTERM, signal.SIGKILL):
            try:
                os.killpg(self.process.pid, number)
            except ProcessLookupError:
                pass
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                continue
            if number == signal.SIGTERM:
                continue  # whatever it started is told to end as well
        self._reader.join(timeout=5)
        if not self._reader.is_alive():
            self.process.stdout.close()


def software_vulkan() -> Path:
    """Mesa's CPU driver, which draws the same picture on every machine."""
    folders = [Path(folder) for folder in SOFTWARE_VULKAN]
    found = [path for folder in folders for path in sorted(folder.glob("lvp_icd*.json"))]
    if not found:
        raise Unavailable("Mesa's lavapipe is missing (package mesa-vulkan-drivers); --gpu uses the graphics card")
    return found[0]


class Sandbox:
    """The private folders, compositor and processes of one run.

    Use it as a context manager: leaving it ends every process and deletes
    its folders.
    """

    def __init__(self, logs: Path, size: tuple[int, int], gpu: bool = False):
        self.logs, self.size = logs, size
        self.services: list[Service] = []
        self.compositor: Service | None = None
        self.display: str | None = None
        # Socket paths are limited to 108 bytes, so this one stays short.
        self.runtime = Path(tempfile.mkdtemp(prefix="sd.", dir="/tmp"))
        self.run = Path(tempfile.mkdtemp(prefix=".sandbox.", dir=logs))
        for name in ("home/.config", "home/.local/share", "home/.local/state", "home/.cache", "tmp", "bin"):
            (self.run / name).mkdir(parents=True)
        self.looks = hide_pointer(self.run / "cursors")
        # Devices are the graphics card and /dev/null; `check_running` refuses
        # sound and input devices.
        writable = [logs, self.run, self.runtime, Path("/dev"), Path("/proc")]
        if not gpu:
            driver = str(software_vulkan())
            # Compiled shaders only, kept beside the runs: they are most of
            # what a start waits for.
            shaders = logs.parents[1] / ".shaders"
            shaders.mkdir(exist_ok=True)
            writable.append(shaders)
            self.looks["MESA_SHADER_CACHE_DIR"] = str(shaders)
            self.looks |= {"VK_DRIVER_FILES": driver, "VK_ICD_FILENAMES": driver, "LIBGL_ALWAYS_SOFTWARE": "1"}
        self.rules = write_only_in(writable)

    def environment(self) -> dict[str, str]:
        """What every process of the run is started with."""
        kept = {name: os.environ[name] for name in KEPT if name in os.environ}
        path = f"{self.run / 'bin'}{os.pathsep}{kept.get('PATH', os.defpath)}"
        display = {"WAYLAND_DISPLAY": self.display} if self.display else {}
        steady = {"PATH": path, "LANG": "C.UTF-8", "TZ": "UTC"}
        return kept | steady | self.looks | expected(self.run, self.runtime) | display

    def start(self, name: str, command: Sequence[str | Path]) -> Service:
        """Starts a process after `check`, and looks at it once it runs."""
        if self.compositor is None:
            raise Refused("refusing to start: there is no private compositor yet")
        environment = self.environment()
        check(environment, self.run, self.runtime, self.compositor.process.pid)
        service = Service(name, command, environment, self.logs / f"{name}.log", self.run, self.rules)
        self.services.append(service)
        self.check_services()
        return service

    def check_services(self) -> None:
        """Looks at what every process of the run really got."""
        for service in self.services:
            service.require_alive()
            check_running(service.process.pid, self.run, self.runtime)

    def start_compositor(self) -> Path:
        """Starts headless sway and returns the path of its socket."""
        sway = shutil.which("sway")
        if sway is None:
            raise Unavailable("sway is not on PATH")
        config = self.run / "sway.conf"
        width, height = self.size
        config.write_text(
            "xwayland disable\n"
            f"output HEADLESS-1 mode {width}x{height} scale 1\n"
            "seat * xcursor_theme invisible 24\n"
            "default_border none\n"
            'for_window [app_id=".*"] fullscreen enable\n'
        )
        failures = []
        for renderer in ("gles2", "pixman"):
            environment = self.environment() | {
                "WLR_BACKENDS": "headless",
                "WLR_RENDERER": renderer,
                "WLR_LIBINPUT_NO_DEVICES": "1",
            }
            check(environment, self.run, self.runtime, None)
            service = Service("sway", [sway, "-c", config], environment, self.logs / "sway.log", self.run, self.rules)
            deadline = time.monotonic() + 60
            while service.alive and time.monotonic() < deadline:
                sockets = [path for path in self.runtime.glob("wayland-*") if path.is_socket()]
                if sockets:
                    self.compositor, self.display = service, sockets[0].name
                    self.services.append(service)
                    check_running(service.process.pid, self.run, self.runtime)
                    check(self.environment(), self.run, self.runtime, service.process.pid)
                    return sockets[0]
                time.sleep(0.02)
            service.stop()
            failures.append(f"{renderer}: {service.tail(5)}")
        raise Unavailable("headless sway did not start:\n" + "\n".join(failures))

    def __enter__(self) -> Sandbox:
        return self

    def __exit__(self, *_: object) -> None:
        for service in reversed(self.services):
            service.stop()
        if self.rules is not None:
            os.close(self.rules)
        shutil.rmtree(self.runtime, ignore_errors=True)
        shutil.rmtree(self.run, ignore_errors=True)
