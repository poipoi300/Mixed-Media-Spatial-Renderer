//! Session stream state, coordinate epochs, and baseline/delta publication.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Cursor, Read};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use spatial_api::{
    ProjectionRequest, SubmitRejection, ViewportRequest, CAPABILITY_ACTIVITY_EVENTS,
    CAPABILITY_GPU_YIELD_ACK, CAPABILITY_PANEL_V2, CAPABILITY_SESSION_SETTLEMENT,
};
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
const MAX_PENDING_SCENES: usize = 16;
const MAX_PENDING_NOTICES: usize = 128;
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
    Attach(ProjectionRequest, StreamTarget, Sender<Result<()>>),
    Submit(ProjectionRequest, Sender<Result<Option<Value>>>),
    Viewport(ViewportRequest, Sender<Result<()>>),
    Media(Option<String>, String, Sender<Option<MediaTarget>>),
    Item(String, Sender<Option<ItemTarget>>),
    Action(Value),
    Cancel(Sender<Result<()>>),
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaTarget {
    File(String),
    Stream {
        plugin_id: String,
        local_key: ItemKey,
        handle: String,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct ItemTarget {
    pub origins: BTreeMap<String, (ItemKey, Option<u64>)>,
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

#[derive(Debug)]
pub struct SessionBusy(pub String);

impl std::fmt::Display for SessionBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Catalog session {} is busy", self.0)
    }
}
impl std::error::Error for SessionBusy {}

pub(crate) fn wait_for_command<T>(
    response: Receiver<Result<T>>,
    id: &str,
    timeout: Duration,
) -> Result<T> {
    match response.recv_timeout(timeout) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => Err(SessionBusy(id.into()).into()),
        Err(RecvTimeoutError::Disconnected) => Err(SessionExpired(id.into()).into()),
    }
}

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
        let (tx, stream) = Stream::channel();
        if request.force_reload {
            if let Some(id) = &request.session_id {
                if let Err(error) = self.cancel(id) {
                    if !error.is::<SessionExpired>() {
                        return Err(error);
                    }
                }
            }
            self.start(request, Startup::Stream(tx))?;
        } else if let Some(id) = &request.session_id {
            let expiration = || SessionExpired(id.clone());
            let handle = self.handle(id)?;
            let (reply, response) = mpsc::channel();
            handle
                .tx
                .send(Command::Attach(request.clone(), tx, reply))
                .map_err(|_| expiration())?;
            wait_for_command(response, id, COMMAND_TIMEOUT)?;
        } else {
            self.start(request, Startup::Stream(tx))?;
        }
        Ok(stream)
    }

    pub fn cancel(&self, id: &str) -> Result<()> {
        let handle = self.handle(id)?;
        let (reply, response) = mpsc::channel();
        handle
            .tx
            .send(Command::Cancel(reply))
            .map_err(|_| SessionExpired(id.into()))?;
        wait_for_command(response, id, COMMAND_TIMEOUT)?;
        self.manager
            .sessions
            .lock()
            .map_err(|_| anyhow!("Session registry unavailable"))?
            .remove(id);
        Ok(())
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
                if let Err(error) = worker.run(&rx) {
                    eprintln!("Catalog session {cleanup} stopped: {error:#}");
                }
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
            return Ok(wait_for_command(rx, id, COMMAND_TIMEOUT)?.unwrap_or_else(|| json!({})));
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
        wait_for_command(rx, &viewport.session_id, COMMAND_TIMEOUT)
    }

    fn all(&self) -> Vec<(String, SessionHandle)> {
        self.manager
            .sessions
            .lock()
            .map(|sessions| {
                sessions
                    .iter()
                    .map(|(id, handle)| (id.clone(), handle.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn lookup<T: Eq>(
        &self,
        session: Option<&str>,
        query: impl Fn(Sender<Option<T>>) -> Command,
    ) -> Result<Option<T>> {
        let handles = match session {
            Some(id) => vec![(id.to_owned(), self.handle(id)?)],
            None => self.all(),
        };
        let mut replies = Vec::with_capacity(handles.len());
        for (id, handle) in handles {
            let (reply, response) = mpsc::channel();
            if handle.tx.send(query(reply)).is_ok() {
                replies.push((id, response));
            } else if session.is_some() {
                return Err(SessionExpired(id).into());
            }
        }
        let deadline = Instant::now() + COMMAND_TIMEOUT;
        let mut found = None;
        for (id, reply) in replies {
            match reply.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Some(value)) => {
                    if found.as_ref().is_some_and(|previous| previous != &value) {
                        bail!("Catalog target belongs to multiple sessions");
                    }
                    found = Some(value);
                }
                Err(RecvTimeoutError::Timeout) if session.is_some() => {
                    return Err(SessionBusy(id).into());
                }
                Err(RecvTimeoutError::Disconnected) if session.is_some() => {
                    return Err(SessionExpired(id).into());
                }
                Ok(None) | Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
            }
        }
        Ok(found)
    }

    pub fn media(
        &self,
        key: Option<String>,
        path: String,
        session: Option<&str>,
    ) -> Result<Option<MediaTarget>> {
        self.lookup(session, |reply| {
            Command::Media(key.clone(), path.clone(), reply)
        })
    }

    pub fn item(&self, key: &str, session: Option<&str>) -> Result<Option<ItemTarget>> {
        self.lookup(session, |reply| Command::Item(key.into(), reply))
    }

    pub(crate) fn follow_action(
        &self,
        watch: crate::supervisor::ActionWatch,
        session: Option<String>,
        job: String,
        action_id: String,
        point_key: Option<String>,
        deadline: Duration,
    ) {
        let sessions = self.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + deadline;
            loop {
                let state = watch
                    .recv(deadline)
                    .unwrap_or_else(|| spatial_api::ActionJobState {
                        status: spatial_api::ActionJobStatus::Failed,
                        label: Some("Try again".into()),
                        detail: Some("The download worker stopped responding.".into()),
                        result_path: None,
                        progress: None,
                    });
                let terminal = state.status != spatial_api::ActionJobStatus::Running;
                sessions.action(
                    json!({
                        "kind": "action_state", "job_id": job, "action_id": action_id,
                        "point_key": point_key, "state": state,
                    }),
                    session.as_deref(),
                );
                if terminal {
                    break;
                }
            }
        });
    }

    pub fn action(&self, event: Value, session: Option<&str>) {
        if let Some(id) = session {
            if let Ok(handle) = self.handle(id) {
                let _ = handle.tx.send(Command::Action(event));
            }
        } else {
            for (_, handle) in self.all() {
                let _ = handle.tx.send(Command::Action(event.clone()));
            }
        }
    }
}

