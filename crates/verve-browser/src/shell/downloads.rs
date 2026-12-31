//! 下载列表的文案、动作和提示。两个前端把它放进命令栏，与历史、归档共用选择和键盘逻辑。

use std::collections::HashMap;

use super::commands::{Action as Command, Mode, Results};
use super::icons::ChromeIcon as Icon;
use super::palette::Row;
use crate::downloads::{Action, Downloads, Hold, Item, Preferences, State, folder_label};
use crate::url_bar::InternalPage;

/// 系统文件管理器的名称。
const REVEAL: &str = if cfg!(target_os = "macos") {
    "Show in Finder"
} else if cfg!(windows) {
    "Show in File Explorer"
} else {
    "Show in folder"
};

/// 十进制单位，与系统文件管理器和多数网站标注的大小一致。
pub fn size_label(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1000.;
    let mut unit = 0;
    // 按显示精度进位，避免出现 1000.0 KB。
    while value >= 999.95 && unit + 1 < UNITS.len() {
        value /= 1000.;
        unit += 1;
    }
    if value >= 100. || unit == 0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn time_left(item: &Item) -> Option<String> {
    let left = item.total?.checked_sub(item.received)?;
    let seconds = left.checked_div(item.speed)?.saturating_add(1);
    Some(match seconds {
        0..60 => format!("{seconds} s left"),
        60..3600 => format!("{} min left", seconds.div_ceil(60)),
        _ => format!("{} h left", seconds.div_ceil(3600)),
    })
}

/// 文件来自哪个网站。`blob:` 地址取创建它的页面。
fn site(url: &str) -> Option<String> {
    let url::Origin::Tuple(_, host, _) = url::Url::parse(url).ok()?.origin() else {
        return None;
    };
    let host = host.to_string();
    Some(host.strip_prefix("www.").map(str::to_owned).unwrap_or(host))
}

fn amount(item: &Item) -> String {
    match item.total {
        Some(total) => format!("{} of {}", size_label(item.received), size_label(total)),
        None => size_label(item.received),
    }
}

fn describe(item: &Item) -> String {
    let mut parts = match &item.state {
        State::Waiting => vec!["Waiting to start".to_owned()],
        State::Choosing => vec!["Choose where to save this file".to_owned()],
        State::Running => {
            let mut parts = vec![amount(item)];
            if item.speed > 0 {
                parts.push(format!("{}/s", size_label(item.speed)));
            }
            parts.extend(time_left(item));
            return parts.join(" · ");
        }
        State::Paused => vec!["Paused".to_owned(), amount(item)],
        State::Done => vec![size_label(item.received)],
        State::Cancelled => vec!["Cancelled".to_owned()],
        State::Failed(reason) => vec![reason.clone()],
        State::Held(Hold::Repeated) => {
            vec!["Blocked · the page started this without a click".to_owned()]
        }
        State::Held(Hold::Insecure) => {
            vec!["Blocked · this file would arrive over an insecure connection".to_owned()]
        }
    };
    parts.extend(site(&item.url));
    parts.join(" · ")
}

fn hint(item: &Item) -> String {
    match item.state {
        State::Running | State::Paused => item
            .progress()
            .map_or(String::new(), |p| format!("{:.0}%", (p * 100.).floor())),
        State::Held(_) => "Review".to_owned(),
        _ => String::new(),
    }
}

fn icon(state: &State) -> Icon {
    match state {
        State::Done => Icon::Check,
        State::Cancelled | State::Failed(_) => Icon::Stop,
        State::Held(_) => Icon::Shield,
        State::Paused => Icon::Clock,
        State::Waiting | State::Choosing | State::Running => Icon::Download,
    }
}

impl Mode {
    /// 内容来自下载列表而不是工作区，列表变化时需要原位刷新。
    pub fn is_downloads(self) -> bool {
        matches!(self, Self::Downloads | Self::Download(_))
    }
}

/// 命令栏在下载模式下的行和动作，同一个索引始终指向同一条命令。
pub fn results(
    downloads: &Downloads,
    prefs: &Preferences,
    mode: Mode,
    query: &str,
) -> (Vec<Row>, Vec<Command>) {
    let items = downloads.items();
    let mut list = Results::new(query);
    match mode {
        Mode::Download(id) => match items.iter().find(|item| item.id == id) {
            Some(item) => item_actions(item, &mut list),
            // 条目可能已被其他窗口移除。
            None => all(&items, prefs, &mut list),
        },
        _ => all(&items, prefs, &mut list),
    }
    list.finish()
}

fn all(items: &[Item], prefs: &Preferences, list: &mut Results<'_>) {
    for item in items {
        list.push(
            icon(&item.state),
            &item.name,
            &describe(item),
            &hint(item),
            Command::Mode(Mode::Download(item.id)),
        );
    }
    let folder = prefs
        .folder()
        .map_or_else(|| "Not set".to_owned(), |path| folder_label(&path));
    list.push(
        Icon::FolderOpen,
        "Open downloads folder",
        &folder,
        "",
        Command::Download(Action::Folder),
    );
    if items.iter().any(|item| !item.state.is_open()) {
        list.push(
            Icon::TabClose,
            "Clear finished downloads",
            "Files stay in their folders",
            "",
            Command::Download(Action::Clear),
        );
    }
    list.push(
        Icon::Settings,
        "Download settings",
        "Choose the folder, or ask for each file",
        "",
        Command::Settings(InternalPage::Settings),
    );
}

fn item_actions(item: &Item, list: &mut Results<'_>) {
    let id = item.id;
    let name = item.name.as_str();
    let mut push = |icon, title, detail: &str, action| {
        list.push(icon, title, detail, "", Command::Download(action));
    };
    match &item.state {
        State::Done => {
            push(Icon::External, "Open", name, Action::Open(id));
            push(Icon::Folder, REVEAL, name, Action::Reveal(id));
        }
        State::Waiting | State::Running => {
            push(Icon::Clock, "Pause", &describe(item), Action::Pause(id));
            push(Icon::Stop, "Cancel", name, Action::Cancel(id));
        }
        State::Choosing => push(Icon::Stop, "Cancel", name, Action::Cancel(id)),
        State::Paused => {
            push(
                Icon::Download,
                "Resume",
                &describe(item),
                Action::Resume(id),
            );
            push(Icon::Stop, "Cancel", name, Action::Cancel(id));
        }
        State::Cancelled | State::Failed(_) => {
            push(
                Icon::Reload,
                "Try again",
                &describe(item),
                Action::Resume(id),
            );
        }
        State::Held(_) => {
            push(Icon::Stop, "Don't download", name, Action::Remove(id));
            push(
                Icon::Download,
                "Download anyway",
                &describe(item),
                Action::Resume(id),
            );
        }
    }
    // 网页生成的内容没有可以分享的地址。
    if item.url.starts_with("http") {
        push(
            Icon::Copy,
            "Copy download link",
            &item.url[..item.url.floor_char_boundary(2048)],
            Action::CopyLink(id),
        );
    }
    if !item.state.is_open() {
        push(
            Icon::TabClose,
            "Remove from list",
            "The file stays in its folder",
            Action::Remove(id),
        );
    }
    list.push(
        Icon::Back,
        "All downloads",
        "",
        "",
        Command::Mode(Mode::Downloads),
    );
}

/// 执行后仍停留在下载列表，便于连续处理多个文件。
pub fn stays_open(action: Action) -> bool {
    !matches!(
        action,
        Action::Open(_) | Action::Reveal(_) | Action::CopyLink(_) | Action::Folder
    )
}

/// 工具栏按钮的状态。本次运行没有下载过，上次也没有留下未完成的下载时，不显示按钮。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Summary {
    pub active: usize,
    /// 所有已知大小的传输合计。
    pub progress: Option<f32>,
    /// 有下载在等待用户允许。
    pub held: bool,
}

