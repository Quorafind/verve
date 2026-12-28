//! 只有主窗口持有写锁。工作区按完整状态替换，写盘队列只保留最新一份待保存状态。

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use serde::{Deserialize, Serialize};

use super::{Pin, SavedTab, Split, Tier, VERSION, Workspace, clean_name, restorable};

/// GUI 使用独立的用户数据目录。无可用用户目录时切换到内存。
pub fn default_data_dir() -> Option<PathBuf> {
    let env_dir = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    #[cfg(windows)]
    let root = env_dir("LOCALAPPDATA");
    #[cfg(target_os = "macos")]
    let root = env_dir("HOME").map(|d| d.join("Library/Application Support"));
    #[cfg(not(any(windows, target_os = "macos")))]
    let root = env_dir("XDG_DATA_HOME").or_else(|| env_dir("HOME").map(|d| d.join(".local/share")));
    root.map(|d| d.join("Verve").join("Browser"))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(skip)]
    pub loaded: bool,
    pub workspace: Workspace,
    pub tabs: Vec<SavedTab>,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid or unsupported browser workspace",
    )
}

// JSON 命令接口中的整数必须可由 JavaScript 精确表示。该范围也给恢复后
// 连续分配空间、账号和标签留出足够的 u64 余量。
const MAX_SAVED_ID: u64 = (1 << 53) - 1;

fn validate_structure(w: &mut Workspace) -> io::Result<()> {
    w.set_component_config(w.component_config());
    let mut ids = HashSet::new();
    let mut identities = HashSet::new();
    if w.profiles
        .iter()
        .any(|p| p.identity == [0; 16] || !identities.insert(p.identity))
    {
        return Err(invalid());
    }
    let valid_id = |id: u64| id > 0 && id < w.next_id;
    if w.version != VERSION
        || w.next_id > MAX_SAVED_ID
        || !w.spaces.iter().any(|s| s.id == w.active)
    {
        return Err(invalid());
    }
    for id in w
        .profiles
        .iter()
        .map(|p| p.id)
        .chain(w.spaces.iter().map(|s| s.id))
        .chain(w.spaces.iter().flat_map(|s| s.folders.iter().map(|f| f.id)))
        .chain(w.favorites.iter().map(|f| f.id))
    {
        if !valid_id(id) || !ids.insert(id) {
            return Err(invalid());
        }
    }
    if w.spaces
        .iter()
        .any(|s| !w.profiles.iter().any(|p| p.id == s.profile))
    {
        return Err(invalid());
    }
    for space in &mut w.spaces {
        space.folder_order().ok_or_else(invalid)?;
        for folder in &mut space.folders {
            folder.name = clean_name(&folder.name);
            if folder.name.is_empty() {
                return Err(invalid());
            }
        }
    }
    for favorite in &mut w.favorites {
        favorite.url = restorable(&favorite.url).ok_or_else(invalid)?;
    }
    w.boosts
        .retain_profiles(|id| w.profiles.iter().any(|p| p.id == id));
    Ok(())
}

