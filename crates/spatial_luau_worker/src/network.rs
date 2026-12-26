use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use spatial_sdk::CancelToken;
use ureq::http::{self, Method, Uri};
use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};
use url::{Host, Url};

const MAX_HTTP_TIME: Duration = Duration::from_secs(10);
const MAX_BODY: u64 = 4 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

#[derive(Clone)]
pub struct Network {
    allowed: bool,
    hosts: Arc<Vec<String>>,
    busy: Arc<AtomicBool>,
}

pub struct Request {
    pub url: String,
    pub method: Method,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
    pub headers: BTreeMap<String, String>,
}

enum Hop {
    Redirect(String, u16),
    Response(Response),
}

impl Network {
    pub fn new(allowed: bool, hosts: Vec<String>) -> Self {
        Self {
            allowed,
            hosts: Arc::new(hosts),
            busy: Arc::default(),
        }
    }

    pub fn request(
        &self,
        request: Request,
        cancel: CancelToken,
        deadline: Instant,
    ) -> Result<Response> {
        ensure!(self.allowed, "network access is disabled");
        let url = Url::parse(&request.url).context("invalid HTTP URL")?;
        self.validate_url(&url)?;
        let deadline = deadline.min(Instant::now() + MAX_HTTP_TIME);
        remaining(&cancel, deadline)?;
        ensure!(
            request.body.len() as u64 <= MAX_BODY,
            "HTTP request body exceeds size limit"
        );
        ensure!(
            !self.busy.swap(true, Ordering::AcqRel),
            "previous HTTP request is still finishing"
        );

        // Run system DNS and the blocking client off the VM thread. The guard
        // bounds detached work if the platform resolver remains blocked.
        let busy = Busy(Arc::clone(&self.busy));
        let network = self.clone();
        let operation_cancel = cancel.clone();
        let (send, receive) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("luau-http".into())
            .spawn(move || {
                let _busy = busy;
                let result = network.follow(url, request, |url, request| {
                    send_hop(url, request, &operation_cancel, deadline)
                });
                let _ = send.send(result);
            })?;
        loop {
            let wait = remaining(&cancel, deadline)?.min(Duration::from_millis(20));
            match receive.recv_timeout(wait) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(error) => return Err(error).context("HTTP worker disconnected"),
            }
        }
    }

    fn validate_url(&self, url: &Url) -> Result<()> {
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "only HTTP and HTTPS URLs are supported"
        );
        ensure!(
            url.username().is_empty() && url.password().is_none(),
            "HTTP URL credentials are forbidden"
        );
        ensure!(
            url.port_or_known_default().is_some_and(|port| port != 0),
            "invalid HTTP port"
        );
        let host = url.host().context("HTTP URL has no hostname")?;
        let all_hosts = self.hosts.is_empty() || self.hosts.as_slice() == ["*"];
        match host {
            Host::Domain(name) => {
                check_host(&self.hosts, all_hosts, name)?;
                ensure!(
                    !name.trim_end_matches('.').eq_ignore_ascii_case("localhost")
                        && !name.trim_end_matches('.').ends_with(".localhost"),
                    "HTTP target is not globally routable"
                );
            }
            Host::Ipv4(ip) => {
                check_host(&self.hosts, all_hosts, &ip.to_string())?;
                ensure!(is_global(ip.into()), "HTTP target is not globally routable");
            }
            Host::Ipv6(ip) => {
                check_host(&self.hosts, all_hosts, &ip.to_string())?;
                ensure!(is_global(ip.into()), "HTTP target is not globally routable");
            }
        }
        Ok(())
    }

    fn follow(
        &self,
        mut url: Url,
        mut request: Request,
        mut send: impl FnMut(&Url, &Request) -> Result<Hop>,
    ) -> Result<Response> {
        for redirect_count in 0..=MAX_REDIRECTS {
            self.validate_url(&url)?;
            url.set_fragment(None);
            match send(&url, &request)? {
                Hop::Response(response) => return Ok(response),
                Hop::Redirect(location, status) => {
                    ensure!(redirect_count < MAX_REDIRECTS, "too many HTTP redirects");
                    let destination = url.join(&location).context("invalid HTTP redirect")?;
                    if destination.origin() != url.origin() {
                        request.headers.clear();
                    }
                    if (status == 303 && request.method != Method::HEAD)
                        || (matches!(status, 301 | 302) && request.method == Method::POST)
                    {
                        request.method = Method::GET;
                        request.body.clear();
                        request
                            .headers
                            .retain(|name, _| !name.to_ascii_lowercase().starts_with("content-"));
                    }
                    url = destination;
                }
            }
        }
        unreachable!("redirect loop either returns a response or reaches its limit")
    }
}

fn check_host(hosts: &[String], all_hosts: bool, host: &str) -> Result<()> {
    let is_allowed = hosts.iter().any(|entry| {
        entry
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim_end_matches('.')
            .eq_ignore_ascii_case(host.trim_end_matches('.'))
    });
    ensure!(
        all_hosts || is_allowed,
        "HTTP hostname is not in the allowlist"
    );
    Ok(())
}

