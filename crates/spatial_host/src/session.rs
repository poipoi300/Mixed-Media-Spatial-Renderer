//! Session stream state, coordinate epochs, and baseline/delta publication.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Cursor, Read};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use spatial_api::{ProjectionRequest, ViewportRequest, CAPABILITY_PANEL_V2};
use spatial_plugin_protocol::{ItemKey, PluginActivityNotice, RepresentationAccess};

use crate::catalog::Identities;
use crate::composer::Rejection;
use crate::pipeline::{Pipeline, Scene};
use crate::supervisor::{Event, Supervisor};

pub const PROJECTION_DEADLINE: Duration = Duration::from_secs(25);
const TICK: Duration = Duration::from_millis(250);
const IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const HEARTBEAT: Duration = Duration::from_secs(5);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_DELTA_BYTES: usize = 512 * 1024;
const MAX_SESSIONS: usize = 64;

#[derive(Clone)]
pub struct Sessions {
    manager: Arc<Manager>,
}

struct Manager {
    supervisor: Supervisor,
    cache: PathBuf,
    identities: Identities,
    sessions: Mutex<BTreeMap<String, SessionHandle>>,
}

#[derive(Clone)]
struct SessionHandle {
    tx: Sender<Command>,
}

enum Command {
    Attach(ProjectionRequest, SyncSender<Vec<u8>>, Sender<Result<()>>),
    Submit(ProjectionRequest, Sender<Result<Option<Value>>>),
    Viewport(ViewportRequest, Sender<Result<()>>),
    Media(Option<String>, String, Sender<Option<MediaTarget>>),
    Item(String, Sender<Option<ItemTarget>>),
    Action(Value),
    Stop,
}

