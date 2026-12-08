use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use spatial_api::{
    CatalogStreamEvent, ControlValue, HealthResponse, PointStatus, ProjectionPoint,
    ProjectionRequest, TrajectoryPath, ViewportRequest, CAPABILITY_ACTIVITY_EVENTS,
    CAPABILITY_DELTA_STREAM, CAPABILITY_GPU_YIELD_ACK, CAPABILITY_POINT_KEYS, CAPABILITY_ROOTLESS,
    CAPABILITY_SESSION_VIEWPORT, CAPABILITY_TRAJECTORIES,
};

const SESSION_CAPABILITIES: [&str; 7] = [
    CAPABILITY_SESSION_VIEWPORT,
    CAPABILITY_ROOTLESS,
    CAPABILITY_POINT_KEYS,
    CAPABILITY_DELTA_STREAM,
    CAPABILITY_ACTIVITY_EVENTS,
    CAPABILITY_GPU_YIELD_ACK,
    CAPABILITY_TRAJECTORIES,
];

macro_rules! wire_fixture {
    ($name:literal) => {
        include_str!(concat!("../../../docs/fixtures/v1/wire/", $name, ".json"))
    };
}

fn round_trip<T: DeserializeOwned + Serialize>(wire: &str) -> T {
    let parsed = serde_json::from_str::<T>(wire).unwrap();
    assert_eq!(
        serde_json::to_value(&parsed).unwrap(),
        serde_json::from_str::<Value>(wire).unwrap()
    );
    parsed
}

#[test]
fn health_advertises_session_capabilities_only_when_present() {
    let legacy: HealthResponse = round_trip(wire_fixture!("health_legacy"));
    assert_eq!(legacy.status, "ok");
    assert!(legacy.capabilities.is_empty());

    let session: HealthResponse = round_trip(wire_fixture!("health_session"));
    assert_eq!(session.status, "ok");
    assert_eq!(session.capabilities, SESSION_CAPABILITIES);
}

#[test]
fn projection_request_negotiates_a_rootless_session_and_preserves_legacy_requests() {
    let legacy: ProjectionRequest = round_trip(
        r#"{"roots":["/media"],"url_catalogs":[],"control_values":{},"activated":null,"offset":0,"limit":100}"#,
    );
    assert!(legacy.client_capabilities.is_empty());
    assert!(legacy.session_id.is_none());
    assert_eq!(legacy.stream_epoch, 0);

    let session: ProjectionRequest = round_trip(wire_fixture!("projection_request_session"));
    assert_eq!(session.client_capabilities, SESSION_CAPABILITIES);
    assert_eq!(session.session_id.as_deref(), Some("session-1"));
    assert_eq!(session.stream_epoch, 3);
    assert!(session.roots.is_empty());
    assert!(session.url_catalogs.is_empty());
    assert_eq!(session.control_values["density"], ControlValue::Number(2.5));
    let built = ProjectionRequest::new(session.limit)
        .with_controls(session.control_values.clone(), session.activated.clone())
        .with_client_capabilities(SESSION_CAPABILITIES.map(str::to_owned).into())
        .with_session("session-1", 3);
    assert_eq!(
        serde_json::to_value(built).unwrap(),
        serde_json::to_value(session).unwrap()
    );
}

#[test]
fn finite_snapshot_has_legacy_defaults() {
    let CatalogStreamEvent::Snapshot {
        complete,
        roots,
        session_id,
        stream_epoch,
        coord_revision,
        trajectories,
        projection,
        panel,
        applied_submit_seq,
        view_key,
        ..
    } = round_trip(wire_fixture!("snapshot_legacy"))
    else {
        panic!("expected a snapshot");
    };
    assert!(complete);
    assert_eq!(applied_submit_seq, 0);
    assert!(view_key.is_none());
    assert_eq!(roots, ["/media"]);
    assert!(session_id.is_none());
    assert_eq!(stream_epoch, 0);
    assert_eq!(coord_revision, 0);
    assert!(trajectories.is_empty());
    assert_eq!(panel.find("jitter").unwrap().id(), "jitter");

    let [point] = projection.points.as_slice() else {
        panic!("expected a single point");
    };
    assert_eq!(point.path, "/media/scene.png");
    assert!(point.point_key.is_none());
    assert_eq!(point.status, PointStatus::Ready);
    assert!(!point.mutable_position);
}

