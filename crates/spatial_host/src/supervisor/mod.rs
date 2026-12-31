//! Owns plugin lifecycles and routes framed RPC across process boundaries.

mod actor;
mod admin;
mod channels;
mod client;
mod grants;
mod health;
mod host_rpc;
mod ipc;
mod lifecycle;
mod resources;
mod rpc;
mod streams;
#[cfg(all(test, unix))]
mod test_support;

use std::time::Duration;

pub use crate::registry::{Plugin, PluginChange};
pub use crate::transport::tcp_authenticate;

pub(crate) use self::client::ActionWatch;
pub use self::client::{
    CallOptions, Event, Failure, PendingCall, PublishOutcome, Supervisor, SupervisorOptions,
};
pub use self::grants::{ReadGrant, SourceReadRoots};

pub(super) const GRACE: Duration = Duration::from_secs(5);
