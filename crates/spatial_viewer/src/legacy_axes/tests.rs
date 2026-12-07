use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};

use bevy::prelude::Vec3;
use spatial_api::{ControlValue, ControlValues, PluginsListResponse, ProjectionPage};

use super::*;
use crate::arrangement_store::{LegacyViewSources, SavedCamera};

const FACETS: [&str; 3] = ["std.hierarchy", "std.created_at", "std.media_length_bucket"];

fn local_source() -> SourceEntry {
    SourceEntry {
        plugin_id: "core.local_fs".to_owned(),
        entry_id: "one".to_owned(),
        config: ControlValues::from([(
            "path".to_owned(),
            ControlValue::Text("/media/photos".to_owned()),
        )]),
    }
}

fn legacy_sources() -> LegacyViewSources {
    LegacyViewSources {
        roots: vec!["/media/photos".to_owned()],
        url_catalogs: Vec::new(),
        values: ControlValues::new(),
    }
}

/// The view as it opens: the axes the layout starts with, not the saved ones.
fn view_input() -> ViewKeyInput {
    ViewKeyInput {
        sources: vec![local_source()],
        layout_id: "dimensions".to_owned(),
        view_values: ControlValues::from([
            (
                "dimensions::x_axis".to_owned(),
                ControlValue::Text("std.created_at".to_owned()),
            ),
            (
                "dimensions::y_axis".to_owned(),
                ControlValue::Text("std.hierarchy".to_owned()),
            ),
        ]),
    }
}

fn legacy_key() -> String {
    let values = ControlValues::from([
        ("x".to_owned(), ControlValue::Number(0.0)),
        ("y".to_owned(), ControlValue::Number(1.0)),
        ("z".to_owned(), ControlValue::Number(2.0)),
    ]);
    ArrangementStore::view_key(&["/media/photos".to_owned()], &[], &values)
}

fn camera() -> SavedCamera {
    SavedCamera {
        position: [4.0, 5.0, 6.0],
        yaw: 0.5,
        pitch: 0.25,
        base_speed: 2.0,
    }
}

fn store_with_legacy_entry() -> ArrangementStore {
    let mut store = ArrangementStore::in_memory();
    store.insert_test_view(legacy_key());
    store.insert_test_camera(legacy_key(), camera());
    store
}

fn pending(store: &mut ArrangementStore) -> PendingAxes {
    let input = view_input();
    let view = input.canonical_json();
    let probe = store
        .legacy_axes_probe(&view, &legacy_sources())
        .expect("a legacy entry with numbered axes");
    PendingAxes {
        view,
        input,
        probe,
        reply: bounded(1).1,
    }
}

fn answer(axes: [Option<&str>; 3]) -> LegacyAxesAnswer {
    LegacyAxesAnswer {
        axes: axes.map(|axis| axis.map(str::to_owned)).to_vec(),
        ambiguous: Vec::new(),
    }
}

fn resolved() -> LegacyAxesAnswer {
    answer(FACETS.map(Some))
}

fn target_of(pending: &PendingAxes) -> String {
    let mut input = pending.input.clone();
    for (id, facet) in [
        ("dimensions::x_axis", FACETS[0]),
        ("dimensions::y_axis", FACETS[1]),
    ] {
        input
            .view_values
            .insert(id.to_owned(), ControlValue::Text(facet.to_owned()));
    }
    input.view_values.insert(
        "z_axis".to_owned(),
        ControlValue::Text(FACETS[2].to_owned()),
    );
    input.canonical_json()
}

#[test]
fn an_unambiguous_answer_copies_placements_folders_and_camera_and_keeps_the_old_entry() {
    let mut store = store_with_legacy_entry();
    let pending = pending(&mut store);
    assert_eq!(pending.probe.indices, [Some(0), Some(1), Some(2)]);
    let target = target_of(&pending);
    assert_ne!(
        target, pending.view,
        "the saved axes are not the opened ones"
    );

    let settled = settle_answer(&mut store, &pending, Ok(Some(resolved())), true);
    assert_eq!(
        settled,
        AxesSettled::Migrated {
            target: target.clone(),
            live: false
        }
    );
    // One image placed, one manual folder, and the camera came along.
    assert_eq!(store.test_contents(&target), Some((1, 1, Some(camera()))));
    // The older entry is as it was.
    assert_eq!(
        store.test_contents(&legacy_key()),
        Some((1, 1, Some(camera())))
    );
    // The view that was opened keeps whatever it had: nothing.
    assert_eq!(store.test_contents(&pending.view), None);
}

