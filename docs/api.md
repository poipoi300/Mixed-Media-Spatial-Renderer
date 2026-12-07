# The viewer API

The viewer holds no knowledge of what its data means: it renders whatever an
HTTP server describes. This is that contract. `crates/shape_api` is a complete,
small reference implementation, and `crates/spatial_api` holds the shared
wire types.

Three endpoints define the base viewer API. The reference server in
`crates/shape_api` arranges a folder of media into 3D shapes:

```powershell
cargo run --release -p shape_api -- --port 8766
cargo run --release -p spatial_viewer -- --api http://127.0.0.1:8766
```

| Endpoint | Purpose |
|---|---|
| `GET /health` | `{"status": "ok"}` with optional `capabilities` |
| `POST /catalog/stream` | NDJSON snapshots; a server may send exactly one |
| `POST /projection` | one snapshot, for a control change |

Both POSTs take the same body: the folder roots the start menu picked, the URL
catalogs it lists, every control value, and the id of the control the user
activated (which is what distinguishes a button press from a value change).
Servers without `session_viewport` keep no per-client state, so a reconnect
cannot desynchronize. A failed projection request returns a non-2xx status
with an `{"error": "..."}` body, so the viewer can preserve the current scene.
A server can report a control it could not honor in `panel.error` while
returning a valid fallback snapshot.

**URL catalogs.** `url_catalogs` lists web pages to show beside the roots. A
server without URL support ignores the field; one with it downloads their
media during `/catalog/stream` (a `/projection` never fetches, since a fetch
outlasts a request). Every field but `url` may be left out:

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

`crates/url_catalog` implements all of it, as a library and as a command-line
tool for servers in other languages, and `crates/shape_api` uses it. A fetch
easily outlasts the viewer's 30-second read timeout, so a server streams
heartbeats (`{"kind": "heartbeat"}`) while it has nothing new to send. It may
also send `{"kind": "progress", "message": "..."}` to say what it is doing
before anything can show; the viewer puts the message in the catalog screen's
status line.

**Web media.** A point a URL catalog fetched carries
`"web": {"source_url": "...", "streamed": false, "links_to": null}`. The
viewer offers such a point a download and its source address, and, when
`links_to` names the page a link's preview opens, to open that page as the
next catalog. A streamed video (`"streamed":
true`) has only its thumbnail at `path`; `media_type`, `width`, `height` and
`duration_seconds` describe the video. Two more endpoints act on web media,
each naming the point by `path` and refusing (404) any path the server did
not fetch:

| Endpoint | Body | Answer |
| --- | --- | --- |
| `POST /media/stream` | `{"path": "..."}` | `{"video": {"url": "...", "http_headers": [["Referer", "..."]]}, "audio": null}` |
| `POST /media/download` | `{"path": "...", "directory": "..."}` | `{"saved_path": "..."}` |

`/media/stream` answers where the video plays from right now (stream
addresses expire, so the viewer asks when it first plays one), with the
headers its host expects; `audio` is set when the site serves sound apart
from the picture. A video saved earlier answers with its local path and no
headers. `/media/download` saves a copy under `directory`, in a folder per
site, or in the server's catalog cache when `directory` is `null`, and
answers once it is saved; a streamed video downloads whole. Errors answer
with a non-2xx status and `{"error": "..."}` (or FastAPI's `{"detail":
"..."}`).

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
| `session_viewport` | Keep a session across requests and accept `POST /viewport` |
| `rootless` | Open a session with empty `roots` and `url_catalogs` |
| `point_keys` | Identify points with session-stable keys |
| `delta_stream` | Send incremental `delta` events |
| `activity_events` | Report server work in `activity` events |
| `gpu_yield_ack` | Acknowledge GPU yield through `POST /viewport` |
| `trajectories` | Send paths in server cube space |
| `panel_layout_v2` | Send v2 panel widgets: sections, rows, grids, segmented controls, meters, local actions, and `submit_action` scopes |
| `theme_spec` | Send theme overrides in `panel.theme`; the client owns its themes and applies only what it recognizes |
| `axis_pole_labels` | Send per-end axis labels in `projection.axis_pole_labels` |
| `submit_seq` | Number session control submissions and report which ones the stream reflects |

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

Session snapshots use `complete: false` to keep the stream open. During idle
periods the server sends `heartbeat` events before the read timeout. A
`session_expired` event carries the expired `session_id` and a `reason`.
It ends the stream, and the client can open a new session without the expired
ID. After a connection loss, the client can try to resume with its last
accepted session ID and epoch. A finite stream still ends with a snapshot
carrying `complete: true` or an `error` event. Ignore unknown event kinds
and continue reading the stream.

### Point identity and updates

With `point_keys`, `image_id` and `point_key` have a one-to-one mapping for
the life of the session, including across reconnects. Paths may change or be
shared by multiple points. A placeholder keeps its ID and key when it becomes
ready. Every `delta` upsert requires a `point_key`.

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

`POST /viewport` sends a JSON report and expects `204 No Content` (or any 2xx
response, with optional body ignored) when accepted or silently discarded as
stale, or `409 Conflict` with `{"error": "..."}` when the server rejects a stale
revision or expired session. Include the current `session_id`, `stream_epoch`,
and `coord_revision`, plus the following fields.

| Field | Meaning |
|---|---|
| `position_cube` | Camera position as `[x, y, z]` in server cube space |
| `forward` | Camera's unit direction vector in the same space |
| `speed` | Camera speed in cubes per second |
| `active` | Whether the viewer is active |
| `request_around_camera` | Explicit request for work around the camera |
| `nearest_point_key` | Optional key of the nearest point |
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

The viewer reports camera motion at most four times per second. It requests
work around the camera once per stationary period after 400 ms, or
immediately when the **Request work around the camera** action is pressed
(`G` by default). Session bindings also include manual GPU yield (`Y`),
waypoint playback (`T`), next and previous waypoint (`.` and `,`), and
waypoint recording (`B`) when the panel offers a `record_waypoint` control.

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
