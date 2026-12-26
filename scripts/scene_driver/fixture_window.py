"""A small application to show as a live window.

It lists what it was given (clicks with their place, typed text, wheel turns)
and writes the same to `$FIXTURE_LOG`, so a scene can tell that input reached
the window and not only the viewer. It takes any size it is asked for.
"""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

from .wayland import KEYS, SHIFTED, Connection, Reader, SharedBuffer

SIZE = (720, 480)


class App:
    """The window and everything it was given."""

    def __init__(self, title: str, log: Path):
        self.title, self.log = title, log
        self.width, self.height = SIZE
        self.text, self.clicks, self.wheel, self.focused = "", [], 0, False
        self.pointer = (0.0, 0.0)
        self.shift = False
        self.open, self.stale = True, True
        self.shifted = {plain: shifted for shifted, plain in SHIFTED.items()}
        self.typed = {code: name for name, code in KEYS.items() if len(name) == 1}

    def as_dict(self) -> dict[str, object]:
        return {"text": self.text, "clicks": self.clicks, "wheel": self.wheel, "focused": self.focused}

    def draw(self) -> bytes:
        image = Image.new("RGB", (self.width, self.height), (246, 244, 238))
        draw = ImageDraw.Draw(image)
        draw.rectangle([0, 0, self.width, 64], fill=(35, 74, 92))
        draw.text((24, 32), self.title, (255, 255, 255), ImageFont.load_default(30), anchor="lm")
        clicks = len(self.clicks)
        lines = [f"Typed: {self.text}", f"Clicks: {clicks}", f"Wheel: {self.wheel}"]
        for row, line in enumerate(lines):
            draw.text((24, 110 + row * 44), line, (24, 26, 30), ImageFont.load_default(24), anchor="lm")
        for column in range(24, self.width - 24, 6):  # fine lines, which blur first
            draw.line([column, 260, column, 330], fill=(24, 26, 30), width=2)
        for x, y in self.clicks:
            draw.ellipse([x - 9, y - 9, x + 9, y + 9], outline=(196, 60, 40), width=4)
        if self.focused and self.height > 348:
            draw.rectangle([4, 344, self.width - 4, self.height - 4], outline=(35, 74, 92), width=4)
        red, green, blue = image.split()
        return Image.merge("RGBX", (blue, green, red, red)).tobytes()

    def changed(self) -> None:
        self.stale = True
        pending = self.log.with_suffix(".part")
        pending.write_text(json.dumps(self.as_dict()))
        pending.replace(self.log)  # a reader never sees half a file

    def pointer_event(self, event: int, reader: Reader) -> None:
        if event == 0:
            reader.uint(), reader.uint()
            self.pointer = (reader.fixed(), reader.fixed())
        elif event == 2:
            reader.uint()
            self.pointer = (reader.fixed(), reader.fixed())
        elif event == 3:
            reader.uint(), reader.uint(), reader.uint()
            if reader.uint() == 1:
                self.clicks.append([round(place, 1) for place in self.pointer])
                self.changed()
        elif event == 4:
            reader.uint()
            if reader.uint() == 0:
                self.wheel += 1 if reader.fixed() > 0 else -1
                self.changed()

    def keyboard_event(self, event: int, reader: Reader) -> None:
        if event == 0:
            reader.uint()
            os.close(reader.fd())  # keys are read by their place on a US keyboard
        elif event in (1, 2):
            self.focused = event == 1
            self.changed()
        elif event == 3:
            reader.uint(), reader.uint()
            code, down = reader.uint(), reader.uint() == 1
            if code == KEYS["shift"]:
                self.shift = down
            elif down and code == KEYS["backspace"]:
                self.text = self.text[:-1]
                self.changed()
            elif down and (code in self.typed or code == KEYS["space"]):
                letter = self.typed.get(code, " ")
                self.text += self.shifted.get(letter, letter.upper()) if self.shift else letter
                self.changed()

    def run(self) -> None:
        path = Path(os.environ["XDG_RUNTIME_DIR"]) / os.environ["WAYLAND_DISPLAY"]
        connection = Connection(path)
        compositor = connection.bind("wl_compositor", 4)
        shm = connection.bind("wl_shm", 1)
        shell: list[int] = []
        shell.append(
            connection.bind("xdg_wm_base", 1, lambda _event, reader: connection.send(shell[0], 3, reader.uint()))
        )
        seat = connection.bind("wl_seat", 5)
        connection.send(seat, 0, connection.new(self.pointer_event))
        connection.send(seat, 1, connection.new(self.keyboard_event))
        surface, xdg_surface, toplevel = connection.new(), 0, 0
        connection.send(compositor, 0, surface)
        ready = []

        def configure(_event: int, reader: Reader) -> None:
            connection.send(xdg_surface, 4, reader.uint())
            ready.append(True)
            self.stale = True

        def window_event(event: int, reader: Reader) -> None:
            self.open &= event != 1
            if event == 0:
                width, height = reader.uint(), reader.uint()
                if width and height:  # zero leaves the size to the window
                    self.width, self.height = width, height

        xdg_surface = connection.new(configure)
        connection.send(shell[0], 2, xdg_surface, surface)
        toplevel = connection.new(window_event)
        connection.send(xdg_surface, 1, toplevel)
        connection.send(toplevel, 2, self.title)
        connection.send(toplevel, 3, "fixture-window")
        connection.send(surface, 6)

        def new_buffers() -> list[SharedBuffer]:
            """Two buffers to use in turn, so the one on screen is never drawn into."""
            size = (self.width, self.height, self.width * 4)
            return [SharedBuffer(connection, shm, *size, 1) for _ in range(2)]

        drawn, buffers = (self.width, self.height), new_buffers()
        self.changed()
        while self.open:
            if self.stale and ready:
                self.stale = False
                old = []
                if drawn != (self.width, self.height):
                    drawn, old, buffers = (self.width, self.height), buffers, new_buffers()
                buffers.reverse()
                buffers[0].memory[:] = self.draw()
                connection.send(surface, 1, buffers[0].id, 0, 0)
                connection.send(surface, 9, 0, 0, self.width, self.height)
                connection.send(surface, 6)
                for buffer in old:
                    buffer.destroy()
            connection.dispatch()


if __name__ == "__main__":
    App(sys.argv[1], Path(os.environ["FIXTURE_LOG"])).run()
