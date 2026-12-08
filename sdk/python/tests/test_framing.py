"""Tests for length-prefixed framing, memory budget draining, and JSON-RPC envelopes."""

from __future__ import annotations

import io
import struct

import pytest

from spatial_plugin import (
    BINARY_ATTACHMENT_HEADER_BYTES,
    MAX_FRAME_BYTES,
    AttachmentMap,
    BinaryAttachmentHeader,
    BudgetExceededError,
    CancelParams,
    FrameEofError,
    FrameKind,
    FrameTooLargeError,
    MalformedAttachmentError,
    MemoryBudget,
    RpcError,
    RpcNotification,
    RpcRequest,
    RpcResponse,
    UnknownFrameKindError,
    read_frame,
    write_binary_attachment,
    write_frame,
    write_json_rpc,
)


def test_json_rpc_replaces_lone_surrogates_with_unicode_replacement() -> None:
    wire = io.BytesIO()
    write_json_rpc(
        wire, RpcNotification(method="plugin.log", params={"message": "\ud800é\ud83d\ude80\udfff"})
    )
    wire.seek(0)
    frame = read_frame(wire)
    assert frame is not None
    assert frame.decode_json_rpc() == RpcNotification(
        method="plugin.log", params={"message": "�é🚀�"}
    )


def test_round_trips_interleaved_json_rpc_and_binary_attachments() -> None:
    wire = io.BytesIO()
    req = RpcRequest(id=42, method="layout.project", params={"limit": 100})
    hb = RpcNotification(method="plugin.heartbeat", params={})
    write_json_rpc(wire, req)
    write_json_rpc(wire, hb)
    write_binary_attachment(wire, 42, 7, b"\x01\x02\x03\x04\x05")

    budget = MemoryBudget(1024)
    wire.seek(0)

    f1 = read_frame(wire, budget=budget)
    assert f1 is not None
    assert f1.kind == FrameKind.JSON_RPC
    assert f1.decode_json_rpc() == req

    f2 = read_frame(wire, budget=budget)
    assert f2 is not None
    assert f2.kind == FrameKind.JSON_RPC
    assert f2.decode_json_rpc() == hb

    f3 = read_frame(wire, budget=budget)
    assert f3 is not None
    assert f3.kind == FrameKind.BINARY_ATTACHMENT
    header, data = f3.decode_attachment()
    assert header == BinaryAttachmentHeader(msg_id=42, attachment_id=7)
    assert data == b"\x01\x02\x03\x04\x05"

    assert budget.used > 0
    f1.release()
    f2.release()
    f3.release()
    assert budget.used == 0
    assert read_frame(wire, budget=budget) is None


def test_binary_attachment_wire_bytes_exact() -> None:
    wire = io.BytesIO()
    write_binary_attachment(wire, 0x0102030405060708, 0x11223344, b"abc")
    raw = wire.getvalue()
    assert len(raw) == 5 + BINARY_ATTACHMENT_HEADER_BYTES + 3
    length, kind = struct.unpack(">IB", raw[:5])
    assert length == 15
    assert kind == 1
    msg_id, att_id = struct.unpack(">QI", raw[5:17])
    assert msg_id == 0x0102030405060708
    assert att_id == 0x11223344
    assert raw[17:] == b"abc"


def test_over_budget_frame_is_drained_and_stream_stays_synchronized() -> None:
    wire = io.BytesIO()
    write_frame(wire, FrameKind.BINARY_ATTACHMENT, b"\xab" * 128)
    ok_msg = RpcNotification(method="plugin.heartbeat", params={"ok": True})
    write_json_rpc(wire, ok_msg)

    budget = MemoryBudget(96)
    wire.seek(0)
    with pytest.raises(BudgetExceededError) as exc_info:
        read_frame(wire, budget=budget)
    assert exc_info.value.length == 128
    assert budget.used == 0

    nxt = read_frame(wire, budget=budget)
    assert nxt is not None
    assert nxt.decode_json_rpc() == ok_msg
    nxt.release()
    assert budget.used == 0