#[test]
fn an_ambiguous_answer_names_the_candidates_and_changes_nothing() {
    let mut store = store_with_legacy_entry();
    let pending = pending(&mut store);
    let target = target_of(&pending);
    let ambiguous = LegacyAxesAnswer {
        axes: vec![Some(FACETS[0].to_owned()), None, Some(FACETS[2].to_owned())],
        ambiguous: vec![AmbiguousAxis {
            index: 1,
            candidates: vec!["std.created_at".to_owned(), "std.modified_at".to_owned()],
            reason: "two facets tie".to_owned(),
        }],
    };
    let AxesSettled::Ambiguous(notice) =
        settle_answer(&mut store, &pending, Ok(Some(ambiguous)), true)
    else {
        panic!("an ambiguous answer is reported");
    };
    for expected in [
        "Y axis",
        "std.created_at",
        "std.modified_at",
        "two facets tie",
    ] {
        assert!(notice.contains(expected), "{notice}");
    }
    assert_eq!(store.test_contents(&target), None);
    assert_eq!(store.test_contents(&pending.view), None);
    assert_eq!(
        store.test_contents(&legacy_key()),
        Some((1, 1, Some(camera())))
    );
}

#[test]
fn an_answer_that_leaves_a_needed_axis_open_or_no_answer_copies_nothing() {
    let mut store = store_with_legacy_entry();
    let pending = pending(&mut store);
    let target = target_of(&pending);
    for answer in [
        Ok(Some(answer([Some(FACETS[0]), None, Some(FACETS[2])]))),
        Ok(Some(answer([Some(FACETS[0]), Some(""), Some(FACETS[2])]))),
        Ok(None),
        Err("refused".to_owned()),
    ] {
        assert_eq!(
            settle_answer(&mut store, &pending, answer, true),
            AxesSettled::Nothing
        );
        assert_eq!(store.test_contents(&target), None);
    }
}

#[test]
fn a_view_with_its_own_arrangement_or_one_already_asked_is_not_looked_up() {
    let mut store = store_with_legacy_entry();
    let own = view_input().canonical_json();
    store.insert_test_view(own.clone());
    assert_eq!(store.legacy_axes_probe(&own, &legacy_sources()), None);

    let mut store = store_with_legacy_entry();
    let first = pending(&mut store);
    assert_eq!(
        store.legacy_axes_probe(&first.view, &legacy_sources()),
        None,
        "asked once per run"
    );
}

#[test]
fn an_arrangement_without_numbered_axes_is_not_a_candidate() {
    let mut store = ArrangementStore::in_memory();
    store.insert_test_view(ArrangementStore::view_key(
        &["/media/photos".to_owned()],
        &[],
        &ControlValues::new(),
    ));
    let view = view_input().canonical_json();
    assert_eq!(store.legacy_axes_probe(&view, &legacy_sources()), None);
}

fn read_request(socket: &mut TcpStream) -> (String, String, Vec<u8>) {
    let mut reader = BufReader::new(socket);
    let mut request = String::new();
    reader.read_line(&mut request).unwrap();
    let mut length = 0;
    let mut headers = String::new();
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
        headers.push_str(&line.to_ascii_lowercase());
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    (request, headers, body)
}

