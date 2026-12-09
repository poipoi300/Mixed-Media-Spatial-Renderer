"""Typed JSON-RPC payloads matching ``spatial_plugin_protocol::content`` byte-for-byte."""

from __future__ import annotations

from collections.abc import Iterable, Mapping
from dataclasses import dataclass, field
from typing import Any

from .binary import MessageAttachments

PROTOCOL_VERSION: int = 1


class Methods:
    """Standard host<->plugin JSON-RPC 2.0 method names."""

    PLUGIN_AUTH = "plugin.auth"
    PLUGIN_HELLO = "plugin.hello"
    PLUGIN_CONFIGURE = "plugin.configure"
    PLUGIN_HEALTH = "plugin.health"
    PLUGIN_SHUTDOWN = "plugin.shutdown"
    PLUGIN_HEARTBEAT = "plugin.heartbeat"
    PLUGIN_ACTIVITY = "plugin.activity"
    PLUGIN_LOG = "plugin.log"

    SOURCE_SCHEMA = "source.schema"
    SOURCE_VALIDATE = "source.validate"
    SOURCE_INGEST = "source.ingest"
    SOURCE_ITEMS = "source.items"
    SOURCE_CREDIT = "source.credit"

    MEDIA_RESOLVE_STREAM = "media.resolve_stream"
    MEDIA_DOWNLOAD = "media.download"
    MEDIA_FETCH = "media.fetch"

    ENRICH_BATCH = "enrich.batch"
    LAYOUT_PROJECT = "layout.project"

    ACTION_LIST = "action.list"
    ACTION_STATE = "action.state"
    ACTION_EXECUTE = "action.execute"
    ACTION_CANCEL = "action.cancel"

    HOST_READ_ITEM = "host.read_item"
    HOST_YIELD_ACK = "host.yield_ack"

    CANCEL_REQUEST = "$/cancelRequest"


def _normalize_str_list(value: str | Iterable[str] | None) -> list[str]:
    if value is None:
        return []
    if isinstance(value, str):
        return [value]
    return [str(v) for v in value]


@dataclass(slots=True)
class Accept:
    """Ordered content representation selector declared by an enricher."""

    role: str
    mime: list[str] = field(default_factory=list)
    access: list[str] = field(default_factory=list)
    fetch: bool = False
    extensions: list[str] = field(default_factory=list)

    def __init__(
        self,
        role: str,
        mime: str | Iterable[str] = (),
        access: str | Iterable[str] = (),
        fetch: bool = False,
        extensions: str | Iterable[str] = (),
    ) -> None:
        self.role = role
        self.mime = _normalize_str_list(mime)
        self.access = _normalize_str_list(access)
        self.fetch = bool(fetch)
        self.extensions = _normalize_str_list(extensions)

    def to_dict(self) -> dict[str, Any]:
        return {
            "role": self.role,
            "mime": list(self.mime),
            "access": list(self.access),
            "fetch": self.fetch,
            "extensions": list(self.extensions),
        }


@dataclass(frozen=True, slots=True)
class ContentStamp:
    """Content fingerprint used for fencing and cache invalidation."""

    kind: str
    dev: int | None = None
    ino: int | None = None
    size: int | None = None
    mtime_ns: int | None = None
    version: str | None = None
    sha256: str | None = None

    @classmethod
    def file(cls, dev: int, ino: int, size: int, mtime_ns: int) -> ContentStamp:
        return cls(kind="file", dev=dev, ino=ino, size=size, mtime_ns=mtime_ns)

    @classmethod
    def stream(cls, version: str) -> ContentStamp:
        return cls(kind="stream", version=version)

    @classmethod
    def digest(cls, sha256: str) -> ContentStamp:
        return cls(kind="digest", sha256=sha256)

    def to_dict(self) -> dict[str, Any]:
        if self.kind == "file":
            return {
                "kind": "file",
                "dev": self.dev,
                "ino": self.ino,
                "size": self.size,
                "mtime_ns": self.mtime_ns,
            }
        if self.kind == "stream":
            return {"kind": "stream", "version": self.version}
        if self.kind == "digest":
            return {"kind": "digest", "sha256": self.sha256}
        raise ValueError(f"unknown ContentStamp kind: {self.kind!r}")

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> ContentStamp:
        kind = str(raw["kind"])
        if kind == "file":
            return cls.file(
                dev=int(raw["dev"]),
                ino=int(raw["ino"]),
                size=int(raw["size"]),
                mtime_ns=int(raw["mtime_ns"]),
            )
        if kind == "stream":
            return cls.stream(version=str(raw["version"]))
        if kind == "digest":
            return cls.digest(sha256=str(raw["sha256"]))
        raise ValueError(f"unknown ContentStamp kind: {kind!r}")


