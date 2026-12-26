# Scene driver

The scene driver plays a scripted scene in a real viewer, on an invisible desk
of its own, and leaves pictures of what happened. Use it before handing over
anything that changes the 3D scene: a feature can pass its tests and still
look wrong the moment someone drags it.

```sh
python3 scripts/drive.py discover-drag              # one scene of tests/scenes
python3 scripts/drive.py --all                      # every scene
python3 scripts/drive.py --repeat 3 --load 8 search # the same result under load?
```

It builds the viewer and host first. `--binaries DIR` uses programs that are
already built, and `--gpu` draws on the graphics card instead of the processor.

It runs on Linux and needs `sway`, Mesa's lavapipe (`mesa-vulkan-drivers`), and
`ffmpeg` 4.4 or newer for scenes with videos. NumPy and Pillow are fetched with
`uv` when Python lacks them. It exits with 0 when every scene passed, 1 when
one failed, 2 for a mistake in a scene file, and 77 when a tool is missing.

## What a run leaves

Each run fills `target/scenes/<scene>/<time>/`:

- `summary.html`: the verdict, a contact sheet and every step. Open this one.
- `contact-sheet.png`: every capture in order. The pointer is drawn in, and
  whatever a failed check looked at has a frame around it.
- `captures/`: the captures at full size, without the pointer.
- `state.jsonl`: what the viewer said it showed, frame by frame.
- `summary.json` and the logs of the viewer, the host and the compositor.

## Isolation

Nothing a scene starts can reach your screen, speakers, catalogs or settings.
The display is a headless `sway` in a private folder, sound libraries are
pointed at nothing, and the catalog, settings and caches are made for the run
and deleted after it. The environment is built from nothing instead of cleaned.
The driver checks it before every process it starts, asks the compositor's
socket who is at the other end, and looks at what the process got once it
runs. If anything could lead outside, it refuses to go on. No process can gain
rights through a helper such as `pkexec`, and on Linux 6.2 or later the kernel
(Landlock) stops all of them from changing a file outside the run's folders.

## Scene files

A scene is a TOML file: what is there, then steps.

```toml
title = "A picture is selected and deselected"
size = [1120, 700]          # the window; this is the default

[fixture]
pictures = 6                # harbour, lantern, meadow, orchard, glacier, ...

[[steps]]
settle = true               # everything has loaded and nothing moves

[[steps]]
click = "picture:harbour.png"

[[steps]]
check = "selection.pictures == ['harbour.png']"
why = "A click selects the picture under it"

[[steps]]
sharp = "picture:harbour.png"
```

The `[fixture]` table takes `pictures`, `videos` (with their length in
`seconds`), `folders` (`{ trip = 5 }`), `items` (fills the catalog up to this
many), `review` (pictures waiting in Discover), `window` (the title of a small
application that `fixture-window` starts from the Windows page), `theme` and
`settings` (what `theme.json` and `media_settings.json` hold) and `camera` (as
`--camera`). Everything is drawn from `seed`, so it is the same on every run.

### Naming things

Steps aim at names, never at pixels:

| Name | What it is |
| --- | --- |
| `picture:harbour.png` | A catalog picture or video, by its file |
| `folder:trip`, `folder-tag:trip`, `folder-close:trip` | A closed folder, its tag, an open folder's close icon |
| `discover`, `discover-bar` | The Discover panel and its drag bar |
| `card:thistle`, `card-bar:thistle`, `card-return:thistle` | A popped-out card, its drag bar and its return button |
| `window:Notes`, `window-bar:Notes` | A live window and its drag bar |
| `window-edge:Notes/right`, `card-edge:thistle/top`, `discover-edge:top-left` | A side or corner that resizes it |
| `strip:clip-1.mp4/PlayPauseButton` | Part of a video's control strip |
| `gizmo:x`, `gizmo:y`, `gizmo:z` | An arrow of the move gizmo |
| `Resume`, `ToggleSearchPill` | A button, by its label or its `ViewerUiButton` |
| `tile:thistle`, `tile-picture:thistle` | A tile in Discover's Review, and the picture in it |

A step that aims at something in the world fails when the viewer says that
something else is under the pointer. `force = true` skips that.

### Steps

