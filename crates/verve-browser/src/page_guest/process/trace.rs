//! 只传布局诊断的标识符和数字，不把文件路径或 JSON 交给渲染器。

use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize};
use verve_layout::trace::{self, RendererEvent};

use super::{invalid, wire::ToHost, worker};

#[derive(Serialize)]
struct Label(String);

impl<'de> Deserialize<'de> for Label {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        // 先在报文内借用字符串，限长后才分配。写入 JSON 前由布局库终检字符集。
        let value = <&str>::deserialize(de)?;
        if !(1..=64).contains(&value.len()) {
            return Err(serde::de::Error::custom("invalid renderer trace label"));
        }
        Ok(Self(value.to_owned()))
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Event {
    cat: Label,
    name: Label,
    thread: u32,
    sent_us: u64,
    duration_us: Option<u64>,
    #[serde(deserialize_with = "verve_dom::bounded_vec::<_, _, 16>")]
    args: Vec<(Label, u64)>,
}

fn wall_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

impl Event {
    fn capture(event: RendererEvent<'_>) -> Self {
        Self {
            sent_us: wall_us(),
            cat: Label(event.cat.to_owned()),
            name: Label(event.name.to_owned()),
            thread: event.thread,
            duration_us: event.duration_us,
            args: event
                .args
                .iter()
                .map(|&(key, value)| (Label(key.to_owned()), value))
                .collect(),
        }
    }
}

pub(super) fn forward() {
    trace::forward_renderer(|event| worker::send(ToHost::Trace(Event::capture(event))));
}

pub(super) fn record(pid: u32, event: Event) -> io::Result<()> {
    // 宿主独占 browser 类别和各个启动里程碑，shell 仅允许子端的绘制计划。
    match event.cat.0.as_str() {
        "layout" | "update" | "layout.retry" | "layout.first_property" => {}
        "shell" if event.name.0 == "plan" => {}
        _ => return Err(invalid("invalid renderer trace category")),
    }
    let mut args = Vec::with_capacity(event.args.len());
    for (key, value) in &event.args {
        let key = key.0.as_str();
        if args.iter().any(|&(previous, _)| previous == key) {
            return Err(invalid("duplicate renderer trace argument"));
        }
        args.push((key, *value));
    }
    // 两个进程的 Instant 不可互传。墙钟只用于估计管道排队延迟，
    // 持续时间和宿主时间轴仍由各自的单调时钟计算。
    let delay = wall_us().saturating_sub(event.sent_us);
    trace::record_renderer(
        pid,
        RendererEvent {
            cat: &event.cat.0,
            name: &event.name.0,
            thread: event.thread,
            duration_us: event.duration_us,
            args: &args,
        },
        delay,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update() -> Event {
        Event::capture(RendererEvent {
            cat: "layout",
            name: "renderer.update",
            thread: 2,
            duration_us: Some(43),
            args: &[("restyled", 3), ("relayout_nodes", 0), ("full", 0)],
        })
    }

    fn round_trip(event: &Event) -> postcard::Result<Event> {
        postcard::from_bytes(&postcard::to_allocvec(event)?)
    }

    #[test]
    fn trace_retains_numeric_arguments_without_host_identity() {
        let event = round_trip(&update()).expect("renderer update");
        assert_eq!(event.cat.0, "layout");
        assert_eq!(event.name.0, "renderer.update");
        assert_eq!(event.thread, 2);
        assert_eq!(event.duration_us, Some(43));
        assert_eq!(event.args[0].0.0, "restyled");
        assert_eq!(event.args[0].1, 3);
        assert_eq!(event.args.len(), 3);
    }

    #[test]
    fn rejects_oversized_events_and_host_markers() {
        let mut event = update();
        event.name = Label("a".repeat(65));
        assert!(round_trip(&event).is_err());
        let mut event = update();
        event.args = (0..17).map(|v| (Label("n".into()), v)).collect();
        assert!(round_trip(&event).is_err());
        let mut event = update();
        event.args.push((Label("full".into()), 1));
        assert!(record(42, event).is_err());
        let mut event = update();
        event.cat = Label("browser".into());
        event.name = Label("navigation".into());
        assert!(record(42, event).is_err());
    }
}