def test_unknown_kind_frame_is_drained_and_stream_stays_synchronized() -> None:
    wire = io.BytesIO()
    wire.write(struct.pack(">IB", 10, 99) + b"0123456789")
    ok_msg = RpcNotification(method="plugin.heartbeat", params={})
    write_json_rpc(wire, ok_msg)
    wire.seek(0)

    with pytest.raises(UnknownFrameKindError) as exc_info:
        read_frame(wire)
    assert exc_info.value.kind == 99

    nxt = read_frame(wire)
    assert nxt is not None
    assert nxt.decode_json_rpc() == ok_msg


def test_oversized_frame_is_drained_and_raises() -> None:
    class _SyntheticOversizeReader:
        """Streams a valid oversized header + zeroes without allocating 64 MiB."""

        def __init__(self, payload_len: int, trailing: bytes) -> None:
            self._header = struct.pack(">IB", payload_len, 0)
            self._remaining_zeroes = payload_len
            self._trailing = trailing
            self._pos = 0

        def read(self, n: int) -> bytes:
            if self._header:
                chunk, self._header = self._header[:n], self._header[n:]
                return chunk
            if self._remaining_zeroes > 0:
                take = min(n, self._remaining_zeroes)
                self._remaining_zeroes -= take
                return b"\x00" * take
            chunk = self._trailing[self._pos : self._pos + n]
            self._pos += len(chunk)
            return chunk

    trailing = io.BytesIO()
    ok_msg = RpcNotification(method="plugin.heartbeat", params={"after": True})
    write_json_rpc(trailing, ok_msg)

    reader = _SyntheticOversizeReader(MAX_FRAME_BYTES + 16, trailing.getvalue())
    with pytest.raises(FrameTooLargeError) as exc_info:
        read_frame(reader)
    assert exc_info.value.length == MAX_FRAME_BYTES + 16

    nxt = read_frame(reader)
    assert nxt is not None
    assert nxt.decode_json_rpc() == ok_msg


def test_truncated_header_and_malformed_attachment_errors() -> None:
    with pytest.raises(FrameEofError):
        read_frame(io.BytesIO(b"\x00\x01"))

    wire = io.BytesIO()
    write_frame(wire, FrameKind.BINARY_ATTACHMENT, b"short")
    wire.seek(0)
    frame = read_frame(wire)
    assert frame is not None
    with pytest.raises(MalformedAttachmentError):
        frame.decode_attachment()


def test_cancel_params_and_rpc_response_wire_format() -> None:
    assert CancelParams(request_id=7).to_dict() == {"request_id": 7}
    assert CancelParams.from_dict({"request_id": 7}).request_id == 7
    assert CancelParams.from_dict({"id": "abc"}).request_id == "abc"

    ok = RpcResponse.ok(1, {}).to_dict()
    assert ok == {"jsonrpc": "2.0", "id": 1, "result": {}}
    assert "error" not in ok

    err = RpcResponse.err(2, RpcError(RpcError.CANCELLED, "cancelled")).to_dict()
    assert err == {
        "jsonrpc": "2.0",
        "id": 2,
        "error": {"code": -32800, "message": "cancelled"},
    }
    assert "result" not in err


def test_attachment_map_releases_reservations_on_pop() -> None:
    budget = MemoryBudget(128)
    att_map = AttachmentMap()
    r1 = budget.try_reserve(16)
    r2 = budget.try_reserve(24)
    att_map.put(10, 0, b"a" * 16, r1)
    att_map.put(10, 1, b"b" * 24, r2)
    assert budget.used == 40

    with att_map.pop_message(10) as popped:
        assert popped[0] == b"a" * 16
        assert popped[1] == b"b" * 24
        assert budget.used == 40
    assert budget.used == 0