| Step | Options | What it does |
| --- | --- | --- |
| `move`, `click`, `double_click`, `press` | `at = [0.5, 0.1]`, `button`, `force` | `at` runs from the target's top left to its bottom right |
| `release` | | Lets go of what `press` or a held drag holds |
| `drag` | `to` or `by = [200, -40]`, `frames`, `hold`, `at` | `hold` keeps the button down at the end |
| `wheel = 3` | `on` | Turns the wheel; positive scrolls down |
| `look = [0, -200]` | `from`, `frames`, `until` | Turns the view with a right-drag |
| `fly = "w"` | `until` or `frames` | Holds the keys; `w+space` holds two |
| `key = "ctrl+z"`, `type = "text"` | | Presses keys |
| `wait = "..."` | `frames` | Waits until a condition holds |
| `settle = true` | | Waits until everything loaded, nothing moves and a paused video shows the frame for its time; `"view"` leaves out what still loads for later |
| `remember = "before"` | | Keeps the state, for later conditions |
| `capture = "name"` | `frames` | Takes a picture, or several consecutive frames |

Input is real: it goes through the compositor as a mouse's and keyboard's
does. Waits are for the viewer's state, and lengths are in frames. The viewer
runs with `--clock-step 16`, so each frame moves its clock by 16 ms however
long the machine took to draw it. The driver gives up on loading only when
nothing has changed for three minutes.

### Conditions

A condition is a short expression over the state log's sections: `window`,
`camera`, `pointer`, `selection`, `panels`, `search`, `videos`, `loading` and
`gizmo`, plus `app` (what the fixture window was given) and whatever
`remember` kept.

```toml
check = "pointer.owner == 'gizmo' and not selection.dragging"
check = "distance(thing('discover').at, thing('discover', before).at) < 0.01"
```

`thing(name)` has `at` and `distance` in world units, `corners` in window
pixels and `in_window`; `thing(name, before)` is what it was when remembered.
There are also `shown(name)`, `center(name)`, `tilt(name)` (how far it leans on
screen, in degrees), `distance(a, b)`, `len`, `abs`, `min` and `max`. About
something that is not there, a check fails and a wait goes on.

`pointer.owner` says who has the pointer, by the viewer's own decision: `ui`,
`menu`, `discover`, `discover-bar`, `card`, `card-bar`, `card-return`, `window`,
`window-bar`, `discover-edge`, `card-edge`, `window-edge`, `strip`, `gizmo`, `axis-gizmo`, `folder`, `folder-tag`,
`folder-close`, `picture`, `plugin`, `scene` for empty space, or `nobody`.
`pointer.under` lists everything along the pointer's ray, nearest first.

### Checks

Checks look at the state, or at the picture itself. Those that look at a
picture take a capture unless `in` names one.

| Check | Holds when |
| --- | --- |
| `check = "condition"` | The condition holds |
| `reachable = "window-bar:Notes"` | A press there would reach it, and not something in front of it |
| `sharp = "picture:harbour.png"` | The right picture is there in its own colours, with at least 80% of the fine detail a perfect renderer would show at that size. It may be up to about 1.5 pixels off its place |
| `readable = "Discover images"` | The text's contrast is at least 4.5:1 |
| `whole = "discover"` | No part of it is cut off by the window's edge; `margin` asks for room |
| `unchanged = ["before", "after"]` | The captures are the same, `within` one target and `ignoring` others |
| `changed = ["before", "after"]` | At least 1% of the pixels differ, with the same options, as in a playing video |
| `steady = "name"` | No pixel blinks in a capture of three frames or more; for a view that stands still, as fine lines shimmer while they move |

A known bug keeps its check, with `expect_failure` and the reason. The scene
then passes while the check fails, and fails once the bug is fixed, so that the
line gets removed.

## The viewer's side

Two options exist for the driver, and are off without it:

- `--state-log FILE` writes one JSON line per frame: its number, the clock,
  and every section that changed since the line before. The viewer never reads
  it back, so a script acts on the viewer only through its window.
- `--clock-step MILLISECONDS` moves the clock this far each frame, which waits
  for the graphics pipelines it needs, so what is in the log is also drawn.

A video has `seconds`, `playing`, and `current` once its picture is the one for
its `seconds`: after a jump that takes as long as decoding it does.

At most 64 pictures are listed, the nearest ones in view; `loading.in_view`
counts them all and `loading.missing` those without a texture. New kinds of
things in the world get their name in
[`state_log.rs`](../crates/spatial_viewer/src/state_log.rs), so that scenes can
aim at them.
