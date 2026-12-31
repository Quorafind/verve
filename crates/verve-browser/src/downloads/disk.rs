//! 下载目录、重名处理和系统的来源标记。

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use crate::shell::components::file_name;

/// 未完成文件的后缀。收齐之前，双击它不会打开残缺的内容。
const PARTIAL: &str = "verve-part";
const MAX_COPIES: u32 = 10_000;

/// 系统的下载文件夹。
pub fn default_folder() -> Option<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())?;
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        if let Some(folder) = fs::read_to_string(config.join("user-dirs.dirs"))
            .ok()
            .and_then(|text| xdg_folder(&text, &home))
        {
            return Some(folder);
        }
    }
    Some(home.join("Downloads"))
}

/// `user-dirs.dirs` 只允许绝对路径或以 `$HOME/` 开头的路径。
#[cfg(any(test, not(any(windows, target_os = "macos"))))]
pub(super) fn xdg_folder(text: &str, home: &Path) -> Option<PathBuf> {
    let value = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("XDG_DOWNLOAD_DIR="))
        .next_back()?
        .trim()
        .trim_matches('"');
    let folder = match value.strip_prefix("$HOME") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(value),
    };
    (folder.is_absolute() && folder != home).then_some(folder)
}

/// 设置页显示的路径，主目录写作 `~`。
pub fn folder_label(path: &Path) -> String {
    if !cfg!(windows)
        && let Some(home) = std::env::var_os("HOME")
        && let Ok(rest) = path.strip_prefix(&home)
        && !home.is_empty()
    {
        return if rest.as_os_str().is_empty() {
            "~".to_owned()
        } else {
            format!("~/{}", rest.display())
        };
    }
    path.display().to_string()
}

fn partial(path: &Path, number: u32) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(match number {
        0 => format!(".{PARTIAL}"),
        number => format!(".{number}.{PARTIAL}"),
    });
    path.with_file_name(name)
}

fn create(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// 选出没有被占用的名称并创建未完成文件。两个窗口同时下载同名文件时，只有一方能创建成功。
pub(super) fn reserve(folder: &Path, name: &str) -> io::Result<(PathBuf, PathBuf, File)> {
    fs::create_dir_all(folder)?;
    for number in 0..MAX_COPIES {
        let path = folder.join(file_name::numbered(name, number));
        if path.symlink_metadata().is_ok() {
            continue;
        }
        let part = partial(&path, 0);
        match create(&part) {
            Ok(file) => return Ok((path, part, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("too many files with this name"))
}

/// 用户在保存对话框里选定了位置，系统已经确认过是否覆盖。
pub(super) fn reserve_exact(path: &Path) -> io::Result<(PathBuf, File)> {
    for number in 0..MAX_COPIES {
        let part = partial(path, number);
        match create(&part) {
            Ok(file) => return Ok((part, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("too many files with this name"))
}

/// 独占未完成文件，另一个进程不能同时写入。部分文件系统不支持锁，此时照常保存。
pub(super) fn hold(file: &File) -> io::Result<()> {
    match file.try_lock() {
        Err(fs::TryLockError::WouldBlock) => Err(io::ErrorKind::WouldBlock.into()),
        _ => Ok(()),
    }
}

/// 让已写入的内容落盘，返回可以信任的长度。
pub(super) fn flush(part: &Path) -> u64 {
    let synced = || {
        let file = OpenOptions::new().write(true).open(part)?;
        file.sync_data()?;
        Ok::<_, io::Error>(file.metadata()?.len())
    };
    synced().unwrap_or(0)
}

/// 接手上次留下的未完成文件，只保留确认落盘的 `synced` 字节，返回可以续传的长度。
/// 没有可用的内容时删除文件。
pub(super) fn reclaim(part: &Path, synced: u64) -> io::Result<u64> {
    // 记录文件可能被改动，不能借它截断或删除其他文件。
    let ours = part.is_absolute() && part.extension().is_some_and(|ext| ext == PARTIAL);
    if !ours || !part.symlink_metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let file = OpenOptions::new().write(true).open(part)?;
    hold(&file)?;
    let length = file.metadata()?.len();
    let usable = length.min(synced);
    if usable == 0 {
        drop(file);
        fs::remove_file(part)?;
    } else if length > synced {
        file.set_len(synced)?;
    }
    Ok(usable)
}

/// 把收齐的文件改为最终名称。等待期间出现的同名文件不会被覆盖，除非用户已确认。
pub(super) fn finish(part: &Path, path: &Path, replace: bool) -> io::Result<PathBuf> {
    if replace {
        fs::rename(part, path)?;
        return Ok(path.to_owned());
    }
    let folder = path.parent().unwrap_or(Path::new(""));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::other("invalid file name"))?;
    for number in 0..MAX_COPIES {
        let candidate = folder.join(file_name::numbered(name, number));
        // 先原子地占住名称，改名只会替换刚创建的空文件。
        match create(&candidate) {
            Ok(_) => {
                return fs::rename(part, &candidate)
                    .inspect_err(|_| {
                        let _ = fs::remove_file(&candidate);
                    })
                    .map(|()| candidate);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("too many files with this name"))
}

/// 标明文件来自网络，系统在首次打开时据此检查。失败不影响保存，部分文件系统不支持标记。
#[cfg(target_os = "macos")]
pub(super) fn mark_downloaded(path: &Path) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    let Ok(target) = CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // 0x0081 表示由浏览器下载且尚未经用户确认，与其他浏览器写入的值相同。
    let value = format!("0081;{now:x};Verve;");
    // SAFETY: 名称和路径均以 NUL 结尾，值的指针与长度来自同一个存活的字符串。
    unsafe {
        libc::setxattr(
            target.as_ptr(),
            c"com.apple.quarantine".as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        );
    }
}

#[cfg(windows)]
pub(super) fn mark_downloaded(path: &Path) {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    // 3 为 Internet 区域。来源地址可能带有凭据，不写入文件。
    let _ = fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n");
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(super) fn mark_downloaded(_: &Path) {}