#[test]
fn session_snapshot_and_delta_preserve_point_identity_when_media_becomes_ready() {
    let CatalogStreamEvent::Snapshot {
        complete,
        roots,
        session_id,
        stream_epoch,
        coord_revision,
        trajectories,
        projection,
        ..
    } = round_trip(wire_fixture!("snapshot_session"))
    else {
        panic!("expected a snapshot");
    };
    assert!(!complete);
    assert!(roots.is_empty());
    assert_eq!(session_id.as_deref(), Some("session-1"));
    assert_eq!((stream_epoch, coord_revision), (4, 7));
    let [path] = trajectories.as_slice() else {
        panic!("expected a single path");
    };
    assert_eq!(path.id, "path-1");
    assert_eq!(path.label.as_deref(), Some("Explore"));
    assert!(path.active);
    assert_eq!(path.color, Some([0.25, 0.5, 1.0, 1.0]));
    let [placeholder, other] = projection.points.as_slice() else {
        panic!("expected two points");
    };
    assert_eq!(placeholder.point_key.as_deref(), Some("point-101"));
    assert_eq!(placeholder.status, PointStatus::Unexplored);
    assert!(placeholder.path.is_empty());
    assert!(placeholder.mutable_position);
    assert_eq!(path.points.last(), Some(&placeholder.position));

    let CatalogStreamEvent::Delta {
        upserts,
        removals,
        panel,
        score_label,
        trajectories,
        session_id: delta_session_id,
        stream_epoch: delta_epoch,
        coord_revision: delta_revision,
        applied_submit_seq: delta_applied,
        total,
        ..
    } = round_trip(wire_fixture!("delta_update"))
    else {
        panic!("expected a delta");
    };
    assert_eq!(delta_applied, 0);
    assert_eq!(total, None);
    assert_eq!(Some(delta_session_id), session_id);
    assert_eq!(
        (delta_epoch, delta_revision),
        (stream_epoch, coord_revision)
    );
    let [ready] = upserts.as_slice() else {
        panic!("expected a single upsert");
    };
    assert_eq!(ready.image_id, placeholder.image_id);
    assert_eq!(ready.point_key, placeholder.point_key);
    assert_eq!(ready.status, PointStatus::Ready);
    assert_eq!(ready.path, "/media/scene.png");
    assert_eq!(ready.display_face_path(), Some(ready.path.as_str()));
    assert_eq!(removals, [other.point_key.as_deref().unwrap()]);
    assert_eq!(panel.unwrap().summary, "1 point");
    assert_eq!(score_label, Some(Some("Similarity".to_owned())));
    assert_eq!(
        trajectories.unwrap()[0].points.last(),
        Some(&ready.position)
    );
}

#[test]
fn delta_distinguishes_clearing_the_score_label_from_omitting_it() {
    let CatalogStreamEvent::Delta {
        panel,
        score_label,
        trajectories,
        ..
    } = round_trip(wire_fixture!("delta_clear_score"))
    else {
        panic!("expected a delta");
    };
    assert_eq!(score_label, Some(None));
    assert!(panel.is_none());
    assert!(trajectories.is_none());

    let CatalogStreamEvent::Delta {
        score_label,
        trajectories,
        ..
    } = round_trip(wire_fixture!("delta_omit_score"))
    else {
        panic!("expected a delta");
    };
    assert!(score_label.is_none());
    assert_eq!(trajectories, Some(Vec::new()));
}

