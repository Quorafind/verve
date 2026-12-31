//! 小窗的来源账号。编号只在一个工作区内唯一，跨窗口和跨进程一律按持久身份匹配。

use std::sync::Arc;

use crate::workspace::Workspace;

/// 没有可用的来源账号时，链接留在小窗里。
pub const NOT_KEPT: &str = "Couldn't open this link in its original profile.";
/// 页面会在主窗口重新加载，用户输入过的内容仍在小窗里。
pub const KEPT_WITH_EDITS: &str = "Opened in Verve. Your edits are still in this window.";

/// 小窗打开时所在的账号和空间。
#[derive(Clone)]
pub struct Origin {
    context: Arc<Workspace>,
}

impl Origin {
    pub fn of(workspace: &Workspace) -> Self {
        Self {
            context: Arc::new(workspace.for_little()),
        }
    }

    /// 只含来源账号和空间的工作区，用来启动小窗。
    pub fn workspace(&self) -> Workspace {
        Workspace::clone(&self.context)
    }

    /// 即使新建的工作区也有 Profile 1，只有持久身份一致时才是同一个账号。
    pub fn profile_in(&self, workspace: &Workspace) -> Option<u64> {
        let identity = self.context.profiles[0].identity;
        workspace
            .profiles
            .iter()
            .find(|p| p.identity == identity)
            .map(|p| p.id)
    }

    /// 应打开链接的空间。原空间已删除或换了账号时，使用同账号的其他空间。
    pub fn space_in(&self, workspace: &Workspace) -> Option<u64> {
        let profile = self.profile_in(workspace)?;
        workspace
            .spaces
            .iter()
            .filter(|space| space.profile == profile)
            .max_by_key(|space| space.id == self.context.active)
            .map(|space| space.id)
    }

    /// 当前空间是否使用来源账号。切换空间后再核对，绝不把链接打开到另一个账号。
    pub fn is_current(&self, workspace: &Workspace) -> bool {
        self.profile_in(workspace) == Some(workspace.current().profile)
    }

    /// 让新打开的主窗口进入来源账号。`loaded` 表示工作区来自磁盘。
    pub fn bind(&self, workspace: &mut Workspace, loaded: bool) {
        if !loaded {
            // 空目录或纯内存启动时不能使用第二次随机生成的默认身份。
            workspace.clone_from(&self.context);
            return;
        }
        if let Some(space) = self.space_in(workspace) {
            workspace.active = space;
            return;
        }
        let profile = self.profile_in(workspace).unwrap_or_else(|| {
            // 冷启动小窗和保留之间，另一个进程可能已创建了同编号的新工作区。
            // 为来源分配空闲编号，已有账号、Boosts、标签和空间绑定都保持不变。
            let mut original = self.context.profiles[0].clone();
            original.id = workspace.next_id();
            let id = original.id;
            workspace.profiles.push(original);
            id
        });
        workspace.active =
            workspace.create_space(self.context.current().name.clone(), Some(profile));
    }
}

#[cfg(test)]
mod tests;
