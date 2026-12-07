use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde_json::{json, Value};
use spatial_api::{ControlValue, ControlValues, PluginStatus, PointStatus};
use spatial_host::catalog::{
    columns, generation, Catalog, Enricher, Fence, Origin, ScoreBindings, ScoreFilter,
};
use spatial_host::composer::{compose, filter_id, status, PanelInput, Rejection, HIGHLIGHT, PLACE};
use spatial_host::core_builtin::{file_stamp, GRID, LOCAL_FS};
use spatial_plugin_protocol::panel_ast::PluginSectionInput;
use spatial_plugin_protocol::{
    ContentStamp, EnrichItemOutput, EnricherItemState, FacetColumn, FacetValue, ItemKey,
    LayoutPointOutput, LayoutProjectResult, PluginAlias, Representation, RepresentationAccess,
    RepresentationRole, ScoreAxisPolicy, SourceItem,
};

fn origin(order: usize, alias: &str) -> Origin {
    Origin {
        order,
        plugin_id: alias.into(),
        alias: alias.into(),
    }
}

fn source(key: &str, local: Option<&Path>, representations: Vec<Representation>) -> SourceItem {
    SourceItem {
        item_key: ItemKey::parse(key).unwrap(),
        primary_kind: "image".into(),
        status: PointStatus::Ready,
        local_file: local.map(|path| path.to_string_lossy().into_owned()),
        face_label: Some("Fixture".into()),
        representations,
        facets: BTreeMap::new(),
        caps: vec!["fixture".into()],
    }
}

fn repr(path: &Path) -> Representation {
    Representation {
        role: RepresentationRole::Primary,
        mime: "image/png".into(),
        access: RepresentationAccess::FilePath {
            path: path.to_string_lossy().into_owned(),
        },
        stamp: Some(file_stamp(path).unwrap()),
        width: Some(1),
        height: Some(1),
        duration_seconds: None,
    }
}

#[test]
fn merge_requires_explicit_local_file_inside_a_user_root() {
    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let inside = root.path().join("inside.png");
    let outside = other.path().join("outside.png");
    fs::write(&inside, b"image").unwrap();
    fs::write(&outside, b"image").unwrap();
    let mut catalog = Catalog::default();
    catalog.roots.push(root.path().canonicalize().unwrap());
    let local = origin(0, LOCAL_FS);
    let remote = origin(1, "remote");
    let local_key = ItemKey::file(&inside.canonicalize().unwrap());
    let id = catalog.upsert(
        &local,
        source(local_key.as_str(), Some(&inside), vec![repr(&inside)]),
    );
    let mut merged = source("remote:inside", Some(&inside), vec![]);
    merged
        .facets
        .insert("std.title".into(), FacetValue::Text("remote title".into()));
    assert_eq!(catalog.upsert(&remote, merged), id);
    assert_eq!(
        catalog.item(id).unwrap().facets()["std.title"],
        FacetValue::Text("remote title".into())
    );
    assert_ne!(
        catalog.upsert(
            &remote,
            source("remote:implicit", None, vec![repr(&inside)])
        ),
        id
    );
    let outside_id = catalog.upsert(
        &remote,
        source("remote:outside", Some(&outside), vec![repr(&outside)]),
    );
    assert_eq!(
        catalog.item(outside_id).unwrap().key.as_str(),
        "remote:outside"
    );
    let forged = catalog.upsert(&origin(2, "file"), source(local_key.as_str(), None, vec![]));
    assert_ne!(forged, id);

    #[cfg(unix)]
    {
        let link = root.path().join("escape.png");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let link_id = catalog.upsert(&remote, source("remote:escape", Some(&link), vec![]));
        assert_eq!(catalog.item(link_id).unwrap().key.as_str(), "remote:escape");
    }
    catalog.reconcile(&remote, &BTreeSet::new());
    assert!(!catalog.item(id).unwrap().facets().contains_key("std.title"));
    catalog.remove(&local, &local_key);
    assert!(catalog.item(id).is_none());
    assert_eq!(
        catalog.upsert(
            &local,
            source(local_key.as_str(), Some(&inside), vec![repr(&inside)])
        ),
        id
    );
}

fn enricher(alias: &str, priority: i32) -> Enricher {
    Enricher {
        alias: alias.into(),
        id: "rank".into(),
        priority,
    }
}

fn fence(request_id: u64, version: u64, stamp: Option<ContentStamp>) -> Fence {
    Fence {
        request_id,
        gen: generation(version, 1, &ControlValues::new(), &0, 1),
        repr_index: 0,
        stamp,
    }
}

fn scored(
    id: u64,
    fence: &Fence,
    state: Option<EnricherItemState>,
    score: Option<f32>,
) -> EnrichItemOutput {
    EnrichItemOutput {
        item_id: id,
        request_id: fence.request_id,
        gen: fence.gen.clone(),
        state,
        scores: score
            .map(|score| BTreeMap::from([("rank".into(), score)]))
            .unwrap_or_default(),
        attributes: BTreeMap::from([("std.title".into(), FacetValue::Text("Enriched".into()))]),
        representations: vec![],
    }
}