struct Busy(Arc<AtomicBool>);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn remaining(cancel: &CancelToken, deadline: Instant) -> Result<Duration> {
    cancel.check()?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    ensure!(!remaining.is_zero(), "HTTP request timed out");
    Ok(remaining)
}

fn resolve_target(url: &Url) -> Result<SocketAddr> {
    let host = url.host().context("HTTP URL has no hostname")?;
    let port = url
        .port_or_known_default()
        .context("HTTP URL has no port")?;
    let addresses = match host {
        Host::Domain(host) => (host, port).to_socket_addrs()?.collect::<Vec<_>>(),
        Host::Ipv4(ip) => vec![SocketAddr::new(ip.into(), port)],
        Host::Ipv6(ip) => vec![SocketAddr::new(ip.into(), port)],
    };
    ensure!(
        addresses.iter().all(|addr| is_global(addr.ip())),
        "HTTP target resolved to a non-global address"
    );
    addresses
        .first()
        .copied()
        .context("HTTP target has no resolved address")
}

fn is_global(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            (0x2000..=0x3fff).contains(&a)
                && !matches!((a, b), (0x2001, 0..=0x1ff | 0xdb8) | (0x2002 | 0x3fff, _))
        }
    }
}

#[derive(Debug)]
struct Pinned(SocketAddr);

impl Resolver for Pinned {
    fn resolve(
        &self,
        _: &Uri,
        _: &ureq::config::Config,
        _: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let mut addresses = self.empty();
        addresses.push(self.0);
        Ok(addresses)
    }
}

fn send_hop(url: &Url, request: &Request, cancel: &CancelToken, deadline: Instant) -> Result<Hop> {
    remaining(cancel, deadline)?;
    let address = resolve_target(url)?;
    send_to_address(url, request, address, remaining(cancel, deadline)?)
}

fn send_to_address(
    url: &Url,
    request: &Request,
    address: SocketAddr,
    timeout: Duration,
) -> Result<Hop> {
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(timeout))
        .build();
    let agent = ureq::Agent::with_parts(config, DefaultConnector::default(), Pinned(address));
    let mut builder = http::Request::builder()
        .method(request.method.clone())
        .uri(url.as_str());
    for (name, value) in &request.headers {
        let name = http::header::HeaderName::from_bytes(name.as_bytes())?;
        if matches!(
            name,
            http::header::HOST
                | http::header::CONTENT_LENGTH
                | http::header::TRANSFER_ENCODING
                | http::header::PROXY_AUTHORIZATION
                | http::header::CONNECTION
                | http::header::UPGRADE
        ) {
            bail!("HTTP header {name} is managed by the worker");
        }
        builder = builder.header(name, value);
    }
    let mut response = agent.run(builder.body(request.body.as_slice())?)?;
    let status = response.status().as_u16();
    if matches!(status, 301 | 302 | 303 | 307 | 308) {
        let location = response
            .headers()
            .get(http::header::LOCATION)
            .context("HTTP redirect has no location")?
            .to_str()?
            .to_owned();
        return Ok(Hop::Redirect(location, status));
    }
    let headers = response
        .headers()
        .iter()
        .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())))
        .collect();
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_BODY)
        .read_to_vec()?;
    Ok(Hop::Response(Response {
        status,
        body,
        headers,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(url: &str) -> Request {
        Request {
            url: url.into(),
            method: Method::GET,
            headers: BTreeMap::new(),
            body: Vec::new(),
        }
    }

    #[test]
    fn redirect_checks_run_before_connecting_to_the_redirect_target() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(spatial_test_support::HANG_LIMIT))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, "GET /redirect HTTP/1.1\r\n");
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            reader.get_mut().write_all(
                b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/private\r\nContent-Length: 0\r\n\r\n"
            ).unwrap();
        });

        let url = "http://8.8.8.8/redirect";
        let network = Network::new(true, Vec::new());
        let mut calls = 0;
        let result = network.follow(Url::parse(url).unwrap(), get(url), |url, request| {
            calls += 1;
            assert_eq!(url.host_str(), Some("8.8.8.8"));
            send_to_address(url, request, addr, spatial_test_support::HANG_LIMIT)
        });
        server.join().unwrap();
        assert!(result
            .err()
            .unwrap()
            .to_string()
            .contains("not globally routable"));
        assert_eq!(calls, 1);
    }

    #[test]
    fn checks_dns_results_and_pins_the_validated_address() {
        let localhost = Url::parse("http://localhost:1234").unwrap();
        assert!(resolve_target(&localhost)
            .unwrap_err()
            .to_string()
            .contains("non-global"));
        let url = Url::parse("https://1.1.1.1:8443").unwrap();
        let selected = resolve_target(&url).unwrap();
        assert_eq!(selected, "1.1.1.1:8443".parse().unwrap());
    }
}
