"""Host-plugin transports: inherited Unix socketpair FD and authenticated loopback TCP."""

from __future__ import annotations

import contextlib
import hmac
import os
import socket
from collections.abc import Mapping
from typing import BinaryIO, Protocol

from .framing import RpcNotification, write_json_rpc

ENV_PLUGIN_ID = "SPATIAL_PLUGIN_ID"
ENV_PLUGIN_ALIAS = "SPATIAL_PLUGIN_ALIAS"
ENV_PLUGIN_DIR = "SPATIAL_PLUGIN_DIR"
ENV_DATA_DIR = "SPATIAL_DATA_DIR"
ENV_HOST_FD = "SPATIAL_HOST_FD"
ENV_HOST_ADDR = "SPATIAL_HOST_ADDR"
ENV_HOST_TOKEN = "SPATIAL_HOST_TOKEN"

METHOD_PLUGIN_AUTH = "plugin.auth"


def constant_time_token_equals(expected: str, actual: str) -> bool:
    """Compares two auth tokens in constant time."""
    return hmac.compare_digest(expected.encode("utf-8"), actual.encode("utf-8"))


class Transport(Protocol):
    """Bidirectional byte stream transport for framed RPC."""

    def read(self, n: int, /) -> bytes: ...
    def write_all(self, data: bytes | bytearray | memoryview, /) -> None: ...
    def close(self) -> None: ...


class SocketTransport:
    """Transport backed by a connected Unix domain or TCP socket."""

    def __init__(self, sock: socket.socket) -> None:
        self._sock = sock

    @property
    def socket(self) -> socket.socket:
        return self._sock

    def read(self, n: int, /) -> bytes:
        return self._sock.recv(n)

    def write_all(self, data: bytes | bytearray | memoryview, /) -> None:
        self._sock.sendall(data)

    def close(self) -> None:
        with contextlib.suppress(OSError):
            self._sock.shutdown(socket.SHUT_RDWR)
        self._sock.close()


class StreamTransport:
    """Transport wrapping separate binary reader and writer streams (for tests)."""

    def __init__(self, reader: BinaryIO, writer: BinaryIO) -> None:
        self._reader = reader
        self._writer = writer

    def read(self, n: int, /) -> bytes:
        return self._reader.read(n)

    def write_all(self, data: bytes | bytearray | memoryview, /) -> None:
        view = memoryview(data)
        total = 0
        while total < len(view):
            written = self._writer.write(view[total:])
            if written is None or written <= 0:
                raise OSError("short write on stream transport")
            total += written
        self._writer.flush()

    def close(self) -> None:
        for stream in (self._writer, self._reader):
            with contextlib.suppress(OSError):
                stream.close()


def _parse_host_port(addr: str) -> tuple[str, int]:
    addr = addr.strip()
    if addr.startswith("["):
        closing = addr.find("]")
        if closing == -1 or closing + 1 >= len(addr) or addr[closing + 1] != ":":
            raise ValueError(f"invalid SPATIAL_HOST_ADDR: {addr!r}")
        host = addr[1:closing]
        port = int(addr[closing + 2 :])
        return host, port
    if ":" not in addr:
        raise ValueError(f"invalid SPATIAL_HOST_ADDR: {addr!r}")
    host, port_str = addr.rsplit(":", 1)
    return host, int(port_str)


def open_host_transport(env: Mapping[str, str] | None = None) -> Transport:
    """Connects to the host over ``SPATIAL_HOST_FD`` or authenticated ``SPATIAL_HOST_ADDR``.

    When connecting via TCP (``SPATIAL_HOST_ADDR``), reads ``SPATIAL_HOST_TOKEN`` and
    immediately sends a ``plugin.auth`` notification ``{"token": "..."}`` before
    returning so authentication completes before waiting for ``plugin.hello``.
    """
    environ = os.environ if env is None else env

    raw_fd = environ.get(ENV_HOST_FD, "").strip()
    if raw_fd:
        fd = int(raw_fd)
        sock = socket.socket(fileno=fd)
        sock.setblocking(True)
        return SocketTransport(sock)

    raw_addr = environ.get(ENV_HOST_ADDR, "").strip()
    if raw_addr:
        token = environ.get(ENV_HOST_TOKEN, "")
        if not token:
            raise RuntimeError(f"{ENV_HOST_ADDR} is set but {ENV_HOST_TOKEN} is missing or empty")
        host, port = _parse_host_port(raw_addr)
        sock = socket.create_connection((host, port), timeout=10.0)
        sock.settimeout(None)
        with contextlib.suppress(OSError):
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        transport = SocketTransport(sock)
        write_json_rpc(
            transport,
            RpcNotification(method=METHOD_PLUGIN_AUTH, params={"token": token}),
        )
        return transport

    raise RuntimeError(f"no host transport configured: set {ENV_HOST_FD} or {ENV_HOST_ADDR}")
