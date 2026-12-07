//! Finds the saved arrangement of a view whose axes an older viewer named by
//! number.
//!
//! Older keys held each axis as the index of a dimension in a list the
//! viewer owned. Today a plugin names its axes by facet key, so only a plugin
//! can say which facet an old index meant. The viewer asks the enabled plugins
//! (`POST /plugins/{id}/legacy-axes`), in the background, and copies the old
//! arrangement to the view the answer names only when every axis it needs
//! resolved to one facet. A plugin without the route answers 404 or 501 and
//! is skipped.

use std::collections::BTreeMap;
use std::time::Duration;

use crossbeam_channel::{bounded, Receiver, TryRecvError};
use serde::{Deserialize, Serialize};
use spatial_api::{SourceEntry, SpatialApiClient, ViewKeyInput, AUTH_TOKEN_HEADER};

use crate::arrangement_store::{ArrangementStore, LegacyAxesProbe};
use crate::folders::ManualArrangement;

const AXIS_NAMES: [&str; 3] = ["X", "Y", "Z"];
const AXIS_KEYS: [&str; 3] = ["x", "y", "z"];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// What a plugin answers: the facet each axis meant, and the axes it could
/// not tell apart.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub(crate) struct LegacyAxesAnswer {
    #[serde(default)]
    pub axes: Vec<Option<String>>,
    #[serde(default)]
    pub ambiguous: Vec<AmbiguousAxis>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub(crate) struct AmbiguousAxis {
    #[serde(default)]
    pub index: usize,
    #[serde(default)]
    pub candidates: Vec<String>,
    #[serde(default)]
    pub reason: String,
}

#[derive(Serialize)]
struct LegacyAxesBody<'a> {
    axes: BTreeMap<&'static str, i64>,
    source_entries: &'a [SourceEntry],
}

/// Asks one plugin. `None` when it does not offer the route.
fn ask(
    http: &reqwest::blocking::Client,
    client: &SpatialApiClient,
    plugin_id: &str,
    body: &[u8],
) -> Result<Option<LegacyAxesAnswer>, String> {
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
/// numbered `indices` of a view over `sources`.
pub(crate) fn lookup(
    client: &SpatialApiClient,
    indices: &[Option<i64>; 3],
    sources: &[SourceEntry],
) -> Result<Option<LegacyAxesAnswer>, String> {
    let axes = AXIS_KEYS
        .iter()
        .zip(indices)
        .filter_map(|(key, index)| index.map(|index| (*key, index)))
        .collect();
    let body = serde_json::to_vec(&LegacyAxesBody {
        axes,
        source_entries: sources,
    })
    .map_err(|error| error.to_string())?;
    let http = reqwest::blocking::Client::new();
    let mut failure = None;
    for plugin in client.list_plugins()?.plugins {
        if !plugin.enabled || plugin.id.starts_with("core.") {
            continue;
        }
        match ask(&http, client, &plugin.id, &body) {
            Ok(Some(answer)) => return Ok(Some(answer)),
            Ok(None) => {}
            Err(error) => failure = Some(error),
        }
    }
    failure.map_or(Ok(None), Err)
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
    reply: Receiver<Result<Option<LegacyAxesAnswer>, String>>,
}

/// The one lookup of the view on show.
#[derive(Default)]
pub(crate) struct LegacyAxesLookup {
    pending: Option<PendingAxes>,
}

impl LegacyAxesLookup {
    /// Asks in the background. A lookup for another view is dropped.
    pub(crate) fn start(
        &mut self,
        client: SpatialApiClient,
        view: String,
        input: ViewKeyInput,
        probe: LegacyAxesProbe,
        wake: impl FnOnce() + Send + 'static,
    ) {
        let (send, reply) = bounded(1);
        let indices = probe.indices;
        let sources = input.sources.clone();
        std::thread::spawn(move || {
            let _ = send.send(lookup(&client, &indices, &sources));
            wake();
        });
        self.pending = Some(PendingAxes {
            view,
            input,
            probe,
            reply,
        });
    }

    /// Settles an answer that arrived, against `store`.
    pub(crate) fn settle(
        &mut self,
        store: &mut ArrangementStore,
        arrangement: &mut ManualArrangement,
    ) -> Option<AxesSettled> {
        let pending = self.pending.as_ref()?;
        let answer = match pending.reply.try_recv() {
            Ok(answer) => answer,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Ok(None),
        };
        let pending = self.pending.take()?;
        let unchanged = store.unchanged_since_kept(arrangement);
        let settled = settle_answer(store, &pending, answer, unchanged);
        if let AxesSettled::Migrated { live: true, .. } = &settled {
            store.reload_current(arrangement);
        }
        Some(settled)
    }
}

/// The notice naming what an ambiguous answer could not choose between.
fn ambiguity_notice(ambiguous: &[AmbiguousAxis]) -> String {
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
    answer: Result<Option<LegacyAxesAnswer>, String>,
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
    match store.migrate_legacy_axes(
        &pending.input,
        &pending.view,
        &pending.probe,
        &axes,
        view_unchanged,
    ) {
        Some(target) => {
            let live = view_unchanged && store.current_view() == Some(target.as_str());
            AxesSettled::Migrated { target, live }
        }
        None => AxesSettled::Nothing,
    }
}

#[cfg(test)]
mod tests;