@dataclass(frozen=True, slots=True)
class RepresentationAccess:
    """Tagged representation access descriptor."""

    kind: str
    path: str | None = None
    handle: str | None = None
    text: str | None = None

    @classmethod
    def file_path(cls, path: str) -> RepresentationAccess:
        return cls(kind="file_path", path=path)

    @classmethod
    def plugin_stream(cls, handle: str) -> RepresentationAccess:
        return cls(kind="plugin_stream", handle=handle)

    @classmethod
    def inline_text(cls, text: str) -> RepresentationAccess:
        return cls(kind="inline_text", text=text)

    def to_dict(self) -> dict[str, Any]:
        if self.kind == "file_path":
            return {"kind": "file_path", "path": self.path}
        if self.kind == "plugin_stream":
            return {"kind": "plugin_stream", "handle": self.handle}
        if self.kind == "inline_text":
            return {"kind": "inline_text", "text": self.text}
        raise ValueError(f"unknown RepresentationAccess kind: {self.kind!r}")

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> RepresentationAccess:
        kind = str(raw["kind"])
        if kind == "file_path":
            return cls.file_path(str(raw["path"]))
        if kind == "plugin_stream":
            return cls.plugin_stream(str(raw["handle"]))
        if kind == "inline_text":
            return cls.inline_text(str(raw["text"]))
        raise ValueError(f"unknown RepresentationAccess kind: {kind!r}")


@dataclass(slots=True)
class Representation:
    """A media representation attached to an item."""

    role: str
    mime: str
    access: RepresentationAccess
    stamp: ContentStamp | None = None
    width: int | None = None
    height: int | None = None
    duration_seconds: float | None = None

    @property
    def path(self) -> str | None:
        return self.access.path if self.access.kind == "file_path" else None

    @property
    def handle(self) -> str | None:
        return self.access.handle if self.access.kind == "plugin_stream" else None

    @property
    def text(self) -> str | None:
        return self.access.text if self.access.kind == "inline_text" else None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "role": self.role,
            "mime": self.mime,
            "access": self.access.to_dict(),
        }
        if self.stamp is not None:
            out["stamp"] = self.stamp.to_dict()
        if self.width is not None:
            out["width"] = self.width
        if self.height is not None:
            out["height"] = self.height
        if self.duration_seconds is not None:
            out["duration_seconds"] = self.duration_seconds
        return out

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> Representation:
        raw_stamp = raw.get("stamp")
        return cls(
            role=str(raw["role"]),
            mime=str(raw["mime"]),
            access=RepresentationAccess.from_dict(raw["access"]),
            stamp=ContentStamp.from_dict(raw_stamp) if raw_stamp is not None else None,
            width=int(raw["width"]) if raw.get("width") is not None else None,
            height=int(raw["height"]) if raw.get("height") is not None else None,
            duration_seconds=(
                float(raw["duration_seconds"]) if raw.get("duration_seconds") is not None else None
            ),
        )


@dataclass(frozen=True, slots=True)
class FacetSchema:
    """Schema metadata for a facet emitted by an enricher."""

    key: str
    display_name: str
    kind: str = "categorical"

    def to_dict(self) -> dict[str, Any]:
        return {
            "key": self.key,
            "display_name": self.display_name,
            "kind": self.kind,
        }

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> FacetSchema:
        return cls(
            key=str(raw["key"]),
            display_name=str(raw["display_name"]),
            kind=str(raw.get("kind", "categorical")),
        )


