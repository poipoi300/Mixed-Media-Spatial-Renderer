//! Optional read-only catalog inspection and explicitly configured HTTP forwarding.

mod proxy;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use anyhow::{anyhow, ensure, Context};
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use serde_json::{json, Value};
use spatial_sdk::api::ControlValue;
use spatial_sdk::protocol::{
    CatalogRecord, CatalogSnapshot, CatalogSnapshotParams, FacetValue, HttpBody, HttpMethod,
    HttpRequest, HttpResponse, PluginConfigureParams, PluginManifest, MAX_CATALOG_SNAPSHOT_ITEMS,
};
use spatial_sdk::{HttpHandler, PluginContext, PluginLifecycle, Result};

use proxy::Upstream;

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 500;

#[derive(Clone, Default)]
pub struct Inspector {
    upstreams: Arc<RwLock<Vec<Upstream>>>,
}

impl PluginLifecycle for Inspector {
    fn plugin_version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn configure(&self, ctx: &PluginContext, params: PluginConfigureParams) -> Result<()> {
        let (upstreams, warning) = match configured_upstreams(ctx, params.settings.get("upstreams"))
        {
            Ok(rules) => (rules, None),
            Err(error) => (
                Vec::new(),
                Some(format!("Invalid upstream configuration: {error}")),
            ),
        };
        *self.upstreams.write().expect("upstream configuration") = upstreams;
        if let Some(warning) = warning {
            let _ = ctx.log("warn", &warning);
        }
        Ok(())
    }
}

fn configured_upstreams(
    ctx: &PluginContext,
    setting: Option<&ControlValue>,
) -> Result<Vec<Upstream>> {
    match setting {
        None => Ok(Vec::new()),
        Some(ControlValue::Text(text)) if text.trim().is_empty() => Ok(Vec::new()),
        Some(ControlValue::Text(text)) => {
            let raw = std::fs::read_to_string(ctx.plugin_dir().join("spatial-plugin.toml"))?;
            let permissions = PluginManifest::parse_toml(&raw)?.permissions;
            proxy::parse_upstreams(text, &permissions.network)
        }
        Some(_) => Err(anyhow!(
            "upstreams must be newline-separated prefix=base_url rules"
        )),
    }
}

impl HttpHandler for Inspector {
    fn handle(&self, ctx: &PluginContext, request: HttpRequest) -> Result<HttpResponse> {
        if request.path == "/proxy" || request.path.starts_with("/proxy/") {
            let upstream = self
                .upstreams
                .read()
                .expect("upstream configuration")
                .iter()
                .find(|rule| rule.matches(&request.path))
                .cloned();
            return Ok(match upstream {
                Some(rule) => rule.forward(request),
                None => error(404, "Unknown upstream route"),
            });
        }
        let endpoint = match (request.method, request.path.as_str()) {
            (HttpMethod::Get, "/records") => Endpoint::Records,
            (HttpMethod::Get, "/catalog/summary") => Endpoint::Summary,
            (HttpMethod::Get | HttpMethod::Post, "/search") => Endpoint::Search,
            (HttpMethod::Get, path) => match path.strip_prefix("/records/") {
                Some(key) if !key.contains('/') => match percent_decode_str(key).decode_utf8() {
                    Ok(key) => Endpoint::Record(key.into_owned()),
                    Err(_) => return Ok(error(400, "Invalid item key")),
                },
                _ => return Ok(error(404, "Unknown inspector route")),
            },
            _ => return Ok(error(404, "Unknown inspector route")),
        };
        let query = match Query::parse(request.query, request.body, request.method) {
            Ok(query) => query,
            Err(failure) => return Ok(error(400, &failure.to_string())),
        };
        match endpoint {
            Endpoint::Records => page(ctx, &query, false),
            Endpoint::Search => page(ctx, &query, true),
            Endpoint::Summary => summary(ctx, query.session_id),
            Endpoint::Record(key) => record(ctx, query.session_id, key),
        }
    }
}

enum Endpoint {
    Records,
    Search,
    Summary,
    Record(String),
}

