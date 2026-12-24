//! `fs`'s file descriptors: the number `openSync` answers stands for a file kept open here, and
//! `readSync`, `writeSync`, `fstatSync` and `closeSync` take it. A file only an overlay holds is
//! its bytes kept here for as long as the descriptor is — a packed file has no descriptor of the
//! system's to read — and everything else is the disk's own.
//!
//! Descriptors 0, 1 and 2 are the process's own standard streams in a realm that is a process
//! (`verve run`): `readFileSync(0)` reads what was piped in, `writeSync(1, …)` writes to standard
//! output as it is given, with no line made of it. A realm that is not a process has no input
//! to read, and what it writes to 1 and 2 goes to its console.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::rc::Rc;

use boa_engine::{Context, JsError, JsResult, JsValue};

use crate::native::coded_error;
use crate::vfs;

use super::{code_of, description, error_with_message, fs_error, io_error, sys};

/// An open file: the disk's, an overlay's bytes kept here, or one of the process's standard
/// streams (0, 1, 2) in a realm that is a process.
pub(crate) enum Handle {
    Disk(File),
    Overlay {
        bytes: Vec<u8>,
        position: u64,
        meta: vfs::Metadata,
    },
    Std(i32),
}

impl Handle {
    pub(super) fn read_into(
        &mut self,
        into: &mut [u8],
        position: Option<u64>,
    ) -> std::io::Result<usize> {
        match self {
            Self::Disk(file) => read_at(file, into, position),
            Self::Std(fd) => std_read(*fd, into, position),
            Self::Overlay {
                bytes,
                position: at,
                ..
            } => {
                let start = (position.unwrap_or(*at) as usize).min(bytes.len());
                let end = (start + into.len()).min(bytes.len());
                into[..end - start].copy_from_slice(&bytes[start..end]);
                if position.is_none() {
                    *at = end as u64;
                }
                Ok(end - start)
            }
        }
    }

    /// Writes `bytes` at `position`, or where the file is; answers how many were written.
    pub(super) fn write_at(
        &mut self,
        bytes: &[u8],
        position: Option<u64>,
    ) -> std::io::Result<usize> {
        match self {
            Self::Disk(file) => write_at(file, bytes, position),
            Self::Std(fd) => std_write(*fd, bytes, position),
            // An overlay's files are read-only: `Overlay::write_denied` refuses the write before
            // a descriptor to one is opened.
            Self::Overlay { .. } => Err(std::io::Error::from(std::io::ErrorKind::Unsupported)),
        }
    }

    pub(super) fn read_to_end(&mut self) -> std::io::Result<Vec<u8>> {
        match self {
            Self::Disk(file) => {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                Ok(bytes)
            }
            Self::Std(fd) => std_read_to_end(*fd),
            Self::Overlay {
                bytes, position, ..
            } => {
                let start = (*position as usize).min(bytes.len());
                *position = bytes.len() as u64;
                Ok(bytes[start..].to_vec())
            }
        }
    }

    pub(super) fn set_len(&mut self, len: u64) -> std::io::Result<()> {
        match self {
            Self::Disk(file) => file.set_len(len),
            Self::Std(_) => Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
            Self::Overlay { .. } => Err(std::io::Error::from(std::io::ErrorKind::Unsupported)),
        }
    }

    pub(super) fn sync(&mut self) -> std::io::Result<()> {
        match self {
            Self::Disk(file) => file.sync_all(),
            Self::Std(fd) => std_flush(*fd),
            Self::Overlay { .. } => Ok(()),
        }
    }

    pub(super) fn sync_data(&mut self) -> std::io::Result<()> {
        match self {
            Self::Disk(file) => file.sync_data(),
            Self::Std(fd) => std_flush(*fd),
            Self::Overlay { .. } => Ok(()),
        }
    }

    pub(super) fn metadata(&self) -> std::io::Result<sys::Meta> {
        Ok(match self {
            Self::Disk(file) => sys::Meta::Disk(file.metadata()?),
            Self::Std(fd) => std_metadata(*fd),
            Self::Overlay { meta, .. } => sys::Meta::Overlay(*meta),
        })
    }

    /// Whether this is an overlay's file, which the disk knows nothing about.
    pub(super) fn is_overlay(&self) -> bool {
        matches!(self, Self::Overlay { .. })
    }
}

/// A file `openSync` opened, kept until `closeSync`.
pub(crate) struct OpenFile {
    pub(super) handle: Handle,
    pub(super) path: String,
}

/// The realm's open files, by the number `openSync` answered.
#[derive(Default)]
struct Descriptors {
    next: Cell<i32>,
    open: RefCell<HashMap<i32, OpenFile>>,
}

fn descriptors(context: &mut Context) -> Rc<Descriptors> {
    if let Some(table) = context.get_data::<Rc<Descriptors>>() {
        return table.clone();
    }
    let table = Rc::new(Descriptors {
        next: Cell::new(20),
        open: RefCell::new(HashMap::new()),
    });
    context.insert_data(table.clone());
    table
}

