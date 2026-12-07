fn main() -> anyhow::Result<()> {
    spatial_luau_worker::run_lua_worker_from_args(&std::env::args().skip(1).collect::<Vec<_>>())
}
