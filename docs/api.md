# The viewer API

The viewer renders the layout, media and controls that an HTTP server
describes. `crates/spatial_host` provides the plugin host and
`crates/spatial_api` holds the shared wire types.

From the repository root, build the host and bundled plugins. Run the host
and viewer in separate terminals using the same private token file.

```sh
cargo build --release -p spatial_host -p spatial-plugin-shapes -p spatial-plugin-dimensions -p spatial-plugin-url-catalog -p spatial-plugin-embeddings
cargo run --release -p spatial_host -- --port 8766 --plugins-dir plugins --write-token-file ./spatial.token
cargo run --release -p spatial_viewer -- --api http://127.0.0.1:8766 --api-token-file ./spatial.token
```

| Endpoint | Purpose |
|---|---|
| `GET /health` | `{"status": "ok"}` with optional `capabilities` |
| `POST /catalog/stream` | NDJSON snapshots; a server may send exactly one |
| `POST /projection` | one snapshot, for a control change |

Both POSTs take the same body. It contains the sources, every control value,
and the id of the control the user activated. A host with `dynamic_sources_v1`
takes ordered `sources` entries with `plugin_id`, `entry_id` and `config`.
Finite servers can use `roots` and `url_catalogs` and return a single snapshot.
A failed projection request returns a non-2xx status with an `{"error": "..."}`
body. The viewer can preserve the current scene. A server can also report a
control it could not honor in `panel.error` while returning a fallback snapshot.

JSON request bodies are capped at 16 MiB. Successful NDJSON responses from
`/catalog/stream` and `/plugins/install` send `Cache-Control: no-store` and
`X-Content-Type-Options: nosniff`.

### Optional catalog inspection

Build the bundled inspector with `cargo build --release -p spatial-plugin-catalog-inspector`
alongside the host. With `--plugins-dir plugins`, enable `builtin:catalog-inspector`
in Plugins or send an authenticated `POST /plugins/builtin%3Acatalog-inspector/enable`
with an empty JSON object. The inspector starts disabled. All its routes require
`X-Spatial-Token` and the host's usual request checks.

| Endpoint | Result |
|---|---|
| `GET /records` | A page of records in item-key order |
| `GET /records/<key>` | One record by percent-encoded item key, including raw facet values, scores, enricher states, and source provenance |
| `GET /catalog/summary` | Total records, counts by media type and source plugin, distinct value counts by facet key, and score channel names |
| `GET /search`, `POST /search` | A page of matching records with optional score ranking |

Pass `session_id` to select a live streaming catalog. With no session specified,
the inspector uses the most recently created active session. A missing session
or keyed item returns `404`. The inspector reads fresh pages from the selected
session, so concurrent probes, enrichment, or source updates can change results.
Inspection requests leave detached sessions on their normal expiration schedule.

Lists take `offset` (default 0) and `limit` (default 100, maximum 500).
The page's `total` counts matches before pagination. Filter with `media_type`,
`origin` (canonical plugin ID), `facet=key:value` (exact value or list member),
and `q` (case-insensitive substring of a key, path, or facet value).
Search also accepts `score_channel` and `min_score`. A channel sorts highest
scores first, with unscored records last and ties broken by item key.
`min_score` requires a channel and excludes unscored records.
For `POST /search`, a JSON object can supply these same fields and overrides
matching URL query parameters.

Set `upstreams` in the inspector's plugin configuration to enable
`GET` and `POST /proxy/<name>/...`. Enter one `prefix=base_url` rule per
line. For example, `/proxy/demo=https://example.com/api` sends
`/proxy/demo/results?q=tree` to `https://example.com/api/results?q=tree`.
The first matching prefix wins. Upstream URLs must use HTTP(S) and be covered
by the plugin's network permission. Forwarding sends the method, path suffix,
query, and POST body. It omits the original headers and disables redirects.
An empty configuration or unmatched proxy path returns `404`. An invalid
configuration clears forwarding rules and writes a warning to the plugin log.

Plugin manifests declare `http_routes` with a literal prefix and a list of
methods (`GET` and/or `POST`). Prefixes match whole path segments, with
the longest match winning and equal lengths ordered by canonical plugin ID.
Core routes and their namespaces are reserved. Plugin HTTP bodies are capped
at 1 MiB. Hosts send no HTTP headers to plugins. The `catalog_read`
permission enables the read-only `host.catalog_snapshot` callback. Its pages
include `session_id`, `total`, and `next_cursor`. Continue with the returned
session ID and cursor as `after`, or pass `item_key` to fetch one record.

