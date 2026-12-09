//! Provisional catalog data and the last successful projections.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spatial_api::SourceEntry;
use spatial_plugin_protocol::{
    ContentStamp, FacetValue, ItemKey, LayoutProjectResult, Representation, SourceItem,
};

use crate::catalog::Origin;
use crate::pipeline::SourceKey;

const VERSION: u32 = 1;
const SAVE_INTERVAL: Duration = Duration::from_secs(30);
const MAX_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_ITEMS: usize = 100_000;
pub(crate) const MAX_LAYOUTS: usize = 4;

#[derive(Deserialize, Serialize)]
pub(crate) struct Envelope {
    pub version: u32,
    pub origins: BTreeMap<usize, SourceKey>,
    pub identities: BTreeMap<ItemKey, u64>,
    pub items: Vec<CachedItem>,
    pub layouts: Vec<CachedProjection>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct CachedItem {
    pub key: ItemKey,
    pub sources: Vec<(Origin, SourceItem)>,
    pub primary: Option<(String, ContentStamp)>,
    pub probe: Option<(BTreeMap<String, FacetValue>, Vec<Representation>)>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct CachedProjection {
    pub id: String,
    pub request_key: String,
    pub result: LayoutProjectResult,
}

pub(crate) struct WarmCache {
    path: PathBuf,
    next_save: Instant,
    saved: Option<(u64, u64)>,
}

impl WarmCache {
    pub(crate) fn new(dir: &Path, entries: &[SourceEntry]) -> Self {
        let encoded = serde_json::to_vec(entries).expect("serializable sources");
        let digest = Sha256::digest(encoded);
        Self {
            path: dir.join(format!("catalog-{}.json", hex::encode(&digest[..16]))),
            next_save: Instant::now() + SAVE_INTERVAL,
            saved: None,
        }
    }

    pub(crate) fn load(&self) -> Option<Envelope> {
        let file = fs::File::open(&self.path).ok()?;
        if file.metadata().ok()?.len() > MAX_BYTES {
            return None;
        }
        let entry: Envelope = serde_json::from_reader(BufReader::new(file)).ok()?;
        (entry.version == VERSION).then_some(entry)
    }

    pub(crate) fn due(&self, revision: (u64, u64), now: Instant, force: bool) -> bool {
        self.saved != Some(revision) && (force || now >= self.next_save)
    }

    pub(crate) fn mark_saved(&mut self, revision: (u64, u64)) {
        self.saved = Some(revision);
    }

    pub(crate) fn save(&mut self, revision: (u64, u64), mut envelope: Envelope) {
        self.next_save = Instant::now() + SAVE_INTERVAL;
        envelope.version = VERSION;
        if self.write(&envelope).is_ok() {
            self.mark_saved(revision);
        }
    }

    fn write(&self, envelope: &Envelope) -> anyhow::Result<()> {
        let dir = self.path.parent().expect("cache directory");
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        {
            let mut writer = BufWriter::new(file.as_file_mut());
            serde_json::to_writer(&mut writer, envelope)?;
            writer.flush()?;
        }
        anyhow::ensure!(
            file.as_file().metadata()?.len() <= MAX_BYTES,
            "Catalog cache is too large"
        );
        file.persist(&self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_or_newer_catalogs_are_ignored() {
        let folder = tempfile::tempdir().unwrap();
        let cache = WarmCache::new(folder.path(), &[]);
        fs::write(&cache.path, b"invalid json").unwrap();
        assert!(cache.load().is_none());
        cache
            .write(&Envelope {
                version: VERSION + 1,
                origins: BTreeMap::new(),
                identities: BTreeMap::new(),
                items: Vec::new(),
                layouts: Vec::new(),
            })
            .unwrap();
        assert!(cache.load().is_none());
    }
}
