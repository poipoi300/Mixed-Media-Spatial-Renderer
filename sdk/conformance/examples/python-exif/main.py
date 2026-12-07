"""Minimal Python EXIF camera model enricher plugin (stdlib only)."""

from __future__ import annotations

import struct
from pathlib import Path

from spatial_plugin import Accept, Plugin


def read_exif_model(path: str | None) -> str | None:
    """Reads EXIF IFD0 tag 0x0110 (Model) from a JPEG file without external deps."""
    if not path:
        return None
    data = Path(path).read_bytes()
    if len(data) < 4 or data[:2] != b"\xff\xd8":
        return None
    pos = 2
    while pos + 4 <= len(data) and data[pos] == 0xFF:
        marker = data[pos + 1]
        if marker in (0xD9, 0xDA):
            break
        seg_len = struct.unpack_from(">H", data, pos + 2)[0]
        seg = data[pos + 4 : pos + 2 + seg_len]
        if marker == 0xE1 and seg.startswith(b"Exif\x00\x00"):
            return _parse_tiff_model(seg[6:])
        pos += 2 + seg_len
    return None


def _parse_tiff_model(tiff: bytes) -> str | None:
    if len(tiff) < 8:
        return None
    endian = "<" if tiff[:2] == b"II" else ">" if tiff[:2] == b"MM" else None
    if endian is None or struct.unpack_from(f"{endian}H", tiff, 2)[0] != 42:
        return None
    ifd_off = struct.unpack_from(f"{endian}I", tiff, 4)[0]
    if ifd_off + 2 > len(tiff):
        return None
    count = struct.unpack_from(f"{endian}H", tiff, ifd_off)[0]
    for i in range(count):
        entry = ifd_off + 2 + i * 12
        if entry + 12 > len(tiff):
            break
        tag, dtype, n = struct.unpack_from(f"{endian}HHI", tiff, entry)
        if tag == 0x0110 and dtype == 2 and n > 0:
            raw = (
                tiff[entry + 8 : entry + 8 + n]
                if n <= 4
                else tiff[(off := struct.unpack_from(f"{endian}I", tiff, entry + 8)[0]) : off + n]
            )
            return raw.split(b"\x00", 1)[0].decode("ascii", errors="replace").strip() or None
    return None


plugin = Plugin()


@plugin.enricher(
    "exif",
    accepts=[Accept(role="primary", mime=["image/jpeg"], access="file_path")],
    provides=["exif-camera.model"],
)
def enrich(batch):
    for item in batch.items:
        model = read_exif_model(item.repr.path)
        yield (item.result(attributes={"model": model}) if model else item.result(state="n/a", reason="no EXIF"))


if __name__ == "__main__":
    plugin.run()
