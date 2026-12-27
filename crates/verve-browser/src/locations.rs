//! 启动目录只负责定位工作区。各工作区独立记录数据位置，不迁移、合并或清理旧文件。
//! 生效路径在 GPUI、网络服务和页面线程启动前固定，所有窗口使用相同的目录。

mod config;
#[cfg(test)]
mod tests;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use config::{Anchor, Folders, directory, read, write};

/// 可以单独指定的浏览器数据类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Location {
    Workspace,
    Profiles,
    History,
    Snapshots,
    Cache,
    Profile(u64),
}

#[derive(Clone, Debug)]
struct Paths {
    root: PathBuf,
    folders: Folders,
}

impl Paths {
    fn load(root: PathBuf) -> io::Result<Self> {
        directory(&root)?;
        let folders: Folders = read(&root, Folders::FILE)?;
        folders.validate()?;
        Ok(Self { root, folders })
    }

    fn path(&self, kind: Location) -> PathBuf {
        let base = self
            .folders
            .override_for(kind)
            .map(|dir| dir.join(format!("Verve-{}", self.folders.namespace)));
        let directory = base.as_deref().unwrap_or(&self.root);
        match kind {
            Location::Workspace => self.root.clone(),
            Location::Profiles => directory.join("profiles"),
            Location::History => directory.join("history"),
            Location::Snapshots => directory.join("snapshots"),
            Location::Cache => directory.join("cache"),
            Location::Profile(id) => base
                .map(|path| path.join("profiles"))
                .unwrap_or_else(|| self.path(Location::Profiles))
                .join(id.to_string()),
        }
    }
}

/// 包含本次进程使用的路径和已写入配置、重启后生效的路径。
#[derive(Clone, Debug)]
pub struct Locations {
    bootstrap: PathBuf,
    current: Paths,
    pending: Paths,
}

impl Locations {
    fn load(bootstrap: &Path) -> io::Result<Self> {
        let bootstrap = std::path::absolute(bootstrap)?;
        config::create_directory(&bootstrap)?;
        let anchor: Anchor = read(&bootstrap, Anchor::FILE)?;
        let current = Paths::load(anchor.workspace.unwrap_or_else(|| bootstrap.clone()))?;
        Ok(Self {
            bootstrap,
            pending: current.clone(),
            current,
        })
    }

    /// 主窗和小窗共享启动时解析出的路径。嵌入宿主直接传入的根目录不重定向。
    pub fn for_root(root: &Path) -> Self {
        if let Some(locations) = STARTUP.get().and_then(|s| s.locations.as_ref())
            && locations.current.root == root
        {
            return locations.clone();
        }
        let current = Paths {
            root: root.to_owned(),
            folders: Folders::default(),
        };
        Self {
            bootstrap: root.to_owned(),
            pending: current.clone(),
            current,
        }
    }

    pub fn path(&self, kind: Location) -> PathBuf {
        self.current.path(kind)
    }

    pub fn pending_path(&self, kind: Location) -> PathBuf {
        self.pending.path(kind)
    }

    pub fn changed(&self, kind: Location) -> bool {
        self.path(kind) != self.pending_path(kind)
    }

    pub fn is_custom(&self, kind: Location) -> bool {
        if kind == Location::Workspace {
            self.pending.root != self.bootstrap
        } else {
            self.pending.folders.override_for(kind).is_some()
        }
    }

    pub fn cache_overridden(&self) -> bool {
        std::env::var_os("VERVE_CACHE_DIR").is_some()
            || std::env::var_os("VERVE_CODE_CACHE").is_some()
            || std::env::var_os("VERVE_HTTP_CACHE").is_some_and(|v| v == "0")
    }

    /// 目录选择器返回绝对目录。工作区使用所选路径本身，其他类别在所选目录下
    /// 自动分区。只更新下一次启动的配置，失败时保留之前的设置。
    pub fn set(&mut self, kind: Location, path: Option<PathBuf>) -> io::Result<()> {
        if let Some(path) = &path {
            directory(path)?;
        }
        if kind == Location::Workspace {
            let root = path.unwrap_or_else(|| self.bootstrap.clone());
            let next = Paths::load(root)?;
            let anchor = |root: &Path| Anchor {
                workspace: (root != self.bootstrap).then(|| root.to_owned()),
            };
            write(
                &self.bootstrap,
                Anchor::FILE,
                &anchor(&self.pending.root),
                &anchor(&next.root),
            )?;
            self.pending = next;
        } else {
            if self.changed(Location::Workspace) {
                return Err(io::Error::other(
                    "Restart Verve before changing this folder",
                ));
            }
            let mut next = self.pending.clone();
            next.folders.set(kind, path)?;
            // 目录可能只读或已被同名文件占用。先验证实际分区，失败时不改引导配置。
            config::create_directory(&next.path(kind))?;
            write(
                &self.current.root,
                Folders::FILE,
                &self.pending.folders,
                &next.folders,
            )?;
            self.pending = next;
        }
        Ok(())
    }
}

struct Startup {
    locations: Option<Locations>,
    error: Option<String>,
}

static STARTUP: OnceLock<Startup> = OnceLock::new();

/// 启动期唯一一次读取路径。无目录表示本进程的 GUI 不使用磁盘存储和网页缓存。
pub fn initialize(bootstrap: Option<PathBuf>) -> io::Result<Option<PathBuf>> {
    let loaded = bootstrap.as_deref().map(Locations::load).transpose();
    let (locations, error) = match &loaded {
        Ok(locations) => (locations.clone(), None),
        Err(error) => (None, Some(format!("In-memory session · {error}"))),
    };
    STARTUP
        .set(Startup { locations, error })
        .map_err(|_| io::Error::other("Storage locations already selected"))?;
    loaded.map(|opt| opt.map(|locations| locations.current.root))
}

pub fn startup_error() -> Option<&'static str> {
    STARTUP.get()?.error.as_deref()
}

/// 未初始化是命令行检查、WPT、测试或嵌入场景，保留各自原来的策略。GUI 的
/// 内存模式优先于环境变量。空路径沿用两个缓存解析器约定的禁用标记。
pub(crate) fn cache_override(variable: &str, leaf: &str) -> Option<PathBuf> {
    cache_path(
        STARTUP.get(),
        std::env::var_os(variable).map(PathBuf::from),
        leaf,
    )
}

fn cache_path(startup: Option<&Startup>, explicit: Option<PathBuf>, leaf: &str) -> Option<PathBuf> {
    let Some(startup) = startup else {
        return explicit;
    };
    let Some(locations) = &startup.locations else {
        return Some(PathBuf::new());
    };
    Some(explicit.unwrap_or_else(|| locations.path(Location::Cache).join(leaf)))
}
