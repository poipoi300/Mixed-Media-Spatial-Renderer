use spatial_plugin_catalog_inspector::Inspector;
use spatial_sdk::PluginServer;

fn main() -> spatial_sdk::Result<()> {
    let inspector = Inspector::default();
    PluginServer::new(inspector.clone())
        .with_http(inspector)
        .run()
}
