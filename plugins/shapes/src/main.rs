use spatial_plugin_shapes::Shapes;
use spatial_sdk::{PluginServer, Result};

fn main() -> Result<()> {
    PluginServer::new(Shapes::default())
        .with_layout(Shapes::default())
        .run()
}