impl Drop for Manager {
    fn drop(&mut self) {
        if let Ok(sessions) = self.sessions.get_mut() {
            for session in sessions.values() {
                let _ = session.tx.send(Command::Stop);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum MediaTarget {
    File(String),
    Stream {
        plugin_id: String,
        local_key: ItemKey,
        handle: String,
    },
}

#[derive(Debug)]
pub struct ItemTarget {
    pub origins: BTreeMap<String, ItemKey>,
    pub caps: Vec<u16>,
    pub cap_table: Vec<String>,
}

#[derive(Debug)]
pub struct SessionExpired(pub String);

impl std::fmt::Display for SessionExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("session_expired")
    }
}
impl std::error::Error for SessionExpired {}

pub fn require_panel(request: &ProjectionRequest) -> Result<()> {
    if !request.has_capability(CAPABILITY_PANEL_V2) {
        bail!("The client must support panel_layout_v2");
    }
    Ok(())
}

impl Sessions {
    pub fn new(supervisor: Supervisor, cache: PathBuf) -> Self {
        Self {
            manager: Arc::new(Manager {
                supervisor,
                cache,
                identities: Identities::default(),
                sessions: Mutex::new(BTreeMap::new()),
            }),
        }
    }

    fn handle(&self, id: &str) -> Result<SessionHandle> {
        self.manager
            .sessions
            .lock()
            .map_err(|_| anyhow!("Session registry unavailable"))?
            .get(id)
            .cloned()
            .ok_or_else(|| SessionExpired(id.into()).into())
    }

    pub fn stream(&self, request: ProjectionRequest) -> Result<Stream> {
        require_panel(&request)?;
        let (tx, rx) = mpsc::sync_channel(8);
        if let Some(id) = &request.session_id {
            let expiration = || SessionExpired(id.clone());
            let handle = self.handle(id)?;
            let (reply, response) = mpsc::channel();
            handle
                .tx
                .send(Command::Attach(request.clone(), tx, reply))
                .map_err(|_| expiration())?;
            response
                .recv_timeout(COMMAND_TIMEOUT)
                .map_err(|_| expiration())??;
        } else {
            self.start(request, Startup::Stream(tx))?;
        }
        Ok(Stream {
            rx,
            cursor: Cursor::new(Vec::new()),
        })
    }

    fn start(&self, request: ProjectionRequest, startup: Startup) -> Result<()> {
        let id = crate::token()?;
        let mut sessions = self
            .manager
            .sessions
            .lock()
            .map_err(|_| anyhow!("Session registry unavailable"))?;
        if sessions.len() >= MAX_SESSIONS {
            bail!("All catalog sessions are in use");
        }
        let handle = self.start_handle(id.clone(), request, startup)?;
        sessions.insert(id, handle);
        Ok(())
    }

    fn start_handle(
        &self,
        id: String,
        request: ProjectionRequest,
        startup: Startup,
    ) -> Result<SessionHandle> {
        let (tx, rx) = mpsc::channel();
        let worker = WorkerStart {
            id: id.clone(),
            request,
            startup,
            supervisor: self.manager.supervisor.clone(),
            cache: self.manager.cache.clone(),
            identities: self.manager.identities.clone(),
        };
        let manager = Arc::downgrade(&self.manager);
        let cleanup = id.clone();
        thread::Builder::new()
            .name(format!("spatial-session-{}", &id[..8]))
            .spawn(move || {
                let _ = worker.run(&rx);
                if let Some(manager) = manager.upgrade() {
                    if let Ok(mut sessions) = manager.sessions.lock() {
                        sessions.remove(&cleanup);
                    }
                }
            })?;
        Ok(SessionHandle { tx })
    }

    pub fn projection(&self, request: ProjectionRequest) -> Result<Value> {
        require_panel(&request)?;
        if let Some(id) = &request.session_id {
            let expiration = || SessionExpired(id.clone());
            let handle = self.handle(id)?;
            let (reply, rx) = mpsc::channel();
            handle
                .tx
                .send(Command::Submit(request.clone(), reply))
                .map_err(|_| expiration())?;
            return Ok(rx
                .recv_timeout(COMMAND_TIMEOUT)
                .map_err(|_| expiration())??
                .unwrap_or_else(|| json!({})));
        }
        let deadline = Instant::now() + PROJECTION_DEADLINE;
        let (tx, rx) = mpsc::channel();
        let handle =
            self.start_handle(crate::token()?, request, Startup::Finite { tx, deadline })?;
        let mut last = None;
        while let Ok((scene, complete)) =
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            last = Some(scene);
            if complete {
                break;
            }
        }
        let _ = handle.tx.send(Command::Stop);
        last.context("Projection could not produce a baseline")
    }

    pub fn viewport(&self, viewport: ViewportRequest) -> Result<()> {
        let expiration = || SessionExpired(viewport.session_id.clone());
        let handle = self.handle(&viewport.session_id)?;
        let (reply, rx) = mpsc::channel();
        handle
            .tx
            .send(Command::Viewport(viewport.clone(), reply))
            .map_err(|_| expiration())?;
        rx.recv_timeout(COMMAND_TIMEOUT).map_err(|_| expiration())?
    }

    fn all(&self) -> Vec<SessionHandle> {
        self.manager
            .sessions
            .lock()
            .map(|sessions| sessions.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn media(&self, key: Option<String>, path: String) -> Option<MediaTarget> {
        let results: Vec<_> = self
            .all()
            .into_iter()
            .filter_map(|session| {
                let (reply, rx) = mpsc::channel();
                session
                    .tx
                    .send(Command::Media(key.clone(), path.clone(), reply))
                    .ok()?;
                Some(rx)
            })
            .collect();
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        results.into_iter().find_map(|rx| {
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .ok()
                .flatten()
        })
    }

    pub fn item(&self, key: &str) -> Option<ItemTarget> {
        let results: Vec<_> = self
            .all()
            .into_iter()
            .filter_map(|session| {
                let (reply, rx) = mpsc::channel();
                session.tx.send(Command::Item(key.into(), reply)).ok()?;
                Some(rx)
            })
            .collect();
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        results.into_iter().find_map(|rx| {
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .ok()
                .flatten()
        })
    }

    pub fn action(&self, event: Value) {
        for session in self.all() {
            let _ = session.tx.send(Command::Action(event.clone()));
        }
    }
}

enum Startup {
    Stream(SyncSender<Vec<u8>>),
    Finite {
        tx: Sender<(Value, bool)>,
        deadline: Instant,
    },
}

struct WorkerStart {
    id: String,
    request: ProjectionRequest,
    startup: Startup,
    supervisor: Supervisor,
    cache: PathBuf,
    identities: Identities,
}

struct Worker {
    pipeline: Pipeline,
    stream: StreamState,
    target: Option<SyncSender<Vec<u8>>>,
    last_contact: Instant,
    last_heartbeat: Instant,
    activities: BTreeMap<String, PluginActivityNotice>,
    activity_seq: u64,
    activity_dirty: bool,
    publication: Publication,
    covers: VecDeque<(u64, Vec<String>)>,
    acknowledged: BTreeMap<String, u64>,
}

struct Publication {
    last: Instant,
    next_milestone: usize,
    rejection: Option<Rejection>,
}

impl Publication {
    fn new(now: Instant) -> Self {
        Self {
            last: now,
            next_milestone: 1,
            rejection: None,
        }
    }

    fn due(&self, now: Instant, count: usize, ingest_active: bool) -> bool {
        !ingest_active
            || count >= self.next_milestone
            || now.duration_since(self.last) >= Duration::from_secs(1)
    }

    fn record(&mut self, now: Instant, count: usize) {
        self.last = now;
        while count >= self.next_milestone {
            self.next_milestone = match self.next_milestone {
                1 => 64,
                64 => 256,
                milestone => milestone.saturating_mul(2),
            };
            if self.next_milestone == usize::MAX {
                break;
            }
        }
    }
}

impl WorkerStart {
    fn run(self, rx: &Receiver<Command>) -> Result<()> {
        let Self {
            id,
            request,
            startup,
            supervisor,
            cache,
            identities,
        } = self;
        let session = supervisor.id();
        let events = supervisor.subscribe(session)?;
        let now = Instant::now();
        let mut worker = Worker {
            pipeline: Pipeline::new(supervisor, session, cache, request, identities),
            stream: StreamState::new(id),
            target: None,
            last_contact: now,
            last_heartbeat: now,
            activities: BTreeMap::new(),
            activity_seq: 0,
            activity_dirty: false,
            publication: Publication::new(now),
            covers: VecDeque::new(),
            acknowledged: BTreeMap::new(),
        };
        let finite = match startup {
            Startup::Stream(target) => {
                worker.target = Some(target);
                worker.publish(true)?;
                None
            }
            Startup::Finite { tx, deadline } => {
                let _ = tx.send((worker.pipeline.scene()?.projection_wire(), false));
                Some((tx, deadline))
            }
        };
        let mut next_tick = now;
        loop {
            let now = Instant::now();
            if now >= next_tick {
                for event in events.try_iter().take(256) {
                    worker.event(event);
                }
                worker.pipeline.tick(now);
                if let Some((tx, deadline)) = &finite {
                    let complete = worker.pipeline.ready() || now + TICK >= *deadline;
                    if tx
                        .send((worker.pipeline.scene()?.projection_wire(), complete))
                        .is_err()
                        || complete
                    {
                        return Ok(());
                    }
                } else if worker.target.is_some() {
                    worker.publish(false)?;
                    if now.duration_since(worker.last_heartbeat) >= HEARTBEAT {
                        worker.send(json!({"kind": "heartbeat"}));
                    }
                    if worker.target.is_some() {
                        worker.last_contact = now;
                    }
                } else if now.duration_since(worker.last_contact) >= IDLE_TIMEOUT {
                    return Ok(());
                }
                next_tick = now + TICK;
            }
            match rx.recv_timeout(next_tick.saturating_duration_since(Instant::now())) {
                Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                Ok(command) => worker.command(command),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

impl Worker {
    fn command(&mut self, command: Command) {
        self.last_contact = Instant::now();
        match command {
            Command::Stop => unreachable!(),
            Command::Attach(request, target, reply) => {
                self.stream.resync(request.stream_epoch);
                self.target = Some(target);
                self.activity_seq = 0;
                self.covers.clear();
                self.acknowledged.clear();
                self.activity_dirty = !self.activities.is_empty();
                let result = self.publish(true);
                let _ = reply.send(result);
            }
            Command::Submit(request, reply) => {
                let result = if request.stream_epoch != self.stream.epoch {
                    Err(SessionExpired(self.stream.id.clone()).into())
                } else {
                    self.pipeline.update_request(request).and_then(|rejection| {
                        rejection
                            .map(|rejection| self.rejection_wire(&rejection))
                            .transpose()
                    })
                };
                let _ = reply.send(result);
            }
            Command::Viewport(viewport, reply) => {
                let result = if viewport.stream_epoch != self.stream.epoch {
                    Err(SessionExpired(self.stream.id.clone()).into())
                } else {
                    if viewport.coord_revision == self.stream.coord_revision {
                        self.acknowledge(viewport.yield_ack_seq);
                    }
                    Ok(())
                };
                let _ = reply.send(result);
            }
            Command::Media(key, path, reply) => {
                let _ = reply.send(self.media(key, &path));
            }
            Command::Item(key, reply) => {
                let _ = reply.send(self.item(&key));
            }
            Command::Action(event) => self.send(event),
        }
    }

    fn rejection_wire(&self, rejection: &Rejection) -> Result<Value> {
        let scene = self.pipeline.scene()?;
        let mut wire = scene.panel.wire();
        wire["clear_drafts"] = json!(rejection.clear_drafts);
        Ok(json!({"panel": wire}))
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Activity { plugin_id, notice } => {
                if notice == PluginActivityNotice::default() {
                    self.activities.remove(&plugin_id);
                } else {
                    self.activities.insert(plugin_id, notice);
                }
                self.activity_dirty = true;
            }
            Event::Source {
                plugin_id,
                generation,
                batch,
                reservation,
            } => {
                self.pipeline.source_batch(&plugin_id, generation, batch);
                drop(reservation);
            }
            Event::Restarted {
                plugin_id,
                generation,
            } => self.pipeline.restart(&plugin_id, generation),
        }
    }

    fn send(&mut self, value: Value) {
        if let Some(target) = &self.target {
            if target.try_send(line(&value)).is_err() {
                self.target = None;
            } else {
                self.last_heartbeat = Instant::now();
            }
        }
    }

    fn publish(&mut self, force_baseline: bool) -> Result<()> {
        let now = Instant::now();
        let count = self.pipeline.catalog.items().count();
        let previous = self.stream.previous.as_ref();
        let handoff_pending = previous.is_some_and(|scene| {
            self.pipeline
                .layout_handoff_pending(&scene.view_key.layout_id)
        });
        let submit_finished = previous
            .is_some_and(|scene| scene.submit_seq != self.pipeline.applied_submit)
            || self.publication.rejection != self.pipeline.rejection;
        if !handoff_pending
            && (force_baseline
                || submit_finished
                || self
                    .publication
                    .due(now, count, self.pipeline.ingest_active()))
        {
            let scene = self.pipeline.scene()?;
            self.publication.record(now, count);
            self.publication.rejection = self.pipeline.rejection.clone();
            if let Some(value) = self.stream.publish(scene) {
                self.send(value);
            }
        } else if force_baseline {
            if let Some(scene) = previous.cloned() {
                if let Some(value) = self.stream.publish(scene) {
                    self.send(value);
                }
            }
        }
        if self.activity_dirty {
            self.activity_dirty = false;
            self.publish_activity();
        }
        Ok(())
    }

    fn publish_activity(&mut self) {
        self.activity_seq += 1;
        let seq = self.activity_seq;
        let plus: Vec<_> = self
            .activities
            .iter()
            .filter(|(_, notice)| notice.busy_local_gpu && notice.local_gpu_shared)
            .collect();
        let active_jobs = self
            .activities
            .values()
            .fold(0u32, |sum, notice| sum.saturating_add(notice.active_jobs));
        let evict_to_mib = plus
            .iter()
            .filter_map(|(_, notice)| notice.evict_to_mib)
            .min();
        let message = self
            .activities
            .values()
            .find_map(|notice| notice.message.as_deref());
        self.covers
            .push_back((seq, plus.iter().map(|(id, _)| (*id).clone()).collect()));
        if self.covers.len() > 128 {
            self.covers.pop_front();
        }
        self.send(json!({
            "kind": "activity", "session_id": self.stream.id, "stream_epoch": self.stream.epoch,
            "seq": seq, "busy_local_gpu": self.activities.values().any(|notice| notice.busy_local_gpu),
            "local_gpu_shared": !plus.is_empty(), "evict_to_mib": evict_to_mib,
            "active_jobs": active_jobs, "message": message,
        }));
    }

    fn acknowledge(&mut self, seq: u64) {
        if seq == 0 || seq > self.activity_seq {
            return;
        }
        let mut newest = BTreeMap::new();
        while self
            .covers
            .front()
            .is_some_and(|(covered, _)| *covered <= seq)
        {
            if let Some((covered, ids)) = self.covers.pop_front() {
                for id in ids {
                    newest.insert(id, covered);
                }
            }
        }
        for (id, covered) in newest {
            if self
                .acknowledged
                .get(&id)
                .is_none_or(|previous| *previous < covered)
                && self
                    .pipeline
                    .supervisor
                    .notify(&id, "host.yield_ack", &json!({"seq": covered}))
                    .is_ok()
            {
                self.acknowledged.insert(id, covered);
            }
        }
    }

    fn media(&self, key: Option<String>, path: &str) -> Option<MediaTarget> {
        let catalog = &self.pipeline.catalog;
        let item = match key {
            Some(key) => catalog.by_key(&ItemKey::parse(key).ok()?)?,
            None => catalog.items().find(|item| item.representations().iter().any(|(_, _, repr)| {
                matches!(&repr.access, RepresentationAccess::FilePath { path: candidate } if candidate == path)
            }) || item.key.as_str() == path)?,
        };
        if let Some(path) = item.primary_path() {
            return Some(MediaTarget::File(path.to_owned()));
        }
        if let Some((origin, local_key, handle)) = item.stream() {
            return Some(MediaTarget::Stream {
                plugin_id: origin.plugin_id.clone(),
                local_key: local_key.clone(),
                handle: handle.into(),
            });
        }
        None
    }

    fn item(&self, key: &str) -> Option<ItemTarget> {
        let key = ItemKey::parse(key).ok()?;
        let catalog = &self.pipeline.catalog;
        let item = catalog.by_key(&key)?;
        let origins = item
            .origins()
            .map(|(origin, key)| (origin.plugin_id.clone(), key.clone()))
            .collect();
        let caps = item
            .capabilities()
            .iter()
            .filter_map(|cap| {
                catalog
                    .caps()
                    .iter()
                    .position(|known| known == *cap)
                    .and_then(|index| u16::try_from(index).ok())
            })
            .collect();
        Some(ItemTarget {
            origins,
            caps,
            cap_table: catalog.caps().to_vec(),
        })
    }
}

impl Scene {
    fn projection_wire(&self) -> Value {
        json!({"panel": self.panel.wire(), "projection": self.page, "view_key": self.view_key})
    }
}

pub struct StreamState {
    pub id: String,
    pub epoch: u64,
    pub coord_revision: u64,
    started: bool,
    previous: Option<Scene>,
    baseline: bool,
}

impl StreamState {
    pub fn new(id: String) -> Self {
        Self {
            id,
            epoch: 1,
            coord_revision: 1,
            previous: None,
            baseline: true,
            started: false,
        }
    }

    pub fn resync(&mut self, requested: u64) {
        self.epoch = self.epoch.saturating_add(1).max(requested);
        self.baseline = true;
    }

    pub fn publish(&mut self, scene: Scene) -> Option<Value> {
        let coordinate_change = self.previous.as_ref().is_some_and(|previous| {
            previous.frame != scene.frame
                || previous.page.axis_labels != scene.page.axis_labels
                || previous.page.axis_pole_labels != scene.page.axis_pole_labels
        });
        if self.started && coordinate_change {
            self.coord_revision += 1;
        }
        let full = self.baseline
            || coordinate_change
            || self.previous.as_ref().is_none_or(|previous| {
                previous.page.cap_table != scene.page.cap_table
                    || previous.page.limit != scene.page.limit
                    || previous.page.offset != scene.page.offset
                    || previous.view_key != scene.view_key
                    || previous.roots != scene.roots
            });
        let event = if full {
            Some(self.snapshot(&scene))
        } else {
            self.delta(self.previous.as_ref().expect("baseline"), &scene)
                .map(|delta| {
                    if serde_json::to_vec(&delta)
                        .map_or(true, |bytes| bytes.len() > MAX_DELTA_BYTES)
                    {
                        self.snapshot(&scene)
                    } else {
                        delta
                    }
                })
        };
        self.baseline = false;
        self.started = true;
        self.previous = Some(scene);
        event
    }

    fn snapshot(&self, scene: &Scene) -> Value {
        json!({
            "kind": "snapshot", "session_id": self.id, "stream_epoch": self.epoch,
            "coord_revision": self.coord_revision, "applied_submit_seq": scene.submit_seq,
            "view_key": scene.view_key, "roots": scene.roots, "panel": scene.panel.wire(),
            "projection": scene.page, "complete": false,
        })
    }

    fn delta(&self, old: &Scene, new: &Scene) -> Option<Value> {
        let before: BTreeMap<_, _> = old
            .page
            .points
            .iter()
            .filter_map(|point| Some((point.point_key.as_deref()?, point)))
            .collect();
        let after: BTreeMap<_, _> = new
            .page
            .points
            .iter()
            .filter_map(|point| Some((point.point_key.as_deref()?, point)))
            .collect();
        let upserts: Vec<_> = after
            .iter()
            .filter_map(|(key, point)| (before.get(key) != Some(point)).then_some(*point))
            .collect();
        let removals: Vec<_> = before
            .keys()
            .filter(|key| !after.contains_key(*key))
            .collect();
        let panel_changed = old.panel != new.panel;
        let score_changed = old.page.score_label != new.page.score_label;
        let seq_changed = old.submit_seq != new.submit_seq;
        let inferred_total = old.page.total.max(old.page.points.len()) - old.page.points.len()
            + new.page.points.len();
        let total_changed = old.page.total != new.page.total || inferred_total != new.page.total;
        if upserts.is_empty()
            && removals.is_empty()
            && !panel_changed
            && !score_changed
            && !seq_changed
            && !total_changed
        {
            return None;
        }
        let mut event = json!({
            "kind": "delta", "session_id": self.id, "stream_epoch": self.epoch,
            "coord_revision": self.coord_revision, "upserts": upserts, "removals": removals,
            "applied_submit_seq": new.submit_seq,
        });
        if total_changed {
            event["total"] = json!(new.page.total);
        }
        if panel_changed {
            event["panel"] = new.panel.wire();
        }
        if score_changed {
            event["score_label"] = json!(new.page.score_label);
        }
        Some(event)
    }
}

pub struct Stream {
    rx: Receiver<Vec<u8>>,
    cursor: Cursor<Vec<u8>>,
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let read = self.cursor.read(buf)?;
        if read != 0 {
            return Ok(read);
        }
        match self.rx.recv_timeout(HEARTBEAT) {
            Ok(bytes) => self.cursor = Cursor::new(bytes),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.cursor = Cursor::new(line(&json!({"kind": "heartbeat"})))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(0),
        }
        self.cursor.read(buf)
    }
}

pub fn line(value: &Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(value).expect("serializable event");
    bytes.push(b'\n');
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_ingest_publishes_at_milestones_timeout_and_settlement() {
        let start = Instant::now();
        let mut publication = Publication::new(start);
        assert!(publication.due(start, 1, true));
        publication.record(start, 1);
        assert!(!publication.due(start + Duration::from_millis(999), 63, true));
        assert!(publication.due(start, 64, true));
        publication.record(start, 64);
        assert!(!publication.due(start, 160, true));
        assert!(publication.due(start + Duration::from_secs(1), 160, true));
        assert!(publication.due(start, 160, false));
        assert!(publication.due(start, 256, true));
    }
}
