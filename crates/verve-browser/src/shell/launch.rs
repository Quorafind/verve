//! 桌面入口共用的启动参数。宿主自己的开关由宿主处理，其余含义在各版本中保持一致。

use std::path::PathBuf;

use super::inbox::external_url;
use crate::url_bar::normalize_input;

/// 要打开的网址、窗口形式和数据目录。
#[derive(Debug, Default)]
pub struct Launch {
    pub urls: Vec<String>,
    /// 只开一个紧凑窗口。
    pub little: bool,
    pub in_memory: bool,
    pub data_dir: Option<PathBuf>,
    /// 启动时自动加载的 Chrome 兼容扩展路径（解压目录、`.zip` 或 `.crx`）。
    pub extensions: Vec<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Taken {
    /// 已经处理，继续读下一个参数。
    Yes,
    Help,
    Version,
    /// 不是共用选项，由宿主处理或报错。
    No,
}

impl Launch {
    /// 处理一个参数，需要取值时从 `rest` 继续读取。
    pub fn take(
        &mut self,
        arg: &str,
        rest: &mut impl Iterator<Item = String>,
    ) -> Result<Taken, &'static str> {
        match arg {
            "--help" | "-h" => return Ok(Taken::Help),
            "--version" | "-V" | "-v" => return Ok(Taken::Version),
            "--little" => self.little = true,
            "--in-memory" => self.in_memory = true,
            "--data-dir" => {
                self.data_dir = Some(path(rest).ok_or("--data-dir requires a directory")?);
            }
            "--load-extension" => {
                self.extensions.push(
                    path(rest).ok_or("--load-extension requires an extension path")?,
                );
            }
            "--external" => {
                // 系统处理程序只传入一条 URL。拒绝其它参数，防止外部链接变成启动选项。
                let url = rest
                    .next()
                    .and_then(|url| external_url(&url))
                    .ok_or("--external requires an HTTP(S) URL")?;
                if self.little || !self.urls.is_empty() || rest.next().is_some() {
                    return Err("--external must be followed by a single URL");
                }
                self.little = true;
                self.urls.push(url);
            }
            // 写错的选项留给宿主报错，不能当成搜索词发给搜索引擎。
            _ if arg.starts_with('-') => return Ok(Taken::No),
            _ => self.urls.push(normalize_input(arg)),
        }
        Ok(Taken::Yes)
    }

    /// 读完所有参数后检查互相冲突的选择。
    pub fn check(&self) -> Result<(), &'static str> {
        if self.in_memory && self.data_dir.is_some() {
            return Err("choose either --in-memory or --data-dir");
        }
        if self.little && self.urls.len() > 1 {
            return Err("Little windows accept a single address");
        }
        Ok(())
    }

    /// 指定的目录总是生效。调试、截图等隔离运行默认不读写日常工作区。
    pub fn data_root(
        &self,
        isolated: bool,
        usual: impl FnOnce() -> Option<PathBuf>,
    ) -> Option<PathBuf> {
        match &self.data_dir {
            Some(dir) => Some(dir.clone()),
            None if self.in_memory || isolated => None,
            None => usual(),
        }
    }
}

/// 读取一个路径。后面紧跟另一个选项时视为漏写。
pub fn path(rest: &mut impl Iterator<Item = String>) -> Option<PathBuf> {
    rest.next()
        .filter(|value| !value.is_empty() && !value.starts_with('-'))
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(args: &[&str]) -> Result<(Launch, Vec<String>), &'static str> {
        let mut launch = Launch::default();
        let mut other = Vec::new();
        let mut args = args.iter().map(|s| (*s).to_owned());
        while let Some(arg) = args.next() {
            if launch.take(&arg, &mut args)? == Taken::No {
                other.push(arg);
            }
        }
        launch.check()?;
        Ok((launch, other))
    }

    #[test]
    fn a_mistyped_option_never_becomes_a_search() {
        let (launch, other) = read(&["example.org", "--data-dirr", "-x", "two words"]).unwrap();
        assert_eq!(other, ["--data-dirr", "-x"]);
        assert_eq!(
            launch.urls,
            [
                "https://example.org".to_owned(),
                normalize_input("two words")
            ]
        );
    }

    #[test]
    fn an_external_link_stands_alone() {
        let (launch, _) = read(&["--data-dir", "d", "--external", "https://a.test/?q=1"]).unwrap();
        assert!(launch.little);
        assert_eq!(launch.urls, ["https://a.test/?q=1"]);
        for args in [
            &["--external"][..],
            &["--external", "--little"],
            &["--external", "file:///local"],
            &["--external", "https://a.test/", "--in-memory"],
            &["b.test", "--external", "https://a.test/"],
            &["--little", "a.test", "b.test"],
        ] {
            assert!(read(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn a_chosen_directory_wins_over_isolation() {
        let usual = || Some(PathBuf::from("usual"));
        let root = |args: &[&str], isolated| read(args).unwrap().0.data_root(isolated, usual);
        assert_eq!(root(&[], false), usual());
        assert_eq!(root(&[], true), None);
        assert_eq!(root(&["--in-memory"], false), None);
        assert_eq!(root(&["--data-dir", "d"], true), Some("d".into()));
        for args in [
            &["--data-dir"][..],
            &["--data-dir", "--little"],
            &["--data-dir", "d", "--in-memory"],
        ] {
            assert!(read(args).is_err(), "{args:?}");
        }
    }
}
