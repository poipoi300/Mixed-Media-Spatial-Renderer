"""A small Wayland client, in the standard library only.

It speaks the few protocols the driver needs: a virtual pointer and keyboard,
so input reaches the viewer through the compositor as a person's does, screen
copies of every frame shown, and a plain window for the fixture application.
Command-line tools cannot hold a button between two steps or copy
consecutive frames.
"""

from __future__ import annotations

import array
import contextlib
import itertools
import mmap
import os
import select
import socket
import struct
import time
from collections.abc import Callable, Iterator
from dataclasses import dataclass
from pathlib import Path

Handler = Callable[[int, "Reader"], None]

BUTTONS = {"left": 0x110, "right": 0x111, "middle": 0x112}

# Linux input event codes of the keys a scene can name.
KEYS = {
    "escape": 1, "backspace": 14, "tab": 15, "enter": 28, "ctrl": 29, "shift": 42,
    "alt": 56, "space": 57, "f1": 59, "right_ctrl": 97, "home": 102, "up": 103, "page_up": 104,
    "left": 105, "right": 106, "end": 107, "down": 108, "page_down": 109, "delete": 111,
}  # fmt: skip
for _first, _row in ((2, "1234567890-="), (16, "qwertyuiop[]"), (30, "asdfghjkl;'`"), (44, "zxcvbnm,./")):
    KEYS.update({_key: _first + _place for _place, _key in enumerate(_row)})
KEYS["`"] = 41

SHIFTED = dict(zip('!@#$%^&*()_+{}:"~<>?', "1234567890-=[];'`,./", strict=True))

_KEYMAP = b"""xkb_keymap {
xkb_keycodes { include "evdev+aliases(qwerty)" };
xkb_types { include "complete" };
xkb_compat { include "complete" };
xkb_symbols { include "pc+us+inet(evdev)" };
};\0"""


def keys_for(character: str) -> tuple[int, bool]:
    """The key that types `character` on a US keyboard, and whether shift is held."""
    if character in SHIFTED:
        return KEYS[SHIFTED[character]], True
    names = {" ": "space", "\n": "enter", "\t": "tab"}
    name = names.get(character, character.lower())
    if name not in KEYS:
        raise ValueError(f"no key types {character!r}")
    return KEYS[name], character.isupper()


class Stopped(RuntimeError):
    """A program of the run ended or hangs."""


class WaylandError(Stopped):
    """The compositor refused a request or went away."""


class Reader:
    """Reads the arguments of one event."""

    def __init__(self, data: bytes, fds: list[int]):
        self.data, self.at, self.fds = data, 0, fds

    def uint(self) -> int:
        (value,) = struct.unpack_from("=I", self.data, self.at)
        self.at += 4
        return value

    def int(self) -> int:
        (value,) = struct.unpack_from("=i", self.data, self.at)
        self.at += 4
        return value

    def fixed(self) -> float:
        return self.int() / 256

    def array(self) -> bytes:
        size = self.uint()
        value = self.data[self.at : self.at + size]
        self.at += (size + 3) & ~3
        return value

    def string(self) -> str:
        return self.array().rstrip(b"\0").decode()

    def fd(self) -> int:
        return self.fds.pop(0)


def _pack(arguments: tuple[object, ...]) -> bytes:
    parts = []
    for argument in arguments:
        if isinstance(argument, bool):
            raise TypeError("pass 0 or 1")
        if isinstance(argument, float):  # Wayland's 24.8 fixed point
            parts.append(struct.pack("=i", round(argument * 256)))
        elif isinstance(argument, int):
            parts.append(struct.pack("=I", argument & 0xFFFFFFFF))
        elif isinstance(argument, str):
            text = argument.encode() + b"\0"
            parts.append(struct.pack("=I", len(text)) + text.ljust((len(text) + 3) & ~3, b"\0"))
        else:
            raise TypeError(f"cannot send {argument!r}")
    return b"".join(parts)


@contextlib.contextmanager
def _answering() -> Iterator[None]:
    """A compositor that ended breaks the socket in one of several ways."""
    try:
        yield
    except OSError as error:
        raise WaylandError(f"the compositor is gone: {error}") from error


