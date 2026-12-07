use std::fs;
use std::io::Write;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use spatial_host::server::Host;

const HELP: &str = "Usage: spatial_host [--host HOST] [--port PORT] [--state-dir DIR]
                    [--plugins-dir DIR] [--path-plugin DIR]...
                    [--token TOKEN | --token-file FILE] [--write-token-file FILE]";

struct Options {
    host: String,
    port: u16,
    state_dir: PathBuf,
    plugins_dir: Option<PathBuf>,
    paths: Vec<PathBuf>,
    token: Option<String>,
    token_file: Option<PathBuf>,
    write_token_file: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        let state_dir = dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("spatial-host");
        Self {
            host: "127.0.0.1".into(),
            port: 8765,
            state_dir,
            plugins_dir: None,
            paths: Vec::new(),
            token: None,
            token_file: None,
            write_token_file: None,
        }
    }
}

fn options(args: impl IntoIterator<Item = String>) -> Result<Option<Options>> {
    let mut options = Options::default();
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        if matches!(flag.as_str(), "-h" | "--help") {
            return Ok(None);
        }
        let value = || format!("Missing value for {flag}");
        match flag.as_str() {
            "--host" => options.host = args.next().with_context(value)?,
            "--port" => {
                options.port = args
                    .next()
                    .with_context(value)?
                    .parse()
                    .context("Invalid port")?
            }
            "--state-dir" => options.state_dir = args.next().with_context(value)?.into(),
            "--plugins-dir" => options.plugins_dir = Some(args.next().with_context(value)?.into()),
            "--path-plugin" => options.paths.push(args.next().with_context(value)?.into()),
            "--token" => options.token = Some(args.next().with_context(value)?),
            "--token-file" => options.token_file = Some(args.next().with_context(value)?.into()),
            "--write-token-file" => {
                options.write_token_file = Some(args.next().with_context(value)?.into())
            }
            _ => bail!("Unknown option {flag}"),
        }
    }
    if options.token.is_some() && options.token_file.is_some() {
        bail!("Use either --token or --token-file");
    }
    Ok(Some(options))
}

fn write_token_file(path: &Path, token: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    writeln!(file, "{token}")?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().is_some_and(|arg| arg == "--lua-worker") {
        args.next();
        let worker_args: Vec<String> = args.collect();
        return spatial_luau_worker::run_lua_worker_from_args(&worker_args);
    }
    let Some(options) = options(args)? else {
        println!("{HELP}");
        return Ok(());
    };
    let token = if let Some(token) = options.token {
        token
    } else if let Some(file) = options.token_file {
        fs::read_to_string(file)?.trim().to_owned()
    } else {
        spatial_host::generate_token()?
    };
    let host = Arc::new(Host::new(
        token.clone(),
        &options.state_dir,
        options.plugins_dir.as_deref(),
        &options.paths,
    )?);
    let listen: SocketAddr = (options.host.as_str(), options.port)
        .to_socket_addrs()?
        .next()
        .context("Host did not resolve to a listen address")?;
    let server = tiny_http::Server::http(listen).map_err(|error| anyhow::anyhow!(error))?;
    let listen = server
        .server_addr()
        .to_ip()
        .context("Expected a TCP listener")?;
    if let Some(path) = options.write_token_file {
        write_token_file(&path, &token)?;
    } else if !std::env::args().any(|argument| argument == "--token" || argument == "--token-file")
    {
        write_token_file(&options.state_dir.join("host.token"), &token)?;
    }
    eprintln!("Spatial host listening on http://{listen}");
    host.serve(&server, listen);
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn generated_token_file_is_private() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("token");
        let token = spatial_host::generate_token().unwrap();
        write_token_file(&file, &token).unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_to_string(file).unwrap().trim(), token);
    }
}
