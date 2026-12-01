//! The media-index v1 protocol types and blocking Unix socket transport.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

#[cfg(unix)]
use serde::de::{self, value::MapAccessDeserializer, DeserializeSeed, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue, Value};

pub trait MediaIndexBackend: Send + Sync {
    fn status(&self) -> Result<Status, BackendError>;
    fn estimate(&self, roots: &[String]) -> Result<Estimate, BackendError>;
    fn index_folders(&self, roots: &[String], steps: usize) -> Result<IndexStep, BackendError>;
    fn vectors(&self, roots: &[String]) -> Result<FileVectors, BackendError>;
    fn embed_text(&self, texts: &[String]) -> Result<TextVectors, BackendError>;
    fn score_texts(&self, roots: &[String], texts: &[String]) -> Result<TextScores, BackendError>;
    fn search(
        &self,
        roots: &[String],
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchHit>, BackendError>;
}

#[derive(Debug, Deserialize)]
pub struct Status {
    pub indexing: IndexingStatus,
}

#[derive(Debug, Deserialize)]
pub struct IndexingStatus {
    pub state: String,
}

#[derive(Debug, Deserialize)]
pub struct Estimate {
    pub total_files: usize,
}

#[derive(Debug, Deserialize)]
pub struct IndexStep {
    pub state: String,
    pub indexed: usize,
    pub remaining: usize,
    #[serde(default)]
    pub errors: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
pub struct VectorResponse<T> {
    pub layout_space_id: String,
    pub dim: usize,
    pub vectors: T,
}

pub type FileVectors = VectorResponse<BTreeMap<String, Vec<f32>>>;
pub type TextVectors = VectorResponse<Vec<Vec<f32>>>;

#[derive(Debug, Deserialize)]
pub struct TextScores {
    pub layout_space_id: String,
    pub dim: usize,
    #[serde(default)]
    pub scoring_mode: String,
    pub scores: BTreeMap<String, Vec<f64>>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SearchHit {
    pub path: String,
    pub score: f64,
    // Forward hit metadata without rounding coordinates or times.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<Box<RawValue>>,
    #[serde(rename = "box", skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_range: Option<Box<RawValue>>,
}

impl SearchHit {
    pub fn normalized_score(&self) -> f64 {
        self.score.clamp(0.0, 1.0)
    }
}

#[derive(Debug)]
pub enum BackendError {
    Protocol(String),
    #[cfg(unix)]
    Remote {
        code: String,
        message: String,
    },
}

impl BackendError {
    pub fn unsupported(&self) -> bool {
        match self {
            #[cfg(unix)]
            Self::Remote { code, .. } => matches!(
                code.as_str(),
                "unknown_command" | "unsupported" | "not_supported"
            ),
            Self::Protocol(_) => false,
        }
    }
}

impl fmt::Display for BackendError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(message) => formatter.write_str(message),
            #[cfg(unix)]
            Self::Remote { code, message } => write!(formatter, "media-index {code}: {message}"),
        }
    }
}

#[cfg(unix)]
struct Envelope<T> {
    protocol_version: u32,
    ok: bool,
    error: Option<RemoteError>,
    payload: Option<T>,
}

#[cfg(unix)]
#[derive(Deserialize)]
struct RemoteError {
    code: String,
    message: String,
}

// The protocol puts envelope and command fields in the same JSON object.
// Intercept the envelope fields while the command deserializes directly from
// the socket response. This avoids buffering vectors in a generic value tree
// and preserves the raw JSON supplied for search hit metadata.
#[cfg(unix)]
struct PayloadFields<A> {
    map: A,
    protocol_version: Option<u32>,
    ok: Option<bool>,
    error: Option<Option<RemoteError>>,
    exhausted: bool,
}

#[cfg(unix)]
impl<'de, A: MapAccess<'de>> MapAccess<'de> for PayloadFields<A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, A::Error> {
        use serde::de::IntoDeserializer;

        while let Some(key) = self.map.next_key::<String>()? {
            match key.as_str() {
                "protocol_version" => read_field(
                    &mut self.map,
                    &mut self.protocol_version,
                    "protocol_version",
                )?,
                "ok" => read_field(&mut self.map, &mut self.ok, "ok")?,
                "error" => read_field(&mut self.map, &mut self.error, "error")?,
                _ => return seed.deserialize(key.into_deserializer()).map(Some),
            }
        }
        self.exhausted = true;
        Ok(None)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, A::Error> {
        self.map.next_value_seed(seed)
    }
}

#[cfg(unix)]
fn read_field<'de, A: MapAccess<'de>, T: Deserialize<'de>>(
    map: &mut A,
    field: &mut Option<T>,
    name: &'static str,
) -> Result<(), A::Error> {
    if field.is_some() {
        return Err(de::Error::duplicate_field(name));
    }
    *field = Some(map.next_value()?);
    Ok(())
}

#[cfg(unix)]
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Envelope<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EnvelopeVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for EnvelopeVisitor<T> {
            type Value = Envelope<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a media-index response object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let mut fields = PayloadFields {
                    map,
                    protocol_version: None,
                    ok: None,
                    error: None,
                    exhausted: false,
                };
                let payload = T::deserialize(MapAccessDeserializer::new(&mut fields));
                let payload = match payload {
                    Ok(payload) => Some(payload),
                    // Error envelopes omit the command's required fields.
                    Err(_) if fields.exhausted && fields.ok == Some(false) => None,
                    Err(error) => return Err(error),
                };
                Ok(Envelope {
                    protocol_version: fields
                        .protocol_version
                        .ok_or_else(|| de::Error::missing_field("protocol_version"))?,
                    ok: fields.ok.ok_or_else(|| de::Error::missing_field("ok"))?,
                    error: fields.error.flatten(),
                    payload,
                })
            }
        }

        deserializer.deserialize_map(EnvelopeVisitor(std::marker::PhantomData))
    }
}

