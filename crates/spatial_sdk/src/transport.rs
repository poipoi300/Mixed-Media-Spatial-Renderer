use std::env;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{ensure, Context};
use serde_json::json;

use crate::protocol::{write_json_rpc, RpcMessage, RpcNotification};
use crate::Result;

pub type Transport = (Box<dyn Read + Send>, Box<dyn Write + Send>);

pub fn connect_from_env() -> Result<Transport> {
    #[cfg(unix)]
    if let Some(fd) = env::var_os("SPATIAL_HOST_FD") {
        use std::os::fd::{AsRawFd, FromRawFd, RawFd};
        use std::os::unix::net::UnixStream;

        let fd: RawFd = fd.to_str().context("invalid SPATIAL_HOST_FD")?.parse()?;
        ensure!(fd > 2, "expected an inherited socket descriptor");
        // Duplicate and mark close-on-exec in the same operation. The inherited
        // descriptor is owned by this process and is closed after duplication.
        let socket_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
        if socket_fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        unsafe { libc::close(fd) };
        let socket = unsafe { UnixStream::from_raw_fd(socket_fd) };
        let mut socket_type: libc::c_int = 0;
        let mut size = std::mem::size_of_val(&socket_type) as libc::socklen_t;
        let status = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_TYPE,
                (&mut socket_type as *mut libc::c_int).cast(),
                &mut size,
            )
        };
        ensure!(
            status == 0 && socket_type == libc::SOCK_STREAM,
            "expected a stream socket"
        );
        socket
            .peer_addr()
            .context("expected a connected Unix socket")?;
        return Ok((Box::new(socket.try_clone()?), Box::new(socket)));
    }
    let addr = env::var("SPATIAL_HOST_ADDR")
        .context("missing SPATIAL_HOST_ADDR")?
        .parse()?;
    let token = env::var("SPATIAL_HOST_TOKEN").context("missing SPATIAL_HOST_TOKEN")?;
    let socket = connect_tcp(addr, &token)?;
    Ok((Box::new(socket.try_clone()?), Box::new(socket)))
}

/// Connect to a loopback listener and send authentication before reading from it.
pub fn connect_tcp(addr: SocketAddr, token: &str) -> Result<TcpStream> {
    ensure!(addr.ip().is_loopback(), "host address must be loopback");
    ensure!(!token.is_empty(), "host token must not be empty");
    let mut socket = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    socket.set_nodelay(true)?;
    write_json_rpc(
        &mut socket,
        &RpcMessage::Notification(RpcNotification::new(
            "plugin.auth",
            json!({ "token": token }),
        )),
    )?;
    Ok(socket)
}