pub(super) fn fd_of(value: &JsValue, context: &mut Context) -> JsResult<i32> {
    match value.as_number() {
        Some(n) if n.fract() == 0. && n >= 0. => Ok(n as i32),
        _ => Err(coded_error(
            context,
            &format!(
                "The \"fd\" argument must be of type number. Received {}",
                value.type_of()
            ),
            "ERR_INVALID_ARG_TYPE",
        )),
    }
}

/// Runs `f` with the open file `fd`, or throws `EBADF`.
pub(super) fn with_fd<R>(
    context: &mut Context,
    fd: i32,
    syscall: &str,
    f: impl FnOnce(&mut OpenFile) -> std::io::Result<R>,
) -> JsResult<R> {
    let table = descriptors(context);
    let mut open = table.open.borrow_mut();
    let Some(file) = open.get_mut(&fd) else {
        drop(open);
        if owns_std(context, fd) {
            return with_std(context, fd, syscall, f);
        }
        return Err(fs_error(context, "EBADF", syscall, None, None));
    };
    let path = file.path.clone();
    let outcome = f(file);
    drop(open);
    let view = crate::vfs::View::disk();
    outcome.map_err(|e| io_error(&view, context, e, syscall, &path, None))
}

/// Keeps `handle` under a number of its own, and answers it.
pub(super) fn take(context: &mut Context, handle: Handle, path: String) -> i32 {
    let table = descriptors(context);
    let fd = table.next.get();
    table.next.set(fd + 1);
    table
        .open
        .borrow_mut()
        .insert(fd, OpenFile { handle, path });
    fd
}

/// Closes `fd`, or throws `EBADF` when nothing is open under it.
pub(super) fn close(context: &mut Context, fd: i32) -> JsResult<()> {
    if descriptors(context).open.borrow_mut().remove(&fd).is_none() && !owns_std(context, fd) {
        return Err(fs_error(context, "EBADF", "close", None, None));
    }
    Ok(())
}

/// Writes to the console what is written to descriptor 1 or 2 of a realm that is not a process:
/// answers whether it did. A process's own descriptors are written to as they are
/// ([`Handle::Std`]).
pub(super) fn console_write(fd: i32, bytes: &[u8], context: &mut Context) -> bool {
    if !(fd == 1 || fd == 2) || owns_std(context, fd) {
        return false;
    }
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_suffix('\n').unwrap_or(&text);
    let level = if fd == 2 {
        crate::Level::Error
    } else {
        crate::Level::Log
    };
    crate::console_line(context, level, text.to_owned());
    true
}

/// Reads at `position` (keeping where the file was), or from where it is.
fn read_at(file: &mut File, into: &mut [u8], position: Option<u64>) -> std::io::Result<usize> {
    let Some(position) = position else {
        return read_full(file, into);
    };
    let was = file.stream_position()?;
    file.seek(SeekFrom::Start(position))?;
    let read = read_full(file, into);
    file.seek(SeekFrom::Start(was))?;
    read
}

fn read_full(file: &mut File, into: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < into.len() {
        match file.read(&mut into[total..])? {
            0 => break,
            n => total += n,
        }
    }
    Ok(total)
}

fn write_at(file: &mut File, bytes: &[u8], position: Option<u64>) -> std::io::Result<usize> {
    let Some(position) = position else {
        file.write_all(bytes)?;
        return Ok(bytes.len());
    };
    let was = file.stream_position()?;
    file.seek(SeekFrom::Start(position))?;
    let written = file.write_all(bytes);
    file.seek(SeekFrom::Start(was))?;
    written.map(|()| bytes.len())
}

// ─── The process's own descriptors ──────────────────────────────────────────────────────────

/// Whether `fd` is one of the standard streams of the process this realm is.
fn owns_std(context: &Context, fd: i32) -> bool {
    (0..=2).contains(&fd) && crate::process::profile(context).is_some()
}

/// What a standard stream does not do: read from output, write to input.
#[derive(Debug)]
struct NotOpenThatWay;

impl std::fmt::Display for NotOpenThatWay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("bad file descriptor")
    }
}

impl std::error::Error for NotOpenThatWay {}

fn not_open_that_way() -> std::io::Error {
    std::io::Error::other(NotOpenThatWay)
}

/// Runs `f` with the standard stream `fd`, as Node's `fs` would reach it: input that
/// `process.stdin` is already reading is not for `fs` to take, as a pipe set non-blocking in
/// Node answers `EAGAIN`.
fn with_std<R>(
    context: &mut Context,
    fd: i32,
    syscall: &str,
    f: impl FnOnce(&mut OpenFile) -> std::io::Result<R>,
) -> JsResult<R> {
    let streaming = fd == 0 && crate::process::stdin_is_streaming(context);
    let outcome = if streaming {
        Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
    } else {
        let mut open = OpenFile {
            handle: Handle::Std(fd),
            path: String::new(),
        };
        f(&mut open)
    };
    outcome.map_err(|e| std_error(context, &e, syscall))
}