**URL catalogs.** The bundled URL Catalog plugin ingests web pages through
`sources`. The legacy `url_catalogs` array describes the same kind of source.
Every field but `url` may be left out:

```json
{"url": "https://example.com/gallery/page/*", "search_depth": 1,
 "first_page": 1, "page_limit": 20,
 "save_videos_to_disk": false, "max_video_height": 720,
 "scroll_for_more": false}
```

- `url`: the start page. A `*` stands for a page number: try `first_page`,
  then each next integer, and stop at the first page that fails or shows
  nothing new, or after `page_limit` pages.
- `search_depth`: levels of same-site links to follow from each page; 0 reads
  only the page.
- `save_videos_to_disk`: save whole videos while fetching. Otherwise videos
  stream: the fetch keeps their thumbnails, and each plays from the web.
- `max_video_height`: the tallest video format to pick, for streaming and
  saving, in pixels; `null` takes the best available. Defaults to 720.
- `as_folder`: show the whole catalog as one folder, as the viewer does for
  pages browsed away from.
- `scroll_for_more`: the pages load more content as they scroll.

A web crawl can outlast a single request, so the host streams
heartbeats (`{"kind": "heartbeat"}`) while it has nothing new to send. It may
also send `{"kind": "progress", "message": "..."}` to say what it is doing
before anything can show; the viewer puts the message in the catalog screen's
status line.

**Web media.** A point a URL catalog fetched carries
`"web": {"source_url": "...", "streamed": false, "links_to": null}`. The
viewer offers such a point a download and its source address, and, when
`links_to` names the page a link's preview opens, to open that page as the
next catalog. A streamed video's `path` can be empty, with its optional
thumbnail in `face_path`. The media type, dimensions and duration describe
the video.

| Endpoint | Example body | Answer |
| --- | --- | --- |
| `POST /media/stream` | `{"point_key": "...", "session_id": "..."}` | `{"video": {"url": "...", "http_headers": [["Referer", "..."]]}, "audio": null}` |
| `POST /media/download` | `{"point_key": "...", "session_id": "...", "directory": "..."}` | `{"saved_path": "..."}` |

The routes accept `path` or `source_url` when no point key is available.
`/media/stream` resolves current playback addresses and gives the plugin up
to 120 seconds. It returns an optional separate audio input. A local file
answers with its readable path and no headers. `/media/download` saves a
copy in `directory` or uses the plugin's cache when the directory is omitted.
For local files with no destination the response contains the existing path.

Both routes return `{"error": "..."}` on failure.

| Status | Meaning |
| --- | --- |
| `400` | Malformed request or invalid field |
| `404` | Unknown or missing media target |
| `500` | Unexpected host error |
| `502` | Upstream or plugin media resolution failed |
| `504` | Media resolution timed out or was cancelled |

A snapshot answers with the points **and** the panel whose controls produced
them, so the pill always describes what is on screen:

```json
{"kind": "snapshot", "complete": true, "roots": ["..."],
 "panel": {"revision": 1, "summary": "Sphere  120 pts",
           "stats": [{"label": "shown", "value": "120 / 500"}],
           "error": null, "widgets": [ ... ]},
 "projection": {"axis_labels": ["Longitude", "Latitude", "Depth"],
                "total": 500, "points": [ ... ]}}
```

`axis_labels` is what the gizmo and billboard coordinate labels display — the
server names its own axes, so the viewer needs no notion of what produced the
layout.

A point may carry an optional `"score"` from 0.0 through 1.0. Omitting it
leaves that point unscored. A projection may also carry an optional
`"score_label"` string, which the viewer shows in the HUD while scores are
present. A synthetic query marker has `"media_type": "query"` and an empty
`"path": ""`. Viewers without dedicated marker support should skip file
decoding for this and other empty-path non-media markers.

**Positions are in cubes.** Every image fills a 1×1×1 cube, and a server lays
cubes out touching: neighbours one unit apart.

**Groups.** A point may name the group it belongs to, for example every image
sharing a coordinate value. The viewer shows a group of two or more images as
a folder, closed until the user opens it, and lays groups out itself so a
closed folder takes one cube and an open one its whole block:

- `key` names the group, and must stay the same across snapshots even when
  its rank changes.
- `index` is the group's slot along each axis, counting from 0 at the low
  end. Groups sharing a slot line up, and each slot is as wide as the widest
  thing the viewer shows in it.
