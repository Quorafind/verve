//! 渲染器启动时只复制当前文档需要的配置。会随主进程脚本变化的策略以及
//! 同一分区的 Cookie 保留在宿主，请求不携带可自行指定的分区或会话编号。

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use url::Url;
use verve::browser_net::Route;

use crate::hub::cookies::{Access, Source};
use crate::hub::{Hub, Privileged, Session, lock};
use crate::launcher::{self, Target};
use crate::msg::{CookieChange, SessionId, WebPreferences, WebRequestStage};

#[cfg(test)]
mod tests;

#[derive(Serialize, Deserialize)]
pub(super) struct Start {
    app: PathBuf,
    packaged: bool,
    resources: PathBuf,
    dark: bool,
    /// What the pages ask for: [`verve::default_languages`].
    languages: String,
    user_data: Option<PathBuf>,
    code_cache: Option<PathBuf>,
    generation: Option<String>,
    privileged: Vec<Privileged>,
    session: SessionId,
    partition: String,
    preloads: Vec<PathBuf>,
}

impl Start {
    pub(super) fn capture(hub: &Arc<Hub>, prefs: &WebPreferences) -> io::Result<Self> {
        let launch = hub.launch();
        let session = hub.session_for(prefs.partition.as_deref());
        let app = std::path::absolute(&hub.options().app_path)?;
        Ok(Self {
            app,
            packaged: matches!(launch.target, Target::Packaged { .. }),
            resources: launch.resources_path.clone(),
            dark: hub.dark(),
            languages: verve::default_languages(),
            user_data: hub.user_data(),
            code_cache: hub.code_cache.get().cloned().flatten(),
            generation: lock(&hub.cache_generation).clone(),
            privileged: hub.privileged(),
            session: session.id(),
            partition: session.partition().to_owned(),
            preloads: session.frame_preload_paths(),
        })
    }

    pub(super) fn sandbox_paths(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let mut ro = Vec::new();
        let app_root = if self.packaged {
            self.app
                .parent()
                .map_or_else(|| self.app.clone(), PathBuf::from)
        } else {
            self.app.clone()
        };
        ro.push(app_root);
        if !self.resources.as_os_str().is_empty() && !ro.contains(&self.resources) {
            ro.push(self.resources.clone());
        }
        for preload in &self.preloads {
            let dir = preload
                .parent()
                .map_or_else(|| preload.clone(), PathBuf::from);
            if !dir.as_os_str().is_empty() && !ro.contains(&dir) {
                ro.push(dir);
            }
        }
        let mut rw = Vec::new();
        if let Some(dir) = &self.code_cache
            && !rw.contains(dir)
        {
            rw.push(dir.clone());
        }
        if let Some(dir) = &self.user_data
            && !rw.contains(dir)
        {
            rw.push(dir.clone());
        }
        (ro, rw)
    }

    pub(super) fn open(self) -> io::Result<Arc<Hub>> {
        if !verve::set_default_languages(&self.languages) {
            return Err(io::Error::other("invalid page languages"));
        }
        let target = if self.packaged {
            Target::Packaged { app_path: self.app }
        } else {
            Target::App {
                app_path: self.app,
                entry: PathBuf::new(),
            }
        };
        let hub = launcher::renderer_hub(&target, self.dark).map_err(io::Error::other)?;
        if self.generation != *lock(&hub.cache_generation) {
            return Err(io::Error::other(
                "app archive changed during renderer startup",
            ));
        }
        // 复用宿主选定的缓存目录，不重做目录清理，也不复制启动参数和预载模块。
        hub.code_cache
            .set(self.code_cache)
            .expect("fresh renderer hub");
        hub.set_launch(launcher::Start {
            target,
            resources_path: self.resources,
            argv: Vec::new(),
            switches: Vec::new(),
            requires: Vec::new(),
            manifest: Default::default(),
        });
        if let Some(path) = self.user_data {
            hub.set_user_data(path);
        }
        hub.set_privileged(self.privileged);
        let session = Session::new(self.session, &self.partition);
        session.set_preloads(self.preloads);
        hub.install_session(session);
        Ok(hub)
    }
}

