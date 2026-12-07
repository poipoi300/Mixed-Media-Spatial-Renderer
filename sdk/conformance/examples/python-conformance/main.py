"""Full Python conformance fixture plugin (enricher, layout, cancel, poison)."""

from __future__ import annotations

import math
import os

from spatial_plugin import (
    Accept,
    LayoutPointOutput,
    LayoutProjectResult,
    Plugin,
)

plugin = Plugin(plugin_id="python-conformance", alias="pyconf", version="0.1.0")
state: dict[str, object] = {"config_rev": 0}


@plugin.configure
def on_configure(cfg):
    state["config_rev"] = cfg.config_rev
    state["settings"] = dict(cfg.settings)


@plugin.enricher(
    "conformance",
    accepts=[Accept(role="primary", mime=["image/*"], access="file_path")],
    provides=["score:aspect", "python-conformance.tag"],
)
def enrich(batch, cancel):
    if batch.control_values.get("poison") is True:
        os._exit(42)

    sleep_ms = float(batch.control_values.get("sleep_ms", 0) or 0)
    if sleep_ms > 0 and cancel.wait(timeout=sleep_ms / 1000.0):
        cancel.raise_if_cancelled()

    for item in batch.items:
        cancel.raise_if_cancelled()
        if item.item_key == "poison:crash":
            os._exit(42)
        if item.repr.width and item.repr.height and item.repr.height > 0:
            aspect = float(item.repr.width) / float(item.repr.height)
            yield item.result(
                attributes={"tag": "measured"},
                scores={"aspect": aspect},
            )
        else:
            yield item.result(state="n/a", reason="missing dimensions")


@plugin.layout("conformance", label="Conformance Grid", score_axis="z_override")
def project(params):
    xs = params.numeric_column("std.x")
    cats = params.categorical_column("conformance.group")
    points: list[LayoutPointOutput] = []
    for idx, item_id in enumerate(params.item_ids):
        x = xs[idx] if xs is not None and not math.isnan(xs[idx]) else float(idx)
        y = 1.0 if (cats is not None and cats[idx] is not None) else 0.0
        label = cats[idx] if cats is not None else None
        points.append(
            LayoutPointOutput(
                item_id=item_id,
                position=(x, y, 0.0),
                coordinate_labels=(f"{x:.2f}", label, None),
            )
        )
    return LayoutProjectResult(
        frame_id="conformance-v1",
        axis_labels=("X", "Group", None),
        points=points,
        summary=f"{len(points)} items",
    )


if __name__ == "__main__":
    plugin.run()