enum Startup {
    Stream(StreamTarget),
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

struct YieldCover {
    generation: u64,
    request: u64,
}

struct Worker {
    pipeline: Pipeline,
    stream: StreamState,
    target: Option<StreamTarget>,
    last_contact: Instant,
    activities: BTreeMap<String, (u64, PluginActivityNotice)>,
    activity_seq: u64,
    activity_dirty: bool,
    activity_events: bool,
    gpu_yield_ack: bool,
    publication: Publication,
    initial_complete: bool,
    source_notices: BTreeMap<(usize, &'static str), Value>,
    submit_replies: BTreeMap<u64, Result<Option<Value>, String>>,
    settlement: bool,
    covers: VecDeque<(u64, BTreeMap<String, YieldCover>)>,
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
        let settlement = request.has_capability(CAPABILITY_SESSION_SETTLEMENT);
        let activity_events = request.has_capability(CAPABILITY_ACTIVITY_EVENTS);
        let gpu_yield_ack = request.has_capability(CAPABILITY_GPU_YIELD_ACK);
        let mut worker = Worker {
            pipeline: Pipeline::new(supervisor, session, cache, request, identities),
            stream: StreamState::new(id),
            target: None,
            last_contact: now,
            activities: BTreeMap::new(),
            activity_seq: 0,
            activity_dirty: false,
            activity_events,
            gpu_yield_ack,
            publication: Publication::new(now),
            initial_complete: false,
            source_notices: BTreeMap::new(),
            submit_replies: BTreeMap::new(),
            settlement,
            covers: VecDeque::new(),
        };
        let finite = match startup {
            Startup::Stream(target) => {
                worker.attach(target);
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
                } else {
                    if worker
                        .target
                        .as_ref()
                        .is_some_and(|target| !target.connected())
                    {
                        worker.detach();
                    }
                    if worker.target.is_some() {
                        worker.publish(false)?;
                        worker.last_contact = now;
                    } else if now.duration_since(worker.last_contact) >= IDLE_TIMEOUT {
                        return Ok(());
                    }
                }
                next_tick = now + TICK;
            }
            match rx.recv_timeout(next_tick.saturating_duration_since(Instant::now())) {
                Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                Ok(Command::Cancel(reply)) => {
                    drop(worker);
                    let _ = reply.send(Ok(()));
                    return Ok(());
                }
                Ok(command) => worker.command(command),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

impl Worker {
    fn attach(&mut self, target: StreamTarget) {
        self.target = Some(target);
        self.pipeline
            .supervisor
            .viewer_presence(self.pipeline.session_id(), self.gpu_yield_ack);
    }

    fn detach(&mut self) {
        self.target = None;
        self.pipeline
            .supervisor
            .viewer_presence(self.pipeline.session_id(), false);
    }

    fn command(&mut self, command: Command) {
        self.last_contact = Instant::now();
        match command {
            Command::Stop | Command::Cancel(_) => unreachable!(),
            Command::Attach(request, target, reply) => {
                if !target.connected() {
                    return;
                }
                self.stream.resync(request.stream_epoch);
                self.settlement = request.has_capability(CAPABILITY_SESSION_SETTLEMENT);
                self.activity_events = request.has_capability(CAPABILITY_ACTIVITY_EVENTS);
                self.gpu_yield_ack = request.has_capability(CAPABILITY_GPU_YIELD_ACK);
                self.attach(target);
                self.source_notices.clear();
                self.covers.clear();
                self.activity_dirty = !self.activities.is_empty();
                let result = self.publish(true);
                let _ = reply.send(result);
            }
            Command::Submit(request, reply) => {
                let result = if request.stream_epoch != self.stream.epoch {
                    Err(SessionExpired(self.stream.id.clone()).into())
                } else {
                    self.submit(request)
                };
                let _ = reply.send(result);
            }
            Command::Viewport(viewport, reply) => {
                let result = if viewport.stream_epoch != self.stream.epoch {
                    Err(SessionExpired(self.stream.id.clone()).into())
                } else {
                    self.stream.acknowledge_rejections(viewport.rejection_ack);
                    // These acknowledgements concern the session epoch, so
                    // a layout change can race their delivery safely.
                    self.acknowledge(viewport.yield_ack_seq);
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

    fn submit(&mut self, request: ProjectionRequest) -> Result<Option<Value>> {
        let seq = request.submit_seq;
        if let Some(previous) = self.submit_replies.get(&seq) {
            return previous.clone().map_err(anyhow::Error::msg);
        }
        if self.settlement
            && self.pipeline.is_new_submit(seq)
            && self.stream.rejections.len() + self.pipeline.pending_submit_count()
                >= MAX_PENDING_NOTICES
        {
            return Err(SessionBusy(self.stream.id.clone()).into());
        }
        let result = self.pipeline.update_request(request).and_then(|rejection| {
            rejection
                .map(|rejection| self.rejection_wire(&rejection))
                .transpose()
        });
        // A timed-out caller retries the same sequence. Replay validation
        // failures after the pipeline has recorded that sequence.
        if seq != 0 && !matches!(result, Ok(None)) {
            self.submit_replies.insert(
                seq,
                result
                    .as_ref()
                    .map(Clone::clone)
                    .map_err(ToString::to_string),
            );
            if self.submit_replies.len() > MAX_PENDING_NOTICES {
                self.submit_replies.pop_first();
            }
        }
        result
    }

    fn rejection_wire(&self, rejection: &Rejection) -> Result<Value> {
        let scene = self.pipeline.scene()?;
        let mut wire = scene.panel.wire();
        wire["clear_drafts"] = json!(rejection.clear_drafts);
        Ok(json!({"panel": wire}))
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Activity {
                plugin_id,
                generation,
                notice,
            } => {
                if notice == PluginActivityNotice::default() {
                    self.activities.remove(&plugin_id);
                } else {
                    self.activities.insert(plugin_id, (generation, notice));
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
            if !target.send(value, &self.stream) {
                self.detach();
            }
        }
    }

    fn publish(&mut self, force_baseline: bool) -> Result<()> {
        let now = Instant::now();
        self.publish_source_notices(!force_baseline);
        let settled = self.pipeline.initial_load_settled();
        let completion_changed = !self.initial_complete && settled;
        let deferred = std::mem::take(&mut self.pipeline.deferred_rejections);
        let rejected = !deferred.is_empty();
        for rejection in deferred {
            self.stream.rejection_serial += 1;
            self.stream.rejections.push_back(SubmitRejection {
                serial: self.stream.rejection_serial,
                submit_seq: rejection.submit_seq,
                message: rejection.message,
                clear_drafts: rejection.clear_drafts,
            });
        }
        if !self.settlement {
            while self.stream.rejections.len() > MAX_PENDING_NOTICES {
                self.stream.rejections.pop_front();
            }
        }
        self.stream.rejections_dirty |= rejected;
        let count = self.pipeline.catalog.items().count();
        let previous = self.stream.previous.as_ref();
        let handoff_pending = previous.is_some_and(|scene| {
            self.pipeline
                .layout_handoff_pending(&scene.view_key.layout_id)
        });
        let submit_finished = previous
            .is_some_and(|scene| scene.submit_seq != self.pipeline.published_submit())
            || self.publication.rejection != self.pipeline.rejection;
        if !handoff_pending
            && (force_baseline
                || completion_changed
                || submit_finished
                || self
                    .publication
                    .due(now, count, self.pipeline.ingest_active()))
        {
            let mut scene = self.pipeline.scene()?;
            self.initial_complete |= settled;
            scene.complete = self.initial_complete;
            self.publication.record(now, count);
            self.publication.rejection = self.pipeline.rejection.clone();
            if let Some(value) = self.stream.publish(scene) {
                self.send(value);
            }
        } else if force_baseline || rejected {
            if let Some(scene) = previous.cloned() {
                if let Some(value) = self.stream.publish(scene) {
                    self.send(value);
                }
            }
        }
        if force_baseline {
            self.publish_source_notices(true);
        }
        if self.activity_dirty {
            self.activity_dirty = false;
            self.publish_activity();
        }
        Ok(())
    }

    fn publish_source_notices(&mut self, include_progress: bool) {
        let mut latest = BTreeMap::new();
        let notices: Vec<_> = self
            .pipeline
            .source_notices
            .iter()
            .filter(|((_, kind), _)| include_progress || *kind != "progress")
            .filter_map(|(&key, value)| {
                latest.insert(key, value.clone());
                (self.source_notices.get(&key) != Some(value)).then(|| value.clone())
            })
            .collect();
        self.source_notices = latest;
        for notice in notices {
            self.send(notice);
        }
    }

    fn publish_activity(&mut self) {
        if !self.activity_events && !self.gpu_yield_ack {
            return;
        }
        self.activity_seq = self.pipeline.supervisor.id();
        let seq = self.activity_seq;
        let plus: Vec<_> = self
            .activities
            .iter()
            .filter(|(_, (_, notice))| notice.busy_local_gpu && notice.local_gpu_shared)
            .collect();
        let active_jobs = self.activities.values().fold(0u32, |sum, (_, notice)| {
            sum.saturating_add(notice.active_jobs)
        });
        let evict_to_mib = plus
            .iter()
            .filter_map(|(_, (_, notice))| notice.evict_to_mib)
            .min();
        let message = self
            .activities
            .values()
            .find_map(|(_, notice)| notice.message.as_deref());
        if self.gpu_yield_ack {
            self.covers.push_back((
                seq,
                plus.iter()
                    .map(|(id, (generation, notice))| {
                        (
                            (*id).clone(),
                            YieldCover {
                                generation: *generation,
                                request: notice.yield_request.unwrap_or(seq),
                            },
                        )
                    })
                    .collect(),
            ));
            if self.covers.len() > 128 {
                self.covers.pop_front();
            }
        }
        self.send(json!({
            "kind": "activity", "session_id": self.stream.id, "stream_epoch": self.stream.epoch,
            "seq": seq, "busy_local_gpu": self.activities.values().any(|(_, notice)| notice.busy_local_gpu),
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
            if let Some((_, requests)) = self.covers.pop_front() {
                newest.extend(requests);
            }
        }
        for (id, cover) in newest {
            self.pipeline.supervisor.yield_ack(
                self.pipeline.session_id(),
                &id,
                cover.generation,
                cover.request,
            );
        }
    }

    fn media(&self, key: Option<String>, path: &str) -> Option<MediaTarget> {
        let catalog = &self.pipeline.catalog;
        let item = match key {
            Some(key) => catalog.by_key(&ItemKey::parse(key).ok()?)?,
            None => {
                let is_url = path.starts_with("https://") || path.starts_with("http://");
                catalog.items().find(|item| {
                    item.key.as_str() == path
                        || item.representations().iter().any(|(_, _, repr)| {
                            matches!(&repr.access, RepresentationAccess::FilePath { path: candidate } if candidate == path)
                        })
                        || (is_url && item.facets().get("std.source_url").is_some_and(|url| url.as_display_string() == path))
                })?
            }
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
        let mut origins = BTreeMap::new();
        for (origin, key) in item.origins() {
            origins
                .entry(origin.plugin_id.clone())
                .or_insert_with(|| (key.clone(), self.pipeline.ingest_for_origin(origin)));
        }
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
    rejections: VecDeque<SubmitRejection>,
    rejections_dirty: bool,
    rejection_serial: u64,
}

impl StreamState {
    pub fn new(id: String) -> Self {
        Self {
            id,
            epoch: 1,
            coord_revision: 1,
            previous: None,
            baseline: true,
            rejections: VecDeque::new(),
            rejections_dirty: false,
            rejection_serial: 0,
            started: false,
        }
    }

    fn acknowledge_rejections(&mut self, serial: u64) {
        if serial <= self.rejection_serial {
            while self
                .rejections
                .front()
                .is_some_and(|rejection| rejection.serial <= serial)
            {
                self.rejections.pop_front();
            }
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
        self.rejections_dirty = false;
        self.started = true;
        self.previous = Some(scene);
        event
    }

    fn snapshot(&self, scene: &Scene) -> Value {
        let mut value = json!({
            "kind": "snapshot", "session_id": self.id, "stream_epoch": self.epoch,
            "coord_revision": self.coord_revision, "applied_submit_seq": scene.submit_seq,
            "view_key": scene.view_key, "roots": scene.roots, "panel": scene.panel.wire(),
            "projection": scene.page, "complete": scene.complete,
        });
        if !self.rejections.is_empty() {
            value["submit_rejections"] = json!(self.rejections);
        }
        value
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
        let completion_changed = old.complete != new.complete;
        let inferred_total = old.page.total.max(old.page.points.len()) - old.page.points.len()
            + new.page.points.len();
        let total_changed = old.page.total != new.page.total || inferred_total != new.page.total;
        if upserts.is_empty()
            && removals.is_empty()
            && !panel_changed
            && !score_changed
            && !seq_changed
            && !completion_changed
            && !total_changed
            && !self.rejections_dirty
        {
            return None;
        }
        let mut event = json!({
            "kind": "delta", "session_id": self.id, "stream_epoch": self.epoch,
            "coord_revision": self.coord_revision, "upserts": upserts, "removals": removals,
            "applied_submit_seq": new.submit_seq,
        });
        if self.rejections_dirty {
            event["submit_rejections"] = json!(self.rejections);
        }
        if completion_changed {
            event["complete"] = json!(new.complete);
        }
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

#[derive(Default)]
struct StreamQueue {
    scenes: usize,
    events: VecDeque<(bool, Value)>,
    closed: bool,
}

struct StreamTarget(Arc<(Mutex<StreamQueue>, Condvar)>);

impl StreamTarget {
    fn connected(&self) -> bool {
        !self.0 .0.lock().unwrap().closed
    }

    fn send(&self, mut value: Value, state: &StreamState) -> bool {
        let (queue, changed) = &*self.0;
        let mut queue = queue.lock().unwrap();
        if queue.closed {
            return false;
        }
        let kind = value["kind"].as_str();
        let scene = matches!(kind, Some("snapshot" | "delta"));
        if scene {
            if queue.scenes == MAX_PENDING_SCENES || (queue.scenes > 0 && kind == Some("snapshot"))
            {
                // A full snapshot can replace every pending delta independently
                // of which prefix of the stream the reader already consumed.
                let first_scene = queue
                    .events
                    .iter()
                    .position(|(is_scene, _)| *is_scene)
                    .expect("queued scene");
                queue.events.retain(|(is_scene, _)| !is_scene);
                if kind != Some("snapshot") {
                    value = state.snapshot(state.previous.as_ref().expect("published scene"));
                }
                queue.events.insert(first_scene, (true, value));
                queue.scenes = 1;
                changed.notify_one();
                return true;
            }
            queue.scenes += 1;
        } else {
            if let Some(index) = queue.events.iter().position(|(is_scene, old)| {
                !is_scene
                    && old["kind"] == value["kind"]
                    && match kind {
                        Some("activity") => true,
                        Some("action_state") => old["job_id"] == value["job_id"],
                        Some("progress") => old["source"] == value["source"],
                        _ => false,
                    }
            }) {
                queue.events.remove(index);
            }
            if queue.events.len() - queue.scenes >= MAX_PENDING_NOTICES {
                let index = queue
                    .events
                    .iter()
                    .position(|(is_scene, _)| !is_scene)
                    .unwrap();
                queue.events.remove(index);
            }
        }
        queue.events.push_back((scene, value));
        changed.notify_one();
        true
    }
}

impl Drop for StreamTarget {
    fn drop(&mut self) {
        close_stream(&self.0);
    }
}

pub struct Stream {
    queue: Arc<(Mutex<StreamQueue>, Condvar)>,
    cursor: Cursor<Vec<u8>>,
}

impl Stream {
    fn channel() -> (StreamTarget, Self) {
        let queue = Arc::new((Mutex::new(StreamQueue::default()), Condvar::new()));
        (
            StreamTarget(Arc::clone(&queue)),
            Self {
                queue,
                cursor: Cursor::default(),
            },
        )
    }
}

fn close_stream(shared: &(Mutex<StreamQueue>, Condvar)) {
    shared.0.lock().unwrap().closed = true;
    shared.1.notify_one();
}

impl Drop for Stream {
    fn drop(&mut self) {
        close_stream(&self.queue);
    }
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
        let (queue, changed) = &*self.queue;
        let (mut queue, _) = changed
            .wait_timeout_while(queue.lock().unwrap(), HEARTBEAT, |queue| {
                !queue.closed && queue.events.is_empty()
            })
            .unwrap();
        let value = match queue.events.pop_front() {
            Some((scene, value)) => {
                queue.scenes -= usize::from(scene);
                value
            }
            None if queue.closed => return Ok(0),
            None => json!({"kind": "heartbeat"}),
        };
        drop(queue);
        self.cursor = Cursor::new(line(&value));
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
    fn unscoped_lookup_uses_responding_sessions_and_rejects_conflicts() {
        let scratch = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::start(scratch.path(), None, &[]).unwrap();
        let sessions = Sessions::new(supervisor, scratch.path().join("cache"));
        let (busy, _commands) = mpsc::channel();
        let (ready, ready_commands) = mpsc::channel();
        sessions.manager.sessions.lock().unwrap().extend([
            ("busy".into(), SessionHandle { tx: busy }),
            ("ready".into(), SessionHandle { tx: ready }),
        ]);
        let reply_once = |commands: Receiver<Command>, path: &str| {
            let path = path.to_owned();
            thread::spawn(move || {
                let Command::Media(_, _, reply) = commands.recv().unwrap() else {
                    panic!("expected media lookup");
                };
                reply.send(Some(MediaTarget::File(path))).unwrap();
            })
        };
        let responder = reply_once(ready_commands, "/one");
        assert_eq!(
            sessions.media(None, "media".into(), None).unwrap(),
            Some(MediaTarget::File("/one".into()))
        );
        responder.join().unwrap();

        let mut responders = Vec::new();
        {
            let mut handles = sessions.manager.sessions.lock().unwrap();
            for path in ["/one", "/two"] {
                let (tx, commands) = mpsc::channel();
                handles.insert(path.into(), SessionHandle { tx });
                responders.push(reply_once(commands, path));
            }
        }
        let error = sessions.media(None, "media".into(), None).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Catalog target belongs to multiple sessions"
        );
        for responder in responders {
            responder.join().unwrap();
        }
    }

    #[test]
    fn a_retried_submit_replays_its_validation_failure() {
        let scratch = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::start(scratch.path(), None, &[]).unwrap();
        let sessions = Sessions::new(supervisor, scratch.path().join("cache"));
        let request =
            ProjectionRequest::new(10).with_client_capabilities(vec![CAPABILITY_PANEL_V2.into()]);
        let mut reader = io::BufReader::new(sessions.stream(request.clone()).unwrap());
        let mut line = String::new();
        io::BufRead::read_line(&mut reader, &mut line).unwrap();
        let initial: Value = serde_json::from_str(&line).unwrap();
        let id = initial["session_id"].as_str().unwrap();
        let request = request
            .with_session(id, 1)
            .with_submit_seq(1)
            .with_controls(Default::default(), Some("missing".into()));
        let (reply, receiver) = mpsc::channel();
        drop(receiver);
        sessions
            .handle(id)
            .unwrap()
            .tx
            .send(Command::Submit(request.clone(), reply))
            .unwrap();
        let failure = sessions.projection(request).unwrap_err().to_string();
        assert!(failure.contains("Unknown control missing"));
    }

    #[test]
    fn rejection_history_acknowledges_delivery_order_instead_of_submit_order() {
        let mut stream = StreamState::new("fixture".into());
        stream.rejection_serial = 2;
        stream.rejections = [(1, 3), (2, 1)]
            .into_iter()
            .map(|(serial, submit_seq)| SubmitRejection {
                serial,
                submit_seq,
                message: "Rejected".into(),
                clear_drafts: false,
            })
            .collect();
        stream.acknowledge_rejections(3);
        assert_eq!(stream.rejections.len(), 2);
        stream.acknowledge_rejections(1);
        assert_eq!(stream.rejections.front().unwrap().submit_seq, 1);
        stream.acknowledge_rejections(2);
        assert!(stream.rejections.is_empty());
    }

    #[test]
    fn slow_reader_gets_a_current_baseline_without_detaching() {
        let scratch = tempfile::tempdir().unwrap();
        let supervisor = Supervisor::start(scratch.path(), None, &[]).unwrap();
        let pipeline = Pipeline::new(
            supervisor,
            1,
            scratch.path().into(),
            ProjectionRequest::new(10),
            Identities::default(),
        );
        let mut state = StreamState::new("slow".into());
        let (target, stream) = Stream::channel();
        let mut reader = io::BufReader::new(stream);
        let mut initial = String::new();
        assert!(target.send(state.publish(pipeline.scene().unwrap()).unwrap(), &state));
        io::BufRead::read_line(&mut reader, &mut initial).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&initial).unwrap()["kind"],
            "snapshot"
        );

        for seq in 1..=(MAX_PENDING_SCENES as u64 + 1) {
            let mut scene = pipeline.scene().unwrap();
            scene.submit_seq = seq;
            assert!(target.send(state.publish(scene).unwrap(), &state));
        }
        let mut coalesced = String::new();
        io::BufRead::read_line(&mut reader, &mut coalesced).unwrap();
        let event: Value = serde_json::from_str(&coalesced).unwrap();
        assert_eq!(event["kind"], "snapshot");
        assert_eq!(event["stream_epoch"], 1);
        assert_eq!(event["applied_submit_seq"], MAX_PENDING_SCENES + 1);
        assert!(target.connected());
        drop(reader);
        assert!(!target.send(json!({"kind": "heartbeat"}), &state));
    }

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