fn reply(socket: &mut TcpStream, status: &str, body: &str) {
    write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn summary(id: &str, enabled: bool) -> spatial_api::PluginSummary {
    serde_json::from_value(serde_json::json!({
        "id": id, "alias": "a", "name": id, "version": "1", "runtime": "rust",
        "enabled": enabled, "builtin": false, "status": "running"
    }))
    .unwrap()
}

#[test]
fn the_lookup_skips_core_disabled_and_unsupporting_plugins_and_sends_the_token() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = SpatialApiClient::new(format!("http://{}", listener.local_addr().unwrap()))
        .with_token("launch-token");
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for turn in 0..3 {
            let (mut socket, _) = listener.accept().unwrap();
            let (request, headers, body) = read_request(&mut socket);
            assert!(
                headers.contains("x-spatial-token: launch-token"),
                "{headers}"
            );
            match turn {
                0 => {
                    let list = PluginsListResponse {
                        plugins: vec![
                            summary("core.local_fs", true),
                            summary("example.off", false),
                            summary("example.plain", true),
                            summary("example.layout", true),
                        ],
                        rollback_available: false,
                    };
                    reply(
                        &mut socket,
                        "200 OK",
                        &serde_json::to_string(&list).unwrap(),
                    );
                }
                1 => reply(&mut socket, "404 Not Found", "{}"),
                _ => reply(
                    &mut socket,
                    "200 OK",
                    r#"{"axes":["std.hierarchy",null,"std.media_length_bucket"],"ambiguous":[{"index":1,"candidates":["std.created_at","std.modified_at"],"reason":"tie"}]}"#,
                ),
            }
            requests.push((request, body));
        }
        requests
    });
    let found = lookup(&client, &[Some(0), Some(1), None], &[local_source()]).unwrap();
    let requests = server.join().unwrap();
    assert!(
        requests[0].0.starts_with("GET /plugins "),
        "{}",
        requests[0].0
    );
    assert!(
        requests[1]
            .0
            .starts_with("POST /plugins/example.plain/legacy-axes "),
        "{}",
        requests[1].0
    );
    assert!(
        requests[2]
            .0
            .starts_with("POST /plugins/example.layout/legacy-axes "),
        "{}",
        requests[2].0
    );
    let body: serde_json::Value = serde_json::from_slice(&requests[2].1).unwrap();
    assert_eq!(body["axes"], serde_json::json!({"x": 0, "y": 1}));
    assert_eq!(body["source_entries"][0]["plugin_id"], "core.local_fs");
    let found = found.expect("the second plugin answered");
    assert_eq!(found.ambiguous[0].candidates.len(), 2);
    assert_eq!(found.axes[0].as_deref(), Some("std.hierarchy"));
}

#[test]
fn an_answer_for_the_view_on_show_fills_it_unless_the_user_has_arranged_it() {
    let opened_as_saved = || {
        let mut input = view_input();
        for (id, facet) in [
            ("dimensions::x_axis", FACETS[0]),
            ("dimensions::y_axis", FACETS[1]),
            ("dimensions::z_axis", FACETS[2]),
        ] {
            input
                .view_values
                .insert(id.to_owned(), ControlValue::Text(facet.to_owned()));
        }
        input
    };
    for arranged_meanwhile in [false, true] {
        let mut store = store_with_legacy_entry();
        let mut arrangement = ManualArrangement::default();
        let input = opened_as_saved();
        let view = input.canonical_json();
        store.switch_view(
            view.clone(),
            &mut arrangement,
            &ProjectionPage::default(),
            Vec3::ZERO,
        );
        let probe = store
            .legacy_axes_probe(&view, &legacy_sources())
            .expect("a candidate");
        let (send, reply) = bounded(1);
        send.send(Ok(Some(resolved()))).unwrap();
        let mut lookup = LegacyAxesLookup {
            pending: Some(PendingAxes {
                view: view.clone(),
                input,
                probe,
                reply,
            }),
        };
        if arranged_meanwhile {
            arrangement.start_view(Default::default(), 7);
        }
        let settled = lookup.settle(&mut store, &mut arrangement);
        if arranged_meanwhile {
            assert_eq!(arrangement.folders_made(), 7, "the user's work stays");
        } else {
            assert_eq!(
                settled,
                Some(AxesSettled::Migrated {
                    target: view.clone(),
                    live: true
                })
            );
            assert_eq!(arrangement.folders_made(), 1);
        }
        assert_eq!(
            store.test_contents(&legacy_key()),
            Some((1, 1, Some(camera())))
        );
    }
}
