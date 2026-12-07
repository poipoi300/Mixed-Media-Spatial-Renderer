"""Out-of-process plugin runtime: decorators, concurrency, cancellation, and host callbacks."""

from __future__ import annotations

import contextlib
import inspect
import os
import queue
import sys
import threading
import tomllib
from collections.abc import Callable, Iterable, Iterator, Mapping
from concurrent.futures import Future, ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from .binary import AttachmentMap, MessageAttachments
from .framing import (
    DEFAULT_PLUGIN_MEMORY_BUDGET,
    CancelParams,
    Frame,
    FrameError,
    FrameKind,
    MemoryBudget,
    RpcError,
    RpcId,
    RpcMessage,
    RpcNotification,
    RpcRequest,
    RpcResponse,
    read_frame,
    rpc_id_as_u64,
    write_binary_attachment,
    write_json_rpc,
)
from .protocol import (
    PROTOCOL_VERSION,
    Accept,
    ActionCancelParams,
    ActionDescriptor,
    ActionExecuteParams,
    ActionExecuteResult,
    ActionListResult,
    ActionStateParams,
    EnrichBatch,
    EnrichBatchResult,
    EnrichItemOutput,
    LayoutProjectParams,
    LayoutProjectResult,
    MediaDownload,
    MediaDownloadParams,
    MediaFetchParams,
    MediaFetchResult,
    MediaResolveStreamParams,
    MediaStream,
    Methods,
    PluginActivityNotice,
    PluginConfigureParams,
    PluginHealthResult,
    PluginHelloParams,
    PluginHelloResult,
    SourceIngestParams,
    SourceItem,
    SourceItemsBatchParams,
    SourceSchema,
    SourceValidateParams,
    SourceValidateResult,
)
from .transport import (
    ENV_DATA_DIR,
    ENV_PLUGIN_ALIAS,
    ENV_PLUGIN_DIR,
    ENV_PLUGIN_ID,
    Transport,
    open_host_transport,
)


class CancelledError(Exception):
    """Raised when an in-flight RPC request is cancelled via ``$/cancelRequest``."""


class CancelToken:
    """Thread-safe cooperative cancellation token for in-flight RPC handlers."""

    def __init__(self) -> None:
        self._event = threading.Event()
        self._lock = threading.Lock()
        self._callbacks: list[Callable[[], None]] = []

    @property
    def is_cancelled(self) -> bool:
        return self._event.is_set()

    def cancel(self) -> None:
        with self._lock:
            if self._event.is_set():
                return
            self._event.set()
            callbacks = list(self._callbacks)
            self._callbacks.clear()
        for callback in callbacks:
            with contextlib.suppress(Exception):
                callback()

    def on_cancel(self, callback: Callable[[], None]) -> None:
        call_now = False
        with self._lock:
            if self._event.is_set():
                call_now = True
            else:
                self._callbacks.append(callback)
        if call_now:
            callback()

    def wait(self, timeout: float | None = None) -> bool:
        """Blocks until cancelled or ``timeout`` expires; returns ``True`` if cancelled."""
        return self._event.wait(timeout=timeout)

    def raise_if_cancelled(self) -> None:
        if self._event.is_set():
            raise CancelledError("request cancelled")


@dataclass(slots=True)
class _OutboundPacket:
    message: RpcMessage
    attachments: list[tuple[int, int, bytes]] = field(default_factory=list)
    flushed: threading.Event | None = None


@dataclass(slots=True)
class _PendingCall:
    future: Future[tuple[Any, MessageAttachments]]


@dataclass(slots=True)
class _EnricherRegistration:
    id: str
    handler: Callable[..., Any]
    accepts: list[Accept]
    provides: list[str]
    requires_facets: list[str]
    priority: int
    cache_version: str | None


@dataclass(slots=True)
class _SourceRegistration:
    id: str
    label: str
    handler: Callable[..., Any]
    description: str
    uses_browser_cookies: bool


@dataclass(slots=True)
class _LayoutRegistration:
    id: str
    label: str
    handler: Callable[..., Any]
    score_axis: str


@dataclass(slots=True)
class _ActionRegistration:
    descriptor: ActionDescriptor
    handler: Callable[..., Any]