#[test]
fn activity_reports_yield_state_and_session_expired_names_the_session() {
    let CatalogStreamEvent::Activity {
        session_id,
        stream_epoch,
        seq,
        busy_local_gpu,
        local_gpu_shared,
        evict_to_mib,
        active_jobs,
        message,
        tasks,
    } = round_trip(wire_fixture!("activity_gpu_yield"))
    else {
        panic!("expected activity");
    };
    assert_eq!(session_id, "session-1");
    assert_eq!((stream_epoch, seq), (4, 12));
    assert!(busy_local_gpu && local_gpu_shared);
    assert_eq!(evict_to_mib, Some(256));
    assert_eq!(active_jobs, 2);
    assert_eq!(message.as_deref(), Some("Rendering previews"));
    assert_eq!(tasks, None);

    let CatalogStreamEvent::SessionExpired {
        session_id: expired_id,
        reason,
    } = round_trip(wire_fixture!("session_expired"))
    else {
        panic!("expected expiration");
    };
    assert_eq!(expired_id, session_id);
    assert_eq!(reason, "Session expired after inactivity.");
}

#[test]
fn fenced_session_events_reject_missing_required_fencing_fields() {
    assert!(serde_json::from_str::<CatalogStreamEvent>(r#"{"kind":"delta"}"#).is_err());
    assert!(serde_json::from_str::<CatalogStreamEvent>(
        r#"{"kind":"delta","session_id":"s1","stream_epoch":1}"#
    )
    .is_err());
    assert!(serde_json::from_str::<CatalogStreamEvent>(r#"{"kind":"activity"}"#).is_err());
    assert!(serde_json::from_str::<CatalogStreamEvent>(
        r#"{"kind":"activity","session_id":"s1","stream_epoch":1}"#
    )
    .is_err());
    assert!(serde_json::from_str::<CatalogStreamEvent>(r#"{"kind":"session_expired"}"#).is_err());
}

#[test]
fn unknown_tags_decode_and_serialize_to_the_unknown_fallback() {
    let wire: Value = serde_json::from_str(wire_fixture!("unknown_event_and_status")).unwrap();
    let event: CatalogStreamEvent = serde_json::from_value(wire["event"].clone()).unwrap();
    assert!(matches!(event, CatalogStreamEvent::Unknown));
    let canonical_event = serde_json::to_value(event).unwrap();
    assert_eq!(canonical_event, json!({"kind": "unknown"}));

    let point: ProjectionPoint = serde_json::from_value(wire["point"].clone()).unwrap();
    assert_eq!(point.status, PointStatus::Unknown);
    assert!(point.path.is_empty());
    let mut canonical_point = wire["point"].clone();
    canonical_point["status"] = json!("unknown");
    assert_eq!(serde_json::to_value(point).unwrap(), canonical_point);
}

#[test]
fn viewport_reports_fenced_camera_pose_and_acknowledgement() {
    let viewport: ViewportRequest = round_trip(wire_fixture!("viewport_request"));
    assert_eq!(viewport.session_id, "session-1");
    assert_eq!((viewport.stream_epoch, viewport.coord_revision), (4, 7));
    assert_eq!(viewport.position_cube, [0.5, 1.0, -2.0]);
    assert_eq!(viewport.forward, [1.0, 0.0, 0.0]);
    assert_eq!(viewport.speed, 2.0);
    assert!(viewport.active && viewport.request_around_camera);
    assert_eq!(viewport.nearest_point_key.as_deref(), Some("point-101"));
    assert_eq!(viewport.yield_ack_seq, 12);
    assert!(viewport.yielded);
    assert_eq!(viewport.effective_budget_bytes, 256 * 1024 * 1024);

    let mut wire = serde_json::to_value(viewport).unwrap();
    wire.as_object_mut().unwrap().remove("nearest_point_key");
    let without_point: ViewportRequest = round_trip(&wire.to_string());
    assert!(without_point.nearest_point_key.is_none());
}

#[test]
fn trajectory_defaults_allow_an_empty_inactive_path() {
    let path: TrajectoryPath = serde_json::from_value(json!({"id": "path-1"})).unwrap();
    assert!(path.points.is_empty());
    assert!(!path.active);
    assert_eq!(
        serde_json::to_value(path).unwrap(),
        json!({"id": "path-1", "points": [], "active": false})
    );
}
