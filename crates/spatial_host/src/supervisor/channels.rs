//! Owns cross-plugin pub/sub channel delivery, rate limits, and
//! bounce-window cycle guards.

use std::time::{Duration, Instant};

use serde_json::json;
use spatial_plugin_protocol::content::methods::PLUGIN_CHANNEL_EVENT;
use spatial_plugin_protocol::{
    valid_channel_name, ChannelEventParams, ChannelPublishParams, ChannelPublishResult, RpcError,
    RpcMessage, RpcNotification, RpcRequest, RpcResponse,
};

use crate::transport::Packet;

use super::actor::Actor;

const MAX_CHANNEL_PAYLOAD_BYTES: usize = 64 * 1024;
const CHANNEL_RATE_LIMIT_PER_SEC: usize = 64;
const CHANNEL_BOUNCE_LIMIT: usize = 16;
const CHANNEL_BOUNCE_WINDOW: Duration = Duration::from_millis(500);

impl Actor {
    pub(super) fn prune_channel_windows(&mut self, now: Instant) {
        self.channel_publish_windows.retain(|_, window| {
            while window
                .front()
                .is_some_and(|t| now.saturating_duration_since(*t) >= Duration::from_secs(1))
            {
                window.pop_front();
            }
            !window.is_empty()
        });
        self.channel_hop_windows.retain(|_, window| {
            while window
                .front()
                .is_some_and(|t| now.saturating_duration_since(*t) >= CHANNEL_BOUNCE_WINDOW)
            {
                window.pop_front();
            }
            !window.is_empty()
        });
    }

    pub(super) fn host_channel_publish(&mut self, id: &str, request: RpcRequest) {
        let Ok(params) = serde_json::from_value::<ChannelPublishParams>(request.params) else {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::INVALID_PARAMS,
                        "Invalid channel publish parameters",
                    ),
                ),
            );
            return;
        };
        if !valid_channel_name(&params.channel)
            || params.session_id.is_empty()
            || params.session_id.len() > 128
        {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::INVALID_PARAMS,
                        "Invalid channel name or session_id",
                    ),
                ),
            );
            return;
        }
        let payload_len = serde_json::to_vec(&params.payload).map_or(usize::MAX, |b| b.len());
        if payload_len > MAX_CHANNEL_PAYLOAD_BYTES {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::INVALID_PARAMS,
                        "Channel payload exceeds 64 KiB limit",
                    ),
                ),
            );
            return;
        }
        let now = Instant::now();
        if self.channel_hop_windows.len() > 256 || self.channel_publish_windows.len() > 256 {
            self.prune_channel_windows(now);
        }
        let pub_window = self
            .channel_publish_windows
            .entry(id.to_owned())
            .or_default();
        while pub_window
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= Duration::from_secs(1))
        {
            pub_window.pop_front();
        }
        if pub_window.len() >= CHANNEL_RATE_LIMIT_PER_SEC {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::INVALID_REQUEST,
                        "Channel publish rate limit exceeded",
                    ),
                ),
            );
            return;
        }
        let hop_key = (params.session_id.clone(), params.channel.clone());
        let hop_window = self.channel_hop_windows.entry(hop_key).or_default();
        while hop_window
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= CHANNEL_BOUNCE_WINDOW)
        {
            hop_window.pop_front();
        }
        if hop_window.len() >= CHANNEL_BOUNCE_LIMIT {
            self.reply_host_rpc(
                id,
                RpcResponse::err(
                    request.id,
                    RpcError::new(
                        RpcError::INVALID_REQUEST,
                        "Channel publish cycle limit exceeded",
                    ),
                ),
            );
            return;
        }
        pub_window.push_back(now);
        hop_window.push_back(now);

        let targets: Vec<String> = self
            .registry
            .plugins
            .iter()
            .filter(|(target_id, plugin)| {
                target_id.as_str() != id
                    && plugin.enabled
                    && plugin.manifest.has_host_worker()
                    && plugin
                        .manifest
                        .subscribe_channels
                        .iter()
                        .any(|ch| ch == &params.channel)
            })
            .map(|(target_id, _)| target_id.clone())
            .collect();
        let event = ChannelEventParams {
            session_id: params.session_id,
            channel: params.channel,
            publisher_plugin_id: id.to_owned(),
            payload: params.payload,
        };
        let event_json = json!(event);
        let mut delivered = 0usize;
        for target in targets {
            if self.active(&target).is_some_and(|active| active.ready)
                && self.enqueue_packet(
                    &target,
                    Packet {
                        message: RpcMessage::Notification(RpcNotification::new(
                            PLUGIN_CHANNEL_EVENT,
                            event_json.clone(),
                        )),
                        msg_id: 0,
                        attachments: Vec::new(),
                    },
                )
            {
                delivered += 1;
            }
        }
        self.reply_host_rpc(
            id,
            RpcResponse::ok(request.id, json!(ChannelPublishResult { delivered })),
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::{Duration, Instant};

    use super::super::test_support::actor;

    #[test]
    fn tick_prunes_expired_channel_publish_and_hop_windows() {
        let (_scratch, mut actor) = actor();
        let start = Instant::now();
        for i in 0..32 {
            actor
                .channel_publish_windows
                .entry(format!("plugin:{i}"))
                .or_default()
                .push_back(start);
            actor
                .channel_hop_windows
                .entry((format!("sess-{i}"), format!("chan.{i}")))
                .or_default()
                .push_back(start);
        }
        assert_eq!(actor.channel_publish_windows.len(), 32);
        assert_eq!(actor.channel_hop_windows.len(), 32);

        // Advance past both 1s publish window and 500ms hop window -> tick prunes all keys.
        actor.tick(start + Duration::from_secs(2));
        assert!(actor.channel_publish_windows.is_empty());
        assert!(actor.channel_hop_windows.is_empty());
    }
}
