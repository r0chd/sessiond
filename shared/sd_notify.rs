use rustix::net;
use std::env;
use std::os::unix::ffi::OsStrExt;

pub fn notify(message: &[u8]) -> rustix::io::Result<()> {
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
