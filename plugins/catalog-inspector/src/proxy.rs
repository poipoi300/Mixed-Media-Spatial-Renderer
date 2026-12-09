use std::io::Read;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use percent_encoding::percent_decode_str;
use spatial_sdk::protocol::{
    http_prefix_matches, valid_http_prefix, HttpBody, HttpMethod, HttpRequest, HttpResponse,
};
use url::Url;

use crate::error;

const MAX_RESPONSE: usize = 1024 * 1024;

#[derive(Clone)]
pub(crate) struct Upstream {
    prefix: String,
    base: Url,
}

pub(crate) fn parse_upstreams(text: &str, network: &[String]) -> Result<Vec<Upstream>> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (prefix, base) = line
                .split_once('=')
                .context("Expected upstream prefix=base_url")?;
            let prefix = prefix.trim();
            ensure!(
                prefix.starts_with("/proxy/") && valid_http_prefix(prefix),
                "Invalid upstream proxy prefix"
            );
            let base = base.trim();
            let (_, authority_and_path) = base
                .split_once("://")
                .context("Expected an HTTP(S) upstream URL")?;
            let (authority, path) = authority_and_path
                .split_once('/')
                .unwrap_or((authority_and_path, ""));
            ensure!(
                !authority.is_empty()
                    && !authority.contains('@')
                    && !base.chars().any(|ch| ch.is_control() || ch == '\\')
                    && path
                        .trim_end_matches('/')
                        .split('/')
                        .all(|segment| safe_segment(segment).is_ok()),
                "Invalid upstream URL"
            );
            let base = Url::parse(base).context("Invalid upstream URL")?;
            ensure!(
                matches!(base.scheme(), "http" | "https")
                    && base.query().is_none()
                    && base.fragment().is_none(),
                "Expected a plain HTTP(S) upstream base URL"
            );
            let host = base.host_str().context("Upstream URL requires a host")?;
            ensure!(
                network
                    .iter()
                    .any(|allowed| allowed == "*" || allowed.eq_ignore_ascii_case(host)),
                "Upstream host is outside the manifest network permission"
            );
            Ok(Upstream {
                prefix: prefix.to_owned(),
                base,
            })
        })
        .collect()
}

fn safe_segment(segment: &str) -> Result<std::borrow::Cow<'_, str>> {
    let decoded = percent_decode_str(segment).decode_utf8()?;
    ensure!(
        !matches!(decoded.as_ref(), "." | "..")
            && !decoded
                .chars()
                .any(|ch| ch.is_control() || matches!(ch, '/' | '\\' | '%' | ';')),
        "Invalid upstream path segment"
    );
    Ok(decoded)
}

impl Upstream {
    pub(crate) fn matches(&self, path: &str) -> bool {
        http_prefix_matches(&self.prefix, path)
    }

    pub(crate) fn forward(&self, request: HttpRequest) -> HttpResponse {
        let mut url = self.base.clone();
        let suffix = &request.path[self.prefix.len()..];
        if let Some(suffix) = suffix.strip_prefix('/') {
            let segments = match suffix
                .split('/')
                .map(safe_segment)
                .collect::<Result<Vec<_>>>()
            {
                Ok(segments) => segments,
                Err(_) => return error(400, "Invalid upstream path"),
            };
            url.path_segments_mut()
                .expect("HTTP URL")
                .pop_if_empty()
                .extend(segments.iter());
        }
        if !request.query.is_empty() {
            url.query_pairs_mut()
                .extend_pairs(request.query.iter().map(|(k, v)| (k, v)));
        }
        self.exchange(url, request)
            .unwrap_or_else(|_| error(502, "Upstream request failed"))
    }

    fn exchange(&self, url: Url, request: HttpRequest) -> Result<HttpResponse> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(10)))
            .http_status_as_error(false)
            .build()
            .into();
        let response = match request.method {
            HttpMethod::Get => agent.get(url.as_str()).call()?,
            HttpMethod::Post => {
                let post = agent.post(url.as_str());
                match request.body {
                    Some(HttpBody::Json(body)) => post
                        .header("Content-Type", "application/json")
                        .send(serde_json::to_vec(&body)?)?,
                    Some(HttpBody::Text(body)) => post
                        .header("Content-Type", "text/plain; charset=utf-8")
                        .send(body.as_bytes())?,
                    None => post.send_empty()?,
                }
            }
        };
        let status = response.status().as_u16();
        let json = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|mime| {
                mime.eq_ignore_ascii_case("application/json")
                    || mime.to_ascii_lowercase().ends_with("+json")
            });
        let mut bytes = Vec::new();
        response
            .into_body()
            .into_reader()
            .take(MAX_RESPONSE as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= MAX_RESPONSE,
            "Upstream response is too large"
        );
        let body = if json && !bytes.is_empty() {
            HttpBody::Json(serde_json::from_slice(&bytes)?)
        } else {
            HttpBody::Text(String::from_utf8(bytes)?)
        };
        Ok(HttpResponse { status, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_rules_require_valid_targets_and_permission() {
        let enabled = ["example.com".to_owned()];
        let allowed = "/proxy/demo=https://example.com/api";
        assert_eq!(parse_upstreams(allowed, &enabled).unwrap().len(), 1);
        assert!(parse_upstreams(allowed, &[]).is_err());
        for rule in [
            "/proxy/demo=file:///tmp/example",
            "/proxy/demo=https://other.example/api",
            "/proxy/demo=https://user@example.com/api",
            "/proxy/demo=https://example.com/api?query",
            "/proxy/demo=https://example.com/api#fragment",
            "/proxy/demo=https://example.com/a/../b",
            "/proxy/demo=https://example.com/a/%2E%2E/b",
            "/proxy/demo=https://example.com/a/%252e%252e/b",
            "/proxy/demo=https://example.com/a/%2F/b",
            "/proxy/../demo=https://example.com/api",
            "/records=https://example.com/api",
        ] {
            assert!(parse_upstreams(rule, &enabled).is_err(), "{rule}");
        }
    }
}