#[test]
fn only_current_request_generation_and_file_stamp_can_commit() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("fixture.png");
    fs::write(&path, b"initial").unwrap();
    let mut catalog = Catalog::default();
    let origin = origin(0, "source");
    let ranker = enricher("ranker", 5);
    let representation = repr(&path);
    let id = catalog.upsert(
        &origin,
        source("source:item", None, vec![representation.clone()]),
    );
    let first = fence(10, 1, representation.stamp.clone());
    let next = fence(11, 2, representation.stamp.clone());
    assert!(catalog.begin(id, &ranker, first.clone()));
    assert!(catalog.settle(&ranker, scored(id, &first, None, Some(0.5))));
    assert_eq!(
        catalog.item(id).unwrap().score("score:ranker:rank"),
        Some(0.5)
    );
    assert!(catalog.begin(id, &ranker, next.clone()));
    let item = catalog.item(id).unwrap();
    assert!(item.score("score:ranker:rank").is_none());
    assert!(!item.facets().contains_key("std.title"));
    let mut stale = scored(id, &next, None, Some(0.8));
    stale.request_id = first.request_id;
    assert!(!catalog.settle(&ranker, stale));
    let mut stale = scored(id, &next, None, Some(0.8));
    stale.gen = first.gen.clone();
    assert!(!catalog.settle(&ranker, stale));
    fs::write(&path, b"changed size").unwrap();
    assert!(!catalog.settle(&ranker, scored(id, &next, None, Some(0.8))));
    assert!(catalog.item(id).unwrap().item_rev > 1);
}

#[test]
fn score_modes_and_unmapped_reasons_follow_item_state() {
    let mut catalog = Catalog::default();
    let owner = origin(0, "source");
    let ranker = enricher("ranker", 1);
    let done = catalog.upsert(&owner, source("source:done", None, vec![]));
    let above = catalog.upsert(&owner, source("source:above", None, vec![]));
    let pending = catalog.upsert(&owner, source("source:pending", None, vec![]));
    let na = catalog.upsert(&owner, source("source:na", None, vec![]));
    let failed = catalog.upsert(&owner, source("source:failed", None, vec![]));
    let fence = fence(1, 1, None);
    for id in [done, above, pending, na, failed] {
        assert!(catalog.begin(id, &ranker, fence.clone()));
    }
    assert!(catalog.settle(&ranker, scored(done, &fence, None, Some(0.6))));
    assert!(catalog.settle(&ranker, scored(above, &fence, None, Some(0.9))));
    assert!(catalog.settle(
        &ranker,
        scored(
            na,
            &fence,
            Some(EnricherItemState::NotApplicable {
                reason: "unsupported".into()
            }),
            None
        )
    ));
    assert!(catalog.settle(
        &ranker,
        scored(
            failed,
            &fence,
            Some(EnricherItemState::Failed {
                reason: "poison".into()
            }),
            None
        )
    ));
    let channel = "score:ranker:rank";
    let mut bindings = ScoreBindings {
        highlight: Some(channel.into()),
        place: Some(channel.into()),
        filters: BTreeMap::from([(channel.into(), ScoreFilter::Top(1))]),
    };
    let mut layout = LayoutPointOutput {
        item_id: above,
        position: [1.0, 2.0, 3.0],
        group: None,
        coordinate_labels: [None, None, None],
        mutable_position: true,
    };
    let item = catalog.item(above).unwrap();
    assert_eq!(
        catalog
            .point(item, &layout, bindings.highlight.as_deref())
            .score,
        Some(0.9)
    );
    let items: Vec<_> = catalog.items().collect();
    let filtered = bindings.filter(&items);
    assert_eq!(filtered[&pending], "Score pending");
    assert_eq!(filtered[&na], "Not applicable: unsupported");
    assert_eq!(filtered[&failed], "Failed: poison");
    assert_eq!(filtered[&done], "Outside top scores");
    assert!(!filtered.contains_key(&above));
    bindings
        .filters
        .insert(channel.into(), ScoreFilter::Threshold(0.7));
    assert_eq!(bindings.filter(&items)[&done], "Below score threshold");
    bindings.place(item, &mut layout, ScoreAxisPolicy::Axis);
    assert_eq!(layout.position, [1.0, 2.0, 3.0]);
    assert_eq!(
        bindings.axis_channel(ScoreAxisPolicy::Axis).as_deref(),
        Some(channel)
    );
    assert!(bindings
        .axis_channel(ScoreAxisPolicy::Unsupported)
        .is_none());
    bindings.place(item, &mut layout, ScoreAxisPolicy::Unsupported);
    assert_eq!(layout.position[2], 3.0);
    bindings.place(item, &mut layout, ScoreAxisPolicy::ZOverride);
    assert_eq!(layout.position, [1.0, 2.0, 0.9]);
    layout.mutable_position = false;
    layout.position[2] = 2.0;
    bindings.place(item, &mut layout, ScoreAxisPolicy::ZOverride);
    assert_eq!(layout.position[2], 0.9);
    assert!(layout.mutable_position);
}

