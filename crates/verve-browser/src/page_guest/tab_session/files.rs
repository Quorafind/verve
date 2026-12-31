//! 网页的 `<input type=file>`：页面说明要几个、什么类型，由前端打开系统的选择框。

use std::path::PathBuf;

use verve_browser_components::mime;
use verve_dom::FileRequest;
use verve_page::PageInput;

use super::TabSession;

/// `accept` 只用来预先筛选，过长的内容不值得处理。
const ACCEPT_LIMIT: usize = 4096;

/// 哪个页面的哪个输入框要文件。选好后交给 [`TabSession::answer_files`]。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChoice {
    request: FileRequest,
    tab: u64,
    frame: u64,
    generation: u64,
}

impl FileChoice {
    pub fn multiple(&self) -> bool {
        self.request.multiple
    }

    pub fn title(&self) -> &'static str {
        if self.request.multiple {
            "Choose files"
        } else {
            "Choose a file"
        }
    }

    /// 选择框的筛选项。页面没有限定类型时为空；限定了也保留“所有文件”，它只是建议。
    pub fn filters(&self) -> Vec<(String, Vec<String>)> {
        let extensions = mime::accepted(&self.request.accept);
        if extensions.is_empty() {
            return Vec::new();
        }
        vec![
            ("Supported files".to_owned(), extensions),
            ("All files".to_owned(), vec!["*".to_owned()]),
        ]
    }
}

impl TabSession {
    /// 页面进程不可信：看不见的标签不能弹出选择框，同一页面同时只有一个。
    pub(super) fn ask_files(&self, frame: u64, mut request: FileRequest) -> Option<FileChoice> {
        if !self.visible || self.choosing.replace(true) {
            return None;
        }
        if request.accept.len() > ACCEPT_LIMIT {
            request.accept.clear();
        }
        Some(FileChoice {
            request,
            tab: self.id,
            frame,
            generation: self.generation(),
        })
    }

    /// 选择框的结果，没有文件表示取消。期间换了文档就作废，另一个页面不该读到这些文件。
    pub fn answer_files(&self, choice: &FileChoice, paths: Vec<PathBuf>) {
        if choice.tab != self.id || choice.generation != self.generation() {
            return;
        }
        self.choosing.set(false);
        if !paths.is_empty() {
            // 选好的文件和填过的内容一样，后台休眠会丢掉它。
            self.typed.set(true);
        }
        self.send_to_frame(
            choice.frame,
            PageInput::Files {
                node: choice.request.node,
                paths,
            },
        );
    }
}
