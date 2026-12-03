//! One listening descriptor per supervisor handoff.

use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr;

use tokio::io::Interest;
use tokio::net::UnixStream;

/// The byte accompanying SCM_RIGHTS on the supervisor's stream.
const LISTENER: u8 = b'L';
const POLICY_DIRECTORY: u8 = b'P';
const CODEX_RELAY: u8 = b'C';

// The kernel aligns cmsghdr to a machine word. Leave room for a second
// descriptor so a malformed offer can be received and closed.
const CONTROL_WORDS: usize = 8;

pub async fn receive(supervisor: &UnixStream) -> io::Result<OwnedFd> {
    receive_marked(supervisor, LISTENER).await
}

pub(super) async fn receive_policy_directory(supervisor: &UnixStream) -> io::Result<OwnedFd> {
    receive_marked(supervisor, POLICY_DIRECTORY).await
}

pub(super) async fn receive_codex_relay(supervisor: &UnixStream) -> io::Result<OwnedFd> {
    receive_marked(supervisor, CODEX_RELAY).await
}

pub(super) async fn send_codex_relay(
    socket: &UnixStream,
    listener: &impl AsRawFd,
) -> io::Result<()> {
    socket
        .async_io(Interest::WRITABLE, || {
            send_once(socket.as_raw_fd(), CODEX_RELAY, &[listener.as_raw_fd()])
        })
        .await
}

async fn receive_marked(supervisor: &UnixStream, marker: u8) -> io::Result<OwnedFd> {
    supervisor
        .async_io(Interest::READABLE, || {
            receive_once(supervisor.as_raw_fd(), marker)
        })
        .await
}

fn receive_once(socket: RawFd, marker: u8) -> io::Result<OwnedFd> {
    let mut byte = 0_u8;
    let mut payload = libc::iovec {
        iov_base: (&raw mut byte).cast(),
        iov_len: 1,
    };
    let mut control = [0_usize; CONTROL_WORDS];
    // SAFETY: zero is a valid initial value for all members of msghdr.
    let mut message: libc::msghdr = unsafe { zeroed() };
    message.msg_iov = &raw mut payload;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = size_of::<[usize; CONTROL_WORDS]>();

    // SAFETY: message points to an iovec and auxiliary buffer valid for the
    // duration of recvmsg. The received descriptors are installed CLOEXEC.
    let length = unsafe { libc::recvmsg(socket, &raw mut message, libc::MSG_CMSG_CLOEXEC) };
    if length < 0 {
        return Err(io::Error::last_os_error());
    }
    if length == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "supervisor closed before handing over its descriptor",
        ));
    }

    let mut descriptors = Vec::new();
    let mut unexpected_control = false;
    // SAFETY: the kernel populated the ancillary records in the aligned
    // control buffer. CMSG_NXTHDR bounds traversal to that buffer.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&raw const message);
        let empty_len = libc::CMSG_LEN(0) as usize;
        while !header.is_null() {
            let control_message = &*header;
            if control_message.cmsg_level == libc::SOL_SOCKET
                && control_message.cmsg_type == libc::SCM_RIGHTS
            {
                let count = (control_message.cmsg_len - empty_len) / size_of::<RawFd>();
                let data = libc::CMSG_DATA(header).cast::<RawFd>();
                for index in 0..count {
                    descriptors.push(OwnedFd::from_raw_fd(ptr::read_unaligned(data.add(index))));
                }
            } else {
                unexpected_control = true;
            }
            header = libc::CMSG_NXTHDR(&raw const message, header);
        }
    }

    if byte != marker
        || unexpected_control
        || message.msg_flags & (libc::MSG_CTRUNC | libc::MSG_TRUNC) != 0
        || descriptors.len() != 1
    {
        // All the descriptors received above are closed on this error path.
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected one marked descriptor from the supervisor",
        ));
    }
    descriptors
        .pop()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing supervisor descriptor"))
}

