//! 站点数据的保存开关和浏览数据的清除，由设置页在后台线程执行。
//! 读写钥匙串可能弹出系统授权框，清除缓存要等待磁盘，都不能占用界面线程。

use std::io;
use std::path::PathBuf;

use super::profiles::profile_dir;
use crate::cookies::BrowserCookies;
use crate::locations::Locations;
use crate::timeline::TimelineWorker;
use crate::workspace::Workspace;

#[cfg(test)]
mod tests;

/// 可以单独清除的浏览数据。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Data {
    /// 当前 Profile 的 Cookie 和 localStorage。
    Site,
    /// 当前 Profile 的访问记录，不含手动快照。
    History,
    /// 所有 Profile 共用的网页缓存和编译过的脚本。
    Cache,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Task {
    /// 按 Profile 当前的设置开始或停止保存站点数据。
    Keep,
    Clear(Data),
}

/// 执行任务所需的窗口状态。
pub struct Source<'a> {
    pub workspace: &'a Workspace,
    pub locations: Option<&'a Locations>,
    pub timeline: Option<&'a TimelineWorker>,
    pub cookies: &'a BrowserCookies,
}

struct Site {
    cookies: BrowserCookies,
    identity: [u8; 16],
    persistent: bool,
    dir: Option<PathBuf>,
}

pub type Outcome = Result<&'static str, String>;

impl Task {
    /// 取走 `profile` 所需的状态。返回的操作可以交给任意线程，不受之后切换页面影响。
    pub fn prepare(
        self,
        profile: u64,
        source: &Source<'_>,
    ) -> impl FnOnce() -> Outcome + Send + 'static + use<> {
        let site = (source.workspace.profiles.iter())
            .find(|p| p.id == profile)
            .map(|p| Site {
                cookies: source.cookies.clone(),
                identity: p.identity,
                persistent: BrowserCookies::CAN_PERSIST && p.persistent,
                dir: profile_dir(source.workspace, source.locations, profile),
            });
        // 立即排队，此前的访问一并清除，之后的访问照常记录。
        let history = (self == Self::Clear(Data::History)).then(|| {
            source
                .timeline
                .ok_or_else(|| io::Error::other("History is not available in this window"))
                .and_then(|worker| worker.clear(profile))
        });
        move || {
            let unavailable = || io::Error::from(io::ErrorKind::NotFound);
            match self {
                Self::Keep => {
                    let site = site.ok_or("Profile unavailable")?;
                    if site.persistent {
                        site.keep().map(|()| "Site data is saved from now on.").map_err(|error| {
                            format!("Could not save site data · {error}. Verve tries again at the next launch.")
                        })
                    } else {
                        site.forget()
                            .map(|()| "Saved site data deleted. You stay signed in until Verve closes.")
                            .map_err(|error| format!("Could not delete the saved site data · {error}"))
                    }
                }
                Self::Clear(Data::Site) => site
                    .ok_or_else(unavailable)
                    .and_then(|site| site.clear())
                    .map(|()| "Site data cleared. Reload open pages to see the change.")
                    .map_err(|error| format!("Could not clear site data · {error}")),
                Self::Clear(Data::History) => history
                    .unwrap_or_else(|| Err(unavailable()))
                    .and_then(|result| {
                        result
                            .recv()
                            .unwrap_or_else(|_| Err(io::ErrorKind::BrokenPipe.into()))
                    })
                    .map(|()| "Browsing history cleared.")
                    .map_err(|error| format!("Could not clear browsing history · {error}")),
                Self::Clear(Data::Cache) => {
                    // 两处都尝试，再报告第一个错误。
                    let pages = crate::net::clear_cache();
                    let scripts = crate::page_guest::clear_code_cache();
                    pages
                        .and(scripts)
                        .map(|()| "Web cache cleared.")
                        .map_err(|error| {
                            format!("Some cached files could not be deleted · {error}")
                        })
                }
            }
        }
    }
}

impl Site {
    fn keep(&self) -> io::Result<()> {
        match &self.dir {
            Some(dir) => self.cookies.keep_saved(dir, &self.identity),
            None => Err(io::Error::other("This window has no data folder")),
        }
    }

    fn forget(&self) -> io::Result<()> {
        match &self.dir {
            Some(dir) => self.cookies.forget_saved(dir),
            None => Ok(()),
        }
    }

    fn clear(&self) -> io::Result<()> {
        self.cookies.clear_site_data()?;
        if self.cookies.is_saved() {
            return Ok(());
        }
        // 启动时没能读取的文件也属于要清除的数据，例如密钥已经丢失。删除后即可重新保存。
        self.forget()?;
        if self.persistent && self.dir.is_some() {
            return self.keep();
        }
        Ok(())
    }
}
