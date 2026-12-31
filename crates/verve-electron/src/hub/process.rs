//! 同一份 electron 程序可作为应用宿主或文档子进程。每份文档只有一对管道，
//! 所属窗口、会话和代次均由宿主绑定，页面不能在消息中重选目标。
mod host;
pub(crate) mod messages;
mod pipe;
mod ports;
pub(super) mod start;
mod worker;

use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use verve_browser::page_guest::process::frame::FramePacket;

use super::Hub;
use crate::msg::{Cloned, ContentsId, FromRenderer, ToRenderer, ToRendererInput, WebPreferences};

pub(super) use host::Remote;
pub(crate) use host::SyncReturn;
pub use worker::worker_entry;

const ROLE: &str = "--verve-electron-renderer";
const MAX_PORTS: usize = 65_536;
const MAX_EVENTS: usize = 1024;

pub(super) enum Role {
    Host {
        executable: PathBuf,
        graphical: bool,
    },
    Worker(Box<worker::Worker>),
}

impl Hub {
    /// 在应用入口已安装子进程分派后启用。单独嵌入 Hub 的调用者仍可使用文档线程。
    pub fn enable_renderer_processes(&self, graphical: bool) -> io::Result<()> {
        self.process
            .set(Role::Host {
                executable: std::env::current_exe()?,
                graphical,
            })
            .map_err(|_| io::Error::other("renderer role already configured"))
    }

    /// 图形宿主仅对独立渲染进程等待跨进程提交的重显帧。
    pub fn is_process_host(&self) -> bool {
        matches!(self.process.get(), Some(Role::Host { .. }))
    }

    pub(super) fn worker(&self) -> Option<&worker::Worker> {
        match self.process.get()? {
            Role::Worker(worker) => Some(worker),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Boot {
    start: start::Start,
    contents: ContentsId,
    generation: u64,
    prefs: WebPreferences,
    graphical: bool,
    frame_shm: Option<verve_page::shm::ShmDescriptor>,
}

#[derive(Serialize, Deserialize)]
struct Transfer<T> {
    value: T,
    #[serde(deserialize_with = "verve_dom::bounded_vec::<_, _, MAX_PORTS>")]
    ports: Vec<u64>,
}

#[derive(Serialize, Deserialize)]
enum Command {
    Apply(Box<Transfer<ToRenderer>>),
    Input {
        serial: u64,
        person: bool,
        input: Box<ToRendererInput>,
    },
    Sync(#[serde(with = "messages::optional_cloned")] Option<Cloned>),
    Session(start::Answer),
    Port(ports::Packet),
    FrameConsumed,
}

#[derive(Serialize, Deserialize)]
enum Event {
    Ready(u32),
    Batch(
        #[serde(deserialize_with = "verve_dom::bounded_vec::<_, _, MAX_EVENTS>")]
        Vec<Transfer<FromRenderer>>,
    ),
    Sync {
        channel: String,
        #[serde(with = "messages::args")]
        args: Vec<Cloned>,
    },
    InputDone,
    Session(start::Query),
    Port(ports::Packet),
    Frame(FramePacket),
    Hidden(u64),
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn thread(name: &str, task: impl FnOnce() + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new()
        .name(name.into())
        .stack_size(super::STACK)
        .spawn(task)
        .map(drop)
}