class Connection:
    """A client's connection: its objects, their events, and the globals on offer."""

    def __init__(self, path: Path):
        self.socket = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            with _answering():
                self.socket.connect(str(path))
        except WaylandError:
            self.socket.close()
            raise
        self._ids = itertools.count(2)
        self._handlers: dict[int, Handler] = {1: self._display_event}
        self._buffer, self._fds = b"", []
        self.offered: dict[str, tuple[int, int]] = {}
        self.registry = self.new(self._registry_event)
        self.send(1, 1, self.registry)
        self.roundtrip()

    @property
    def peer(self) -> int:
        """The process id of the compositor at the other end."""
        credentials = self.socket.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
        return struct.unpack("=iII", credentials)[0]

    def new(self, handler: Handler | None = None) -> int:
        """Reserves an object id whose events go to `handler`."""
        name = next(self._ids)
        self._handlers[name] = handler or (lambda _event, _reader: None)
        return name

    def bind(self, interface: str, version: int, handler: Handler | None = None) -> int:
        """Binds a global. Raises `WaylandError` when the compositor lacks it."""
        if interface not in self.offered:
            raise WaylandError(f"the compositor does not offer {interface}")
        number, highest = self.offered[interface]
        name = self.new(handler)
        self.send(self.registry, 0, number, interface, min(version, highest), name)
        return name

    def send(self, target: int, request: int, *arguments: object, fds: tuple[int, ...] = ()) -> None:
        body = _pack(arguments)
        message = struct.pack("=II", target, (len(body) + 8) << 16 | request) + body
        ancillary = [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", fds))] if fds else []
        with _answering():
            sent = self.socket.sendmsg([message], ancillary)
            self.socket.sendall(message[sent:])

    def _display_event(self, event: int, reader: Reader) -> None:
        if event == 0:
            target, code, text = reader.uint(), reader.uint(), reader.string()
            raise WaylandError(f"protocol error {code} on object {target}: {text}")
        # delete_id: ids are never reused, so there is nothing to free.

    def _registry_event(self, event: int, reader: Reader) -> None:
        if event == 0:
            number, interface, version = reader.uint(), reader.string(), reader.uint()
            self.offered[interface] = (number, version)

    def dispatch(self, timeout: float | None = None) -> bool:
        """Handles what has arrived, waiting up to `timeout` seconds for something."""
        if not select.select([self.socket], [], [], timeout)[0]:
            return False
        with _answering():
            data, ancillary, _, _ = self.socket.recvmsg(1 << 16, socket.CMSG_SPACE(4 * 28))
        if not data:
            raise WaylandError("the compositor closed the connection")
        for level, kind, payload in ancillary:
            if level == socket.SOL_SOCKET and kind == socket.SCM_RIGHTS:
                received = array.array("i")
                received.frombytes(payload[: len(payload) // 4 * 4])
                self._fds.extend(received)
        self._buffer += data
        while len(self._buffer) >= 8:
            target, header = struct.unpack_from("=II", self._buffer)
            size, event = header >> 16, header & 0xFFFF
            if len(self._buffer) < size:
                break
            body, self._buffer = self._buffer[8:size], self._buffer[size:]
            handler = self._handlers.get(target)
            if handler:
                handler(event, Reader(body, self._fds))
        return True

    def roundtrip(self) -> None:
        """Waits until the compositor has handled everything sent so far."""
        done = []
        self.send(1, 0, self.new(lambda _event, _reader: done.append(True)))
        while not done:
            if not self.dispatch(30):
                raise WaylandError("the compositor does not answer")

    def close(self) -> None:
        self.socket.close()


class SharedBuffer:
    """A `wl_buffer` in shared memory."""

    def __init__(self, connection: Connection, shm: int, width: int, height: int, stride: int, format_: int):
        self.connection, self.size = connection, stride * height
        fd = os.memfd_create("scene-driver")
        try:
            os.ftruncate(fd, self.size)
            self.memory = mmap.mmap(fd, self.size)
            pool = connection.new()
            connection.send(shm, 0, pool, self.size, fds=(fd,))
        finally:
            os.close(fd)
        self.id = connection.new()
        connection.send(pool, 0, self.id, 0, width, height, stride, format_)
        connection.send(pool, 1)

    def destroy(self) -> None:
        self.connection.send(self.id, 0)
        self.memory.close()


@dataclass(frozen=True)
class RawFrame:
    """A copy of the screen as the compositor hands it over: 32-bit BGRX rows."""

    width: int
    height: int
    stride: int
    rgb_order: bool
    data: bytes


class Desk:
    """The driver's hands and eyes on the private compositor."""

    def __init__(self, path: Path, size: tuple[int, int]):
        self.connection = connection = Connection(path)
        self.size = size
        self.seat = connection.bind("wl_seat", 1)
        self.output = connection.bind("wl_output", 1)
        self.shm = connection.bind("wl_shm", 1)
        pointers = connection.bind("zwlr_virtual_pointer_manager_v1", 1)
        self.pointer = connection.new()
        connection.send(pointers, 0, self.seat, self.pointer)
        keyboards = connection.bind("zwp_virtual_keyboard_manager_v1", 1)
        self.keyboard = connection.new()
        connection.send(keyboards, 0, self.seat, self.keyboard)
        fd = os.memfd_create("keymap")
        os.write(fd, _KEYMAP)
        connection.send(self.keyboard, 0, 1, len(_KEYMAP), fds=(fd,))
        os.close(fd)
        self.copier = connection.bind("zwlr_screencopy_manager_v1", 3)
        self.held_modifiers = 0
        connection.roundtrip()

    @staticmethod
    def _now() -> int:
        return time.monotonic_ns() // 1_000_000 & 0xFFFFFFFF

    def _pointer(self, request: int, *arguments: object) -> None:
        self.connection.send(self.pointer, request, *arguments)
        self.connection.send(self.pointer, 4)  # frame
        self.connection.roundtrip()

    def move(self, x: float, y: float) -> None:
        """Puts the pointer at a window pixel."""
        width, height = self.size
        x, y = min(max(x, 0), width - 1), min(max(y, 0), height - 1)
        # In 64ths, so an aim between two pixels is kept.
        self._pointer(1, self._now(), round(x * 64), round(y * 64), width * 64, height * 64)

    def nudge(self, dx: float, dy: float) -> None:
        """Moves the pointer by a distance, as a mouse does, also while it is locked."""
        self._pointer(0, self._now(), float(dx), float(dy))

    def button(self, name: str, down: bool) -> None:
        self._pointer(2, self._now(), BUTTONS[name], int(down))

    def wheel(self, clicks: int) -> None:
        """Turns the wheel; positive scrolls down."""
        self.connection.send(self.pointer, 5, 0)  # the source is a wheel
        self._pointer(7, self._now(), 0, clicks * 15.0, clicks)

    def key(self, code: int, down: bool) -> None:
        self.connection.send(self.keyboard, 1, self._now(), code, int(down))
        modifier = {KEYS["shift"]: 1, KEYS["ctrl"]: 4, KEYS["alt"]: 8, KEYS["right_ctrl"]: 4}.get(code)
        if modifier:
            self.held_modifiers = self.held_modifiers | modifier if down else self.held_modifiers & ~modifier
            self.connection.send(self.keyboard, 2, self.held_modifiers, 0, 0, 0)
        self.connection.roundtrip()

    def copy(self, fresh: bool = False, timeout: float = 120) -> RawFrame:
        """Copies the screen, without the pointer.

        Args:
            fresh: Wait for the next frame the viewer shows instead of copying
                the one on screen.
            timeout: Seconds without a frame after which the viewer is taken
                for stuck.
        """
        offers: list[tuple[int, int, int, int]] = []
        ended: list[str] = []

        def handle(event: int, reader: Reader) -> None:
            if event == 0:
                offers.append((reader.uint(), reader.uint(), reader.uint(), reader.uint()))
            elif event in (2, 3):
                ended.append("ready" if event == 2 else "failed")
            elif event == 6:
                ended.append("offered")

        connection = self.connection
        frame = connection.new(handle)
        connection.send(self.copier, 0, frame, 0, self.output)
        deadline = time.monotonic() + timeout
        while "offered" not in ended and "failed" not in ended:
            connection.dispatch(max(0.0, deadline - time.monotonic()))
            if time.monotonic() > deadline:
                raise WaylandError("the compositor offers no frame")
        # Formats 0 and 1 are BGRA and BGRX; the two codes are RGBA and RGBX.
        rgb = {0x34324241, 0x34324258}
        offer = next((offer for offer in offers if offer[0] in {0, 1} | rgb), None)
        if offer is None or "failed" in ended:
            raise WaylandError(f"no usable screen format among {[hex(offer[0]) for offer in offers]}")
        format_, width, height, stride = offer
        buffer = SharedBuffer(connection, self.shm, width, height, stride, format_)
        try:
            connection.send(frame, 2 if fresh else 0, buffer.id)
            while "ready" not in ended and "failed" not in ended:
                if not connection.dispatch(max(0.0, deadline - time.monotonic())):
                    raise WaylandError(f"no new frame within {timeout:.0f} s")
            if "failed" in ended:
                raise WaylandError("the screen copy failed")
            return RawFrame(width, height, stride, format_ in rgb, buffer.memory[:])
        finally:
            connection.send(frame, 1)
            buffer.destroy()

    def close(self) -> None:
        self.connection.close()