impl State {
    fn validate_tabs(&mut self) -> io::Result<()> {
        let w = &mut self.workspace;
        let profiles: HashSet<_> = w.profiles.iter().map(|p| p.id).collect();
        let spaces: HashMap<_, _> = w.spaces.iter().map(|s| (s.id, s)).collect();
        let mut ids = HashSet::new();
        let mut favorites = HashSet::new();
        let live = self.tabs.iter_mut().map(|tab| (tab, false));
        let archive = Arc::make_mut(&mut w.archive)
            .iter_mut()
            .map(|entry| (&mut entry.tab, true));
        for (tab, archived) in live.chain(archive) {
            let space = spaces.get(&tab.space).ok_or_else(invalid)?;
            // 切换空间账号后，原账号的标签仍应保留，不能强制匹配当前账号。
            if !profiles.contains(&tab.profile)
                || !(1..=MAX_SAVED_ID).contains(&tab.id)
                || !ids.insert(tab.id)
                || (archived && tab.tier != Tier::Today)
            {
                return Err(invalid());
            }
            tab.url = restorable(&tab.url).ok_or_else(invalid)?;
            if matches!(tab.tier, Tier::Pinned(_)) {
                if let Some(pin) = &mut tab.pin {
                    let pin = Arc::make_mut(pin);
                    pin.url = restorable(&pin.url).ok_or_else(invalid)?;
                    pin.label = pin
                        .label
                        .as_deref()
                        .map(clean_name)
                        .filter(|s| !s.is_empty());
                } else {
                    // 旧版存档只有当前网址，将它作为首次恢复后的固定入口。
                    tab.pin = Pin::new(&tab.url);
                }
            } else {
                tab.pin = None;
            }
            match tab.tier {
                Tier::Pinned(Some(folder)) if !space.folders.iter().any(|f| f.id == folder) => {
                    return Err(invalid());
                }
                Tier::Favorite(id)
                    if !w.favorites.iter().any(|f| f.id == id)
                        || !favorites.insert((id, tab.profile)) =>
                {
                    return Err(invalid());
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn validate(&mut self) -> io::Result<()> {
        validate_structure(&mut self.workspace)?;
        self.validate_tabs()?;
        let w = &mut self.workspace;
        let tabs: HashMap<_, _> = self.tabs.iter().map(|tab| (tab.id, tab)).collect();
        for space in &mut w.spaces {
            // 内联文档和预览不跨启动保存，保留其它可恢复的标签。
            let in_scope = |id: u64| {
                tabs.get(&id).is_some_and(|t| {
                    t.profile == space.profile
                        && (t.space == space.id || matches!(t.tier, Tier::Favorite(_)))
                })
            };
            space.selected = space.selected.filter(|id| in_scope(*id));
            let panes = &space.split.panes;
            let mut unique = HashSet::new();
            if !(2..=Split::LIMIT).contains(&panes.len())
                || panes
                    .iter()
                    .any(|p| !in_scope(p.id) || !unique.insert(p.id) || p.weight <= 0.)
                || (panes.iter().map(|p| p.weight).sum::<f32>() - 1.).abs() > 0.001
            {
                space.split = Split::default();
            }
        }
        Ok(())
    }
}

pub struct WorkspaceFile {
    queue: async_channel::Sender<State>,
    errors: async_channel::Receiver<String>,
    writer: Option<JoinHandle<()>>,
}

impl WorkspaceFile {
    pub fn read(root: &Path) -> io::Result<State> {
        let file = match File::open(root.join("workspace.json")) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(State::default()),
            Err(e) => return Err(e),
        };
        let mut state: State = serde_json::from_reader(io::BufReader::new(file))?;
        state.validate()?;
        state.loaded = true;
        Ok(state)
    }

    /// 没有主窗口的第一次外链启动也要先持久化身份，避免历史失去归属。
    /// 已有工作区只读，绝不把小窗的 URL 或布局保存为主窗口的状态。
    pub fn for_little(root: &Path) -> io::Result<State> {
        let state = Self::read(root)?;
        if state.loaded {
            return Ok(state);
        }
        let _lock = Self::lock(root)?;
        let mut state = Self::read(root)?;
        if !state.loaded {
            write_state(root, &state)?;
            state.loaded = true;
        }
        Ok(state)
    }

    fn lock(root: &Path) -> io::Result<File> {
        let mut dir = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dir.mode(0o700);
        }
        dir.recursive(true).create(root)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("workspace.lock"))?;
        lock.try_lock().map_err(io::Error::from)?;
        Ok(lock)
    }

    pub fn open(root: &Path, wake: async_channel::Sender<()>) -> io::Result<(Self, State)> {
        let lock = Self::lock(root)?;
        let state = Self::read(root)?;
        let (queue, rx) = async_channel::bounded(1);
        let (tx, errors) = async_channel::bounded(1);
        let root = root.to_owned();
        let writer = thread::Builder::new()
            .name("workspace-save".into())
            .spawn(move || {
                while let Ok(next) = rx.recv_blocking() {
                    if let Err(error) = write_state(&root, &next) {
                        let _ = tx.force_send(format!("Workspace not saved · {error}"));
                        let _ = wake.try_send(());
                    }
                }
                drop(lock);
            })?;
        Ok((
            Self {
                queue,
                errors,
                writer: Some(writer),
            },
            state,
        ))
    }

    pub fn save(&self, workspace: Workspace, tabs: Vec<SavedTab>) {
        let _ = self.queue.force_send(State {
            workspace,
            tabs,
            loaded: false,
        });
    }

    pub fn error(&self) -> Option<String> {
        self.errors.try_recv().ok()
    }
}

impl Drop for WorkspaceFile {
    fn drop(&mut self) {
        self.queue.close();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

fn write_state(root: &Path, state: &State) -> io::Result<()> {
    let temp = root.join(format!(
        "workspace-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.create_new(true).write(true).open(&temp)?;
    file.write_all(&serde_json::to_vec(state)?)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temp, root.join("workspace.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{Archived, Favorite};

    fn with_archive() -> State {
        let mut state = State::default();
        let tab = SavedTab {
            id: 1,
            profile: state.workspace.current().profile,
            space: state.workspace.active,
            tier: Tier::Today,
            pin: None,
            title: "Example".into(),
            url: "https://example.test/".into(),
            last_seen: 42,
        };
        state.tabs.push(tab.clone());
        state.workspace.archive_mut().push(Archived {
            tab: SavedTab { id: 2, ..tab },
            archived_at: 43,
        });
        state
    }

    #[test]
    fn component_layout_survives_restart_legacy_files_and_unrecognized_ids() -> io::Result<()> {
        use crate::shell::components::{Component, Config, Control, Dock};
        let dir = tempfile::tempdir()?;
        let mut state = with_archive();
        let mut config = Config::default();
        config.place(Component::Spaces, Dock::Right, None);
        config.set_visible(Component::Address, false);
        config.set_visible(Component::TabBar, true);
        config.set_control_visible(Control::Back, false);
        config.set_control_visible(Control::Library, false);
        config.left_width = 310.;
        config.left_open = false;
        config.right_width = 222.;
        state.workspace.set_component_config(config.clone());
        write_state(dir.path(), &state)?;
        let restored = WorkspaceFile::read(dir.path())?;
        assert_eq!(restored.workspace.component_config(), config);
        assert_eq!(restored.workspace.for_little().component_config(), config);

        let path = dir.path().join("workspace.json");
        let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        let workspace = saved["workspace"].as_object_mut().expect("workspace");
        assert!(workspace["components"].get("leftOpen").is_none());
        workspace.remove("components");
        let expected = Config {
            left_open: false,
            left_width: 310.,
            ..Config::default()
        };
        for old in [true, false] {
            if !old {
                saved["workspace"]["components"] = serde_json::json!({"top":["future-component"]});
            }
            fs::write(&path, serde_json::to_vec(&saved)?)?;
            let loaded = WorkspaceFile::read(dir.path())?;
            assert_eq!(loaded.workspace.component_config(), expected);
            assert_eq!(loaded.tabs[0].id, state.tabs[0].id);
            assert_eq!(loaded.workspace.archive.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn nested_folders_roundtrip_and_root_folders_need_no_parent_field() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut state = with_archive();
        let root = state.workspace.create_folder("Work".into());
        let child = state.workspace.create_subfolder(root, "Docs").unwrap();
        state.tabs[0].tier = Tier::Pinned(Some(child));
        state.workspace.current_mut().folders[0].collapsed = true;
        state.workspace.current_mut().folders[1].name = " 文\n档 ".into();
        write_state(dir.path(), &state)?;
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("workspace.json"))?)?;
        let folders = &json["workspace"]["spaces"][0]["folders"];
        assert!(folders[0].get("parent").is_none());
        assert_eq!(folders[1]["parent"], root);
        let restored = WorkspaceFile::read(dir.path())?;
        let space = restored.workspace.current();
        assert!(space.folders[0].collapsed);
        assert_eq!(space.folder_depth(child), 1);
        assert_eq!(space.folders[1].name, "文档");
        assert_eq!(restored.tabs[0].tier, Tier::Pinned(Some(child)));
        Ok(())
    }

    #[test]
    fn invalid_folder_trees_never_reach_the_sidebar() {
        let mut state = State::default();
        let root = state.workspace.create_folder("Root".into());
        let child = state.workspace.create_subfolder(root, "Child").unwrap();
        let third = state.workspace.create_subfolder(child, "Three").unwrap();
        let fourth = state.workspace.create_subfolder(third, "Four").unwrap();
        state.workspace.create_folder("Five".into());
        state.validate().unwrap();
        state.workspace.current_mut().folders[4].parent = Some(fourth);
        assert!(state.validate().is_err());
        state.workspace.current_mut().folders[4].parent = None;
        for parent in [root, child, u64::MAX] {
            state.workspace.current_mut().folders[0].parent = Some(parent);
            assert!(state.validate().is_err());
        }
        state.workspace.current_mut().folders[0].parent = None;
        state.workspace.current_mut().folders[1].name = "\n ".into();
        assert!(state.validate().is_err());
        state.workspace.current_mut().folders[1].name = "Child".into();
        state.workspace.active = state.workspace.create_space("Other".into(), None);
        state.workspace.create_folder("Other".into());
        state.workspace.current_mut().folders[0].parent = Some(root);
        assert!(state.validate().is_err());
    }

    #[test]
    fn pinned_entry_survives_navigation_and_upgrades_old_workspaces() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut state = with_archive();
        state.tabs[0].tier = Tier::Pinned(None);
        state.tabs[0].url = "https://user:pw@origin.test/path".into();
        write_state(dir.path(), &state)?;
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("workspace.json"))?)?;
        assert!(json["tabs"][0].get("pin").is_none());
        let mut state = WorkspaceFile::read(dir.path())?;
        let tab = &mut state.tabs[0];
        assert_eq!(tab.pin, Pin::new("https://origin.test/path"));
        tab.url = "https://example.test/other".into();
        tab.pin = Some(Arc::new(Pin {
            url: "https://user:pw@origin.test/path".into(),
            label: Some(format!("  中\n文{}  ", "🗂".repeat(70))),
        }));
        write_state(dir.path(), &state)?;
        let state = WorkspaceFile::read(dir.path())?;
        let tab = &state.tabs[0];
        assert_eq!(tab.url, "https://example.test/other");
        let pin = tab.pin.as_ref().expect("恢复固定入口");
        assert_eq!(pin.url, "https://origin.test/path");
        assert_eq!(pin.label, Some(format!("中文{}", "🗂".repeat(62))));
        write_state(dir.path(), &state)?;
        assert_eq!(WorkspaceFile::read(dir.path())?.tabs[0].pin, tab.pin);
        Ok(())
    }

    #[test]
    fn pin_validation_rejects_bad_entries_and_discards_unrelated_metadata() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut state = with_archive();
        state.tabs[0].tier = Tier::Pinned(None);
        for url in ["data:,x", "file:///tmp/x", "verve://unknown"] {
            assert!(Pin::new(url).is_none());
            state.tabs[0].pin = Some(Arc::new(Pin {
                url: url.into(),
                label: None,
            }));
            write_state(dir.path(), &state)?;
            assert!(
                matches!(WorkspaceFile::read(dir.path()), Err(e) if e.kind() == io::ErrorKind::InvalidData)
            );
        }
        state.tabs[0].pin = Some(Arc::new(Pin {
            url: "verve://flags/".into(),
            label: Some("  \t\0  ".into()),
        }));
        state.validate()?;
        let pin = state.tabs[0].pin.as_ref().expect("固定入口");
        assert_eq!(pin.url, "verve://flag");
        assert_eq!(pin.label, None);
        state.tabs[0].tier = Tier::Today;
        state.workspace.archive_mut()[0].tab.pin = state.tabs[0].pin.clone();
        state.validate()?;
        assert!(state.tabs[0].pin.is_none());
        assert!(state.workspace.archive[0].tab.pin.is_none());
        Ok(())
    }

    #[test]
    fn snapshot_shares_archive_until_a_write_and_keeps_the_json_array() {
        let mut state = with_archive();
        let snapshot = state.clone();
        assert!(Arc::ptr_eq(
            &state.workspace.archive,
            &snapshot.workspace.archive
        ));
        state.workspace.archive_mut()[0].tab.title = "Changed".into();
        assert!(!Arc::ptr_eq(
            &state.workspace.archive,
            &snapshot.workspace.archive
        ));
        assert_eq!(snapshot.workspace.archive[0].tab.title, "Example");
        let json = serde_json::to_value(&snapshot).expect("序列化快照");
        assert_eq!(json["workspace"]["archive"][0]["tab"]["title"], "Example");
        let restored: State = serde_json::from_value(json).expect("读取原数组格式");
        assert_eq!(restored.workspace.archive[0].tab.title, "Example");
    }

    #[test]
    fn reject_exhausted_counters_and_invalid_archive_references() {
        for id in [0, MAX_SAVED_ID + 1, u64::MAX - 1, u64::MAX] {
            let mut state = with_archive();
            state.workspace.next_id = id;
            assert!(state.validate().is_err());
            let mut state = with_archive();
            state.tabs[0].id = id;
            assert!(state.validate().is_err());
            let mut state = with_archive();
            state.workspace.archive_mut()[0].tab.id = id;
            assert!(state.validate().is_err());
        }
        let mut state = with_archive();
        state.workspace.archive_mut()[0].tab.space = 99;
        assert!(state.validate().is_err());
        let mut state = with_archive();
        state.workspace.archive_mut()[0].tab.id = state.tabs[0].id;
        assert!(state.validate().is_err());
        let mut state = with_archive();
        let duplicate = state.workspace.archive[0].clone();
        state.workspace.archive_mut().push(duplicate);
        assert!(state.validate().is_err());
    }

    #[test]
    fn restore_sanitizes_all_addresses_and_preserves_inactive_account_tabs() {
        let mut state = with_archive();
        let w = &mut state.workspace;
        let new_profile = w.create_profile("Other".into());
        w.current_mut().profile = new_profile;
        let id = w.next_id();
        let url = "https://me:pw@host.test/文";
        w.favorites.push(Favorite {
            id,
            url: url.into(),
            title: String::new(),
        });
        state.tabs[0].url = url.into();
        w.archive_mut()[0].tab.url = url.into();
        state.validate().expect("旧账号标签仍可恢复");
        let expected = "https://host.test/%E6%96%87";
        assert_eq!(state.tabs[0].url, expected);
        assert_eq!(state.workspace.favorites[0].url, expected);
        assert_eq!(state.workspace.archive[0].tab.url, expected);
        state.validate().expect("规范化后可再次加载");
    }

    #[test]
    fn old_percent_encoded_archive_loads_but_excessive_addresses_are_rejected() {
        let mut state = with_archive();
        let url = format!("https://example.test/{}", "%E6%96%87".repeat(20_000));
        state.workspace.archive_mut()[0].tab.url.clone_from(&url);
        state.validate().expect("兼容旧版编码后的长地址");
        assert_eq!(state.workspace.archive[0].tab.url, url);
        state.workspace.archive_mut()[0].tab.url.push_str(&url);
        assert!(state.validate().is_err());
    }

    #[test]
    fn orphaned_boosts_do_not_apply_to_future_profiles() {
        let mut state = State::default();
        let w = &mut state.workspace;
        let existing = w.current().profile;
        let future = w.next_id;
        let site = "https://example.test";
        for id in [existing, future] {
            w.boosts.set(
                id,
                site,
                crate::boosts::Boost {
                    size: Some(18),
                    ..Default::default()
                },
            );
        }
        state.validate().expect("保留有效的账号规则");
        assert!(state.workspace.boosts.rule(existing, site).is_some());
        assert!(state.workspace.boosts.rule(future, site).is_none());
    }

    #[test]
    fn first_external_launch_has_a_durable_identity_and_does_not_hold_the_lock() {
        let dir = tempfile::tempdir().expect("data root");
        let first = WorkspaceFile::for_little(dir.path()).expect("first external launch");
        assert!(first.loaded);
        let (_file, main) =
            WorkspaceFile::open(dir.path(), async_channel::bounded(1).0).expect("main window");
        assert_eq!(
            main.workspace.profiles[0].identity,
            first.workspace.profiles[0].identity
        );
        assert!(main.tabs.is_empty());
        let next = WorkspaceFile::for_little(dir.path()).expect("external launch while locked");
        assert_eq!(
            main.workspace.profiles[0].identity,
            next.workspace.profiles[0].identity
        );
    }

    #[test]
    fn single_writer_and_last_update_survive_restart() {
        let dir = tempfile::tempdir().expect("test profile");
        let open = || WorkspaceFile::open(dir.path(), async_channel::bounded(1).0);
        let (file, mut state) = open().expect("create");
        assert!(open().is_err());
        for i in 0..10 {
            state.workspace.current_mut().name = format!("Space {i}");
            file.save(state.workspace.clone(), vec![]);
        }
        drop(file);
        let (_, restored) = open().expect("reopen");
        assert_eq!(restored.workspace.current().name, "Space 9");
    }

    #[test]
    fn unreadable_workspace_is_preserved() {
        let dir = tempfile::tempdir().expect("test profile");
        let path = dir.path().join("workspace.json");
        fs::write(&path, "{").expect("bad file");
        assert!(WorkspaceFile::open(dir.path(), async_channel::bounded(1).0).is_err());
        assert_eq!(fs::read_to_string(&path).expect("preserved"), "{");
    }

    #[test]
    fn reject_cross_profile_or_duplicate_saved_tab() {
        let mut s = State::default();
        let mut tab = SavedTab {
            id: 1,
            profile: 2,
            space: s.workspace.active,
            tier: Tier::Today,
            pin: None,
            title: "Example".into(),
            url: "https://example.test/".into(),
            last_seen: 42,
        };
        s.tabs.push(tab.clone());
        assert!(s.validate().is_err());
        tab.profile = s.workspace.current().profile;
        s.tabs[0] = tab.clone();
        assert!(s.validate().is_ok());
        s.tabs.push(tab);
        assert!(s.validate().is_err());
    }
}