class PluginContext:
    """Host interaction handle passed into plugin handlers."""

    def __init__(self, runtime: _PluginRuntime) -> None:
        self._runtime = runtime

    @property
    def plugin_id(self) -> str:
        return self._runtime.plugin.plugin_id

    @property
    def alias(self) -> str:
        return self._runtime.plugin.alias

    @property
    def plugin_dir(self) -> Path:
        return self._runtime.plugin.plugin_dir

    @property
    def data_dir(self) -> Path:
        return self._runtime.plugin.data_dir

    @property
    def last_yield_ack(self) -> int:
        return self._runtime.last_yield_ack

    def log(self, level: str, message: str) -> None:
        """Sends a structured ``plugin.log`` notification to the host."""
        self._runtime.send_notification(
            Methods.PLUGIN_LOG,
            {"level": str(level), "message": str(message)},
        )

    def send_activity(
        self,
        *,
        busy_local_gpu: bool = False,
        local_gpu_shared: bool = False,
        evict_to_mib: int | None = None,
        active_jobs: int = 0,
        message: str | None = None,
    ) -> None:
        """Sends a ``plugin.activity`` notification to the host."""
        notice = PluginActivityNotice(
            busy_local_gpu=busy_local_gpu,
            local_gpu_shared=local_gpu_shared,
            evict_to_mib=evict_to_mib,
            active_jobs=active_jobs,
            message=message,
        )
        self._runtime.send_notification(Methods.PLUGIN_ACTIVITY, notice.to_dict())

    def send_source_items(
        self,
        ingest_id: int,
        seq: int,
        *,
        items: Iterable[SourceItem | dict[str, Any]] = (),
        removals: Iterable[str] = (),
        progress_message: str | None = None,
        complete: bool = False,
        cancel: CancelToken | None = None,
    ) -> None:
        """Sends a ``source.items`` batch after acquiring credit from ``source.credit``."""
        self._runtime.acquire_source_credit(ingest_id, cancel=cancel)
        batch = SourceItemsBatchParams(
            ingest_id=ingest_id,
            seq=seq,
            items=list(items),
            removals=list(removals),
            progress_message=progress_message,
            complete=complete,
        )
        self._runtime.send_notification(Methods.SOURCE_ITEMS, batch.to_dict())

    def read_item(
        self,
        item_id: int,
        repr_index: int = 0,
        *,
        max_bytes: int | None = None,
        timeout: float | None = 30.0,
    ) -> tuple[str, bytes]:
        """Requests item bytes from the host via ``host.read_item``."""
        params: dict[str, Any] = {
            "item_id": int(item_id),
            "repr_index": int(repr_index),
            "max_bytes": int(max_bytes) if max_bytes is not None else None,
        }
        result, attachments = self._runtime.call_host(
            Methods.HOST_READ_ITEM,
            params,
            timeout=timeout,
        )
        try:
            if not isinstance(result, Mapping):
                raise RpcError(RpcError.INTERNAL_ERROR, "invalid host.read_item response")
            mime = str(result.get("mime", "application/octet-stream"))
            attachment_id = int(result.get("attachment_id", 0))
            payload = attachments.get(attachment_id)
            if payload is None:
                raise RpcError(
                    RpcError.INTERNAL_ERROR,
                    f"missing binary attachment {attachment_id} for host.read_item",
                )
            return mime, payload
        finally:
            attachments.release()

    def call_host(
        self,
        method: str,
        params: Any = None,
        *,
        attachments: list[tuple[int, bytes]] | None = None,
        timeout: float | None = 30.0,
    ) -> tuple[Any, MessageAttachments]:
        """Sends an arbitrary JSON-RPC request from the plugin to the host."""
        return self._runtime.call_host(
            method,
            params,
            attachments=attachments,
            timeout=timeout,
        )


def _invoke_handler(
    fn: Callable[..., Any],
    primary: Any,
    *,
    has_primary: bool,
    ctx: PluginContext,
    cancel: CancelToken,
    attachments: MessageAttachments,
) -> Any:
    """Invokes a handler while flexibly injecting ``ctx``, ``cancel``, and ``attachments``."""
    sig = inspect.signature(fn)
    params = list(sig.parameters.values())

    positional_args: list[Any] = []
    keyword_args: dict[str, Any] = {}
    has_var_positional = any(p.kind == inspect.Parameter.VAR_POSITIONAL for p in params)
    has_var_keyword = any(p.kind == inspect.Parameter.VAR_KEYWORD for p in params)

    known_named: dict[str, Any] = {
        "ctx": ctx,
        "context": ctx,
        "cancel": cancel,
        "cancel_token": cancel,
        "attachments": attachments,
    }

    primary_consumed = not has_primary
    positional_non_named_index = 0

    for param in params:
        if param.kind in (inspect.Parameter.VAR_POSITIONAL, inspect.Parameter.VAR_KEYWORD):
            continue
        name = param.name
        if param.kind == inspect.Parameter.KEYWORD_ONLY:
            if name in known_named:
                keyword_args[name] = known_named[name]
            continue

        if name in known_named:
            positional_args.append(known_named[name])
            continue

        if not primary_consumed:
            positional_args.append(primary)
            primary_consumed = True
            positional_non_named_index += 1
        elif positional_non_named_index == 1:
            positional_args.append(ctx)
            positional_non_named_index += 1
        elif positional_non_named_index == 2:
            positional_args.append(cancel)
            positional_non_named_index += 1

    if not primary_consumed and has_var_positional:
        positional_args.append(primary)
    if has_var_keyword:
        for key in ("ctx", "cancel"):
            if key not in keyword_args:
                keyword_args[key] = known_named[key]

    return fn(*positional_args, **keyword_args)


def _load_manifest_metadata(plugin_dir: Path) -> dict[str, Any]:
    manifest_path = plugin_dir / "spatial-plugin.toml"
    if not manifest_path.is_file():
        return {}
    try:
        with manifest_path.open("rb") as fh:
            data = tomllib.load(fh)
        return data if isinstance(data, dict) else {}
    except Exception:
        return {}


