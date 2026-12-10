use rustix::{fd, io, net};
use std::os::unix::ffi::OsStrExt;
use std::{env, fs, path};

/// Binds a `NOTIFY_SOCKET` datagram socket at `path` owned by `uid`/`gid`.
///
/// # Errors
///
/// Returns an error if the socket cannot be created, bound or chowned.
pub fn notify_socket(
    path: &path::Path,
    uid: rustix::fs::Uid,
    gid: rustix::fs::Gid,
) -> io::Result<fd::OwnedFd> {
    let _ = fs::remove_file(path);
    let fd = net::socket_with(
        net::AddressFamily::UNIX,
        net::SocketType::DGRAM,
        net::SocketFlags::CLOEXEC | net::SocketFlags::NONBLOCK,
        None,
    )?;
    net::bind(&fd, &net::SocketAddrUnix::new(path)?)?;
    rustix::fs::chown(path, Some(uid), Some(gid))?;
    rustix::fs::chmod(path, rustix::fs::Mode::from_raw_mode(0o600))?;
    net::sockopt::set_socket_passcred(&fd, true)?;
    Ok(fd)
}

/// Sends `message` to the service manager via `$NOTIFY_SOCKET`, if set.
///
/// # Errors
///
/// Returns an error if the socket cannot be reached.
pub fn notify(message: &[u8]) -> io::Result<()> {
    let Some(socket_path) = env::var_os("NOTIFY_SOCKET") else {
        return Ok(());
    };

    let address = socket_path.as_bytes().strip_prefix(b"@").map_or_else(
        || net::SocketAddrUnix::new(&socket_path),
        net::SocketAddrUnix::new_abstract_name,
    )?;
    let socket = net::socket(net::AddressFamily::UNIX, net::SocketType::DGRAM, None)?;
    net::connect(&socket, &address)?;
    net::send(&socket, message, net::SendFlags::empty())?;
    Ok(())
}