pub struct UnixSocketBackend {
    #[cfg(unix)]
    path: PathBuf,
}

impl UnixSocketBackend {
    pub fn new(path: Option<PathBuf>) -> Result<Self, String> {
        #[cfg(unix)]
        {
            let path = path
                .or_else(|| std::env::var_os("MEDIA_INDEX_SOCKET").map(PathBuf::from))
                .or_else(|| {
                    std::env::var_os("XDG_RUNTIME_DIR")
                        .map(|directory| PathBuf::from(directory).join("media-index.sock"))
                })
                .ok_or("Set MEDIA_INDEX_SOCKET or XDG_RUNTIME_DIR, or pass --socket <PATH>.")?;
            Ok(Self { path })
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Err("The media-index socket backend requires a Unix platform.".to_owned())
        }
    }

    #[cfg(unix)]
    fn call<T: serde::de::DeserializeOwned>(&self, request: Value) -> Result<T, BackendError> {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        const MAX_REQUEST: usize = 16 * 1024 * 1024;
        const MAX_RESPONSE: usize = 256 * 1024 * 1024;

        let command = request["cmd"].as_str().unwrap_or_default();
        let protocol_error =
            |detail| BackendError::Protocol(format!("media-index {command}: {detail}"));
        let invalid_json = |error: serde_json::Error| protocol_error(error.to_string());
        let socket_error =
            |error: std::io::Error| protocol_error(format!("{}: {error}", self.path.display()));

        let mut encoded = serde_json::to_vec(&request).map_err(invalid_json)?;
        if encoded.len() > MAX_REQUEST {
            return Err(protocol_error("request exceeds 16 MiB".to_owned()));
        }
        encoded.push(b'\n');

        let mut socket = UnixStream::connect(&self.path).map_err(socket_error)?;
        socket
            .set_read_timeout(Some(Duration::from_secs(600)))
            .map_err(socket_error)?;
        socket
            .set_write_timeout(Some(Duration::from_secs(30)))
            .map_err(socket_error)?;
        socket.write_all(&encoded).map_err(socket_error)?;

        let mut line = Vec::new();
        BufReader::new(socket)
            .take((MAX_RESPONSE + 2) as u64)
            .read_until(b'\n', &mut line)
            .map_err(socket_error)?;
        let payload = line.strip_suffix(b"\n").unwrap_or(&line);
        let payload = payload.strip_suffix(b"\r").unwrap_or(payload);
        if payload.len() > MAX_RESPONSE {
            return Err(protocol_error("response exceeds 256 MiB".to_owned()));
        }
        if !line.ends_with(b"\n") {
            return Err(protocol_error(
                "response ended before its newline".to_owned(),
            ));
        }

        let envelope: Envelope<T> = serde_json::from_slice(payload).map_err(invalid_json)?;
        if envelope.protocol_version != 1 {
            return Err(protocol_error(format!(
                "unsupported protocol version {}",
                envelope.protocol_version
            )));
        }
        if !envelope.ok {
            let error = envelope
                .error
                .ok_or_else(|| protocol_error("missing error details".to_owned()))?;
            return Err(BackendError::Remote {
                code: error.code,
                message: error.message,
            });
        }
        envelope
            .payload
            .ok_or_else(|| protocol_error("missing response payload".to_owned()))
    }

    #[cfg(not(unix))]
    fn call<T>(&self, _request: Value) -> Result<T, BackendError> {
        Err(BackendError::Protocol(
            "The media-index socket backend requires a Unix platform.".to_owned(),
        ))
    }
}

impl MediaIndexBackend for UnixSocketBackend {
    fn status(&self) -> Result<Status, BackendError> {
        self.call(json!({"cmd": "status"}))
    }

    fn estimate(&self, roots: &[String]) -> Result<Estimate, BackendError> {
        self.call(json!({"cmd": "estimate", "roots": roots, "excludes": []}))
    }

    fn index_folders(&self, roots: &[String], steps: usize) -> Result<IndexStep, BackendError> {
        self.call(json!({
            "cmd": "index_folders", "roots": roots, "excludes": [],
            "steps": steps, "batch_size": 32, "pool": "mean"
        }))
    }

    fn vectors(&self, roots: &[String]) -> Result<FileVectors, BackendError> {
        self.call(json!({"cmd": "vectors", "roots": roots, "pool": "mean"}))
    }

    fn embed_text(&self, texts: &[String]) -> Result<TextVectors, BackendError> {
        self.call(json!({"cmd": "embed_text", "texts": texts, "pool": "mean"}))
    }

    fn score_texts(&self, roots: &[String], texts: &[String]) -> Result<TextScores, BackendError> {
        self.call(json!({"cmd": "score_texts", "roots": roots, "texts": texts, "pool": "mean"}))
    }

    fn search(
        &self,
        roots: &[String],
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchHit>, BackendError> {
        #[derive(Deserialize)]
        struct SearchResults {
            hits: Vec<SearchHit>,
        }

        self.call::<SearchResults>(json!({
            "cmd": "search", "roots": roots, "query": query, "limit": limit, "pool": "mean"
        }))
        .map(|results| results.hits)
    }
}