class Plugin:
    """Declarative out-of-process plugin host server."""

    def __init__(
        self,
        *,
        plugin_id: str | None = None,
        alias: str | None = None,
        version: str | None = None,
        plugin_dir: Path | str | None = None,
        data_dir: Path | str | None = None,
        cache_version: str | None = None,
        capabilities: Iterable[str] | None = None,
        memory_budget_bytes: int = DEFAULT_PLUGIN_MEMORY_BUDGET,
        max_workers: int = 8,
    ) -> None:
        resolved_dir = Path(
            plugin_dir
            if plugin_dir is not None
            else os.environ.get(ENV_PLUGIN_DIR, str(Path.cwd()))
        )
        manifest = _load_manifest_metadata(resolved_dir)

        env_id = os.environ.get(ENV_PLUGIN_ID, "").strip()
        env_alias = os.environ.get(ENV_PLUGIN_ALIAS, "").strip()
        env_data = os.environ.get(ENV_DATA_DIR, "").strip()

        manifest_id = str(manifest.get("id", "")).strip()
        manifest_version = str(manifest.get("version", "")).strip()
        manifest_cache = manifest.get("cache_version")

        self.plugin_dir: Path = resolved_dir
        self.data_dir: Path = (
            Path(data_dir) if data_dir is not None else Path(env_data or str(resolved_dir))
        )
        self.plugin_id: str = plugin_id or env_id or manifest_id or "plugin"
        self.alias: str = alias or env_alias or manifest_id or self.plugin_id
        self.version: str = version or manifest_version or "0.1.0"
        self.cache_version: str | None = (
            cache_version
            if cache_version is not None
            else (str(manifest_cache) if manifest_cache is not None else None)
        )
        self._extra_capabilities: list[str] = list(capabilities) if capabilities else []
        self._memory_budget_bytes = memory_budget_bytes
        self._max_workers = max(1, int(max_workers))

        self._enrichers: dict[str, _EnricherRegistration] = {}
        self._sources: dict[str, _SourceRegistration] = {}
        self._layouts: dict[str, _LayoutRegistration] = {}
        self._actions: dict[str, _ActionRegistration] = {}
        self._custom_methods: dict[str, Callable[..., Any]] = {}

        self._configure_handler: Callable[..., Any] | None = None
        self._health_handler: Callable[..., Any] | None = None
        self._shutdown_handler: Callable[..., Any] | None = None
        self._source_schema_handler: Callable[..., Any] | None = None
        self._source_validate_handler: Callable[..., Any] | None = None
        self._media_resolve_stream_handler: Callable[..., Any] | None = None
        self._media_download_handler: Callable[..., Any] | None = None
        self._media_fetch_handler: Callable[..., Any] | None = None
        self._action_state_handler: Callable[..., Any] | None = None
        self._action_cancel_handler: Callable[..., Any] | None = None

    # ------------------------------------------------------------------
    # Decorators
    # ------------------------------------------------------------------

    def enricher(
        self,
        enricher_id: str,
        *,
        accepts: Iterable[Accept] = (),
        provides: Iterable[str] = (),
        requires_facets: Iterable[str] = (),
        priority: int = 0,
        cache_version: str | None = None,
    ) -> Callable[[Callable[..., Any]], Callable[..., Any]]:
        """Registers an ``enrich.batch`` handler for ``enricher_id``."""

        def decorator(fn: Callable[..., Any]) -> Callable[..., Any]:
            self._enrichers[enricher_id] = _EnricherRegistration(
                id=enricher_id,
                handler=fn,
                accepts=list(accepts),
                provides=list(provides),
                requires_facets=list(requires_facets),
                priority=priority,
                cache_version=cache_version,
            )
            if cache_version is not None and self.cache_version is None:
                self.cache_version = cache_version
            return fn

        return decorator

    def source(
        self,
        source_id: str,
        *,
        label: str | None = None,
        description: str = "",
        uses_browser_cookies: bool = False,
    ) -> Callable[[Callable[..., Any]], Callable[..., Any]]:
        """Registers a ``source.ingest`` handler."""

        def decorator(fn: Callable[..., Any]) -> Callable[..., Any]:
            self._sources[source_id] = _SourceRegistration(
                id=source_id,
                label=label or source_id,
                handler=fn,
                description=description,
                uses_browser_cookies=uses_browser_cookies,
            )
            return fn

        return decorator

    def source_schema(self, fn: Callable[..., Any]) -> Callable[..., Any]:
        """Registers a ``source.schema`` handler."""
        self._source_schema_handler = fn
        return fn

    def source_validate(self, fn: Callable[..., Any]) -> Callable[..., Any]:
        """Registers a ``source.validate`` handler."""
        self._source_validate_handler = fn
        return fn

    def layout(
        self,
        layout_id: str,
        *,
        label: str | None = None,
        score_axis: str = "z_override",
    ) -> Callable[[Callable[..., Any]], Callable[..., Any]]:
        """Registers a ``layout.project`` handler for ``layout_id``."""

        def decorator(fn: Callable[..., Any]) -> Callable[..., Any]:
            self._layouts[layout_id] = _LayoutRegistration(
                id=layout_id,
                label=label or layout_id,
                handler=fn,
                score_axis=score_axis,
            )
            return fn

        return decorator

    def action(
        self,
        action_id: str,
        *,
        label: str | None = None,
        section: str = "",
        kind: str = "action",
        scope: str = "single_billboard",
        when: Mapping[str, Any] | None = None,
        effects: Iterable[str] = (),
        dynamic_state: bool = False,
    ) -> Callable[[Callable[..., Any]], Callable[..., Any]]:
        """Registers an ``action.execute`` handler and advertises it in ``action.list``."""

        def decorator(fn: Callable[..., Any]) -> Callable[..., Any]:
            desc = ActionDescriptor(
                id=action_id,
                plugin_id=self.plugin_id,
                label=label or action_id,
                section=section,
                kind=kind,
                scope=scope,
                when=dict(when) if when is not None else {"op": "always"},
                effects=list(effects),
                dynamic_state=dynamic_state,
            )
            self._actions[action_id] = _ActionRegistration(descriptor=desc, handler=fn)
            return fn

        return decorator

    def action_state(self, fn: Callable[..., Any]) -> Callable[..., Any]:
        """Registers an ``action.state`` handler."""
        self._action_state_handler = fn
        return fn

    def action_cancel(self, fn: Callable[..., Any]) -> Callable[..., Any]:
        """Registers an ``action.cancel`` handler."""
        self._action_cancel_handler = fn
        return fn

    def configure(self, fn: Callable[..., Any]) -> Callable[..., Any]:
        """Registers a ``plugin.configure`` handler."""
        self._configure_handler = fn
        return fn

    def health(self, fn: Callable[..., Any]) -> Callable[..., Any]:
        """Registers a ``plugin.health`` handler."""
        self._health_handler = fn
        return fn

    def shutdown(self, fn: Callable[..., Any]) -> Callable[..., Any]:
        """Registers a ``plugin.shutdown`` hook."""
        self._shutdown_handler = fn
        return fn

    def media_resolve_stream(self, fn: Callable[..., Any]) -> Callable[..., Any]:
        """Registers a ``media.resolve_stream`` handler."""
        self._media_resolve_stream_handler = fn
        return fn

    def media_download(self, fn: Callable[..., Any]) -> Callable[..., Any]:
        """Registers a ``media.download`` handler."""
        self._media_download_handler = fn
        return fn

    def media_fetch(self, fn: Callable[..., Any]) -> Callable[..., Any]:
        """Registers a ``media.fetch`` handler."""
        self._media_fetch_handler = fn
        return fn

    def method(self, name: str) -> Callable[[Callable[..., Any]], Callable[..., Any]]:
        """Registers a custom JSON-RPC method handler (e.g. ``legacy_axes``)."""

        def decorator(fn: Callable[..., Any]) -> Callable[..., Any]:
            self._custom_methods[name] = fn
            return fn

        return decorator

    # ------------------------------------------------------------------
    # Capabilities & lifecycle
    # ------------------------------------------------------------------

    def declared_capabilities(self) -> list[str]:
        caps: list[str] = []
        if self._sources or self._source_schema_handler is not None:
            caps.append("source")
        if self._enrichers:
            caps.append("enricher")
        if self._layouts:
            caps.append("layout")
        if self._actions:
            caps.append("action")
        for extra in self._extra_capabilities:
            if extra not in caps:
                caps.append(extra)
        return caps

    def run(self, env: Mapping[str, str] | None = None) -> None:
        """Connects to the host transport and serves RPC requests until shutdown/EOF."""
        transport = open_host_transport(env)
        try:
            self.run_transport(transport)
        finally:
            transport.close()

    def run_transport(self, transport: Transport) -> None:
        """Runs the RPC server loop over an already-opened :class:`Transport`."""
        runtime = _PluginRuntime(
            plugin=self,
            transport=transport,
            budget=MemoryBudget(self._memory_budget_bytes),
            max_workers=self._max_workers,
        )
        runtime.run()


