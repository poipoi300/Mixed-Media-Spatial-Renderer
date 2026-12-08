//! Finds the saved arrangement of a view whose axes an older viewer named by
//! number.
//!
//! Older keys held each axis as the index of a dimension in a list the
//! viewer owned. Today a plugin names its axes by facet key, so only a plugin
//! can say which facet an old index meant. The viewer asks the enabled plugins
//! (`POST /plugins/{id}/legacy-axes`), in the background, and copies the old
//! arrangement to the view the answer names only when every axis it needs
//! resolved to one facet. A plugin without the route answers 404 or 501 and
//! is skipped. A view counts as asked only once the host gave a definite
//! answer, so one that failed is asked again when the view next opens.

use std::time::Duration;

use bevy::prelude::Vec3;
use crossbeam_channel::{bounded, Receiver, TryRecvError};
use spatial_api::{
    ControlValue, LegacyAxesRequest, LegacyAxesResponse, LegacyAxisAmbiguity, SourceEntry,
    SpatialApiClient, UrlCatalog, ViewKeyInput, AUTH_TOKEN_HEADER,
};

use crate::arrangement_store::{ArrangementStore, LegacyAxesProbe};
use crate::folders::ManualArrangement;

const AXIS_NAMES: [&str; 3] = ["X", "Y", "Z"];
const AXIS_KEYS: [&str; 3] = ["x", "y", "z"];
/// Long enough for a plugin's first answer after an upgrade, which may have
/// to read every source before it can tell.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// A definite answer is `Ok`: a plugin's reply, or `None` when no enabled
/// plugin offers the route. Anything that may pass is `Err`.
type LookupReply = Result<Option<LegacyAxesResponse>, String>;

/// Asks one plugin. `None` when it does not offer the route.
fn ask(
    http: &reqwest::blocking::Client,
    client: &SpatialApiClient,
    plugin_id: &str,
    body: &[u8],
) -> LookupReply {
    let mut url = reqwest::Url::parse(client.base_url()).map_err(|error| error.to_string())?;
    url.path_segments_mut()
        .map_err(|()| "The host address cannot take a path.".to_owned())?
        .pop_if_empty()
        .extend(["plugins", plugin_id, "legacy-axes"]);
    let mut request = http
        .post(url)
        .timeout(REQUEST_TIMEOUT)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body.to_vec());
    if let Some(token) = client.token() {
        request = request.header(AUTH_TOKEN_HEADER, token);
    }
    let response = request.send().map_err(|error| error.to_string())?;
    let status = response.status();
    if matches!(status.as_u16(), 404 | 501) {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(format!("{status}"));
    }
    let bytes = response.bytes().map_err(|error| error.to_string())?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| error.to_string())
}

/// The first answer an enabled plugin other than a core one gives for the
/// numbered `indices` of a view over `sources`. A host that lists no plugins
/// yet has not answered; enabled plugins still starting are queued by the host.
pub(crate) fn lookup(
    client: &SpatialApiClient,
    indices: &[Option<i64>; 3],
    sources: &[SourceEntry],
) -> LookupReply {
    let http = reqwest::blocking::Client::new();
    let mut failure = None;
    let plugins = client.list_plugins()?.plugins;
    if plugins.is_empty() {
        return Err("The host has not listed its plugins yet.".to_owned());
    }
    let url_alias = plugins
        .iter()
        .find(|plugin| {
            plugin.enabled
                && matches!(
                    plugin.id.as_str(),
                    UrlCatalog::SOURCE_PLUGIN_ID | "url-catalog"
                )
        })
        .map(|plugin| plugin.alias.clone());
    let mut request = legacy_request(indices, sources, url_alias);
    if !request.has_url_sources {
        request.url_alias = None;
    }
    let body = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
    for plugin in plugins {
        if !plugin.enabled || plugin.id.starts_with("core.") {
            continue;
        }
        match ask(&http, client, &plugin.id, &body) {
            Ok(Some(mut answer)) => {
                if request.has_url_sources {
                    let alias = request.url_alias.as_deref().unwrap_or("url-catalog");
                    for key in answer.axes.iter_mut().flatten() {
                        *key = resolve_url_axis(key, alias);
                    }
                }
                return Ok(Some(answer));
            }
            Ok(None) => {}
            Err(error) => failure = Some(error),
        }
    }
    failure.map_or(Ok(None), Err)
}

fn legacy_request(
    indices: &[Option<i64>; 3],
    sources: &[SourceEntry],
    url_alias: Option<String>,
) -> LegacyAxesRequest {
    let axes = AXIS_KEYS
        .iter()
        .zip(indices)
        .filter_map(|(key, index)| {
            index.map(|index| ((*key).to_owned(), ControlValue::Number(index as f64)))
        })
        .collect();
    LegacyAxesRequest {
        axes,
        source_entries: sources.to_vec(),
        has_url_sources: sources.iter().any(|source| {
            matches!(
                source.plugin_id.as_str(),
                UrlCatalog::SOURCE_PLUGIN_ID | "url-catalog"
            )
        }),
        url_alias,
    }
}

