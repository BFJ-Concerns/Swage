//! Listener adoption after a Placed reply from the authenticated supervisor.

use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixListener;
use std::path::Path;

use swage_protocol::sandbox::worker::PrivateBridge;

/// Consume one SCM_RIGHTS descriptor from this lease. The expected directory
/// comes from the supervisor-issued placement ID. Failure closes the descriptor.
pub(crate) fn take_listener(
    descriptor: OwnedFd,
    placement_directory: &Path,
    bridge: PrivateBridge,
) -> io::Result<tokio::net::UnixListener> {
    let listener = UnixListener::from(descriptor);
    if socket_option(&listener, libc::SO_DOMAIN)? != libc::AF_UNIX
        || socket_option(&listener, libc::SO_TYPE)? != libc::SOCK_STREAM
        || socket_option(&listener, libc::SO_ACCEPTCONN)? != 1
        || listener.local_addr()?.as_pathname()
            != Some(placement_directory.join(bridge.socket_name()).as_path())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected the placement's {} listener", bridge.socket_name()),
        ));
    }
    listener.set_nonblocking(true)?;
    tokio::net::UnixListener::from_std(listener)
}

fn socket_option(socket: &impl AsFd, option: libc::c_int) -> io::Result<libc::c_int> {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of_val(&value) as libc::socklen_t;
    // SAFETY: these SOL_SOCKET options write a single int to the supplied buffer.
    let result = unsafe {
        libc::getsockopt(
            socket.as_fd().as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            (&raw mut value).cast(),
            &raw mut size,
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(value)
    }
}