impl Summary {
    pub fn label(&self) -> String {
        match (self.held, self.active) {
            (true, _) => "Downloads · needs your approval".to_owned(),
            (_, 0) => "Downloads".to_owned(),
            (_, count) => match self.progress {
                Some(p) => format!(
                    "Downloads · {count} in progress, {:.0}%",
                    (p * 100.).floor()
                ),
                None => format!("Downloads · {count} in progress"),
            },
        }
    }
}

/// 窗口上次看到的下载状态，用来刷新按钮和产生一次性的提示。
#[derive(Default)]
pub struct Watch {
    revision: u64,
    states: HashMap<u64, State>,
    summary: Option<Summary>,
}

impl Watch {
    /// 新窗口不重复提示已有的下载。
    pub fn new(downloads: &Downloads) -> Self {
        let mut watch = Self::default();
        watch.poll(downloads);
        watch
    }

    pub fn summary(&self) -> Option<Summary> {
        self.summary
    }

    /// 列表有变化时返回最新的提示，没有值得提示的事时内容为空。
    pub fn poll(&mut self, downloads: &Downloads) -> Option<Option<String>> {
        let revision = downloads.revision();
        if revision == self.revision {
            return None;
        }
        self.revision = revision;
        let items = downloads.items();
        let mut notice = None;
        // 列表从新到旧排列，倒序遍历后保留最近一条。
        for item in items.iter().rev() {
            let before = self.states.get(&item.id);
            if before == Some(&item.state) || (before.is_none() && item.restored) {
                continue;
            }
            notice = match &item.state {
                State::Running if !matches!(before, Some(State::Paused)) => {
                    Some(format!("Downloading {}", item.name))
                }
                State::Done => Some(format!("Saved {}", item.name)),
                State::Failed(reason) => Some(format!("Couldn't save {} · {reason}", item.name)),
                State::Held(_) => Some(format!(
                    "Blocked a download · Open Downloads to allow {}",
                    item.name
                )),
                _ => None,
            }
            .or(notice);
        }
        self.states = items
            .iter()
            .map(|item| (item.id, item.state.clone()))
            .collect();
        let current = |item: &Item| !item.restored || item.state.is_open();
        self.summary = items.iter().any(current).then(|| {
            let running = items
                .iter()
                .filter(|i| matches!(i.state, State::Waiting | State::Choosing | State::Running));
            let known = running.clone().filter(|i| i.total.is_some());
            let (received, total) = known.fold((0u64, 0u64), |(received, total), item| {
                (
                    received.saturating_add(item.received),
                    total.saturating_add(item.total.unwrap_or(0)),
                )
            });
            Summary {
                active: running.count(),
                progress: (total > 0).then(|| (received as f64 / total as f64).min(1.) as f32),
                held: items.iter().any(|i| matches!(i.state, State::Held(_))),
            }
        });
        #[cfg(target_os = "macos")]
        dock::reflect(self.summary, &items);
        Some(downloads.take_trouble().or(notice))
    }
}