- `offset` is the point's cube center relative to the center of its group's
  block.

`position` still gives the point's place with every group laid out whole, for
a client that does not lay groups out. A server without groups omits `group`,
and the viewer then uses `position` as sent.

```json
{"image_id": 7, "path": "...", "position": [2.0, -0.5, 0.0],
 "group": {"key": "2024-05-01", "index": [1, 0, 0], "offset": [0.0, -0.5, 0.0]},
 "media_type": "image", "coordinate_labels": ["2024-05-01", null, null]}
```

**Widgets.** Six kinds: `group` (nests, optionally collapsible), `select`,
`button`, `slider`, `text` and `toggle`. Each leaf carries an `id`, a `label`,
its current `value`, and optionally `detail` and `disabled`.

**`submits` is how a server declares its apply model.** Interacting with a
`submits: true` widget sends the request; a `submits: false` widget only
updates the viewer's local values until something else submits. So apply-on-
change is every widget submitting, and a submit-style form is a run of
non-submitting fields plus one submitting button. The pill marks any control
edited since the last submission, so an unsent form is never mistaken for
applied state.

**`revision`** changes only when the widget *structure* does — one added,
removed, reordered, or its kind changed. Values, stats, labels and errors move
freely without it. The viewer rebuilds its widget entities when it changes, so
a server that bumps it needlessly makes the panel flicker.

Two error paths, both needed: `panel.error` is the server rejecting the values
it was sent (the scene stays as it was), while `{"kind": "error", "message":
"..."}` ends a stream.

## Session streams

The server advertises supported extensions in the `capabilities` array from
`GET /health`. The client advertises its own support in `client_capabilities`
on the shared request body for `POST /catalog/stream` and `POST /projection`.
An omitted array means no extensions. Ignore unknown capability names and use
an extension when both sides advertise it.

| Capability | Wire behavior |
|---|---|
| `rootless` | Open a session with empty `roots` and `url_catalogs` |
| `point_keys` | Identify points with session-stable keys |
| `delta_stream` | Open a session and send incremental `delta` events |
| `session_load_control` | Cancel a load and explicitly re-ingest sources |
| `session_settlement_v1` | Report and acknowledge deferred control rejections |
| `dynamic_sources_v1` | Accept ordered plugin source entries and expose their schemas |
| `item_actions_v1` | Publish plugin actions and their item capability predicates |
| `media_rev` | Version display faces and primary media independently |
| `view_key` | Identify the active layout and its saved-view controls |
| `plugins_v1` | List, configure and manage plugins |
| `activity_events` | Report server work in `activity` events |
| `gpu_yield_ack` | Acknowledge GPU yield through `POST /viewport` |
| `trajectories` | Send paths in server cube space |
| `panel_layout_v2` | Send v2 panel widgets: sections, rows, grids, segmented controls, meters, local actions, and `submit_action` scopes |
| `theme_spec` | Send theme overrides in `panel.theme`; the client owns its themes and applies only what it recognizes |
| `axis_pole_labels` | Send per-end axis labels in `projection.axis_pole_labels` |
| `submit_seq` | Number session control submissions and report which ones the stream reflects |
| `session_viewport` | Accept camera reports through `POST /viewport` and page the session around the camera |

With `session_viewport`, a first page (`offset` 0) follows the camera when
its placed items do not fit. Synthetic points, such as a search marker, take
page slots first, so paging starts once the placed items exceed `limit` minus
the synthetic points. Items near the camera replace the farthest items on the
page through `delta` events in the same `coord_revision`. A replacement must
be clearly nearer than the item it evicts, so small camera movements at the
page edge leave the page unchanged. `nearest_point_key` keeps its item only
when that item is already on the page; a key the page no longer holds is
ignored rather than added back. A report counts only for the `coord_revision`
it names. Each new revision, including a return to an earlier arrangement,
starts again from the first items until a report for that revision arrives.
A page with a non-zero `offset` is not paged by the camera.

A theme override in `panel.theme` can select a viewer preset with `preset`.
Built-in choices are `basalt_tungsten` and `classic`. The viewer can also apply
server overrides over an already resolved user theme. Omitted and invalid
fields inherit from the chosen base. Numeric overrides outside their allowed
ranges produce warnings during resolution; values of the wrong type are
ignored without a warning. Opacity and strength values must be in 0–1
(including `axes.neg_label_lift`), pixel sizes in 0–48, meter dot pitch in
(0, 48], and meter dot rows in 1–8.

