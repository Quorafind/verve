//! 每个渲染进程独占两条单向管道。首部为协议版本与小端字节长度，任何错误均结束连接。

use std::fs::File;
use std::io::{self, Read, Write};

use postcard::ser_flavors::Flavor;
use serde::{Serialize, de::DeserializeOwned};

const MAGIC: [u8; 4] = *b"VEP\x01";
const HEADER: usize = 8;
const MAX_BODY: usize = 80 * 1024 * 1024;
const SMALL: usize = 256;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

pub(super) fn read<T: DeserializeOwned>(reader: &mut impl Read) -> io::Result<T> {
    let mut magic = [0; 4];
    reader.read_exact(&mut magic)?;
    if magic != MAGIC {
        return Err(invalid("Electron renderer protocol mismatch"));
    }
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    let size = u32::from_le_bytes(length) as usize;
    if !(1..=MAX_BODY).contains(&size) {
        return Err(invalid("invalid Electron renderer message length"));
    }
    let mut small;
    let mut large;
    let data = if size <= SMALL {
        small = [0; SMALL];
        &mut small[..size]
    } else {
        large = vec![0; size];
        large.as_mut_slice()
    };
    reader.read_exact(data)?;
    let (value, tail) = postcard::take_from_bytes(data)
        .map_err(|_| invalid("invalid Electron renderer message"))?;
    if !tail.is_empty() {
        return Err(invalid("trailing data in Electron renderer message"));
    }
    Ok(value)
}

// 在写入前限制大小。图块和结构化克隆只序列化一次，不重复计算整帧的像素压缩。
struct Message(Vec<u8>);

impl Flavor for Message {
    type Output = Vec<u8>;

    fn try_push(&mut self, byte: u8) -> postcard::Result<()> {
        if self.0.len() == HEADER + MAX_BODY {
            return Err(postcard::Error::SerializeBufferFull);
        }
        self.0.push(byte);
        Ok(())
    }

    fn try_extend(&mut self, data: &[u8]) -> postcard::Result<()> {
        if data.len() > HEADER + MAX_BODY - self.0.len() {
            return Err(postcard::Error::SerializeBufferFull);
        }
        self.0.extend_from_slice(data);
        Ok(())
    }

    fn finalize(mut self) -> postcard::Result<Vec<u8>> {
        let length = self.0.len() - HEADER;
        if length == 0 {
            return Err(postcard::Error::SerializeBufferFull);
        }
        self.0[..4].copy_from_slice(&MAGIC);
        self.0[4..HEADER].copy_from_slice(&(length as u32).to_le_bytes());
        Ok(self.0)
    }
}

pub(super) fn write(writer: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let mut buffer = Vec::with_capacity(SMALL);
    buffer.resize(HEADER, 0);
    let message = postcard::serialize_with_flavor(value, Message(buffer))
        .map_err(|_| invalid("cannot encode Electron renderer message within 80 MiB"))?;
    writer.write_all(&message)?;
    writer.flush()
}

/// 只在子角色入口、创建线程和启动 JS 之前调用。协议流不得被 Node 读取、写入或继承。
#[cfg(unix)]
pub(super) fn worker_stdio() -> io::Result<(File, File)> {
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::fs::FileTypeExt;

    // try_clone_to_owned 在复制时设置 FD_CLOEXEC。
    let input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    if !input.metadata()?.file_type().is_fifo() || !output.metadata()?.file_type().is_fifo() {
        return Err(invalid("Electron renderer requires two pipes"));
    }
    let null = File::open("/dev/null")?;
    // SAFETY: null 在调用期间持有有效描述符。只替换本进程的标准描述符 0 和 1。
    if unsafe { libc::dup2(null.as_raw_fd(), 0) < 0 || libc::dup2(2, 1) < 0 } {
        return Err(io::Error::last_os_error());
    }
    Ok((input, output))
}