@dataclass(slots=True)
class FacetColumn:
    """Columnar facet payload sent from ``spatial_host`` to ``layout.project``."""

    encoding: str
    key: str
    display_name: str
    attachment_id: int | None = None
    codes_attachment_id: int | None = None
    dict_values: list[str] = field(default_factory=list)
    codes: list[int] = field(default_factory=list)
    null_code: int | None = None
    length: int = 0

    def to_dict(self) -> dict[str, Any]:
        if self.encoding in ("numeric_f32", "numeric_f64"):
            return {
                "encoding": self.encoding,
                "key": self.key,
                "display_name": self.display_name,
                "attachment_id": self.attachment_id,
                "len": self.length,
            }
        if self.encoding == "categorical":
            return {
                "encoding": "categorical",
                "key": self.key,
                "display_name": self.display_name,
                "dict": list(self.dict_values),
                "codes_attachment_id": self.codes_attachment_id,
                "null_code": self.null_code,
                "len": self.length,
            }
        if self.encoding == "categorical_inline":
            return {
                "encoding": "categorical_inline",
                "key": self.key,
                "display_name": self.display_name,
                "dict": list(self.dict_values),
                "codes": list(self.codes),
                "null_code": self.null_code,
            }
        raise ValueError(f"unknown FacetColumn encoding: {self.encoding!r}")

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> FacetColumn:
        encoding = str(raw["encoding"])
        if encoding in ("numeric_f32", "numeric_f64"):
            return cls(
                encoding=encoding,
                key=str(raw["key"]),
                display_name=str(raw["display_name"]),
                attachment_id=int(raw["attachment_id"]),
                length=int(raw["len"]),
            )
        if encoding == "categorical":
            return cls(
                encoding=encoding,
                key=str(raw["key"]),
                display_name=str(raw["display_name"]),
                dict_values=[str(v) for v in raw.get("dict", [])],
                codes_attachment_id=int(raw["codes_attachment_id"]),
                null_code=int(raw["null_code"]),
                length=int(raw["len"]),
            )
        if encoding == "categorical_inline":
            codes = [int(c) for c in raw.get("codes", [])]
            return cls(
                encoding=encoding,
                key=str(raw["key"]),
                display_name=str(raw["display_name"]),
                dict_values=[str(v) for v in raw.get("dict", [])],
                codes=codes,
                null_code=int(raw["null_code"]),
                length=len(codes),
            )
        raise ValueError(f"unknown FacetColumn encoding: {encoding!r}")

    def decode_numeric(self, attachments: MessageAttachments) -> list[float]:
        if self.attachment_id is not None:
            if self.encoding == "numeric_f32":
                return attachments.decode_f32(self.attachment_id, expected_len=self.length)
            if self.encoding == "numeric_f64":
                return attachments.decode_f64(self.attachment_id, expected_len=self.length)
        raise ValueError(f"column {self.key!r} is not numeric")

    def decode_categorical(self, attachments: MessageAttachments) -> list[str | None]:
        if self.encoding == "categorical_inline":
            codes = self.codes
        elif self.encoding == "categorical" and self.codes_attachment_id is not None:
            codes = attachments.decode_u32(self.codes_attachment_id, expected_len=self.length)
        else:
            raise ValueError(f"column {self.key!r} is not categorical")
        out: list[str | None] = []
        for code in codes:
            if code == self.null_code or code >= len(self.dict_values):
                out.append(None)
            else:
                out.append(self.dict_values[code])
        return out


@dataclass(frozen=True, slots=True)
class EnricherItemState:
    """Tagged enricher item state matching ``EnricherItemState``."""

    state: str
    reason: str | None = None

    @classmethod
    def pending(cls) -> EnricherItemState:
        return cls(state="pending")

    @classmethod
    def done(cls) -> EnricherItemState:
        return cls(state="done")

    @classmethod
    def not_applicable(cls, reason: str) -> EnricherItemState:
        return cls(state="n/a", reason=reason)

    @classmethod
    def failed(cls, reason: str) -> EnricherItemState:
        return cls(state="failed", reason=reason)

    def to_dict(self) -> dict[str, Any]:
        if self.state in {"pending", "done"}:
            return {"state": self.state}
        if self.state in {"n/a", "failed"}:
            return {"state": self.state, "reason": self.reason or ""}
        raise ValueError(f"unknown EnricherItemState: {self.state!r}")

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> EnricherItemState:
        state = str(raw["state"])
        if state in {"pending", "done"}:
            return cls(state=state)
        if state in {"n/a", "failed"}:
            return cls(state=state, reason=str(raw.get("reason", "")))
        raise ValueError(f"unknown EnricherItemState: {state!r}")


# ---------------------------------------------------------------------------
# Lifecycle payloads
# ---------------------------------------------------------------------------


