//! Niri's Mutter-compatible ScreenCast service can bind a PipeWire stream
//! to an IPC window ID. The portal picker does not accept that ID.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use futures_lite::{future, StreamExt};
use zbus::names::{BusName, OwnedUniqueName};
use zbus::{Connection, OwnedObjectPath, Proxy, Variant};

use super::platform_error;
use crate::Error;

const SERVICE: &str = "org.gnome.Mutter.ScreenCast";
const ROOT: &str = "/org/gnome/Mutter/ScreenCast";
const SESSION: &str = "org.gnome.Mutter.ScreenCast.Session";
const STREAM: &str = "org.gnome.Mutter.ScreenCast.Stream";
const CALL_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct ScreenCast {
    connection: Connection,
    destination: OwnedUniqueName,
    path: OwnedObjectPath,
}

impl ScreenCast {
    pub(super) fn open(pid: u32, id: u64, cursor: bool) -> Result<(Self, u32), Error> {
        // Keep the session guard outside block_on so it can call Stop if
        // recording or startup fails after CreateSession succeeded.
        let session = zbus::block_on(bounded(Self::create(pid)))?;
        let node = zbus::block_on(bounded(session.record(id, cursor)))?;
        Ok((session, node))
    }

    async fn create(pid: u32) -> Result<Self, Error> {
        let connection = zbus::connection::Builder::session()
            .method_timeout(CALL_TIMEOUT)
            .build()
            .await
            .map_err(bus_error)?;
        let bus = zbus::fdo::DBusProxy::new(&connection)
            .await
            .map_err(bus_error)?;
        let destination = bus
            .get_name_owner(SERVICE.try_into().map_err(bus_error)?)
            .await
            .map_err(|error| match error {
                zbus::fdo::Error::NameHasNoOwner(_) => {
                    Error::UnsupportedFeature("niri ScreenCast D-Bus service is unavailable")
                }
                error => bus_error(error),
            })?;
        let owner_pid = bus
            .get_connection_unix_process_id(BusName::from(destination.as_ref()))
            .await
            .map_err(bus_error)?;
        // Lock the service to this unique bus owner. An enclosing niri
        // session can use the same user bus and have overlapping window IDs.
        if owner_pid != pid {
            return Err(Error::UnsupportedFeature(
                "niri ScreenCast service belongs to another compositor",
            ));
        }
        let root = Proxy::new(&connection, destination.as_ref(), ROOT, SERVICE)
            .await
            .map_err(bus_error)?;
        let options: HashMap<&str, Variant<'_>> = HashMap::new();
        let path = root
            .call("CreateSession", &(options,))
            .await
            .map_err(bus_error)?;
        drop(root);
        Ok(Self {
            connection,
            destination,
            path,
        })
    }

    async fn record(&self, id: u64, cursor: bool) -> Result<u32, Error> {
        let session = self.session_proxy().await?;
        let options = HashMap::from([
            ("window-id", Variant::U64(id)),
            ("cursor-mode", Variant::U32(u32::from(cursor))),
        ]);
        let stream: OwnedObjectPath = session
            .call("RecordWindow", &(options,))
            .await
            .map_err(bus_error)?;
        let stream = Proxy::new(&self.connection, self.destination.as_ref(), stream, STREAM)
            .await
            .map_err(bus_error)?;
        let mut nodes = stream
            .receive_signal("PipeWireStreamAdded")
            .await
            .map_err(bus_error)?;
        session
            .call::<_, _, ()>("Start", &())
            .await
            .map_err(bus_error)?;
        let message = nodes.next().await.ok_or_else(|| {
            Error::Platform("niri closed its ScreenCast stream during startup".into())
        })?;
        let (node,) = message.body().deserialize().map_err(bus_error)?;
        Ok(node)
    }

    async fn session_proxy(&self) -> Result<Proxy<'_>, Error> {
        Proxy::new(
            &self.connection,
            self.destination.as_ref(),
            self.path.as_ref(),
            SESSION,
        )
        .await
        .map_err(bus_error)
    }

    async fn stop(&self) -> Result<(), Error> {
        self.session_proxy()
            .await?
            .call("Stop", &())
            .await
            .map_err(bus_error)
    }
}

impl Drop for ScreenCast {
    fn drop(&mut self) {
        if let Err(error) = zbus::block_on(bounded(self.stop())) {
            // The compositor may have already destroyed this session on close.
            log::debug!("stopping niri ScreenCast: {error}");
        }
    }
}

async fn bounded<T>(call: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    future::race(call, async {
        async_io::Timer::after(CALL_TIMEOUT).await;
        Err(Error::Platform(
            "niri ScreenCast D-Bus request timed out".into(),
        ))
    })
    .await
}

fn bus_error(error: impl std::fmt::Display) -> Error {
    platform_error("niri ScreenCast D-Bus request", error)
}
