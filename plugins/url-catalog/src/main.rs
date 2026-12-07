use spatial_plugin_url_catalog::UrlCatalogPlugin;
use spatial_sdk::{PluginIdentity, PluginServer};

fn main() -> spatial_sdk::Result<()> {
    let identity = PluginIdentity::from_env();
    let plugin = UrlCatalogPlugin::new();
    if !identity.data_dir.as_os_str().is_empty() {
        let _ = plugin.prepare_cache_dir(&identity.data_dir);
    }
    PluginServer::new(plugin.clone())
        .with_identity(identity)
        .with_source(plugin.clone())
        .with_action(plugin)
        .run()
}