@dataclass(slots=True)
class PluginHelloParams:
    protocol_version: int
    host_version: str
    plugin_id: str
    alias: str
    data_dir: str
    token: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "protocol_version": self.protocol_version,
            "host_version": self.host_version,
            "plugin_id": self.plugin_id,
            "alias": self.alias,
            "data_dir": self.data_dir,
        }
        if self.token is not None:
            out["token"] = self.token
        return out

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> PluginHelloParams:
        return cls(
            protocol_version=int(raw.get("protocol_version", PROTOCOL_VERSION)),
            host_version=str(raw.get("host_version", "")),
            plugin_id=str(raw.get("plugin_id", "")),
            alias=str(raw.get("alias", "")),
            data_dir=str(raw.get("data_dir", "")),
            token=str(raw["token"]) if raw.get("token") is not None else None,
        )


@dataclass(slots=True)
class PluginHelloResult:
    protocol_version: int = PROTOCOL_VERSION
    plugin_version: str = "0.1.0"
    capabilities: list[str] = field(default_factory=list)
    cache_version: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "protocol_version": self.protocol_version,
            "plugin_version": self.plugin_version,
            "capabilities": list(self.capabilities),
        }
        if self.cache_version is not None:
            out["cache_version"] = self.cache_version
        return out

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> PluginHelloResult:
        return cls(
            protocol_version=int(raw["protocol_version"]),
            plugin_version=str(raw["plugin_version"]),
            capabilities=[str(c) for c in raw.get("capabilities", [])],
            cache_version=(
                str(raw["cache_version"]) if raw.get("cache_version") is not None else None
            ),
        )


@dataclass(slots=True)
class PluginConfigureParams:
    settings: dict[str, Any] = field(default_factory=dict)
    config_rev: int = 0

    def to_dict(self) -> dict[str, Any]:
        return {"settings": dict(self.settings), "config_rev": self.config_rev}

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> PluginConfigureParams:
        return cls(
            settings=dict(raw.get("settings", {})),
            config_rev=int(raw.get("config_rev", 0)),
        )


@dataclass(slots=True)
class PluginHealthResult:
    ok: bool = True
    message: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {"ok": self.ok}
        if self.message is not None:
            out["message"] = self.message
        return out

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> PluginHealthResult:
        return cls(
            ok=bool(raw["ok"]),
            message=str(raw["message"]) if raw.get("message") is not None else None,
        )


@dataclass(slots=True)
class PluginActivityNotice:
    busy_local_gpu: bool = False
    local_gpu_shared: bool = False
    evict_to_mib: int | None = None
    active_jobs: int = 0
    message: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "busy_local_gpu": self.busy_local_gpu,
            "local_gpu_shared": self.local_gpu_shared,
            "active_jobs": self.active_jobs,
        }
        if self.evict_to_mib is not None:
            out["evict_to_mib"] = self.evict_to_mib
        if self.message is not None:
            out["message"] = self.message
        return out


# ---------------------------------------------------------------------------
# Source & media payloads
# ---------------------------------------------------------------------------


@dataclass(slots=True)
class SourceItem:
    item_key: str
    primary_kind: str
    status: str = "ready"
    local_file: str | None = None
    face_label: str | None = None
    representations: list[Representation] = field(default_factory=list)
    facets: dict[str, Any] = field(default_factory=dict)
    caps: list[str] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "item_key": self.item_key,
            "primary_kind": self.primary_kind,
            "status": self.status,
            "representations": [
                r.to_dict() if isinstance(r, Representation) else r for r in self.representations
            ],
            "facets": dict(self.facets),
            "caps": list(self.caps),
        }
        if self.local_file is not None:
            out["local_file"] = self.local_file
        if self.face_label is not None:
            out["face_label"] = self.face_label
        return out


@dataclass(slots=True)
class SourceIngestParams:
    ingest_id: int
    entries: list[dict[str, Any]] = field(default_factory=list)
    credit_window: int = 0

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> SourceIngestParams:
        return cls(
            ingest_id=int(raw["ingest_id"]),
            entries=list(raw.get("entries", [])),
            credit_window=int(raw.get("credit_window", 0)),
        )


@dataclass(slots=True)
class SourceItemsBatchParams:
    ingest_id: int
    seq: int
    items: list[SourceItem | dict[str, Any]] = field(default_factory=list)
    removals: list[str] = field(default_factory=list)
    progress_message: str | None = None
    complete: bool = False

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "ingest_id": self.ingest_id,
            "seq": self.seq,
            "items": [
                item.to_dict() if isinstance(item, SourceItem) else item for item in self.items
            ],
            "removals": list(self.removals),
            "complete": self.complete,
        }
        if self.progress_message is not None:
            out["progress_message"] = self.progress_message
        return out


