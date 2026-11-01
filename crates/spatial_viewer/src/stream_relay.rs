//! A loopback relay between ffmpeg and the web, for streamed videos.
//!
//! Video hosts behind bot protection judge a client by its TLS handshake,
//! and some refuse ffmpeg's (the common Windows builds use GnuTLS) while
//! they serve an ordinary HTTP client. So ffmpeg and ffprobe never read a
//! web stream themselves: they read `http://127.0.0.1:<port>/<token>/<path>`
//! from this relay, which fetches `<origin>/<path>` with the viewer's own
//! client and the headers the server said the host expects (its referrer,
//! cookies, user agent), and passes the answer back, byte ranges included,
//! so seeking works as it does on the host.
//!
//! The path is kept as it is under the token, so a stream playlist's
//! relative segment addresses resolve back through the relay by
//! themselves; absolute ones are rewritten to it. Tokens are random, so no
//! other local program can borrow the user's cookies through the relay.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::header::{CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE};
use spatial_api::MediaInput;

/// Upstream connections that go quiet this long are given up on, so a
/// stalled host cannot hold a decode forever.
const UPSTREAM_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// The most a request from ffmpeg may send before its body, which it never
/// has.
const MAX_REQUEST_HEAD_BYTES: u64 = 64 * 1024;
/// Response headers passed back to ffmpeg as the host sent them.
const PASSED_HEADERS: [reqwest::header::HeaderName; 3] =
    [CONTENT_TYPE, CONTENT_RANGE, CONTENT_LENGTH];

/// One host the relay reads for ffmpeg, and how it asks it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Origin {
    /// `https://host[:port]`.
    base: String,
    http_headers: Vec<(String, String)>,
}

/// The running relay. Cloning shares it.
#[derive(Clone)]
pub struct StreamRelay {
    port: u16,
    origins: Arc<Mutex<HashMap<String, Origin>>>,
    random: RandomState,
}

