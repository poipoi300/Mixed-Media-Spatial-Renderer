//! Shared Unix socket-pair session harness for SDK and plugin RPC round-trip
//! tests.

use std::fmt;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use spatial_plugin_protocol::content::methods::PLUGIN_SHUTDOWN;
use spatial_plugin_protocol::{
    read_frame, write_json_rpc, RpcId, RpcMessage, RpcNotification, RpcRequest, RpcResponse,
};

use crate::HANG_LIMIT;

const SHUTDOWN_REQUEST_ID: u64 = 900_999;

/// Drives an in-process plugin RPC loop over a Unix `socketpair`, defaulting
/// socket read timeouts to [`HANG_LIMIT`] and shutting down cleanly on drop.
pub struct PluginSession {
    pub stream: UnixStream,
    server: Option<JoinHandle<Result<(), String>>>,
}

impl PluginSession {
    /// Spawns a plugin server loop closure on a background thread over a fresh
    /// `UnixStream::pair()`.
    pub fn spawn<E: fmt::Display + Send + 'static>(
        run: impl FnOnce(UnixStream, UnixStream) -> Result<(), E> + Send + 'static,
    ) -> Self {
        let (stream, peer) = UnixStream::pair().expect("create Unix socketpair");
        stream
            .set_read_timeout(Some(HANG_LIMIT))
            .expect("set plugin session read timeout");
        let reader = peer.try_clone().expect("clone peer UnixStream");
        let server = thread::spawn(move || run(reader, peer).map_err(|err| err.to_string()));
        Self {
            stream,
            server: Some(server),
        }
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) {
        self.stream
            .set_read_timeout(timeout)
            .expect("set plugin session read timeout");
    }

    pub fn send(&mut self, message: RpcMessage) {
        write_json_rpc(&mut self.stream, &message).expect("write JSON-RPC frame");
    }

    pub fn request(&mut self, id: u64, method: &str, params: Value) {
        self.send(RpcMessage::Request(RpcRequest::new(id, method, params)));
    }

    pub fn notify(&mut self, method: &str, params: Value) {
        self.send(RpcMessage::Notification(RpcNotification::new(
            method, params,
        )));
    }

    pub fn next_message(&mut self) -> RpcMessage {
        read_frame(&mut self.stream, None)
            .expect("read plugin frame")
            .expect("unexpected EOF from plugin")
            .decode_json_rpc()
            .expect("decode JSON-RPC message")
    }

    pub fn response(&mut self, id: u64) -> RpcResponse {
        let RpcMessage::Response(response) = self.next_message() else {
            panic!("expected response for request {id}");
        };
        assert_eq!(response.id, RpcId::Number(id));
        response
    }

    /// Reads messages until a [`RpcResponse`] arrives, forwarding interleaved
    /// notifications to `on_notification`.
    pub fn response_with(
        &mut self,
        id: u64,
        mut on_notification: impl FnMut(RpcNotification),
    ) -> RpcResponse {
        loop {
            match self.next_message() {
                RpcMessage::Response(response) => {
                    assert_eq!(response.id, RpcId::Number(id));
                    return response;
                }
                RpcMessage::Notification(note) => on_notification(note),
                other => {
                    panic!("unexpected message while waiting for response {id}: {other:?}")
                }
            }
        }
    }

    pub fn ok(&mut self, id: u64) -> Value {
        let response = self.response(id);
        assert_eq!(response.error, None, "unexpected RPC error: {response:?}");
        response.result.unwrap_or(Value::Null)
    }

    pub fn ok_with(&mut self, id: u64, on_notification: impl FnMut(RpcNotification)) -> Value {
        let response = self.response_with(id, on_notification);
        assert_eq!(response.error, None, "unexpected RPC error: {response:?}");
        response.result.unwrap_or(Value::Null)
    }

    pub fn result<T: DeserializeOwned>(&mut self, id: u64) -> T {
        serde_json::from_value(self.ok(id)).expect("deserialize RPC result")
    }

    pub fn result_with<T: DeserializeOwned>(
        &mut self,
        id: u64,
        on_notification: impl FnMut(RpcNotification),
    ) -> T {
        serde_json::from_value(self.ok_with(id, on_notification)).expect("deserialize RPC result")
    }

    /// Requests clean `plugin.shutdown`, ignores any trailing notifications
    /// emitted during teardown, closes the socket, and joins the server thread.
    pub fn finish(mut self) {
        self.request(SHUTDOWN_REQUEST_ID, PLUGIN_SHUTDOWN, Value::Null);
        self.ok_with(SHUTDOWN_REQUEST_ID, |_| {});
        let _ = self.stream.shutdown(Shutdown::Both);
        if let Some(handle) = self.server.take() {
            handle
                .join()
                .expect("plugin server thread panicked")
                .expect("plugin server returned error");
        }
    }

    /// Signals EOF by shutting down the write half and joins the server thread.
    pub fn close_and_join(mut self) {
        self.stream
            .shutdown(Shutdown::Write)
            .expect("shutdown plugin session write half");
        if let Some(handle) = self.server.take() {
            handle
                .join()
                .expect("plugin server thread panicked")
                .expect("plugin server returned error");
        }
    }
}

impl Drop for PluginSession {
    fn drop(&mut self) {
        if let Some(handle) = self.server.take() {
            let _ = self.stream.shutdown(Shutdown::Both);
            let _ = handle.join();
        }
    }
}
