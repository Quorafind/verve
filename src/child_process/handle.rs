//! OS-level TCP socket and listener handle transfer across child-process IPC channels.
//!
//! Windows duplicates Winsock sockets for a target process via `WSADuplicateSocketW` and restores
//! them with `WSASocketW` over the existing named-pipe channel. Unix sends duplicated file
//! descriptors over the IPC `UnixStream` socketpair with `SCM_RIGHTS`.

use std::net::{TcpListener, TcpStream};

/// The Node handle type carried across an IPC message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HandleKind {
    TcpSocket,
    TcpServer,
}

impl HandleKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::TcpSocket => "tcp_socket",
            Self::TcpServer => "tcp_server",
        }
    }

    pub(crate) fn from_str(s: &str) -> Option<Self> {
        match s {
            "tcp_socket" => Some(Self::TcpSocket),
            "tcp_server" => Some(Self::TcpServer),
            _ => None,
        }
    }
}

/// Platform representation of an exported TCP socket/listener handle in transit.
pub(crate) enum ExportedHandle {
    #[cfg(windows)]
    ProtocolInfo(Vec<u8>),
    #[cfg(unix)]
    Fd(std::os::fd::OwnedFd),
}

/// A restored standard-library TCP handle ready to be registered in the receiving reactor.
pub(crate) enum RestoredHandle {
    Socket(TcpStream),
    Server(TcpListener),
}

#[cfg(windows)]
mod platform {
    use std::mem::{MaybeUninit, size_of};
    use std::net::{TcpListener, TcpStream};
    use std::os::windows::io::{AsRawSocket, FromRawSocket, RawSocket};

    use windows_sys::Win32::Networking::WinSock::{
        FROM_PROTOCOL_INFO, INVALID_SOCKET, SOCKET, WSA_FLAG_OVERLAPPED, WSADATA,
        WSADuplicateSocketW, WSAGetLastError, WSAPROTOCOL_INFOW, WSASocketW, WSAStartup,
    };

    use super::{ExportedHandle, HandleKind, RestoredHandle};

