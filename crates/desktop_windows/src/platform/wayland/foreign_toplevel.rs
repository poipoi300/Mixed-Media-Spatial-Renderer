use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use wayland_client::backend::ObjectId;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1 as handle, ext_foreign_toplevel_list_v1 as list,
};

use super::{platform_error, RawWindowId};
use crate::{Error, WindowId, WindowInfo};

pub(super) fn list_windows(connection: Connection) -> Result<Vec<WindowInfo>, Error> {
    let (globals, mut queue) = registry_queue_init::<Toplevels>(&connection)
        .map_err(|error| platform_error("discovering Wayland globals", error))?;
    let _list: list::ExtForeignToplevelListV1 = globals
        .bind(&queue.handle(), 1..=1, ())
        .map_err(|_| Error::UnsupportedPlatform)?;
    let mut state = Toplevels::default();
    queue
        .roundtrip(&mut state)
        .map_err(|error| platform_error("listing Wayland toplevels", error))?;
    if state.finished {
        return Err(Error::UnsupportedPlatform);
    }
    let mut windows: Vec<_> = state
        .windows
        .into_values()
        .filter_map(Toplevel::into_info)
        .collect();
    windows.sort_by_key(|window| window.id);
    Ok(windows)
}

#[derive(Default)]
struct Toplevel {
    identifier: String,
    title: String,
    app_id: String,
    done: bool,
}

impl Toplevel {
    fn into_info(self) -> Option<WindowInfo> {
        if !self.done || self.identifier.is_empty() {
            return None;
        }
        let title = if self.title.is_empty() {
            self.app_id
        } else {
            self.title
        };
        if title.is_empty() {
            return None;
        }
        let mut id = DefaultHasher::new();
        self.identifier.hash(&mut id);
        Some(WindowInfo {
            id: WindowId(RawWindowId::ForeignToplevel(id.finish())),
            title,
            executable_name: None,
            process_id: 0,
            width: 0,
            height: 0,
        })
    }
}

#[derive(Default)]
struct Toplevels {
    windows: HashMap<ObjectId, Toplevel>,
    finished: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Toplevels {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<list::ExtForeignToplevelListV1, ()> for Toplevels {
    fn event(
        state: &mut Self,
        _: &list::ExtForeignToplevelListV1,
        event: list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            list::Event::Toplevel { toplevel } => {
                state.windows.insert(toplevel.id(), Toplevel::default());
            }
            list::Event::Finished => state.finished = true,
            _ => {}
        }
    }

    wayland_client::event_created_child!(Self, list::ExtForeignToplevelListV1, [
        list::EVT_TOPLEVEL_OPCODE => (handle::ExtForeignToplevelHandleV1, ())
    ]);
}

impl Dispatch<handle::ExtForeignToplevelHandleV1, ()> for Toplevels {
    fn event(
        state: &mut Self,
        handle: &handle::ExtForeignToplevelHandleV1,
        event: handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = handle.id();
        let Some(window) = state.windows.get_mut(&id) else {
            return;
        };
        match event {
            handle::Event::Identifier { identifier } => window.identifier = identifier,
            handle::Event::Title { title } => window.title = title,
            handle::Event::AppId { app_id } => window.app_id = app_id,
            handle::Event::Done => window.done = true,
            handle::Event::Closed => {
                state.windows.remove(&id);
                handle.destroy();
            }
            _ => {}
        }
    }
}