@dataclass(slots=True)
class SourceValidateParams:
    config: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> SourceValidateParams:
        return cls(config=dict(raw.get("config", {})))


@dataclass(slots=True)
class SourceValidateResult:
    valid: bool
    normalized: dict[str, Any] | None = None
    error: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {"valid": self.valid}
        if self.normalized is not None:
            out["normalized"] = dict(self.normalized)
        if self.error is not None:
            out["error"] = self.error
        return out


@dataclass(slots=True)
class SourceSchema:
    plugin_id: str
    alias: str
    label: str
    description: str = ""
    widgets: list[dict[str, Any]] = field(default_factory=list)
    visible_when: dict[str, Any] = field(default_factory=dict)
    uses_browser_cookies: bool = False

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "plugin_id": self.plugin_id,
            "alias": self.alias,
            "label": self.label,
            "description": self.description,
            "widgets": list(self.widgets),
            "uses_browser_cookies": self.uses_browser_cookies,
        }
        if self.visible_when:
            out["visible_when"] = dict(self.visible_when)
        return out


@dataclass(slots=True)
class MediaInput:
    url: str
    http_headers: list[tuple[str, str]] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        return {
            "url": self.url,
            "http_headers": [[k, v] for k, v in self.http_headers],
        }


@dataclass(slots=True)
class MediaStream:
    video: MediaInput
    audio: MediaInput | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {"video": self.video.to_dict()}
        if self.audio is not None:
            out["audio"] = self.audio.to_dict()
        return out


@dataclass(slots=True)
class MediaDownload:
    saved_path: str

    def to_dict(self) -> dict[str, Any]:
        return {"saved_path": self.saved_path}


@dataclass(slots=True)
class MediaResolveStreamParams:
    item_key: str
    handle: str

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> MediaResolveStreamParams:
        return cls(item_key=str(raw["item_key"]), handle=str(raw["handle"]))


@dataclass(slots=True)
class MediaDownloadParams:
    item_key: str
    handle: str
    directory: str | None = None

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> MediaDownloadParams:
        return cls(
            item_key=str(raw["item_key"]),
            handle=str(raw["handle"]),
            directory=str(raw["directory"]) if raw.get("directory") is not None else None,
        )


@dataclass(slots=True)
class MediaFetchParams:
    item_key: str
    handle: str
    role: str
    mime: str

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> MediaFetchParams:
        return cls(
            item_key=str(raw["item_key"]),
            handle=str(raw["handle"]),
            role=str(raw["role"]),
            mime=str(raw["mime"]),
        )


@dataclass(slots=True)
class MediaFetchResult:
    path: str
    mime: str
    stamp: ContentStamp | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {"path": self.path, "mime": self.mime}
        if self.stamp is not None:
            out["stamp"] = self.stamp.to_dict()
        return out


# ---------------------------------------------------------------------------
# Enricher payloads
# ---------------------------------------------------------------------------


@dataclass(slots=True)
class EnrichItemOutput:
    """Single item result returned in ``EnrichBatchResult.results``."""

    item_id: int
    request_id: int
    gen: str
    attributes: dict[str, Any] = field(default_factory=dict)
    scores: dict[str, float] = field(default_factory=dict)
    representations: list[Representation | dict[str, Any]] = field(default_factory=list)
    state: EnricherItemState | None = None
    background_pending: bool = False

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "item_id": self.item_id,
            "request_id": self.request_id,
            "gen": self.gen,
        }
        if self.attributes:
            out["attributes"] = dict(self.attributes)
        if self.scores:
            out["scores"] = {str(k): float(v) for k, v in self.scores.items()}
        if self.representations:
            out["representations"] = [
                r.to_dict() if isinstance(r, Representation) else r for r in self.representations
            ]
        if self.state is not None:
            out["state"] = self.state.to_dict()
        if self.background_pending:
            out["background_pending"] = True
        return out

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> EnrichItemOutput:
        raw_state = raw.get("state")
        return cls(
            item_id=int(raw["item_id"]),
            request_id=int(raw["request_id"]),
            gen=str(raw["gen"]),
            attributes=dict(raw.get("attributes", {})),
            scores={str(k): float(v) for k, v in raw.get("scores", {}).items()},
            representations=[Representation.from_dict(r) for r in raw.get("representations", [])],
            state=EnricherItemState.from_dict(raw_state) if raw_state is not None else None,
            background_pending=bool(raw.get("background_pending", False)),
        )