/// 下载状态在程序坞里的样子。下载列表属于整个程序，几个窗口都会看到同一次变化，
/// 这里记住已经显示过的内容，图标只重画一次。
#[cfg(target_os = "macos")]
mod dock {
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    use verve_browser_components::dock::{self, Progress};

    use super::{Item, State, Summary};

    struct Shown {
        progress: Progress,
        /// 见过它没有完成的样子，完成时让“下载”文件夹跳一下。
        open: BTreeSet<u64>,
    }

    static SHOWN: Mutex<Shown> = Mutex::new(Shown {
        progress: Progress::None,
        open: BTreeSet::new(),
    });

    pub(super) fn reflect(summary: Option<Summary>, items: &[Item]) {
        let mut shown = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
        let progress = progress(summary);
        if shown.progress != progress {
            shown.progress = progress;
            dock::set_progress(progress);
        }
        for item in items {
            if item.state.is_open() {
                shown.open.insert(item.id);
            } else if shown.open.remove(&item.id)
                && item.state == State::Done
                && let Some(path) = &item.path
            {
                dock::download_finished(&path.to_string_lossy());
            }
        }
    }

    /// 图标上的进度精确到百分之一，传输再快也不会不停重画。
    pub(super) fn progress(summary: Option<Summary>) -> Progress {
        match summary {
            Some(Summary {
                active: 1..,
                progress,
                ..
            }) => progress.map_or(Progress::Unknown, |part| {
                Progress::Part(f64::from((part * 100.).floor()) / 100.)
            }),
            _ => Progress::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(state: State) -> Item {
        Item {
            id: 7,
            name: "report.pdf".to_owned(),
            url: "https://www.example.com/report.pdf?token=1".to_owned(),
            path: None,
            received: 12_400_000,
            total: Some(80_000_000),
            speed: 5_100_000,
            state,
            restored: false,
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_dock_icon_shows_whole_percents_while_something_is_arriving() {
        use verve_browser_components::dock::Progress;
        let shown = |active, progress| {
            dock::progress(Some(Summary {
                active,
                progress,
                held: false,
            }))
        };
        assert_eq!(dock::progress(None), Progress::None);
        assert_eq!(shown(0, Some(0.5)), Progress::None);
        assert_eq!(shown(2, None), Progress::Unknown);
        assert_eq!(shown(1, Some(0.256)), Progress::Part(0.25));
        assert_eq!(shown(1, Some(0.2599)), shown(1, Some(0.25)));
    }

    fn titles(state: State) -> Vec<(String, Command)> {
        let mut list = Results::new("");
        item_actions(&item(state), &mut list);
        let (rows, actions) = list.finish();
        rows.into_iter().map(|r| r.title).zip(actions).collect()
    }

    #[test]
    fn sizes_and_progress_read_like_the_file_manager() {
        for (bytes, label) in [
            (0, "0 B"),
            (999, "999 B"),
            (1_500, "2 KB"),
            (999_960, "1.0 MB"),
            (12_400_000, "12.4 MB"),
            (250_000_000, "250 MB"),
            (4_700_000_000, "4.7 GB"),
        ] {
            assert_eq!(size_label(bytes), label);
        }
        assert_eq!(
            describe(&item(State::Running)),
            "12.4 MB of 80.0 MB · 5.1 MB/s · 14 s left"
        );
        assert_eq!(hint(&item(State::Running)), "15%");
        assert_eq!(describe(&item(State::Done)), "12.4 MB · example.com");
        let made = Item {
            url: "blob:https://editor.example/8f1c".to_owned(),
            ..item(State::Done)
        };
        assert_eq!(describe(&made), "12.4 MB · editor.example");
    }

    #[test]
    fn every_state_offers_only_actions_that_apply() {
        let has = |state: State, action| {
            titles(state)
                .iter()
                .any(|(_, a)| *a == Command::Download(action))
        };
        assert_eq!(titles(State::Done)[0].0, "Open");
        assert!(has(State::Running, Action::Pause(7)) && !has(State::Running, Action::Remove(7)));
        assert!(has(State::Paused, Action::Resume(7)) && has(State::Paused, Action::Cancel(7)));
        assert!(has(State::Failed("x".into()), Action::Resume(7)));
        // 被拦下的下载默认选中安全的一项。
        assert_eq!(titles(State::Held(Hold::Insecure))[0].0, "Don't download");
        for state in [State::Done, State::Running, State::Cancelled] {
            let last = titles(state).pop().expect("actions");
            assert_eq!(last.1, Command::Mode(Mode::Downloads));
        }
    }

    #[test]
    fn an_empty_list_still_leads_to_the_folder_and_settings() {
        let (rows, actions) = results(
            &Downloads::default(),
            &Preferences::default(),
            Mode::Downloads,
            "",
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(actions[0], Command::Download(Action::Folder));
        assert_eq!(actions[1], Command::Settings(InternalPage::Settings));
        assert!(Watch::new(&Downloads::default()).summary().is_none());
    }
}
