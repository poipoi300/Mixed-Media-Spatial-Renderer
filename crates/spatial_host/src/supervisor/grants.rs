//! Owns per-call file read grants and anti-TOCTOU file-stamp checks for
//! `host.read_item` RPCs.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};
use std::thread;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::json;
use spatial_plugin_protocol::content::methods::ENRICH_BATCH;
use spatial_plugin_protocol::{ContentStamp, RpcError, RpcId, RpcMessage, RpcRequest, RpcResponse};

use crate::catalog::approved_path;
use crate::transport::{self, Packet};

use super::actor::{Actor, Command};

const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;

pub type SourceReadRoots = Arc<RwLock<BTreeMap<String, Vec<PathBuf>>>>;

#[derive(Debug, Clone)]
pub struct ReadGrant {
    pub item_id: u64,
    pub repr_index: usize,
    pub path: PathBuf,
    pub mime: String,
    pub stamp: Option<ContentStamp>,
    pub roots: Arc<Vec<PathBuf>>,
    pub source_roots: Option<(SourceReadRoots, String)>,
}

#[derive(Debug, Deserialize)]
struct ReadItemParams {
    item_id: u64,
    repr_index: usize,
    max_bytes: Option<usize>,
}

fn read_grant(grant: &ReadGrant, limit: Option<usize>) -> Result<Vec<u8>> {
    let mut file = {
        let source = grant
            .source_roots
            .as_ref()
            .and_then(|(roots, owner)| Some((roots.read().ok()?, owner)));
        let path = approved_path(&grant.path, &grant.roots)
            .or_else(|| {
                let (roots, owner) = source.as_ref()?;
                approved_path(&grant.path, roots.get(*owner)?)
            })
            .context("access denied")?;
        transport::open_approved(&path)?
    };
    let metadata = file.metadata()?;
    let limit = limit.unwrap_or(MAX_FILE_BYTES).min(MAX_FILE_BYTES);
    if !metadata.is_file() || metadata.len() > limit as u64 {
        bail!("access denied")
    }
    // Stamped from the open handle, so this is the file that is read.
    let opened = spatial_sdk::stamp_of(&file)?;
    if let Some(expected @ ContentStamp::File { .. }) = &grant.stamp {
        if opened != *expected {
            bail!("access denied")
        }
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    (&mut file).take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit || spatial_sdk::stamp_of(&file)? != opened {
        bail!("access denied");
    }
    Ok(bytes)
}

impl Actor {
    pub(super) fn read_item(&mut self, id: &str, request: RpcRequest) {
        let params = serde_json::from_value::<ReadItemParams>(request.params);
        let authorization = params.ok().and_then(|params| {
            let active = self.active(id)?;
            if active.reads >= 2 || request.id.as_u64().is_none() {
                return None;
            }
            let (&call, grant) = active
                .in_flight
                .iter()
                .filter(|(_, call)| {
                    call.method == ENRICH_BATCH
                        && !call.cancelled
                        && !call.abandoned.load(Ordering::Acquire)
                })
                .find_map(|(id, call)| {
                    call.grants
                        .iter()
                        .find(|grant| {
                            grant.item_id == params.item_id && grant.repr_index == params.repr_index
                        })
                        .map(|grant| (id, grant))
                })?;
            active.reads += 1;
            Some((call, grant.clone(), params.max_bytes))
        });
        let Some((call, grant, limit)) = authorization else {
            self.read_response(id, request.id, String::new(), None);
            return;
        };
        let generation = self.registry.plugins[id].worker_gen;
        let tx = self.tx.clone();
        let id = id.to_owned();
        thread::spawn(move || {
            let bytes = read_grant(&grant, limit);
            let _ = tx.send(Command::ReadReady(
                id, generation, call, request.id, grant.mime, bytes,
            ));
        });
    }

    pub(super) fn read_response(
        &mut self,
        id: &str,
        request: RpcId,
        mime: String,
        bytes: Option<Vec<u8>>,
    ) {
        if let (Some(msg_id), Some(bytes)) = (request.as_u64(), bytes) {
            let response = RpcResponse::ok(
                request,
                json!({"mime": mime, "size": bytes.len(), "attachment_id": 0}),
            );
            let _ = self.enqueue_packet(
                id,
                Packet {
                    message: RpcMessage::Response(response),
                    msg_id,
                    attachments: vec![(0, bytes)],
                },
            );
        } else {
            let response = RpcResponse::err(request, RpcError::new(-32001, "access denied"));
            self.reply_host_rpc(id, response);
        }
    }
}

/// Grant reads run on every platform; the rest of the tests drive a Unix
/// worker script.
#[cfg(test)]
mod grant_tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    /// Puts another file with the same size and modification time at `path`.
    fn replace_keeping_size_and_mtime(path: &Path, contents: &[u8]) {
        let replacement = path.with_extension("replacement");
        fs::write(&replacement, contents).unwrap();
        let mtime = fs::metadata(path).unwrap().modified().unwrap();
        fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        fs::rename(&replacement, path).unwrap();
    }

    /// #57: a grant reads the file stamped when it was scanned, and not
    /// another file put in its place with the same size and mtime.
    #[test]
    fn a_grant_reads_the_scanned_file_and_not_one_put_in_its_place() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("photo.png");
        fs::write(&path, b"scanned").unwrap();
        let scanned = crate::core_builtin::file_stamp(&path).unwrap();
        let grant = ReadGrant {
            item_id: 1,
            repr_index: 0,
            path: path.clone(),
            mime: "image/png".into(),
            stamp: Some(scanned.clone()),
            roots: Arc::new(vec![root]),
            source_roots: None,
        };
        // The scan's stamp agrees with the one read_grant takes from the handle.
        assert_eq!(read_grant(&grant, None).unwrap(), b"scanned");

        replace_keeping_size_and_mtime(&path, b"swapped");
        let (
            ContentStamp::File { size, mtime_ns, .. },
            ContentStamp::File {
                size: new_size,
                mtime_ns: new_mtime_ns,
                ..
            },
        ) = (&scanned, crate::core_builtin::file_stamp(&path).unwrap())
        else {
            panic!("local files have file stamps")
        };
        assert_eq!((*size, *mtime_ns), (new_size, new_mtime_ns));
        let error = read_grant(&grant, None).unwrap_err();
        assert_eq!(error.to_string(), "access denied");
    }
}