@dataclass(slots=True)
class EnrichBatchItem:
    """One item passed to an enricher handler inside ``EnrichBatch``."""

    item_id: int
    item_key: str
    item_rev: int
    gen: str
    repr: Representation
    facets: dict[str, Any] = field(default_factory=dict)
    request_id: int = 0

    def result(
        self,
        *,
        attributes: Mapping[str, Any] | None = None,
        scores: Mapping[str, float] | None = None,
        representations: Iterable[Representation | dict[str, Any]] | None = None,
        state: str | EnricherItemState | None = None,
        reason: str | None = None,
        background_pending: bool = False,
    ) -> EnrichItemOutput:
        """Builds an :class:`EnrichItemOutput` with ``item_id``, ``request_id``, and ``gen``."""
        resolved_state: EnricherItemState | None
        if state is None or state == "done":
            resolved_state = None
        elif isinstance(state, EnricherItemState):
            resolved_state = None if state.state == "done" else state
        elif state == "n/a":
            resolved_state = EnricherItemState.not_applicable(reason or "")
        elif state == "failed":
            resolved_state = EnricherItemState.failed(reason or "")
        elif state == "pending":
            resolved_state = EnricherItemState.pending()
        else:
            raise ValueError(f"unsupported enricher state: {state!r}")

        return EnrichItemOutput(
            item_id=self.item_id,
            request_id=self.request_id,
            gen=self.gen,
            attributes=dict(attributes) if attributes else {},
            scores={str(k): float(v) for k, v in scores.items()} if scores else {},
            representations=list(representations) if representations else [],
            state=resolved_state,
            background_pending=background_pending,
        )

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any], *, request_id: int = 0) -> EnrichBatchItem:
        return cls(
            item_id=int(raw["item_id"]),
            item_key=str(raw["item_key"]),
            item_rev=int(raw["item_rev"]),
            gen=str(raw["gen"]),
            repr=Representation.from_dict(raw["repr"]),
            facets=dict(raw.get("facets", {})),
            request_id=request_id,
        )


@dataclass(slots=True)
class EnrichBatch:
    """Parameters delivered to an ``@plugin.enricher(...)`` handler."""

    enricher_id: str
    request_id: int
    items: list[EnrichBatchItem] = field(default_factory=list)
    control_values: dict[str, Any] = field(default_factory=dict)
    attachments: MessageAttachments = field(default_factory=MessageAttachments)
    lend_gpu: bool = field(default=False, kw_only=True)
    lend_gpu_epoch: int = field(default=0, kw_only=True)

    @classmethod
    def from_dict(
        cls,
        raw: Mapping[str, Any],
        *,
        attachments: MessageAttachments | None = None,
    ) -> EnrichBatch:
        request_id = int(raw["request_id"])
        items = [
            EnrichBatchItem.from_dict(item, request_id=request_id) for item in raw.get("items", [])
        ]
        return cls(
            enricher_id=str(raw["enricher_id"]),
            request_id=request_id,
            items=items,
            control_values=dict(raw.get("control_values", {})),
            lend_gpu=bool(raw.get("lend_gpu", False)),
            lend_gpu_epoch=int(raw.get("lend_gpu_epoch", 0)),
            attachments=attachments if attachments is not None else MessageAttachments(),
        )


@dataclass(slots=True)
class EnrichBatchResult:
    results: list[EnrichItemOutput] = field(default_factory=list)
    sections: list[dict[str, Any]] = field(default_factory=list)
    facet_schemas: list[FacetSchema] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "results": [
                item.to_dict() if isinstance(item, EnrichItemOutput) else item
                for item in self.results
            ]
        }
        if self.sections:
            out["sections"] = list(self.sections)
        if self.facet_schemas:
            out["facet_schemas"] = [
                fs.to_dict() if isinstance(fs, FacetSchema) else fs for fs in self.facet_schemas
            ]
        return out


# ---------------------------------------------------------------------------
# Layout payloads
# ---------------------------------------------------------------------------