impl StreamRelay {
    /// Starts the relay on a loopback port of its own.
    pub fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let relay = Self {
            port: listener.local_addr()?.port(),
            origins: Arc::default(),
            random: RandomState::new(),
        };
        let client = Client::builder()
            .timeout(None)
            .connect_timeout(UPSTREAM_READ_TIMEOUT)
            .build()
            .map_err(std::io::Error::other)?;
        let serving = relay.clone();
        std::thread::Builder::new()
            .name("stream-relay".to_owned())
            .spawn(move || {
                for connection in listener.incoming().flatten() {
                    let (relay, client) = (serving.clone(), client.clone());
                    std::thread::spawn(move || {
                        if let Err(error) = relay.serve(connection, &client) {
                            eprintln!("Stream relay: {error}");
                        }
                    });
                }
            })?;
        Ok(relay)
    }

    /// The address ffmpeg reads `input` at through the relay, with no
    /// headers of its own: the relay sends them. A local path stays as it
    /// is.
    pub fn relayed(&self, input: &MediaInput) -> MediaInput {
        let Some((base, rest)) = split_origin(&input.url) else {
            return input.clone();
        };
        let token = self.token_for(Origin {
            base: base.to_owned(),
            http_headers: input.http_headers.clone(),
        });
        MediaInput {
            url: format!("http://127.0.0.1:{}/{token}{rest}", self.port),
            http_headers: Vec::new(),
        }
    }

    /// The token of `origin`, registering it the first time.
    fn token_for(&self, origin: Origin) -> String {
        let mut origins = self
            .origins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((token, _)) = origins.iter().find(|(_, known)| **known == origin) {
            return token.clone();
        }
        let token = (0..2)
            .map(|half| {
                let mut hasher = self.random.build_hasher();
                hasher.write_usize(origins.len());
                hasher.write_u8(half);
                format!("{:016x}", hasher.finish())
            })
            .collect::<String>();
        origins.insert(token.clone(), origin);
        token
    }

    /// Answers one ffmpeg request: fetches the address it names upstream and
    /// passes the answer back.
    fn serve(&self, connection: TcpStream, client: &Client) -> std::io::Result<()> {
        connection.set_read_timeout(Some(UPSTREAM_READ_TIMEOUT))?;
        let mut reader = BufReader::new(connection.try_clone()?.take(MAX_REQUEST_HEAD_BYTES));
        let mut request_line = String::new();
        reader.read_line(&mut request_line)?;
        let mut range = None;
        let mut line = String::new();
        while reader.read_line(&mut line)? > 2 {
            if let Some((name, value)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("range") {
                    range = Some(value.trim().to_owned());
                }
            }
            line.clear();
        }
        let mut connection = connection;
        let target = request_line.split_whitespace().nth(1).unwrap_or("/");
        let Some((origin, rest)) = self.resolve(target) else {
            return respond(&mut connection, 404, "Not Found", &[], b"unknown stream");
        };
        let mut upstream = client.get(format!("{}{rest}", origin.base));
        for (name, value) in &origin.http_headers {
            upstream = upstream.header(name.as_str(), value.as_str());
        }
        if let Some(range) = range {
            upstream = upstream.header(RANGE, range);
        }
        let mut response = match upstream.send() {
            Ok(response) => response,
            Err(error) => {
                return respond(
                    &mut connection,
                    502,
                    "Bad Gateway",
                    &[],
                    error.to_string().as_bytes(),
                )
            }
        };
        let status = response.status();
        let mut headers: Vec<(String, String)> = PASSED_HEADERS
            .iter()
            .filter_map(|name| {
                let value = response.headers().get(name)?.to_str().ok()?;
                Some((name.as_str().to_owned(), value.to_owned()))
            })
            .collect();
        let reason = status.canonical_reason().unwrap_or("");
        // A partial answer is part of a playlist, which cannot be rewritten
        // alone; ffmpeg asks for playlists whole.
        if is_playlist(rest, &headers) && status == reqwest::StatusCode::OK {
            let mut text = String::new();
            response.read_to_string(&mut text)?;
            let rewritten = self.rewrite_playlist(&text, &origin);
            headers.retain(|(name, _)| !name.eq_ignore_ascii_case("content-length"));
            return respond(
                &mut connection,
                status.as_u16(),
                reason,
                &headers,
                rewritten.as_bytes(),
            );
        }
        write_head(&mut connection, status.as_u16(), reason, &headers)?;
        std::io::copy(&mut response, &mut connection)?;
        connection.flush()
    }

    /// The origin and the rest of the address a relay path names.
    fn resolve<'a>(&self, target: &'a str) -> Option<(Origin, &'a str)> {
        let without_slash = target.strip_prefix('/')?;
        let (token, rest) = without_slash
            .find(['/', '?'])
            .map_or((without_slash, ""), |at| without_slash.split_at(at));
        let origins = self
            .origins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Some((origins.get(token)?.clone(), rest))
    }

    /// `playlist` with every absolute address, in a line or a `URI="..."`
    /// attribute, moved onto the relay with `origin`'s headers. Another host
    /// gets them without the cookies, which belong to `origin`'s.
    fn rewrite_playlist(&self, playlist: &str, origin: &Origin) -> String {
        let relay = |address: &str| {
            let same_host = split_origin(address).is_some_and(|(base, _)| base == origin.base);
            let http_headers = origin
                .http_headers
                .iter()
                .filter(|(name, _)| same_host || !name.eq_ignore_ascii_case("cookie"))
                .cloned()
                .collect();
            self.relayed(&MediaInput {
                url: address.to_owned(),
                http_headers,
            })
            .url
        };
        playlist
            .lines()
            .map(|line| {
                if line.starts_with('#') {
                    rewrite_uri_attributes(line, &relay)
                } else if is_absolute(line.trim()) {
                    relay(line.trim())
                } else {
                    line.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn is_absolute(address: &str) -> bool {
    address.starts_with("https://") || address.starts_with("http://")
}

/// `https://host[:port]` and the path and query after it.
fn split_origin(url: &str) -> Option<(&str, &str)> {
    if !is_absolute(url) {
        return None;
    }
    let after_scheme = url.find("://")? + 3;
    let path_start = url[after_scheme..]
        .find(['/', '?'])
        .map_or(url.len(), |at| after_scheme + at);
    Some(url.split_at(path_start))
}

fn is_playlist(rest: &str, headers: &[(String, String)]) -> bool {
    let path = rest.split('?').next().unwrap_or_default();
    path.to_ascii_lowercase().ends_with(".m3u8")
        || headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("content-type")
                && value.to_ascii_lowercase().contains("mpegurl")
        })
}

/// `line` with each absolute `URI="..."` value passed through `relay`.
fn rewrite_uri_attributes(line: &str, relay: &impl Fn(&str) -> String) -> String {
    let mut rewritten = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find("URI=\"") {
        let value_start = start + "URI=\"".len();
        let Some(length) = rest[value_start..].find('"') else {
            break;
        };
        let value = &rest[value_start..value_start + length];
        rewritten.push_str(&rest[..value_start]);
        if is_absolute(value) {
            rewritten.push_str(&relay(value));
        } else {
            rewritten.push_str(value);
        }
        rest = &rest[value_start + length..];
    }
    rewritten.push_str(rest);
    rewritten
}

fn write_head(
    connection: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(String, String)],
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("Accept-Ranges: bytes\r\nConnection: close\r\n\r\n");
    connection.write_all(head.as_bytes())
}

fn respond(
    connection: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut headers = headers.to_vec();
    headers.push(("Content-Length".to_owned(), body.len().to_string()));
    write_head(connection, status, reason, &headers)?;
    connection.write_all(body)?;
    connection.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(url: &str) -> MediaInput {
        MediaInput {
            url: url.to_owned(),
            http_headers: vec![("Referer".to_owned(), "https://site.example/".to_owned())],
        }
    }

    #[test]
    fn a_web_address_keeps_its_path_under_a_token_and_a_file_stays_put() {
        let relay = StreamRelay::start().unwrap();
        let relayed = relay.relayed(&input("https://cdn.example.com/hls/v/index.m3u8?h=1"));
        let prefix = format!("http://127.0.0.1:{}/", relay.port);
        let rest = relayed.url.strip_prefix(&prefix).unwrap();
        let (token, path) = rest.split_at(32);
        assert_eq!(path, "/hls/v/index.m3u8?h=1");
        assert!(relayed.http_headers.is_empty());
        // The same host and headers share a token; the path resolves back.
        let again = relay.relayed(&input("https://cdn.example.com/other.mp4"));
        assert!(again.url.contains(token));
        let segment = format!("/{token}/seg-1.ts?h=1");
        let (origin, rest) = relay.resolve(&segment).unwrap();
        assert_eq!(origin.base, "https://cdn.example.com");
        assert_eq!(rest, "/seg-1.ts?h=1");
        assert!(relay.resolve("/0123/seg.ts").is_none());

        let local = input("E:/videos/clip.mp4");
        assert_eq!(relay.relayed(&local), local);
    }

    #[test]
    fn playlists_move_absolute_addresses_onto_the_relay_and_keep_relative_ones() {
        let relay = StreamRelay::start().unwrap();
        let origin = Origin {
            base: "https://cdn.example.com".to_owned(),
            http_headers: Vec::new(),
        };
        let playlist = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4?h=1\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"https://keys.example.com/k\"\nseg-1.ts\nhttps://other.example.com/seg-2.ts";
        let rewritten = relay.rewrite_playlist(playlist, &origin);
        let lines: Vec<&str> = rewritten.lines().collect();
        assert_eq!(lines[1], "#EXT-X-MAP:URI=\"init.mp4?h=1\"");
        assert!(lines[2].contains("URI=\"http://127.0.0.1:") && lines[2].ends_with("/k\""));
        assert_eq!(lines[3], "seg-1.ts");
        assert!(lines[4].starts_with("http://127.0.0.1:") && lines[4].ends_with("/seg-2.ts"));
    }

    #[test]
    fn cookies_go_only_to_the_host_they_came_from() {
        let relay = StreamRelay::start().unwrap();
        let origin = Origin {
            base: "https://cdn.example.com".to_owned(),
            http_headers: vec![
                ("Referer".to_owned(), "https://site.example/".to_owned()),
                ("Cookie".to_owned(), "session=secret".to_owned()),
            ],
        };
        let playlist = "https://cdn.example.com/seg-1.ts\nhttps://elsewhere.example/seg-2.ts";
        let rewritten = relay.rewrite_playlist(playlist, &origin);
        let headers_of = |line: &str| {
            let rest = line.strip_prefix(&format!("http://127.0.0.1:{}", relay.port));
            relay.resolve(rest.unwrap()).unwrap().0.http_headers
        };
        let lines: Vec<&str> = rewritten.lines().collect();
        assert_eq!(headers_of(lines[0]), origin.http_headers);
        assert_eq!(
            headers_of(lines[1]),
            [("Referer".to_owned(), "https://site.example/".to_owned())]
        );
    }
}