class _PluginRuntime:
    """Internal connection state with dedicated reader, writer, and worker pool."""

    def __init__(
        self,
        *,
        plugin: Plugin,
        transport: Transport,
        budget: MemoryBudget,
        max_workers: int,
    ) -> None:
        self.plugin = plugin
        self._transport = transport
        self._budget = budget
        self._attachments = AttachmentMap()
        self._outbound: queue.Queue[_OutboundPacket | None] = queue.Queue()
        self._shutdown_event = threading.Event()

        self._lock = threading.Lock()
        self._active_cancels: dict[RpcId, CancelToken] = {}
        self._active_action_jobs: dict[str, CancelToken] = {}
        self._next_host_req_id: int = 1
        self._pending_calls: dict[int, _PendingCall] = {}
        self._last_yield_ack: int = 0

        self._credit_cond = threading.Condition()
        self._credits: dict[int, int] = {}

        self._ctx = PluginContext(self)
        self._executor = ThreadPoolExecutor(
            max_workers=max_workers,
            thread_name_prefix="spatial-plugin-worker",
        )
        self._writer_thread = threading.Thread(
            target=self._writer_loop,
            name="spatial-plugin-writer",
            daemon=True,
        )

    @property
    def last_yield_ack(self) -> int:
        with self._lock:
            return self._last_yield_ack

    def run(self) -> None:
        self._writer_thread.start()
        try:
            while not self._shutdown_event.is_set():
                try:
                    frame = read_frame(self._transport, budget=self._budget)
                except FrameError as exc:
                    print(f"[spatial-plugin] frame error: {exc}", file=sys.stderr, flush=True)
                    break
                except OSError:
                    break

                if frame is None:
                    break

                self._handle_frame(frame)
        finally:
            self._shutdown_event.set()
            self._cancel_all_inflight()
            self._fail_all_pending_calls("transport closed")
            with self._credit_cond:
                self._credit_cond.notify_all()
            self._executor.shutdown(wait=True, cancel_futures=True)
            self._outbound.put(None)
            self._writer_thread.join(timeout=5.0)
            self._attachments.clear()

    def _writer_loop(self) -> None:
        while True:
            packet = self._outbound.get()
            if packet is None:
                return
            try:
                for msg_id, attachment_id, data in packet.attachments:
                    write_binary_attachment(self._transport, msg_id, attachment_id, data)
                write_json_rpc(self._transport, packet.message)
            except OSError:
                self._shutdown_event.set()
            finally:
                if packet.flushed is not None:
                    packet.flushed.set()

    def _enqueue(
        self,
        message: RpcMessage,
        *,
        attachments: list[tuple[int, int, bytes]] | None = None,
        wait_flush: bool = False,
    ) -> None:
        flushed = threading.Event() if wait_flush else None
        self._outbound.put(
            _OutboundPacket(
                message=message,
                attachments=attachments or [],
                flushed=flushed,
            )
        )
        if flushed is not None:
            flushed.wait(timeout=5.0)

    def send_notification(self, method: str, params: Any) -> None:
        self._enqueue(RpcNotification(method=method, params=params))

    def call_host(
        self,
        method: str,
        params: Any = None,
        *,
        attachments: list[tuple[int, bytes]] | None = None,
        timeout: float | None = 30.0,
    ) -> tuple[Any, MessageAttachments]:
        with self._lock:
            req_id = self._next_host_req_id
            self._next_host_req_id += 1
            future: Future[tuple[Any, MessageAttachments]] = Future()
            self._pending_calls[req_id] = _PendingCall(future=future)

        wire_attachments = [(req_id, att_id, payload) for att_id, payload in (attachments or [])]
        self._enqueue(
            RpcRequest(id=req_id, method=method, params=params),
            attachments=wire_attachments,
        )
        try:
            return future.result(timeout=timeout)
        except Exception:
            with self._lock:
                self._pending_calls.pop(req_id, None)
            self._attachments.discard_message(req_id)
            raise

    def acquire_source_credit(self, ingest_id: int, *, cancel: CancelToken | None = None) -> None:
        def _wake() -> None:
            with self._credit_cond:
                self._credit_cond.notify_all()

        if cancel is not None:
            cancel.on_cancel(_wake)

        with self._credit_cond:
            while self._credits.get(ingest_id, 0) <= 0:
                if cancel is not None and cancel.is_cancelled:
                    raise CancelledError("source ingest cancelled while waiting for credit")
                if self._shutdown_event.is_set():
                    raise CancelledError("plugin shutting down")
                self._credit_cond.wait(timeout=0.5)
            self._credits[ingest_id] -= 1

    def _add_source_credit(self, ingest_id: int, credits: int) -> None:
        with self._credit_cond:
            self._credits[ingest_id] = self._credits.get(ingest_id, 0) + max(0, credits)
            self._credit_cond.notify_all()

    def _init_source_credit(self, ingest_id: int, credit_window: int) -> None:
        with self._credit_cond:
            self._credits[ingest_id] = self._credits.get(ingest_id, 0) + max(0, credit_window)
            self._credit_cond.notify_all()

    def _handle_frame(self, frame: Frame) -> None:
        if frame.kind == FrameKind.BINARY_ATTACHMENT:
            try:
                header, raw = frame.decode_attachment()
            except FrameError:
                frame.release()
                return
            reservation = frame.reservation
            frame.reservation = None
            self._attachments.put(header.msg_id, header.attachment_id, raw, reservation)
            return

        try:
            msg = frame.decode_json_rpc()
        except FrameError as exc:
            print(f"[spatial-plugin] invalid JSON-RPC frame: {exc}", file=sys.stderr, flush=True)
            return
        finally:
            frame.release()

        if isinstance(msg, RpcResponse):
            self._handle_response(msg)
        elif isinstance(msg, RpcNotification):
            self._handle_notification(msg)
        elif isinstance(msg, RpcRequest):
            self._handle_request(msg)

    def _handle_response(self, resp: RpcResponse) -> None:
        numeric_id = rpc_id_as_u64(resp.id)
        attachments = (
            self._attachments.pop_message(numeric_id)
            if numeric_id is not None
            else MessageAttachments()
        )
        with self._lock:
            pending = self._pending_calls.pop(numeric_id, None) if numeric_id is not None else None
        if pending is None:
            attachments.release()
            return
        if resp.error is not None:
            attachments.release()
            pending.future.set_exception(resp.error)
        else:
            pending.future.set_result((resp.result, attachments))

    def _handle_notification(self, note: RpcNotification) -> None:
        params = note.params if isinstance(note.params, Mapping) else {}
        if note.method == Methods.CANCEL_REQUEST:
            try:
                cancel_params = CancelParams.from_dict(dict(params))
            except FrameError:
                return
            self._cancel_request(cancel_params.request_id)
        elif note.method == Methods.SOURCE_CREDIT:
            ingest_id = int(params.get("ingest_id", 0))
            credits = int(params.get("credits", 0))
            self._add_source_credit(ingest_id, credits)
        elif note.method == Methods.HOST_YIELD_ACK:
            seq = int(params.get("seq", 0))
            with self._lock:
                self._last_yield_ack = max(self._last_yield_ack, seq)
        elif note.method == Methods.PLUGIN_HEARTBEAT:
            return
        elif note.method in self.plugin._custom_methods:
            fn = self.plugin._custom_methods[note.method]
            token = CancelToken()
            self._executor.submit(
                self._run_custom_notification,
                fn,
                note.params,
                token,
            )

    def _run_custom_notification(
        self,
        fn: Callable[..., Any],
        params: Any,
        token: CancelToken,
    ) -> None:
        try:
            _invoke_handler(
                fn,
                params,
                has_primary=True,
                ctx=self._ctx,
                cancel=token,
                attachments=MessageAttachments(),
            )
        except Exception as exc:
            print(f"[spatial-plugin] notification error: {exc}", file=sys.stderr, flush=True)

    def _handle_request(self, req: RpcRequest) -> None:
        # Heartbeat is answered directly on the I/O reader thread so busy workers never delay it.
        if req.method == Methods.PLUGIN_HEARTBEAT:
            self._enqueue(RpcResponse.ok(req.id, {"ok": True}))
            return

        numeric_id = rpc_id_as_u64(req.id)
        attachments = (
            self._attachments.pop_message(numeric_id)
            if numeric_id is not None
            else MessageAttachments()
        )

        # Shutdown runs synchronously on the reader path so the response is guaranteed flushed.
        if req.method == Methods.PLUGIN_SHUTDOWN:
            attachments.release()
            self._cancel_all_inflight()
            if self.plugin._shutdown_handler is not None:
                try:
                    _invoke_handler(
                        self.plugin._shutdown_handler,
                        None,
                        has_primary=False,
                        ctx=self._ctx,
                        cancel=CancelToken(),
                        attachments=MessageAttachments(),
                    )
                except Exception as exc:
                    self._enqueue(
                        RpcResponse.err(req.id, RpcError(RpcError.INTERNAL_ERROR, str(exc))),
                        wait_flush=True,
                    )
                    self._shutdown_event.set()
                    return
            self._enqueue(RpcResponse.ok(req.id, {}), wait_flush=True)
            self._shutdown_event.set()
            return

        token = CancelToken()
        with self._lock:
            self._active_cancels[req.id] = token

        if req.method == Methods.SOURCE_INGEST and isinstance(req.params, Mapping):
            ingest_id = int(req.params.get("ingest_id", 0))
            credit_window = int(req.params.get("credit_window", 0))
            self._init_source_credit(ingest_id, credit_window)

        self._executor.submit(self._dispatch_worker, req, token, attachments)

    def _dispatch_worker(
        self,
        req: RpcRequest,
        token: CancelToken,
        attachments: MessageAttachments,
    ) -> None:
        job_id: str | None = None
        if req.method == Methods.ACTION_EXECUTE and isinstance(req.params, Mapping):
            raw_job = req.params.get("job_id")
            if raw_job is not None:
                job_id = str(raw_job)
                with self._lock:
                    self._active_action_jobs[job_id] = token
        try:
            result = self._dispatch(req, token, attachments)
            if token.is_cancelled:
                self._enqueue(
                    RpcResponse.err(req.id, RpcError(RpcError.CANCELLED, "request cancelled"))
                )
            else:
                self._enqueue(RpcResponse.ok(req.id, result))
        except CancelledError as exc:
            self._enqueue(
                RpcResponse.err(
                    req.id,
                    RpcError(RpcError.CANCELLED, str(exc) or "request cancelled"),
                )
            )
        except RpcError as exc:
            self._enqueue(RpcResponse.err(req.id, exc))
        except Exception as exc:
            self._enqueue(RpcResponse.err(req.id, RpcError(RpcError.INTERNAL_ERROR, str(exc))))
        finally:
            attachments.release()
            with self._lock:
                self._active_cancels.pop(req.id, None)
                if job_id is not None:
                    self._active_action_jobs.pop(job_id, None)

    def _dispatch(
        self,
        req: RpcRequest,
        token: CancelToken,
        attachments: MessageAttachments,
    ) -> Any:
        method = req.method
        raw_params = req.params if isinstance(req.params, Mapping) else {}

        if method == Methods.PLUGIN_HELLO:
            hello = PluginHelloParams.from_dict(raw_params)
            if hello.plugin_id:
                self.plugin.plugin_id = hello.plugin_id
            if hello.alias:
                self.plugin.alias = hello.alias
            if hello.data_dir:
                self.plugin.data_dir = Path(hello.data_dir)
            result = PluginHelloResult(
                protocol_version=PROTOCOL_VERSION,
                plugin_version=self.plugin.version,
                capabilities=self.plugin.declared_capabilities(),
                cache_version=self.plugin.cache_version,
            )
            return result.to_dict()

        if method == Methods.PLUGIN_CONFIGURE:
            cfg = PluginConfigureParams.from_dict(raw_params)
            if self.plugin._configure_handler is not None:
                res = _invoke_handler(
                    self.plugin._configure_handler,
                    cfg,
                    has_primary=True,
                    ctx=self._ctx,
                    cancel=token,
                    attachments=attachments,
                )
                return res if isinstance(res, dict) else {}
            return {}

        if method == Methods.PLUGIN_HEALTH:
            if self.plugin._health_handler is not None:
                res = _invoke_handler(
                    self.plugin._health_handler,
                    None,
                    has_primary=False,
                    ctx=self._ctx,
                    cancel=token,
                    attachments=attachments,
                )
                if isinstance(res, PluginHealthResult):
                    return res.to_dict()
                if isinstance(res, dict):
                    return res
                if isinstance(res, bool):
                    return PluginHealthResult(ok=res).to_dict()
            return PluginHealthResult(ok=True).to_dict()

        if method == Methods.ENRICH_BATCH:
            batch = EnrichBatch.from_dict(raw_params, attachments=attachments)
            reg = self.plugin._enrichers.get(batch.enricher_id)
            if reg is None and len(self.plugin._enrichers) == 1:
                reg = next(iter(self.plugin._enrichers.values()))
            if reg is None:
                raise RpcError(
                    RpcError.METHOD_NOT_FOUND,
                    f"unknown enricher_id: {batch.enricher_id}",
                )
            res = _invoke_handler(
                reg.handler,
                batch,
                has_primary=True,
                ctx=self._ctx,
                cancel=token,
                attachments=attachments,
            )
            return self._normalize_enrich_result(res, token)

        if method == Methods.LAYOUT_PROJECT:
            params = LayoutProjectParams.from_dict(raw_params, attachments=attachments)
            reg_layout = self.plugin._layouts.get(params.layout_id)
            if reg_layout is None and len(self.plugin._layouts) == 1:
                reg_layout = next(iter(self.plugin._layouts.values()))
            if reg_layout is None:
                raise RpcError(
                    RpcError.METHOD_NOT_FOUND,
                    f"unknown layout_id: {params.layout_id}",
                )
            res = _invoke_handler(
                reg_layout.handler,
                params,
                has_primary=True,
                ctx=self._ctx,
                cancel=token,
                attachments=attachments,
            )
            if isinstance(res, LayoutProjectResult):
                return res.to_dict()
            if isinstance(res, dict):
                return res
            raise RpcError(
                RpcError.INTERNAL_ERROR, "layout handler must return LayoutProjectResult"
            )

        if method == Methods.SOURCE_SCHEMA:
            if self.plugin._source_schema_handler is not None:
                res = _invoke_handler(
                    self.plugin._source_schema_handler,
                    None,
                    has_primary=False,
                    ctx=self._ctx,
                    cancel=token,
                    attachments=attachments,
                )
                return res.to_dict() if isinstance(res, SourceSchema) else res
            if self.plugin._sources:
                src = next(iter(self.plugin._sources.values()))
                return SourceSchema(
                    plugin_id=self.plugin.plugin_id,
                    alias=self.plugin.alias,
                    label=src.label,
                    description=src.description,
                    uses_browser_cookies=src.uses_browser_cookies,
                ).to_dict()
            raise RpcError(RpcError.METHOD_NOT_FOUND, f"method not implemented: {method}")

        if method == Methods.SOURCE_VALIDATE:
            if self.plugin._source_validate_handler is None:
                return SourceValidateResult(valid=True).to_dict()
            params = SourceValidateParams.from_dict(raw_params)
            res = _invoke_handler(
                self.plugin._source_validate_handler,
                params,
                has_primary=True,
                ctx=self._ctx,
                cancel=token,
                attachments=attachments,
            )
            return res.to_dict() if isinstance(res, SourceValidateResult) else res

        if method == Methods.SOURCE_INGEST:
            if not self.plugin._sources:
                raise RpcError(RpcError.METHOD_NOT_FOUND, f"method not implemented: {method}")
            src = next(iter(self.plugin._sources.values()))
            params = SourceIngestParams.from_dict(raw_params)
            res = _invoke_handler(
                src.handler,
                params,
                has_primary=True,
                ctx=self._ctx,
                cancel=token,
                attachments=attachments,
            )
            return res if isinstance(res, dict) else {}

        if method == Methods.MEDIA_RESOLVE_STREAM:
            if self.plugin._media_resolve_stream_handler is None:
                raise RpcError(RpcError.METHOD_NOT_FOUND, f"method not implemented: {method}")
            params = MediaResolveStreamParams.from_dict(raw_params)
            res = _invoke_handler(
                self.plugin._media_resolve_stream_handler,
                params,
                has_primary=True,
                ctx=self._ctx,
                cancel=token,
                attachments=attachments,
            )
            return res.to_dict() if isinstance(res, MediaStream) else res

        if method == Methods.MEDIA_DOWNLOAD:
            if self.plugin._media_download_handler is None:
                raise RpcError(RpcError.METHOD_NOT_FOUND, f"method not implemented: {method}")
            params = MediaDownloadParams.from_dict(raw_params)
            res = _invoke_handler(
                self.plugin._media_download_handler,
                params,
                has_primary=True,
                ctx=self._ctx,
                cancel=token,
                attachments=attachments,
            )
            return res.to_dict() if isinstance(res, MediaDownload) else res

        if method == Methods.MEDIA_FETCH:
            if self.plugin._media_fetch_handler is None:
                raise RpcError(RpcError.METHOD_NOT_FOUND, f"method not implemented: {method}")
            params = MediaFetchParams.from_dict(raw_params)
            res = _invoke_handler(
                self.plugin._media_fetch_handler,
                params,
                has_primary=True,
                ctx=self._ctx,
                cancel=token,
                attachments=attachments,
            )
            return res.to_dict() if isinstance(res, MediaFetchResult) else res

        if method == Methods.ACTION_LIST:
            descriptors = []
            for reg_act in self.plugin._actions.values():
                desc = reg_act.descriptor
                if not desc.plugin_id or desc.plugin_id == "plugin":
                    desc.plugin_id = self.plugin.plugin_id
                descriptors.append(desc)
            return ActionListResult(actions=descriptors).to_dict()

        if method == Methods.ACTION_STATE:
            if self.plugin._action_state_handler is None:
                return ActionListResult(actions=[]).to_dict()
            params = ActionStateParams.from_dict(raw_params)
            res = _invoke_handler(
                self.plugin._action_state_handler,
                params,
                has_primary=True,
                ctx=self._ctx,
                cancel=token,
                attachments=attachments,
            )
            return res.to_dict() if isinstance(res, ActionListResult) else res

        if method == Methods.ACTION_EXECUTE:
            params = ActionExecuteParams.from_dict(raw_params)
            reg_act = self.plugin._actions.get(params.action_id)
            if reg_act is None:
                raise RpcError(
                    RpcError.METHOD_NOT_FOUND,
                    f"unknown action_id: {params.action_id}",
                )
            res = _invoke_handler(
                reg_act.handler,
                params,
                has_primary=True,
                ctx=self._ctx,
                cancel=token,
                attachments=attachments,
            )
            if isinstance(res, ActionExecuteResult):
                return res.to_dict()
            if isinstance(res, dict):
                return res
            return ActionExecuteResult().to_dict()

        if method == Methods.ACTION_CANCEL:
            params = ActionCancelParams.from_dict(raw_params)
            with self._lock:
                job_token = self._active_action_jobs.get(params.job_id)
            if job_token is not None:
                job_token.cancel()
            if self.plugin._action_cancel_handler is not None:
                res = _invoke_handler(
                    self.plugin._action_cancel_handler,
                    params,
                    has_primary=True,
                    ctx=self._ctx,
                    cancel=token,
                    attachments=attachments,
                )
                return res if isinstance(res, dict) else {}
            return {}

        if method in self.plugin._custom_methods:
            fn = self.plugin._custom_methods[method]
            res = _invoke_handler(
                fn,
                req.params,
                has_primary=True,
                ctx=self._ctx,
                cancel=token,
                attachments=attachments,
            )
            return {} if res is None else res

        raise RpcError(RpcError.METHOD_NOT_FOUND, f"unknown method: {method}")

    def _normalize_enrich_result(self, res: Any, token: CancelToken) -> dict[str, Any]:
        if isinstance(res, EnrichBatchResult):
            return res.to_dict()
        if isinstance(res, dict):
            return res
        if res is None:
            return EnrichBatchResult().to_dict()
        if isinstance(res, (Iterator, Iterable)):
            items: list[EnrichItemOutput] = []
            for entry in res:
                token.raise_if_cancelled()
                if isinstance(entry, EnrichItemOutput):
                    items.append(entry)
                elif isinstance(entry, Mapping):
                    items.append(EnrichItemOutput.from_dict(entry))
                else:
                    raise RpcError(
                        RpcError.INTERNAL_ERROR,
                        f"unexpected enricher item output: {type(entry)!r}",
                    )
            return EnrichBatchResult(results=items).to_dict()
        raise RpcError(
            RpcError.INTERNAL_ERROR,
            f"unexpected enricher result type: {type(res)!r}",
        )

    def _cancel_request(self, target_id: RpcId) -> None:
        with self._lock:
            token = self._active_cancels.get(target_id)
            if token is None:
                numeric = rpc_id_as_u64(target_id)
                if numeric is not None:
                    for active_id, active_token in self._active_cancels.items():
                        if rpc_id_as_u64(active_id) == numeric:
                            token = active_token
                            break
        if token is not None:
            token.cancel()

    def _cancel_all_inflight(self) -> None:
        with self._lock:
            tokens = list(self._active_cancels.values())
        for token in tokens:
            token.cancel()

    def _fail_all_pending_calls(self, reason: str) -> None:
        with self._lock:
            pending = list(self._pending_calls.values())
            self._pending_calls.clear()
        err = RpcError(RpcError.INTERNAL_ERROR, reason)
        for call in pending:
            if not call.future.done():
                call.future.set_exception(err)