@dataclass(slots=True)
class LayoutProjectParams:
    layout_id: str
    item_ids: list[int] = field(default_factory=list)
    facet_columns: list[FacetColumn] = field(default_factory=list)
    control_values: dict[str, Any] = field(default_factory=dict)
    activated: str | None = None
    offset: int = 0
    limit: int = 0
    place_score_channel: str | None = None
    attachments: MessageAttachments = field(default_factory=MessageAttachments)

    @classmethod
    def from_dict(
        cls,
        raw: Mapping[str, Any],
        *,
        attachments: MessageAttachments | None = None,
    ) -> LayoutProjectParams:
        return cls(
            layout_id=str(raw["layout_id"]),
            item_ids=[int(i) for i in raw.get("item_ids", [])],
            facet_columns=[FacetColumn.from_dict(c) for c in raw.get("facet_columns", [])],
            control_values=dict(raw.get("control_values", {})),
            activated=str(raw["activated"]) if raw.get("activated") is not None else None,
            offset=int(raw.get("offset", 0)),
            limit=int(raw.get("limit", 0)),
            place_score_channel=(
                str(raw["place_score_channel"])
                if raw.get("place_score_channel") is not None
                else None
            ),
            attachments=attachments if attachments is not None else MessageAttachments(),
        )

    def column(self, key: str) -> FacetColumn | None:
        for col in self.facet_columns:
            if col.key == key:
                return col
        return None

    def numeric_column(self, key: str) -> list[float] | None:
        col = self.column(key)
        if col is None:
            return None
        return col.decode_numeric(self.attachments)

    def categorical_column(self, key: str) -> list[str | None] | None:
        col = self.column(key)
        if col is None:
            return None
        return col.decode_categorical(self.attachments)


@dataclass(slots=True)
class PointGroup:
    key: str
    index: tuple[int, int, int]
    offset: tuple[float, float, float]

    def to_dict(self) -> dict[str, Any]:
        return {
            "key": self.key,
            "index": [int(self.index[0]), int(self.index[1]), int(self.index[2])],
            "offset": [float(self.offset[0]), float(self.offset[1]), float(self.offset[2])],
        }


@dataclass(slots=True)
class LayoutPointOutput:
    item_id: int
    position: tuple[float, float, float]
    group: PointGroup | None = None
    coordinate_labels: tuple[str | None, str | None, str | None] = (None, None, None)
    mutable_position: bool = False

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "item_id": self.item_id,
            "position": [
                float(self.position[0]),
                float(self.position[1]),
                float(self.position[2]),
            ],
            "coordinate_labels": list(self.coordinate_labels),
            "mutable_position": self.mutable_position,
        }
        if self.group is not None:
            out["group"] = self.group.to_dict()
        return out


@dataclass(slots=True)
class LayoutProjectResult:
    frame_id: str
    axis_labels: tuple[str | None, str | None, str | None] = (None, None, None)
    axis_pole_labels: (
        tuple[tuple[str, str] | None, tuple[str, str] | None, tuple[str, str] | None] | None
    ) = None
    points: list[LayoutPointOutput] = field(default_factory=list)
    synthetic_points: list[dict[str, Any]] = field(default_factory=list)
    unmapped_reasons: dict[int, str] = field(default_factory=dict)
    score_axis: str = "z_override"
    summary: str = ""
    stats: list[dict[str, str]] = field(default_factory=list)
    layout_hint: str = "standard"
    sections: list[dict[str, Any]] = field(default_factory=list)
    error: str | None = None
    clear_drafts: bool = False

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "frame_id": self.frame_id,
            "axis_labels": list(self.axis_labels),
            "points": [p.to_dict() if isinstance(p, LayoutPointOutput) else p for p in self.points],
            "score_axis": self.score_axis,
            "summary": self.summary,
            "stats": list(self.stats),
            "layout_hint": self.layout_hint,
            "sections": list(self.sections),
            "clear_drafts": self.clear_drafts,
        }
        if self.axis_pole_labels is not None:
            out["axis_pole_labels"] = [
                list(pair) if pair is not None else None for pair in self.axis_pole_labels
            ]
        if self.synthetic_points:
            out["synthetic_points"] = list(self.synthetic_points)
        if self.unmapped_reasons:
            out["unmapped_reasons"] = {str(k): v for k, v in self.unmapped_reasons.items()}
        if self.error is not None:
            out["error"] = self.error
        return out


# ---------------------------------------------------------------------------
# Action payloads
# ---------------------------------------------------------------------------