The contrast guard uses the lower WCAG ratio under premultiplied linear-light
and sRGB compositing and gradient interpolation. It also checks gradient
interiors, using conservative bounds for sRGB where the ratio varies.
General text is checked on HUD surfaces. The numeric readout and active
matrix colors are checked on the display glass over a black backing. When an
override fails a check, the viewer restores the base theme's value for that
color and reports a warning; the rest of the override still applies.

`axes.x`, `axes.y`, and `axes.z` set the axis colors. Labels are derived from
those colors when an axis changes. Optional `axes.x_label`, `axes.y_label`,
and `axes.z_label` colors must maintain 6.5:1 contrast against the gizmo halo
on both poles. A rejected label color produces a warning and keeps the base
label, or a label derived from the new axis color when that axis also
changes to a different color. A base label that an accepted
`axes.neg_label_lift` makes unreadable is also replaced by a derived one. An `axes.neg_label_lift` that leaves no readable negative label is
rejected with a warning.

### Sessions and fencing

Open a session on `POST /catalog/stream` with `session_id` omitted and
`stream_epoch` omitted or zero. The server assigns an opaque `session_id` and
sends it in the first `snapshot`. Send back that ID and the latest accepted
`stream_epoch` to resume the session or submit controls through
`POST /projection`. The server advances the epoch when a new stream replaces
the old one and sends a full snapshot to resynchronize it. In a session, the
stream carries the authoritative scene, panel, and score label. A projection
response can report a rejected control submission in `panel.error`.
A rejection can also sit on a section (`sections[].error`), and
`clear_drafts: true` tells the client to drop the rejected values instead of
keeping them for correction.

With `session_load_control`, `POST /catalog/cancel` takes
`{"session_id": "..."}` and stops that session's load. Open a stream with
`force_reload: true` to re-ingest the selected sources. Include the prior
session ID to replace that session as part of the reload. Source progress
and warnings arrive on the catalog stream.

With `session_settlement_v1`, an expired session returns `410` with
`error: "session_expired"`. Open a new session with the same sources and
controls. A live session too busy to reply returns `503` with
`error: "session_busy"`. Retry the request against the same session.
Deferred rejections appear in `submit_rejections` on snapshots and deltas
until the viewer sends their highest processed serial as `rejection_ack`
to `POST /viewport`.

With `submit_seq`, each session `POST /projection` carries a `submit_seq`
that increases for the life of the session. It is never reused, even across
epochs. Each later submission also carries the values of earlier ones still
unanswered. Session `snapshot` and `delta` events report `applied_submit_seq`,
the highest accepted `submit_seq` their state reflects. The server applies
submissions in order. A rejected submission does not advance it. An omitted
value, or zero, reports nothing new. The client keeps showing a submitted value
until an event reports its `submit_seq` applied, and then shows the event's
value, normalized or not. The `/projection` response only needs to report
rejections. A stale snapshot already in flight cannot revert an accepted
value, because its `applied_submit_seq` is too old to settle the submission.

Each session `snapshot` includes `session_id`, `stream_epoch` and
`coord_revision` alongside its usual fields. The coordinate revision
identifies the server's current coordinate frame. A frame change starts with
a full snapshot carrying a new revision. Apply deltas only when all three
fields match the accepted snapshot. Discard stale snapshots and activity
from earlier epochs. Viewport reports use the same three fields so the server
can discard stale reports. An omitted epoch or coordinate revision on a
snapshot decodes as zero.

Session snapshots and deltas report initial load completion through
`complete`. The session stays open for updates after the load completes.
During idle periods the server sends `heartbeat` events. Legacy clients can
receive a terminal `session_expired` event with the expired ID and a reason.
After a connection loss, the client can try to resume with its last
accepted session ID and epoch. A finite stream still ends with a snapshot
carrying `complete: true` or an `error` event. Ignore unknown event kinds
and continue reading the stream.

### Point identity and updates

With `point_keys`, `image_id` and `point_key` have a one-to-one mapping for
the life of the session, including across reconnects. Paths may change or be
shared by multiple points. A placeholder keeps its ID and key when it becomes
ready. Every `delta` upsert requires a `point_key`.

For media points, `path` holds the primary local file when available.
`face_path` can name a separate still used on the billboard. `media_rev`
tracks the display face, while `primary_rev` tracks the media used for
playback and file actions. A streamed video can carry a `face_label` for a
kind tile before it has a display face.