#[test]
fn facet_columns_keep_stable_dictionary_and_explicit_nulls() {
    let mut catalog = Catalog::default();
    let owner = origin(0, "column");
    for index in 0..40 {
        let mut item = source(&format!("column:{index:02}"), None, vec![]);
        if index % 2 == 0 {
            item.facets
                .insert("std.category".into(), FacetValue::Text("a".into()));
            item.facets.insert("std.value".into(), FacetValue::Int(5));
        }
        catalog.upsert(&owner, item);
    }
    let items: Vec<_> = catalog.items().collect();
    let (large, attached) = columns(&items, &BTreeMap::new());
    assert!(matches!(
        &large[0],
        FacetColumn::Categorical {
            null_code: u32::MAX,
            len: 40,
            ..
        }
    ));
    assert!(matches!(&large[1], FacetColumn::NumericF32 { len: 40, .. }));
    assert_eq!(&attached[0].1[..8], &[0, 0, 0, 0, 255, 255, 255, 255]);
    assert!(f32::from_le_bytes(attached[1].1[4..8].try_into().unwrap()).is_nan());
    let (inline, _) = columns(&items[..2], &BTreeMap::new());
    assert!(
        matches!(&inline[0], FacetColumn::CategoricalInline { codes, null_code: u32::MAX, .. } if codes == &[0, u32::MAX])
    );
}

fn section(id: &str, widget: &str) -> Value {
    json!({"id": id, "label": id, "error": "arbitrary plugin error", "children": [
        {"kind":"text","id":widget,"label":"Input","value":"","submits":false,"persist":"view"},
        {"kind":"future_widget","id":format!("{widget}-future"),"arbitrary":{"preserved":true}},
    ]})
}

#[test]
fn section_errors_and_apply_drafts_stay_in_the_target_scope() {
    let a = PluginAlias::new("alpha").unwrap();
    let b = PluginAlias::new("beta").unwrap();
    let inputs = vec![
        PluginSectionInput {
            alias: a.clone(),
            sections: vec![section("first", "query"), section("second", "other")],
            submit_rejection: None,
            status: status(&a, PluginStatus::Error, Some("Offline")),
            extra_stats: vec![],
        },
        PluginSectionInput {
            alias: b.clone(),
            sections: vec![section("first", "query")],
            submit_rejection: None,
            status: None,
            extra_stats: vec![],
        },
    ];
    let layouts = BTreeMap::from([(GRID.into(), "Grid".into())]);
    let scores = BTreeSet::from(["score:alpha:rank".into()]);
    let values =
        ControlValues::from([("alpha::query".into(), ControlValue::Text("original".into()))]);
    let frame = LayoutProjectResult::default();
    let rejection = Rejection {
        section: "alpha::second".into(),
        message: "Invalid value".into(),
        clear_drafts: true,
    };
    let render = |rejection| {
        compose(PanelInput {
            layouts: &layouts,
            active_layout: GRID,
            frame: &frame,
            score_policy: ScoreAxisPolicy::Unsupported,
            scores: &scores,
            values: &values,
            plugins: inputs.clone(),
            rejection,
        })
        .unwrap()
    };
    let panel = render(Some(&rejection));
    assert_eq!(
        panel.submit_scope("alpha::__apply::second").unwrap(),
        ("alpha::second", BTreeSet::from(["alpha::other".into()]))
    );
    assert_eq!(
        panel.submit_scope("beta::__apply::first").unwrap(),
        ("beta::first", BTreeSet::from(["beta::query".into()]))
    );
    let wire = panel.wire();
    let sections = wire["widgets"][0]["sections"].as_array().unwrap();
    let find = |id| sections.iter().find(|section| section["id"] == id).unwrap();
    let score_controls = find("__scores")["children"].as_array().unwrap();
    let persist = |id: &str| {
        &score_controls
            .iter()
            .find(|control| control["id"] == id)
            .unwrap()["persist"]
    };
    assert_eq!(persist(HIGHLIGHT), "none");
    assert_eq!(persist(PLACE), "view");
    assert_eq!(persist(&filter_id("score:alpha:rank")), "view");
    assert_eq!(find("alpha::first")["badge"], "Error");
    assert_eq!(find("alpha::first")["children"][0]["kind"], "info");
    assert!(find("alpha::first").get("error").is_none());
    assert_eq!(find("alpha::second")["error"], "Invalid value");
    assert!(find("beta::first").get("error").is_none());
    assert_eq!(
        find("beta::first")["children"][1]["arbitrary"]["preserved"],
        true
    );
    assert!(panel.typed.clear_drafts);
    let clean = render(None);
    assert!(!clean.typed.clear_drafts);
    assert!(clean.typed.rejection().is_none());
    assert_eq!(panel.typed.revision, clean.typed.revision);
}