#[derive(Serialize, Deserialize)]
pub(in crate::hub) enum Query {
    Handles(String),
    Wants(WebRequestStage, String, String),
    Permission(bool),
    Route(String),
    UserAgent,
    Header(String, Access),
    Store(String, String, Source, bool),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Route")]
enum WireRoute {
    Realm,
    Direct,
    Via { host: String, port: u16 },
    Unsupported(String),
}

#[derive(Serialize, Deserialize)]
pub(in crate::hub) enum Answer {
    Flag(bool),
    Route(#[serde(with = "WireRoute")] Route),
    UserAgent(Option<String>),
    Header(String),
    Changes(Vec<CookieChange>),
}

/// 宿主读线程只查询会话数据，不调 JS、不等待页面。应用回调仍走原有事件队列。
pub(super) fn answer(hub: &Hub, prefs: &WebPreferences, query: Query) -> io::Result<Answer> {
    let session = hub.session_for(prefs.partition.as_deref());
    let url =
        |text: &str| Url::parse(text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
    Ok(match query {
        Query::Handles(scheme) => Answer::Flag(session.handles(&scheme)),
        Query::Wants(stage, target, kind) => {
            Answer::Flag(session.web_request_wants(stage, &url(&target)?, &kind))
        }
        Query::Permission(check) => Answer::Flag(session.has_permission_handler(check)),
        Query::Route(target) => Answer::Route(session.route(&url(&target)?)),
        Query::UserAgent => Answer::UserAgent(session.user_agent()),
        Query::Header(target, access) => {
            Answer::Header(hub.cookies_of(&session).header(&url(&target)?, access))
        }
        Query::Store(target, line, source, cross_site) => {
            let jar = hub.cookies_of(&session);
            let changes = jar.store(&url(&target)?, &line, source, cross_site);
            Answer::Changes(if jar.watched() { changes } else { Vec::new() })
        }
    })
}

/// 仅页面线程调用。一个文档最多一条未完成查询，读线程可直接投递回复。
pub(in crate::hub) struct Remote {
    send: Box<dyn Fn(Query) -> io::Result<()> + Send + Sync>,
    reply: Mutex<mpsc::Receiver<Answer>>,
}

pub(super) fn connect(
    hub: &Hub,
    prefs: &WebPreferences,
    send: impl Fn(Query) -> io::Result<()> + Send + Sync + 'static,
) -> mpsc::SyncSender<Answer> {
    let (tx, rx) = mpsc::sync_channel(1);
    hub.session_for(prefs.partition.as_deref())
        .connect(Arc::new(Remote {
            send: Box::new(send),
            reply: Mutex::new(rx),
        }));
    tx
}

impl Remote {
    fn ask(&self, query: Query) -> Answer {
        // 会话失联时终止当前文档，不能把缺失回答解释成“无权限检查”或“直连”。
        let reply = self.reply.lock().expect("renderer session closed");
        (self.send)(query).expect("renderer session request failed");
        reply
            .recv_timeout(Duration::from_secs(30))
            .expect("renderer session unavailable")
    }

    pub(in crate::hub) fn flag(&self, query: Query) -> bool {
        let Answer::Flag(value) = self.ask(query) else {
            panic!("invalid session flag")
        };
        value
    }

    pub(in crate::hub) fn route(&self, url: &Url) -> Route {
        let Answer::Route(value) = self.ask(Query::Route(url.to_string())) else {
            panic!("invalid session route")
        };
        value
    }

    pub(in crate::hub) fn user_agent(&self) -> Option<String> {
        let Answer::UserAgent(value) = self.ask(Query::UserAgent) else {
            panic!("invalid session agent")
        };
        value
    }

    pub(in crate::hub) fn header(&self, url: &Url, access: Access) -> String {
        let Answer::Header(value) = self.ask(Query::Header(url.to_string(), access)) else {
            panic!("invalid cookie header")
        };
        value
    }

    pub(in crate::hub) fn store(
        &self,
        url: &Url,
        line: &str,
        source: Source,
        cross_site: bool,
    ) -> Vec<CookieChange> {
        let query = Query::Store(url.to_string(), line.to_owned(), source, cross_site);
        let Answer::Changes(value) = self.ask(query) else {
            panic!("invalid cookie response")
        };
        value
    }
}
