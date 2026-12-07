# spatial-plugin-sdk

Zero-dependency Python 3.12+ SDK for building out-of-process plugins for
Mixed-Media-Spatial-Renderer.

## Quick start

```python
from spatial_plugin import Accept, Plugin

plugin = Plugin()


@plugin.enricher(
    "exif",
    accepts=[Accept(role="primary", mime=["image/jpeg"], access="file_path")],
    provides=["exif-camera.model"],
)
def enrich(batch):
    for item in batch.items:
        yield item.result(attributes={"model": "example"})


plugin.run()
```