#[derive(Deserialize)]
struct Query {
    session_id: Option<String>,
    q: Option<String>,
    facet: Option<String>,
    media_type: Option<String>,
    origin: Option<String>,
    score_channel: Option<String>,
    min_score: Option<f32>,
    offset: Option<usize>,
    limit: Option<usize>,
}

impl Query {
    fn parse(
        query: Vec<(String, String)>,
        body: Option<HttpBody>,
        method: HttpMethod,
    ) -> Result<Self> {
        let mut fields = serde_json::Map::new();
        for (key, value) in query {
            let value = match key.as_str() {
                "offset" | "limit" => json!(value
                    .parse::<usize>()
                    .with_context(|| format!("Invalid {key}"))?),
                "min_score" => {
                    let score = value.parse::<f32>().context("Invalid min_score")?;
                    ensure!(score.is_finite(), "Invalid min_score");
                    json!(score)
                }
                _ => Value::String(value),
            };
            fields.insert(key, value);
        }
        if let (HttpMethod::Post, Some(body)) = (method, body) {
            let HttpBody::Json(Value::Object(body)) = body else {
                return Err(anyhow!("Search body must be a JSON object"));
            };
            fields.extend(body);
        }
        Ok(serde_json::from_value(Value::Object(fields))?)
    }
}

fn record(ctx: &PluginContext, session_id: Option<String>, key: String) -> Result<HttpResponse> {
    let Some(page) = ctx.catalog_snapshot(CatalogSnapshotParams {
        session_id,
        item_key: Some(key),
        ..Default::default()
    })?
    else {
        return Ok(error(404, "Unknown catalog session"));
    };
    Ok(match page.items.into_iter().next() {
        Some(item) => (200, serde_json::to_value(item)?).into(),
        None => error(404, "Unknown catalog item"),
    })
}

fn scan_catalog(
    ctx: &PluginContext,
    session_id: Option<String>,
    first_limit: usize,
    mut visit: impl FnMut(CatalogSnapshot) -> Result<Option<usize>>,
) -> Result<Option<String>> {
    let mut params = CatalogSnapshotParams {
        session_id,
        limit: Some(first_limit),
        ..Default::default()
    };
    loop {
        let Some(mut page) = ctx.catalog_snapshot(params)? else {
            return Ok(None);
        };
        let session_id = page.session_id.clone();
        let cursor = page.next_cursor.take();
        let (Some(after), Some(limit)) = (cursor, visit(page)?) else {
            return Ok(Some(session_id));
        };
        params = CatalogSnapshotParams {
            session_id: Some(session_id),
            after: Some(after),
            limit: Some(limit),
            item_key: None,
        };
    }
}

