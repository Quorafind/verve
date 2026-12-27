use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::Location;

/// 引导文件只保存一层跳转。通过 --data-dir 直接打开某工作区时不会递归跳转。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Anchor {
    pub workspace: Option<PathBuf>,
}

impl Anchor {
    pub const FILE: &str = "workspace-location.json";
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Folders {
    /// 同一个外部目录可以被多个独立工作区选择。随机前缀隔开其重复的 Profile 序号。
    pub namespace: String,
    profiles: Option<PathBuf>,
    history: Option<PathBuf>,
    snapshots: Option<PathBuf>,
    cache: Option<PathBuf>,
    by_profile: BTreeMap<u64, PathBuf>,
}

impl Folders {
    pub const FILE: &str = "storage-locations.json";

    pub fn validate(&self) -> io::Result<()> {
        if *self == Self::default() {
            return Ok(());
        }
        if self.namespace.len() != 32 || !self.namespace.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid storage namespace",
            ));
        }
        for path in [&self.profiles, &self.history, &self.snapshots, &self.cache]
            .into_iter()
            .flatten()
            .chain(self.by_profile.values())
        {
            directory(path)?;
        }
        Ok(())
    }

    pub fn override_for(&self, kind: Location) -> Option<&Path> {
        match kind {
            Location::Profiles => self.profiles.as_deref(),
            Location::History => self.history.as_deref(),
            Location::Snapshots => self.snapshots.as_deref(),
            Location::Cache => self.cache.as_deref(),
            Location::Profile(id) => self.by_profile.get(&id).map(PathBuf::as_path),
            Location::Workspace => None,
        }
    }

    pub fn set(&mut self, kind: Location, path: Option<PathBuf>) -> io::Result<()> {
        if self.namespace.is_empty() && path.is_some() {
            self.namespace = random_id()?;
        }
        match kind {
            Location::Profiles => self.profiles = path,
            Location::History => self.history = path,
            Location::Snapshots => self.snapshots = path,
            Location::Cache => self.cache = path,
            Location::Profile(id) => {
                if let Some(path) = path {
                    self.by_profile.insert(id, path);
                } else {
                    self.by_profile.remove(&id);
                }
            }
            Location::Workspace => unreachable!(),
        }
        Ok(())
    }
}

fn random_id() -> io::Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|err| io::Error::other(err.to_string()))?;
    Ok(format!("{:032x}", u128::from_le_bytes(bytes)))
}

pub(super) fn directory(path: &Path) -> io::Result<()> {
    if !path.is_absolute() || path.to_str().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Choose an absolute folder path",
        ));
    }
    let meta = path
        .metadata()
        .map_err(|e| io::Error::new(e.kind(), format!("{} · {e}", path.display())))?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("Not a folder: {}", path.display()),
        ));
    }
    Ok(())
}

pub(super) fn create_directory(root: &Path) -> io::Result<()> {
    let mut dir = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    dir.recursive(true)
        .create(root)
        .map_err(|error| io::Error::new(error.kind(), format!("{} · {error}", root.display())))
}

pub(super) fn read<T: DeserializeOwned + Default>(root: &Path, name: &str) -> io::Result<T> {
    let path = root.join(name);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(T::default()),
        Err(error) => return Err(error),
    };
    serde_json::from_reader(io::BufReader::new(file)).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} · {error}", path.display()),
        )
    })
}

fn private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// 文件锁只在短暂写入期间持有，避免多个设置窗口基于旧配置覆盖新记录。
pub(super) fn write<T>(root: &Path, name: &str, before: &T, after: &T) -> io::Result<()>
where
    T: DeserializeOwned + Default + PartialEq + Serialize,
{
    let lock = private_file()
        .read(true)
        .create(true)
        .truncate(false)
        .open(root.join("storage-locations.lock"))?;
    lock.try_lock().map_err(io::Error::from)?;
    if read::<T>(root, name)? != *before {
        return Err(io::Error::other(
            "Storage settings changed. Restart Verve to reload them.",
        ));
    }
    if before == after {
        return Ok(());
    }
    let path = root.join(format!("{name}.{}.tmp", random_id()?));
    let data = serde_json::to_vec_pretty(after)?;
    let mut file = private_file().create_new(true).open(&path)?;
    file.write_all(&data)?;
    file.sync_all()?;
    drop(file);
    fs::rename(path, root.join(name))
}
