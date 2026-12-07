use spatial_plugin_dimensions::Dimensions;
use spatial_sdk::{PluginServer, Result};

fn main() -> Result<()> {
    PluginServer::new(Dimensions).with_layout(Dimensions).run()
}