    fn ensure_winsock() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            let mut data = MaybeUninit::<WSADATA>::uninit();
            // SAFETY: WSAStartup initializes Winsock 2.2 into `data`.
            unsafe {
                let _ = WSAStartup(0x0202, data.as_mut_ptr());
            }
        });
    }

    fn duplicate_raw(raw: RawSocket, target_pid: u32) -> Result<ExportedHandle, String> {
        ensure_winsock();
        let mut info = MaybeUninit::<WSAPROTOCOL_INFOW>::zeroed();
        // SAFETY: `raw` is a live Winsock socket owned by the reactor; `info` is a valid output buffer.
        let rc = unsafe { WSADuplicateSocketW(raw as SOCKET, target_pid, info.as_mut_ptr()) };
        if rc != 0 {
            // SAFETY: WSAGetLastError has no preconditions.
            let err = unsafe { WSAGetLastError() };
            return Err(format!("WSADuplicateSocketW failed with WSA error {err}"));
        }
        // SAFETY: `WSADuplicateSocketW` succeeded and initialized `info`.
        let info = unsafe { info.assume_init() };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&info as *const WSAPROTOCOL_INFOW).cast::<u8>(),
                size_of::<WSAPROTOCOL_INFOW>(),
            )
        };
        Ok(ExportedHandle::ProtocolInfo(bytes.to_vec()))
    }

    pub(crate) fn export_stream(
        stream: &mio::net::TcpStream,
        target_pid: u32,
    ) -> Result<ExportedHandle, String> {
        duplicate_raw(stream.as_raw_socket(), target_pid)
    }

    pub(crate) fn export_listener(
        listener: &mio::net::TcpListener,
        target_pid: u32,
    ) -> Result<ExportedHandle, String> {
        duplicate_raw(listener.as_raw_socket(), target_pid)
    }

    pub(crate) fn restore_from_bytes(
        kind: HandleKind,
        bytes: &[u8],
    ) -> Result<RestoredHandle, String> {
        ensure_winsock();
        if bytes.len() != size_of::<WSAPROTOCOL_INFOW>() {
            return Err("invalid WSAPROTOCOL_INFOW payload length".to_owned());
        }
        let mut info = MaybeUninit::<WSAPROTOCOL_INFOW>::zeroed();
        // SAFETY: lengths match `size_of::<WSAPROTOCOL_INFOW>()`; copying raw bytes into MaybeUninit.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                info.as_mut_ptr().cast::<u8>(),
                bytes.len(),
            );
        }
        // SAFETY: `info` now holds the duplicated protocol info structure.
        let sock = unsafe {
            WSASocketW(
                FROM_PROTOCOL_INFO,
                FROM_PROTOCOL_INFO,
                FROM_PROTOCOL_INFO,
                info.as_ptr(),
                0,
                WSA_FLAG_OVERLAPPED,
            )
        };
        if sock == INVALID_SOCKET {
            // SAFETY: WSAGetLastError has no preconditions.
            let err = unsafe { WSAGetLastError() };
            return Err(format!("WSASocketW failed with WSA error {err}"));
        }
        let raw = sock as RawSocket;
        match kind {
            HandleKind::TcpSocket => {
                // SAFETY: `raw` is a newly created owned Winsock stream socket.
                let stream = unsafe { TcpStream::from_raw_socket(raw) };
                stream
                    .set_nonblocking(true)
                    .map_err(|e| format!("set_nonblocking: {e}"))?;
                Ok(RestoredHandle::Socket(stream))
            }
            HandleKind::TcpServer => {
                // SAFETY: `raw` is a newly created owned Winsock listening socket.
                let listener = unsafe { TcpListener::from_raw_socket(raw) };
                listener
                    .set_nonblocking(true)
                    .map_err(|e| format!("set_nonblocking: {e}"))?;
                Ok(RestoredHandle::Server(listener))
            }
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::io;
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};

    use super::{ExportedHandle, HandleKind, RestoredHandle};

    fn dup_fd(fd: RawFd) -> Result<ExportedHandle, String> {
        // SAFETY: `dup` duplicates a live kernel fd or returns -1 with errno.
        let new_fd = unsafe { libc::dup(fd) };
        if new_fd < 0 {
            return Err(format!("dup failed: {}", io::Error::last_os_error()));
        }
        // SAFETY: `fcntl` sets FD_CLOEXEC on our newly duplicated descriptor.
        unsafe {
            libc::fcntl(new_fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        // SAFETY: `new_fd` is owned exclusively here.
        Ok(ExportedHandle::Fd(unsafe { OwnedFd::from_raw_fd(new_fd) }))
    }

    pub(crate) fn export_stream(
        stream: &mio::net::TcpStream,
        _target_pid: u32,
    ) -> Result<ExportedHandle, String> {
        dup_fd(stream.as_raw_fd())
    }

    pub(crate) fn export_listener(
        listener: &mio::net::TcpListener,
        _target_pid: u32,
    ) -> Result<ExportedHandle, String> {
        dup_fd(listener.as_raw_fd())
    }

    pub(crate) fn restore_from_fd(kind: HandleKind, fd: OwnedFd) -> Result<RestoredHandle, String> {
        let raw = fd.into_raw_fd();
        match kind {
            HandleKind::TcpSocket => {
                // SAFETY: `raw` is an owned socket descriptor received via SCM_RIGHTS.
                let stream = unsafe { TcpStream::from_raw_fd(raw) };
                stream
                    .set_nonblocking(true)
                    .map_err(|e| format!("set_nonblocking: {e}"))?;
                Ok(RestoredHandle::Socket(stream))
            }
            HandleKind::TcpServer => {
                // SAFETY: `raw` is an owned listening socket descriptor received via SCM_RIGHTS.
                let listener = unsafe { TcpListener::from_raw_fd(raw) };
                listener
                    .set_nonblocking(true)
                    .map_err(|e| format!("set_nonblocking: {e}"))?;
                Ok(RestoredHandle::Server(listener))
            }
        }
    }

    /// Sends `bytes` along with `fd` over a Unix domain stream socket using `SCM_RIGHTS`.
    pub(crate) fn send_with_fd(sock_fd: RawFd, bytes: &[u8], fd: RawFd) -> io::Result<usize> {
        let mut iov = libc::iovec {
            iov_base: bytes.as_ptr().cast_mut().cast(),
            iov_len: bytes.len(),
        };
        let cmsg_space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) } as usize;
        let mut cmsg_buf = vec![0u8; cmsg_space];
        // SAFETY: msghdr and control buffer are valid for the duration of `sendmsg`.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cmsg_buf.as_mut_ptr().cast();
            msg.msg_controllen = cmsg_space as _;
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            if cmsg.is_null() {
                return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
            }
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
            std::ptr::copy_nonoverlapping(
                (&fd as *const RawFd).cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                std::mem::size_of::<RawFd>(),
            );
            let n = libc::sendmsg(sock_fd, &msg, 0);
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        }
    }

    /// Receives bytes and any attached `SCM_RIGHTS` descriptors from a Unix domain stream socket.
    pub(crate) fn recv_with_fds(
        sock_fd: RawFd,
        buf: &mut [u8],
    ) -> io::Result<(usize, Vec<OwnedFd>)> {
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        let cmsg_space =
            unsafe { libc::CMSG_SPACE((std::mem::size_of::<RawFd>() * 8) as u32) } as usize;
        let mut cmsg_buf = vec![0u8; cmsg_space];
        // SAFETY: msghdr and buffers remain valid for the duration of `recvmsg`.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cmsg_buf.as_mut_ptr().cast();
            msg.msg_controllen = cmsg_space as _;
            let n = libc::recvmsg(sock_fd, &mut msg, 0);
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut fds = Vec::new();
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let data_ptr = libc::CMSG_DATA(cmsg);
                    let hdr_len = data_ptr as usize - cmsg as usize;
                    let total_len = (*cmsg).cmsg_len as usize;
                    if total_len > hdr_len {
                        let count = (total_len - hdr_len) / std::mem::size_of::<RawFd>();
                        for i in 0..count {
                            let mut raw: RawFd = -1;
                            std::ptr::copy_nonoverlapping(
                                data_ptr.add(i * std::mem::size_of::<RawFd>()),
                                (&mut raw as *mut RawFd).cast::<u8>(),
                                std::mem::size_of::<RawFd>(),
                            );
                            if raw >= 0 {
                                libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC);
                                fds.push(OwnedFd::from_raw_fd(raw));
                            }
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
            Ok((n as usize, fds))
        }
    }
}

#[cfg(windows)]
pub(crate) use platform::restore_from_bytes;
pub(crate) use platform::{export_listener, export_stream};
#[cfg(unix)]
pub(crate) use platform::{recv_with_fds, restore_from_fd, send_with_fd};