A point's `status` defaults to `ready`. Other statuses are `unexplored`,
`queued`, `generating`, and `failed`. Treat unfamiliar status strings as
`unknown`. A point whose status differs from `ready` may carry an empty
`path` and can be displayed without opening a media file.
`mutable_position` defaults to `false`. A server can move a placeholder or
a point with `mutable_position: true` within the same coordinate revision.
Omit optional non-nullable fields (`status`, `mutable_position`, and snapshot
`trajectories`) when unused rather than sending `null`.

A `delta` requires the snapshot's fencing fields (`session_id`, `stream_epoch`,
`coord_revision`) and carries the following optional updates.

| Field | Effect |
|---|---|
| `upserts` | Insert or replace full points by `point_key` |
| `removals` | Remove points by `point_key` |
| `panel` | A panel object replaces the full panel. Omission or `null` retains it |
| `score_label` | A string sets the label, `null` clears it, and omission retains it |
| `trajectories` | An array replaces all paths, including `[]` to clear them. Omission or `null` retains them |

A snapshot carries the full `trajectories` list, which defaults to empty.
Each path has an `id`, optional `label`, and an ordered list of `points`
as `[x, y, z]` triplets in server cube space. The points default to an empty
list. `active` marks the current path and defaults to false. Optional
`color` is an `[r, g, b, a]` array with components from 0 through 1.

### Activity and viewport reporting

An `activity` event requires `session_id`, `stream_epoch`, and `seq`.
Its `seq` starts at `1` in each epoch and increases monotonically (`0` is
reserved in `POST /viewport`'s `yield_ack_seq` to mean no acknowledgement yet).
`busy_local_gpu` signals work on a local GPU, and `local_gpu_shared` indicates
that the viewer also uses that GPU. Optional `evict_to_mib` requests a temporary
texture budget in MiB. `active_jobs` is the number of jobs in progress, and
optional `message` is display text. When a new stream epoch opens while local
GPU work is still active, the server sends an `activity` event immediately after
the initial resync `snapshot`; otherwise the viewer clears server-driven yield
and restores its normal session ceiling.

`POST /viewport` accepts a JSON report and returns a 2xx response. Include
the latest `session_id`, `stream_epoch` and `coord_revision`. An expired
session returns `410`. The bundled host fences both acknowledgements by
session epoch. A layout change during delivery keeps them valid.

| Field | Meaning |
|---|---|
| `position_cube` | Camera position as `[x, y, z]` in server cube space |
| `forward` | Camera's unit direction vector in the same space |
| `speed` | Camera speed in cubes per second |
| `active` | Whether the viewer is active |
| `request_around_camera` | Explicit request for work around the camera: queued file reads and enrichment move to the items nearest `position_cube` |
| `nearest_point_key` | Optional key of the nearest point; with `session_viewport` it keeps that point on the page only while the point is already there |
| `rejection_ack` | Highest deferred rejection serial processed, or zero |
| `yield_ack_seq` | Latest activity sequence acknowledged for this epoch, or zero before an acknowledgement |
| `yielded` | Whether the viewer is currently yielding GPU resources |
| `effective_budget_bytes` | Current effective viewer texture budget in bytes |

The viewer opens a rootless session on startup when the server offers it.
The Billboards panel sets the active texture VRAM budget (`--texture-budget-mib`,
6144 MiB by default). When `--session-vram-budget-mib` is passed, session mode
also caps the budget at that ceiling.
A shared-device activity request can temporarily lower this ceiling to zero.
The viewer reports its actual ceiling and acknowledges the request after
poster decodes have drained and the resident cache fits. A disconnected
stream keeps the last enforced ceiling while it reconnects.

The viewer sends camera updates and shows **Request work around the camera**
only with a server advertising `session_viewport`. Without it, the viewer
posts to `/viewport` only when an acknowledgement is due. Session bindings also
include manual GPU yield (`Y`), waypoint playback (`T`), next and previous
waypoint (`.` and `,`), and waypoint recording (`B`) when the panel offers a
`record_waypoint` control.

The [v1 wire fixtures](fixtures/v1/wire/) include both finite and session
payloads.

## Embedding search

The embedding server also provides `POST /search`. Send the folder roots
and a text query, with an optional hit limit.

```json
{"roots": ["/media"], "query": "sunset", "limit": 50}
```

An omitted or zero `limit` uses 50. The response is an array of hits with
`path` and `score`, plus `page`, `box` and `time_range` when supplied by
the index. Scores range from 0.0 through 1.0.
