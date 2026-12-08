"""Binary column encoders/decoders and ``(msg_id, attachment_id)`` attachment buffer."""

from __future__ import annotations

import math
import struct
import threading
from collections.abc import Iterable, Iterator
from dataclasses import dataclass

from .framing import MemoryReservation


def encode_f32_column(values: Iterable[float | None]) -> bytes:
    """Packs an iterable of floats into little-endian IEEE 754 ``f32`` bytes.

    ``None`` values are encoded as ``NaN``, matching ``FacetColumn::NumericF32``.
    """
    floats = [math.nan if value is None else float(value) for value in values]
    if not floats:
        return b""
    return struct.pack(f"<{len(floats)}f", *floats)


def decode_f32_column(
    data: bytes | bytearray | memoryview,
    expected_len: int | None = None,
) -> list[float]:
    """Unpacks little-endian IEEE 754 ``f32`` bytes into a list of floats."""
    nbytes = len(data)
    if nbytes % 4 != 0:
        raise ValueError(f"f32 column byte length {nbytes} is not a multiple of 4")
    count = nbytes // 4
    if expected_len is not None and count != expected_len:
        raise ValueError(f"f32 column length mismatch: got {count}, expected {expected_len}")
    if count == 0:
        return []
    return list(struct.unpack(f"<{count}f", data))


def decode_f64_column(
    data: bytes | bytearray | memoryview,
    expected_len: int | None = None,
) -> list[float]:
    """Unpacks little-endian IEEE 754 ``f64`` bytes into a list of floats."""
    count, remainder = divmod(len(data), 8)
    if remainder:
        raise ValueError(f"f64 column byte length {len(data)} is not a multiple of 8")
    if expected_len is not None and count != expected_len:
        raise ValueError(f"f64 column length mismatch: got {count}, expected {expected_len}")
    return list(struct.unpack(f"<{count}d", data))


def encode_u32_column(values: Iterable[int]) -> bytes:
    """Packs an iterable of unsigned 32-bit integers into little-endian ``u32`` bytes."""
    ints = [int(value) for value in values]
    if not ints:
        return b""
    return struct.pack(f"<{len(ints)}I", *ints)


def decode_u32_column(
    data: bytes | bytearray | memoryview,
    expected_len: int | None = None,
) -> list[int]:
    """Unpacks little-endian ``u32`` bytes into a list of unsigned integers."""
    nbytes = len(data)
    if nbytes % 4 != 0:
        raise ValueError(f"u32 column byte length {nbytes} is not a multiple of 4")
    count = nbytes // 4
    if expected_len is not None and count != expected_len:
        raise ValueError(f"u32 column length mismatch: got {count}, expected {expected_len}")
    if count == 0:
        return []
    return list(struct.unpack(f"<{count}I", data))


@dataclass(slots=True)
class _StoredAttachment:
    payload: bytes
    reservation: MemoryReservation | None = None

    def release(self) -> None:
        if self.reservation is not None:
            self.reservation.release()
            self.reservation = None


class MessageAttachments:
    """Read-only view of binary attachments delivered for a single RPC message."""

    def __init__(self, entries: dict[int, _StoredAttachment] | None = None) -> None:
        self._entries: dict[int, _StoredAttachment] = entries or {}

    def get(self, attachment_id: int) -> bytes | None:
        entry = self._entries.get(attachment_id)
        return entry.payload if entry is not None else None

    def __getitem__(self, attachment_id: int) -> bytes:
        return self._entries[attachment_id].payload

    def __contains__(self, attachment_id: object) -> bool:
        return attachment_id in self._entries

    def __len__(self) -> int:
        return len(self._entries)

    def __iter__(self) -> Iterator[int]:
        return iter(self._entries)

    def keys(self) -> list[int]:
        return list(self._entries.keys())

    def decode_f32(self, attachment_id: int, expected_len: int | None = None) -> list[float]:
        return decode_f32_column(self[attachment_id], expected_len=expected_len)

    def decode_f64(self, attachment_id: int, expected_len: int | None = None) -> list[float]:
        return decode_f64_column(self[attachment_id], expected_len=expected_len)

    def decode_u32(self, attachment_id: int, expected_len: int | None = None) -> list[int]:
        return decode_u32_column(self[attachment_id], expected_len=expected_len)

    def release(self) -> None:
        for entry in self._entries.values():
            entry.release()
        self._entries.clear()

    def __enter__(self) -> MessageAttachments:
        return self

    def __exit__(self, *_exc: object) -> None:
        self.release()


class AttachmentMap:
    """Thread-safe buffer of in-flight attachments keyed by ``(msg_id, attachment_id)``.

    Attachments always arrive *before* the JSON-RPC frame referencing them. Buffering
    by ``(msg_id, attachment_id)`` ensures interleaved heartbeats or concurrent RPCs
    never mis-assign binary frames.
    """

    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._by_msg: dict[int, dict[int, _StoredAttachment]] = {}

    def put(
        self,
        msg_id: int,
        attachment_id: int,
        payload: bytes,
        reservation: MemoryReservation | None = None,
    ) -> None:
        with self._lock:
            bucket = self._by_msg.setdefault(msg_id, {})
            previous = bucket.get(attachment_id)
            if previous is not None:
                previous.release()
            bucket[attachment_id] = _StoredAttachment(payload=payload, reservation=reservation)

    def get(self, msg_id: int, attachment_id: int) -> bytes | None:
        with self._lock:
            bucket = self._by_msg.get(msg_id)
            if bucket is None:
                return None
            entry = bucket.get(attachment_id)
            return entry.payload if entry is not None else None

    def pop_message(self, msg_id: int) -> MessageAttachments:
        with self._lock:
            bucket = self._by_msg.pop(msg_id, None)
        return MessageAttachments(bucket)

    def discard_message(self, msg_id: int) -> int:
        with self._lock:
            bucket = self._by_msg.pop(msg_id, None)
        if not bucket:
            return 0
        count = len(bucket)
        for entry in bucket.values():
            entry.release()
        return count

    def clear(self) -> None:
        with self._lock:
            all_buckets = list(self._by_msg.values())
            self._by_msg.clear()
        for bucket in all_buckets:
            for entry in bucket.values():
                entry.release()

    def __len__(self) -> int:
        with self._lock:
            return sum(len(bucket) for bucket in self._by_msg.values())