/// A standard stream's failure, as Node says it: with no path in the message.
fn std_error(context: &mut Context, error: &std::io::Error, syscall: &str) -> JsError {
    use std::io::ErrorKind as K;
    let code = if error.get_ref().is_some_and(|e| e.is::<NotOpenThatWay>()) {
        "EBADF"
    } else {
        match error.kind() {
            K::BrokenPipe => "EPIPE",
            K::WouldBlock => "EAGAIN",
            K::NotSeekable => "ESPIPE",
            _ => code_of(error),
        }
    };
    let text = match code {
        "EPIPE" => "broken pipe",
        "EAGAIN" => "resource temporarily unavailable",
        "ESPIPE" => "invalid seek",
        _ => description(code),
    };
    error_with_message(
        context,
        &format!("{code}: {text}, {syscall}"),
        code,
        syscall,
        None,
        None,
    )
}

/// A file of its own for standard stream `fd`: the same open file, to read or write at a
/// position and to ask about.
fn std_file(fd: i32) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        let owned = match fd {
            0 => std::io::stdin().as_fd().try_clone_to_owned(),
            1 => std::io::stdout().as_fd().try_clone_to_owned(),
            _ => std::io::stderr().as_fd().try_clone_to_owned(),
        };
        owned.map(File::from)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsHandle;
        let owned = match fd {
            0 => std::io::stdin().as_handle().try_clone_to_owned(),
            1 => std::io::stdout().as_handle().try_clone_to_owned(),
            _ => std::io::stderr().as_handle().try_clone_to_owned(),
        };
        owned.map(File::from)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = fd;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "standard file descriptors are unavailable on this target",
        ))
    }
}

/// Reads from the process's input: what one `read` brings, as `read(2)` does — a pipe's
/// short read is an answer, not a reason to wait for more. A `position` reads the file the
/// input is, and fails (`ESPIPE`) on a pipe.
fn std_read(fd: i32, into: &mut [u8], position: Option<u64>) -> std::io::Result<usize> {
    if fd != 0 {
        return Err(not_open_that_way());
    }
    if position.is_some() {
        return read_at(&mut std_file(fd)?, into, position);
    }
    let mut input = std::io::stdin().lock();
    loop {
        match input.read(into) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            outcome => return outcome,
        }
    }
}

fn std_read_to_end(fd: i32) -> std::io::Result<Vec<u8>> {
    if fd != 0 {
        return Err(not_open_that_way());
    }
    let mut bytes = Vec::new();
    std::io::stdin().lock().read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Writes to the process's output or error as `bytes` are, flushed: nothing waits in a buffer
/// for a process about to end. A `position` writes into the file the output is redirected to.
fn std_write(fd: i32, bytes: &[u8], position: Option<u64>) -> std::io::Result<usize> {
    if fd == 0 {
        return Err(not_open_that_way());
    }
    if position.is_some() {
        return write_at(&mut std_file(fd)?, bytes, position);
    }
    crate::process::write_fd(fd, bytes)?;
    Ok(bytes.len())
}

fn std_flush(fd: i32) -> std::io::Result<()> {
    match fd {
        0 => Err(not_open_that_way()),
        1 => std::io::stdout().flush(),
        _ => std::io::stderr().flush(),
    }
}

/// What `fstat` says of a standard stream: the file it is, when it is one; else a terminal
/// (a character device) or a pipe, which the system's calls may not describe at all.
fn std_metadata(fd: i32) -> sys::Meta {
    use std::io::IsTerminal;
    if let Ok(file) = std_file(fd)
        && is_disk_file(&file)
        && let Ok(meta) = file.metadata()
    {
        return sys::Meta::Disk(meta);
    }
    let terminal = match fd {
        0 => std::io::stdin().is_terminal(),
        1 => std::io::stdout().is_terminal(),
        _ => std::io::stderr().is_terminal(),
    };
    let (kind, mode) = if terminal {
        (super::stat::S_IFCHR, 0o620)
    } else {
        (super::stat::S_IFIFO, 0o666)
    };
    let now = super::stat::millis(Ok(std::time::SystemTime::now()));
    sys::Meta::Overlay(vfs::Metadata::new(vfs::Kind::File, 0, now, kind | mode))
}

/// Whether `file` is a file on a disk. Where the system has no `fstat`, a pipe and a console
/// answer a file's questions too (as an empty file), so the kind is asked first.
#[cfg(windows)]
fn is_disk_file(file: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, GetFileType};
    // SAFETY: `GetFileType` only reads the kind of the handle, which `file` keeps open.
    unsafe { GetFileType(file.as_raw_handle()) == FILE_TYPE_DISK }
}

/// Where `fstat` tells a pipe, a terminal and a file apart, the metadata already says which.
#[cfg(not(windows))]
fn is_disk_file(_: &File) -> bool {
    true
}