@dataclass(slots=True)
class ActionDescriptor:
    id: str
    plugin_id: str
    label: str
    section: str = ""
    kind: str = "action"
    scope: str = "single_billboard"
    when: dict[str, Any] = field(default_factory=lambda: {"op": "always"})
    effects: list[str] = field(default_factory=list)
    dynamic_state: bool = False
    value: str | None = None
    disabled: bool = False

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "id": self.id,
            "plugin_id": self.plugin_id,
            "label": self.label,
            "section": self.section,
            "kind": self.kind,
            "scope": self.scope,
            "when": dict(self.when),
            "effects": list(self.effects),
            "dynamic_state": self.dynamic_state,
            "disabled": self.disabled,
        }
        if self.value is not None:
            out["value"] = self.value
        return out


@dataclass(slots=True)
class ActionListResult:
    actions: list[ActionDescriptor] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        return {
            "actions": [a.to_dict() if isinstance(a, ActionDescriptor) else a for a in self.actions]
        }


@dataclass(slots=True)
class ActionStateParams:
    item_key: str

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> ActionStateParams:
        return cls(item_key=str(raw["item_key"]))


@dataclass(slots=True)
class ActionJobState:
    status: str
    label: str | None = None
    detail: str | None = None
    result_path: str | None = None
    progress: float | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {"status": self.status}
        if self.label is not None:
            out["label"] = self.label
        if self.detail is not None:
            out["detail"] = self.detail
        if self.result_path is not None:
            out["result_path"] = self.result_path
        if self.progress is not None:
            out["progress"] = float(self.progress)
        return out


@dataclass(slots=True)
class TypedEffect:
    """Tagged typed effect matching ``spatial_api::TypedEffect``."""

    kind: str
    fields: dict[str, Any] = field(default_factory=dict)

    @classmethod
    def copy_text(cls, text: str) -> TypedEffect:
        return cls(kind="copy_text", fields={"text": text})

    @classmethod
    def open_url(cls, url: str) -> TypedEffect:
        return cls(kind="open_url", fields={"url": url})

    @classmethod
    def reveal_path(cls, path: str) -> TypedEffect:
        return cls(kind="reveal_path", fields={"path": path})

    @classmethod
    def open_path(cls, path: str) -> TypedEffect:
        return cls(kind="open_path", fields={"path": path})

    @classmethod
    def open_sources(
        cls,
        entries: list[dict[str, Any]],
        *,
        mode: str = "replace",
        push_history: bool = False,
    ) -> TypedEffect:
        return cls(
            kind="open_sources",
            fields={"entries": entries, "mode": mode, "push_history": push_history},
        )

    @classmethod
    def toast(cls, message: str, *, is_error: bool = False) -> TypedEffect:
        return cls(kind="toast", fields={"message": message, "is_error": is_error})

    @classmethod
    def set_action_state(cls, job_id: str, state: ActionJobState) -> TypedEffect:
        return cls(
            kind="set_action_state",
            fields={"job_id": job_id, "state": state.to_dict()},
        )

    def to_dict(self) -> dict[str, Any]:
        return {"kind": self.kind, **self.fields}


@dataclass(slots=True)
class ActionExecuteParams:
    action_id: str
    job_id: str
    item_keys: list[str] = field(default_factory=list)
    current_entries: list[dict[str, Any]] = field(default_factory=list)
    download_directory: str | None = None
    value: Any = None

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> ActionExecuteParams:
        return cls(
            action_id=str(raw["action_id"]),
            job_id=str(raw["job_id"]),
            item_keys=[str(k) for k in raw.get("item_keys", [])],
            current_entries=list(raw.get("current_entries", [])),
            download_directory=(
                str(raw["download_directory"])
                if raw.get("download_directory") is not None
                else None
            ),
            value=raw.get("value"),
        )


@dataclass(slots=True)
class ActionExecuteResult:
    effects: list[TypedEffect | dict[str, Any]] = field(default_factory=list)
    state: ActionJobState | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "effects": [e.to_dict() if isinstance(e, TypedEffect) else e for e in self.effects]
        }
        if self.state is not None:
            out["state"] = self.state.to_dict()
        return out


@dataclass(slots=True)
class ActionCancelParams:
    job_id: str

    @classmethod
    def from_dict(cls, raw: Mapping[str, Any]) -> ActionCancelParams:
        return cls(job_id=str(raw["job_id"]))