pub(crate) fn legacy_url_axis_suffix(key: &str) -> Option<&str> {
    key.strip_prefix("std.url_")
        .or_else(|| key.strip_prefix("url-catalog."))
        .filter(|suffix| matches!(*suffix, "catalog" | "page" | "linked_page"))
}

pub(crate) fn resolve_url_axis(key: &str, alias: &str) -> String {
    legacy_url_axis_suffix(key).map_or_else(|| key.to_owned(), |suffix| format!("{alias}.{suffix}"))
}

/// What the viewer does with an answer.
#[derive(Debug, PartialEq)]
pub(crate) enum AxesSettled {
    /// The older arrangement went to `target`, which is the view on show
    /// when `live`.
    Migrated {
        target: String,
        live: bool,
    },
    /// The plugin could not tell some axes apart; this says which, for the
    /// user, and nothing was copied.
    Ambiguous(String),
    Nothing,
}

/// A view's axis lookup in flight.
pub(crate) struct PendingAxes {
    view: String,
    input: ViewKeyInput,
    probe: LegacyAxesProbe,
    reply: Receiver<LookupReply>,
}

/// The lookups in flight, at most one per view.
#[derive(Default)]
pub(crate) struct LegacyAxesLookup {
    pending: Vec<PendingAxes>,
}

impl LegacyAxesLookup {
    /// Asks in the background, unless `view` is already being asked about.
    pub(crate) fn start(
        &mut self,
        client: SpatialApiClient,
        view: String,
        input: ViewKeyInput,
        probe: LegacyAxesProbe,
        wake: impl FnOnce() + Send + 'static,
    ) {
        if self.pending.iter().any(|pending| pending.view == view) {
            return;
        }
        let (send, reply) = bounded(1);
        let indices = probe.indices;
        let sources = input.sources.clone();
        std::thread::spawn(move || {
            let _ = send.send(lookup(&client, &indices, &sources));
            wake();
        });
        self.pending.push(PendingAxes {
            view,
            input,
            probe,
            reply,
        });
    }

    /// Settles one answer that arrived, against `store`. `camera_unchanged`
    /// is false once the user has moved the live camera away from automatic
    /// placement, even before the idle camera save runs.
    pub(crate) fn settle(
        &mut self,
        store: &mut ArrangementStore,
        arrangement: &mut ManualArrangement,
        camera_unchanged: bool,
        origin: Vec3,
    ) -> Option<AxesSettled> {
        let (at, answer) =
            self.pending.iter().enumerate().find_map(|(at, pending)| {
                match pending.reply.try_recv() {
                    Ok(answer) => Some((at, answer)),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => {
                        Some((at, Err("The lookup ended unexpectedly.".to_owned())))
                    }
                }
            })?;
        let pending = self.pending.remove(at);
        match &answer {
            Ok(_) => store.mark_axes_asked(&pending.view),
            Err(error) => eprintln!("Failed to look up older axes: {error}"),
        }
        let unchanged = camera_unchanged && store.unchanged_since_kept(arrangement);
        let settled = settle_answer(store, &pending, answer, unchanged);
        if let AxesSettled::Migrated { live: true, .. } = &settled {
            store.reload_current(arrangement, origin);
        }
        Some(settled)
    }
}

/// The notice naming what an ambiguous answer could not choose between.
fn ambiguity_notice(ambiguous: &[LegacyAxisAmbiguity]) -> String {
    let parts: Vec<String> = ambiguous
        .iter()
        .map(|axis| {
            let name = AXIS_NAMES.get(axis.index).copied().unwrap_or("An");
            let mut part = format!("the {name} axis is one of {}", axis.candidates.join(", "));
            if !axis.reason.is_empty() {
                part.push_str(&format!(" ({})", axis.reason));
            }
            part
        })
        .collect();
    format!(
        "An older arrangement was not carried over: {}. Pick the axes by hand to start a new one.",
        parts.join("; ")
    )
}

fn settle_answer(
    store: &mut ArrangementStore,
    pending: &PendingAxes,
    answer: LookupReply,
    view_unchanged: bool,
) -> AxesSettled {
    let Ok(Some(answer)) = answer else {
        return AxesSettled::Nothing;
    };
    if !answer.ambiguous.is_empty() {
        return AxesSettled::Ambiguous(ambiguity_notice(&answer.ambiguous));
    }
    let mut axes: [Option<String>; 3] = [None, None, None];
    for (axis, index) in pending.probe.indices.iter().enumerate() {
        if index.is_none() {
            continue;
        }
        match answer.axes.get(axis) {
            Some(Some(key)) if !key.is_empty() => axes[axis] = Some(key.clone()),
            _ => return AxesSettled::Nothing,
        }
    }
    match store.migrate_legacy_axes(&pending.input, &pending.probe, &axes, view_unchanged) {
        Some(target) => {
            let live = view_unchanged && store.current_view() == Some(target.as_str());
            AxesSettled::Migrated { target, live }
        }
        None => AxesSettled::Nothing,
    }
}

#[cfg(test)]
mod tests;