pub(super) async fn send(socket: &UnixStream, listener: &impl AsRawFd) -> io::Result<()> {
    socket
        .async_io(Interest::WRITABLE, || {
            send_once(socket.as_raw_fd(), LISTENER, &[listener.as_raw_fd()])
        })
        .await
}

pub(super) async fn send_policy_directory(
    socket: &UnixStream,
    directory: &impl AsRawFd,
) -> io::Result<()> {
    socket
        .async_io(Interest::WRITABLE, || {
            send_once(
                socket.as_raw_fd(),
                POLICY_DIRECTORY,
                &[directory.as_raw_fd()],
            )
        })
        .await
}

fn send_once(socket: RawFd, marker: u8, descriptors: &[RawFd]) -> io::Result<()> {
    let mut marker = marker;
    let mut payload = libc::iovec {
        iov_base: (&raw mut marker).cast(),
        iov_len: 1,
    };
    let mut control = [0_usize; CONTROL_WORDS];
    let descriptor_bytes = u32::try_from(size_of_val(descriptors)).map_err(io::Error::other)?;
    // SAFETY: zero is valid for msghdr. The ancillary buffer is suitably
    // aligned and large enough for one listening descriptor.
    let mut message: libc::msghdr = unsafe { zeroed() };
    message.msg_iov = &raw mut payload;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    unsafe {
        message.msg_controllen = libc::CMSG_SPACE(descriptor_bytes) as usize;
        if message.msg_controllen > size_of_val(&control) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too many descriptors",
            ));
        }
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(descriptor_bytes) as usize;
        ptr::copy_nonoverlapping(
            descriptors.as_ptr().cast::<u8>(),
            libc::CMSG_DATA(header),
            descriptor_bytes as usize,
        );
        if libc::sendmsg(socket, &raw const message, libc::MSG_NOSIGNAL) != 1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn a_policy_directory_has_its_own_descriptor_marker() {
        let (supervisor, gateway) = UnixStream::pair().unwrap();
        let directory = std::fs::File::open(".").unwrap();
        send_policy_directory(&supervisor, &directory)
            .await
            .unwrap();
        let error = receive(&gateway).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        send_policy_directory(&supervisor, &directory)
            .await
            .unwrap();
        let received = std::fs::File::from(receive_policy_directory(&gateway).await.unwrap());
        assert!(received.metadata().unwrap().is_dir());
    }

    #[tokio::test]
    async fn receives_a_cloexec_duplicate_and_keeps_the_origin_reserved() {
        let (supervisor, gateway) = UnixStream::pair().unwrap();
        let reserved = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = reserved.local_addr().unwrap();
        send_once(supervisor.as_raw_fd(), LISTENER, &[reserved.as_raw_fd()]).unwrap();
        let received = receive(&gateway).await.unwrap();
        // SAFETY: the descriptor is valid through the borrow.
        let flags = unsafe { libc::fcntl(received.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
        let generation = TcpListener::from(received);
        assert_eq!(generation.local_addr().unwrap(), address);
        drop(generation);
        assert_eq!(
            TcpListener::bind(address).unwrap_err().kind(),
            io::ErrorKind::AddrInUse
        );

        send_once(supervisor.as_raw_fd(), LISTENER, &[reserved.as_raw_fd()]).unwrap();
        let replacement = TcpListener::from(receive(&gateway).await.unwrap());
        assert_eq!(replacement.local_addr().unwrap(), address);
    }

    #[tokio::test]
    async fn refuses_missing_extra_and_mislabeled_descriptors() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let fd = listener.as_raw_fd();
        for (marker, descriptors) in [(LISTENER, vec![fd, fd]), (b'?', vec![fd])] {
            let (supervisor, gateway) = UnixStream::pair().unwrap();
            send_once(supervisor.as_raw_fd(), marker, &descriptors).unwrap();
            assert_eq!(
                receive(&gateway).await.unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }

        let (mut supervisor, gateway) = UnixStream::pair().unwrap();
        supervisor.write_all(&[LISTENER]).await.unwrap();
        assert_eq!(
            receive(&gateway).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        drop(supervisor);
        assert_eq!(
            receive(&gateway).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
}
