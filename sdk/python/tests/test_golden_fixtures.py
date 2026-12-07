"""Verifies the Python SDK against the shared golden wire fixtures."""

from __future__ import annotations

import io
import json
from pathlib import Path

from spatial_plugin import (
    BinaryAttachmentHeader,
    FrameKind,
    read_frame,
    write_binary_attachment,
    write_json_rpc,
)

GOLDEN_PATH = (
    Path(__file__).resolve().parents[2] / "conformance" / "fixtures" / "golden_frames.json"
)


def test_python_sdk_matches_golden_frames_byte_for_byte() -> None:
    data = json.loads(GOLDEN_PATH.read_text(encoding="utf-8"))
    assert data["protocol_version"] == 1

    for entry in data["frames"]:
        wire = bytes.fromhex(entry["wire_hex"])
        frame = read_frame(io.BytesIO(wire))
        assert frame is not None
        assert int(frame.kind) == entry["kind"]

        out = io.BytesIO()
        if frame.kind == FrameKind.JSON_RPC:
            msg = frame.decode_json_rpc()
            assert msg.to_dict() == entry["message"]
            write_json_rpc(out, msg)
        else:
            header, raw = frame.decode_attachment()
            assert header == BinaryAttachmentHeader(
                msg_id=entry["msg_id"],
                attachment_id=entry["attachment_id"],
            )
            assert raw == bytes.fromhex(entry["payload_hex"])
            write_binary_attachment(out, header.msg_id, header.attachment_id, raw)

        assert out.getvalue() == wire, f"wire mismatch on golden fixture {entry['name']}"
