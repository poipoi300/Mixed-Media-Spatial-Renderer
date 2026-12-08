"""Tests for protocol payload serialization, binary columns, and cache helpers."""

from __future__ import annotations

import math
import struct
from pathlib import Path

import pytest

from spatial_plugin import (
    Accept,
    ContentStamp,
    EnrichBatch,
    EnricherItemState,
    FacetColumn,
    MessageAttachments,
    Representation,
    RepresentationAccess,
    TypedEffect,
    cleanup_old_cache_versions,
    compute_cache_fingerprint,
    constant_time_token_equals,
    decode_f32_column,
    decode_u32_column,
    encode_f32_column,
    encode_u32_column,
)
from spatial_plugin.binary import _StoredAttachment


def test_tagged_protocol_wire_shapes() -> None:
    stamp = ContentStamp.file(dev=1, ino=2, size=300, mtime_ns=4000)
    assert stamp.to_dict() == {
        "kind": "file",
        "dev": 1,
        "ino": 2,
        "size": 300,
        "mtime_ns": 4000,
    }
    assert ContentStamp.from_dict(stamp.to_dict()) == stamp

    access = RepresentationAccess.file_path("/tmp/photo.jpg")
    assert access.to_dict() == {"kind": "file_path", "path": "/tmp/photo.jpg"}

    rep = Representation(role="primary", mime="image/jpeg", access=access, width=800, height=600)
    assert rep.path == "/tmp/photo.jpg"
    assert rep.handle is None
    assert rep.text is None
    assert Representation.from_dict(rep.to_dict()).path == "/tmp/photo.jpg"

    accept = Accept(role="primary", mime=["image/jpeg"], access="file_path")
    assert accept.to_dict() == {
        "role": "primary",
        "mime": ["image/jpeg"],
        "access": ["file_path"],
        "fetch": False,
        "extensions": [],
    }

    assert EnricherItemState.not_applicable("no EXIF").to_dict() == {
        "state": "n/a",
        "reason": "no EXIF",
    }
    assert EnricherItemState.failed("corrupt").to_dict() == {
        "state": "failed",
        "reason": "corrupt",
    }
    assert TypedEffect.toast("done", is_error=False).to_dict() == {
        "kind": "toast",
        "message": "done",
        "is_error": False,
    }


def test_enrich_item_result_auto_fills_fencing_and_omits_done_state() -> None:
    batch = EnrichBatch.from_dict(
        {
            "enricher_id": "exif",
            "request_id": 99,
            "items": [
                {
                    "item_id": 7,
                    "item_key": "file:/img/a.jpg",
                    "item_rev": 3,
                    "gen": "gen-abc",
                    "repr": {
                        "role": "primary",
                        "mime": "image/jpeg",
                        "access": {"kind": "file_path", "path": "/img/a.jpg"},
                    },
                    "facets": {},
                }
            ],
            "control_values": {},
        }
    )
    item = batch.items[0]
    done = item.result(attributes={"model": "Camera X"})
    assert done.to_dict() == {
        "item_id": 7,
        "request_id": 99,
        "gen": "gen-abc",
        "attributes": {"model": "Camera X"},
    }
    assert "state" not in done.to_dict()

    na = item.result(state="n/a", reason="no EXIF")
    assert na.to_dict() == {
        "item_id": 7,
        "request_id": 99,
        "gen": "gen-abc",
        "state": {"state": "n/a", "reason": "no EXIF"},
    }


def test_binary_column_encoding_and_facet_column_decoding() -> None:
    f32_bytes = encode_f32_column([1.5, None, -2.25])
    decoded_f32 = decode_f32_column(f32_bytes, expected_len=3)
    assert decoded_f32[0] == pytest.approx(1.5)
    assert math.isnan(decoded_f32[1])
    assert decoded_f32[2] == pytest.approx(-2.25)

    u32_bytes = encode_u32_column([0, 2, 1])
    assert decode_u32_column(u32_bytes, expected_len=3) == [0, 2, 1]

    attachments = MessageAttachments(
        {
            0: _StoredAttachment(payload=f32_bytes),
            1: _StoredAttachment(payload=u32_bytes),
        }
    )
    num_col = FacetColumn.from_dict(
        {
            "encoding": "numeric_f32",
            "key": "std.width",
            "display_name": "Width",
            "attachment_id": 0,
            "len": 3,
        }
    )
    cat_col = FacetColumn.from_dict(
        {
            "encoding": "categorical",
            "key": "exif.model",
            "display_name": "Model",
            "dict": ["CamA", "CamB"],
            "codes_attachment_id": 1,
            "null_code": 2,
            "len": 3,
        }
    )
    assert math.isnan(num_col.decode_numeric(attachments)[1])
    assert cat_col.decode_categorical(attachments) == ["CamA", None, "CamB"]


def test_numeric_f64_facet_column_preserves_epoch_precision() -> None:
    wire = {
        "encoding": "numeric_f64",
        "key": "std.created_at",
        "display_name": "Created at",
        "attachment_id": 0,
        "len": 3,
    }
    times = [1_735_707_599.875, 1_735_707_600.125]
    attachments = MessageAttachments({0: _StoredAttachment(struct.pack("<3d", *times, math.nan))})
    column = FacetColumn.from_dict(wire)
    assert column.to_dict() == wire
    values = column.decode_numeric(attachments)
    assert values[:2] == times
    assert math.isnan(values[2])


def test_cache_cleanup_and_fingerprint(tmp_path: Path) -> None:
    cache_root = tmp_path / "cache"
    (cache_root / "v1").mkdir(parents=True)
    (cache_root / "v1" / "stale.bin").write_bytes(b"old")
    (cache_root / "v2").mkdir()
    (cache_root / "v2" / "fresh.bin").write_bytes(b"new")
    outside = tmp_path / "outside"
    outside.mkdir()
    (outside / "keep.txt").write_text("safe")
    (cache_root / "old_link").symlink_to(outside)

    removed = cleanup_old_cache_versions(cache_root, "v2")
    assert removed == 2
    assert (cache_root / "v2" / "fresh.bin").read_bytes() == b"new"
    assert not (cache_root / "v1").exists()
    assert not (cache_root / "old_link").exists()
    assert (outside / "keep.txt").read_text() == "safe"

    fp1 = compute_cache_fingerprint("model-a", 1, quant="fp16", dim=512)
    fp2 = compute_cache_fingerprint("model-a", 1, dim=512, quant="fp16")
    fp3 = compute_cache_fingerprint("model-b", 1, dim=512, quant="fp16")
    assert fp1 == fp2
    assert fp1 != fp3
    assert constant_time_token_equals("secret-token", "secret-token")
    assert not constant_time_token_equals("secret-token", "wrong-token")