fn page(ctx: &PluginContext, query: &Query, search: bool) -> Result<HttpResponse> {
    let channel = if search {
        query.score_channel.as_deref()
    } else {
        None
    };
    if search && query.min_score.is_some() && channel.is_none() {
        return Ok(error(400, "min_score requires score_channel"));
    }
    let facet = match query.facet.as_deref() {
        Some(raw) => match raw.split_once(':') {
            Some((key, value)) if !key.is_empty() => Some((key, value)),
            _ => return Ok(error(400, "facet must use key:value")),
        },
        None => None,
    };
    let needle = query.q.as_ref().map(|text| text.to_lowercase());
    let unfiltered = query.media_type.is_none()
        && query.origin.is_none()
        && facet.is_none()
        && needle.is_none()
        && channel.is_none();
    let score =
        |item: &CatalogRecord| channel.and_then(|channel| item.scores.get(channel).copied());
    let compare_scores = |a: &CatalogRecord, b: &CatalogRecord| {
        let order = match (score(a), score(b)) {
            (Some(a), Some(b)) => f64::from(b).total_cmp(&f64::from(a)),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        };
        order.then_with(|| a.item_key.cmp(&b.item_key))
    };
    let mut items = Vec::new();
    let mut matches = 0_usize;
    let mut total = 0;
    let offset = query.offset.unwrap_or(0);
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
    let end = if limit == 0 {
        0
    } else {
        offset.saturating_add(limit)
    };
    let needed = |seen| {
        end.saturating_sub(seen)
            .clamp(1, MAX_CATALOG_SNAPSHOT_ITEMS)
    };
    let first_limit = if unfiltered {
        needed(0)
    } else {
        MAX_CATALOG_SNAPSHOT_ITEMS
    };
    let session_id = scan_catalog(ctx, query.session_id.clone(), first_limit, |page| {
        total = page.total;
        if unfiltered && offset >= total {
            return Ok(None);
        }
        for item in page.items {
            let matched = query
                .media_type
                .as_ref()
                .is_none_or(|kind| item.media_type == *kind)
                && query
                    .origin
                    .as_ref()
                    .is_none_or(|id| item.origins.iter().any(|origin| origin.plugin_id == *id))
                && facet.is_none_or(|(key, value)| {
                    item.attributes
                        .get(key)
                        .is_some_and(|facet| facet_matches(facet, |candidate| candidate == value))
                })
                && needle.as_ref().is_none_or(|needle| {
                    let contains = |text: &str| text.to_lowercase().contains(needle);
                    contains(item.item_key.as_str())
                        || contains(&item.path)
                        || item
                            .attributes
                            .values()
                            .any(|facet| facet_matches(facet, contains))
                })
                && (!search
                    || query
                        .min_score
                        .is_none_or(|min| score(&item).is_some_and(|score| score >= min)));
            if matched {
                if limit != 0 && (channel.is_some() || (offset..end).contains(&matches)) {
                    items.push(item);
                }
                matches += 1;
            }
        }
        if channel.is_some() && items.len() > end {
            items.select_nth_unstable_by(end, compare_scores);
            items.truncate(end);
        }
        if unfiltered {
            Ok((matches < end).then(|| needed(matches)))
        } else {
            Ok(Some(MAX_CATALOG_SNAPSHOT_ITEMS))
        }
    })?;
    let Some(session_id) = session_id else {
        return Ok(error(404, "Unknown catalog session"));
    };
    if !unfiltered {
        total = matches;
    }
    if channel.is_some() {
        items.sort_unstable_by(compare_scores);
        items = items.into_iter().skip(offset).collect();
    }
    Ok((200, json!({
        "session_id": session_id, "total": total, "offset": offset, "limit": limit, "items": items,
    })).into())
}

fn facet_matches(facet: &FacetValue, matches: impl Fn(&str) -> bool) -> bool {
    match facet {
        FacetValue::Text(value) => matches(value),
        FacetValue::List(values) => values.iter().any(|value| matches(value)),
        _ => matches(&facet.as_display_string()),
    }
}

fn summary(ctx: &PluginContext, session_id: Option<String>) -> Result<HttpResponse> {
    let mut total = 0;
    let mut media_types = BTreeMap::new();
    let mut origins = BTreeMap::new();
    let mut values: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut score_channels = BTreeSet::new();
    let session_id = scan_catalog(ctx, session_id, MAX_CATALOG_SNAPSHOT_ITEMS, |page| {
        for item in page.items {
            total += 1;
            *media_types.entry(item.media_type).or_insert(0_usize) += 1;
            let item_origins: BTreeSet<_> = item
                .origins
                .into_iter()
                .map(|origin| origin.plugin_id)
                .collect();
            for origin in item_origins {
                *origins.entry(origin).or_insert(0_usize) += 1;
            }
            for (key, value) in item.attributes {
                values
                    .entry(key)
                    .or_default()
                    .insert(serde_json::to_string(&value)?);
            }
            score_channels.extend(item.scores.into_keys());
        }
        Ok(Some(MAX_CATALOG_SNAPSHOT_ITEMS))
    })?;
    let Some(session_id) = session_id else {
        return Ok(error(404, "Unknown catalog session"));
    };
    let cardinalities: BTreeMap<_, _> = values
        .into_iter()
        .map(|(key, values)| (key, values.len()))
        .collect();
    Ok((200, json!({
        "session_id": session_id, "total": total, "media_types": media_types,
        "origins": origins, "facet_cardinalities": cardinalities, "score_channels": score_channels,
    })).into())
}

fn error(status: u16, message: &str) -> HttpResponse {
    (status, json!({"error": message})).into()
}