/// 与 Unix 相同，重定向前先复制管道。Windows 还要同步 CRT 的文件描述符和系统标准句柄。
#[cfg(windows)]
pub(super) fn worker_stdio() -> io::Result<(File, File)> {
    use std::os::windows::io::{AsHandle, AsRawHandle};
    use windows_sys::Win32::Foundation::{
        HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
    };
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
    use windows_sys::Win32::System::Console::{STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};

    for handle in [io::stdin().as_raw_handle(), io::stdout().as_raw_handle()] {
        // SAFETY: 只查询启动时传入的标准句柄，并取消原句柄的继承标志。
        unsafe {
            if GetFileType(handle) != FILE_TYPE_PIPE {
                return Err(invalid("Electron renderer requires two pipes"));
            }
            if SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    let input = File::from(io::stdin().as_handle().try_clone_to_owned()?);
    let output = File::from(io::stdout().as_handle().try_clone_to_owned()?);
    let error = io::stderr().as_raw_handle();
    let log = if error.is_null() || error == INVALID_HANDLE_VALUE {
        File::create("NUL")?
    } else {
        File::from(io::stderr().as_handle().try_clone_to_owned()?)
    };
    redirect(File::open("NUL")?, 0, STD_INPUT_HANDLE)?;
    redirect(log, 1, STD_OUTPUT_HANDLE)?;
    Ok((input, output))
}

#[cfg(windows)]
fn redirect(file: File, target: i32, stream: u32) -> io::Result<()> {
    use std::os::windows::io::{AsRawHandle, IntoRawHandle};
    use windows_sys::Win32::System::Console::SetStdHandle;

    unsafe extern "C" {
        fn _open_osfhandle(handle: isize, flags: i32) -> i32;
        fn _dup2(source: i32, target: i32) -> i32;
        fn _close(fd: i32) -> i32;
        fn _get_osfhandle(fd: i32) -> isize;
    }
    const BINARY: i32 = 0x8000;
    const WRITE_ONLY: i32 = 1;
    let flags = BINARY | if target == 1 { WRITE_ONLY } else { 0 };
    // SAFETY: 成功后将独占句柄所有权交给 CRT。只复制到标准描述符，临时描述符只关闭一次。
    unsafe {
        let fd = _open_osfhandle(file.as_raw_handle() as isize, flags);
        if fd < 0 {
            return Err(io::Error::other("cannot open renderer standard stream"));
        }
        let _ = file.into_raw_handle();
        if fd != target {
            let result = _dup2(fd, target);
            _close(fd);
            if result < 0 {
                return Err(io::Error::other("cannot redirect renderer standard stream"));
            }
        }
        let handle = _get_osfhandle(target);
        if handle == -1 || SetStdHandle(stream, handle as _) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};

    use super::*;

    #[test]
    fn reads_one_message_at_a_time_on_both_sides_of_the_stack_limit() {
        let mut data = Vec::new();
        for size in [SMALL - 1, SMALL, SMALL + 1] {
            let start = data.len();
            write(&mut data, &vec![42_u8; size - 2]).unwrap();
            assert_eq!(data.len() - start, HEADER + size);
        }
        let mut cursor = data.as_slice();
        for size in [SMALL - 1, SMALL, SMALL + 1] {
            assert_eq!(read::<Vec<u8>>(&mut cursor).unwrap(), vec![42; size - 2]);
        }
        assert!(cursor.is_empty());
    }

    #[test]
    fn rejects_version_length_truncation_and_trailing_bytes() {
        let mut data = Vec::new();
        assert!(write(&mut data, &()).is_err());
        assert!(data.is_empty());
        write(&mut data, &true).unwrap();
        for end in 0..data.len() {
            assert_eq!(
                read::<bool>(&mut &data[..end]).unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof
            );
        }
        let rejected = |mut data: &[u8]| {
            assert_eq!(
                read::<bool>(&mut data).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        };
        data[3] ^= 1;
        rejected(&data);
        data[3] ^= 1;
        data.push(0);
        for size in [0_u32, 2, MAX_BODY as u32 + 1, u32::MAX] {
            data[4..HEADER].copy_from_slice(&size.to_le_bytes());
            rejected(&data);
        }
    }

    #[test]
    fn isolates_standard_streams_in_a_child() {
        // 只在专用子测试进程中重定向，不修改并行测试共用的标准流。
        const MARKER: &str = "electron-renderer-pipe-stdio-child";
        const LOG: &[u8] = b"node-stdout-in-renderer";
        if std::env::args_os().any(|arg| arg == MARKER) {
            let (mut input, mut output) = worker_stdio().unwrap();
            assert_eq!(io::stdin().read(&mut [0_u8]).unwrap(), 0);
            io::stdout().write_all(LOG).unwrap();
            io::stdout().flush().unwrap();
            let request: u32 = read(&mut input).unwrap();
            write(&mut output, &(request + 1)).unwrap();
            return;
        }
        let (_, module) = module_path!().split_once("::").unwrap();
        let test = format!("{module}::isolates_standard_streams_in_a_child");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture", "--skip", MARKER])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        write(&mut child.stdin.take().unwrap(), &41_u32).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.windows(LOG.len()).any(|bytes| bytes == LOG));
        assert!(!output.stdout.windows(LOG.len()).any(|bytes| bytes == LOG));
        // 子测试框架在调用测试函数前已写过启动信息，协议流从首个版本头开始。
        let at = output
            .stdout
            .windows(4)
            .position(|bytes| bytes == MAGIC)
            .unwrap();
        assert_eq!(read::<u32>(&mut &output.stdout[at..]).unwrap(), 42);
    }
}
