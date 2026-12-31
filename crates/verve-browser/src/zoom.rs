//! 网页缩放比例。按 Profile 和主机名记住，同一网站的标签共用一个值。

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use url::Url;

/// 每次增减停留的比例，单位为百分比。
const STOPS: [u16; 16] = [
    25, 33, 50, 67, 75, 80, 90, 100, 110, 125, 150, 175, 200, 250, 300, 400,
];
const NORMAL: u16 = 100;
/// 每行一个网站，写作 `125 example.com`。
const FILE: &str = "zoom.txt";
const MAX_SITES: usize = 4096;
const MAX_STORED: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    In,
    Out,
    Reset,
}

impl Step {
    /// 从 `now` 走一步后的比例。不在档位上的值会落到同方向的下一档。
    fn from(self, now: u16) -> u16 {
        match self {
            Self::Reset => NORMAL,
            Self::In => (STOPS.into_iter().find(|stop| *stop > now)).unwrap_or(now),
            Self::Out => (STOPS.into_iter().rev().find(|stop| *stop < now)).unwrap_or(now),
        }
    }
}

#[derive(Default)]
struct Levels {
    sites: BTreeMap<String, u16>,
    dir: Option<PathBuf>,
}

/// 克隆共享同一 Profile 的比例表。
#[derive(Clone, Default)]
pub struct Zooms(Arc<Mutex<Levels>>);

impl Zooms {
    fn lock(&self) -> MutexGuard<'_, Levels> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `url` 所在网站的比例，单位为百分比。
    pub fn percent(&self, url: &str) -> u16 {
        site(url)
            .and_then(|site| self.lock().sites.get(&site).copied())
            .unwrap_or(NORMAL)
    }

    /// 调整 `url` 所在网站的比例并返回新值。没有主机名的页面返回 `None`。
    pub fn step(&self, url: &str, step: Step) -> Option<(u16, io::Result<()>)> {
        let site = site(url)?;
        let mut levels = self.lock();
        let now = levels.sites.get(&site).copied().unwrap_or(NORMAL);
        let next = step.from(now);
        if next == now {
            return Some((now, Ok(())));
        }
        if next == NORMAL {
            levels.sites.remove(&site);
        } else if levels.sites.len() < MAX_SITES || levels.sites.contains_key(&site) {
            levels.sites.insert(site, next);
        }
        let saved = levels
            .dir
            .as_deref()
            .map_or(Ok(()), |dir| save(dir, &levels.sites));
        Some((next, saved))
    }

    /// 载入 Profile 目录里的比例，之后的改动写回同一目录。
    pub fn open(&self, dir: &Path) -> io::Result<()> {
        let mut levels = self.lock();
        levels.dir = Some(dir.to_owned());
        levels.sites = load(dir)?;
        Ok(())
    }
}

/// 缩放后给用户看的一句话。
pub fn notice(stepped: Option<(u16, io::Result<()>)>) -> String {
    match stepped {
        Some((percent, Ok(()))) => format!("Zoom {percent}%"),
        Some((percent, Err(error))) => {
            format!("Zoom {percent}% for this session · Couldn't save it: {error}")
        }
        None => "This page can't be zoomed.".into(),
    }
}

/// 比例按主机名保存。本地文件共用一个值。
fn site(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    match url.scheme() {
        "http" | "https" => {
            let host = url.host_str()?.trim_end_matches('.');
            (!host.is_empty()).then(|| host.to_owned())
        }
        "file" => Some("file:".into()),
        _ => None,
    }
}

fn load(dir: &Path) -> io::Result<BTreeMap<String, u16>> {
    let path = dir.join(FILE);
    let size = match fs::metadata(&path) {
        Ok(info) => info.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e),
    };
    if size > MAX_STORED {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Zoom levels exceed 2 MiB.",
        ));
    }
    let text = fs::read_to_string(path)?;
    let line = |line: &str| {
        let (percent, site) = line.split_once(' ')?;
        let percent = percent.parse().ok()?;
        // 手工改坏的值不能把页面缩到无法阅读。
        (STOPS.contains(&percent) && percent != NORMAL).then(|| (site.to_owned(), percent))
    };
    Ok(text.lines().filter_map(line).take(MAX_SITES).collect())
}

fn save(dir: &Path, sites: &BTreeMap<String, u16>) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let temp = dir.join(format!("zoom-{}.tmp", std::process::id()));
    let lines = sites
        .iter()
        .map(|(site, percent)| format!("{percent} {site}\n"));
    fs::write(&temp, lines.collect::<String>())?;
    fs::rename(temp, dir.join(FILE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_stop_at_the_ends_and_return_to_normal() {
        let zooms = Zooms::default();
        let page = "https://example.com/a";
        let step = |step| zooms.step(page, step).expect("a site").0;
        assert_eq!([step(Step::In), step(Step::In)], [110, 125]);
        assert_eq!(zooms.percent("http://example.com:8080/b"), 125);
        assert_eq!(zooms.percent("https://www.example.com/"), 100);
        for _ in 0..20 {
            step(Step::Out);
        }
        assert_eq!(zooms.percent(page), 25);
        assert_eq!(step(Step::Reset), 100);
        for _ in 0..20 {
            step(Step::In);
        }
        assert_eq!(zooms.percent(page), 400);
        assert!(zooms.step("verve://start", Step::In).is_none());
    }

    #[test]
    fn levels_survive_a_restart_and_unusable_ones_are_dropped() {
        let dir = std::env::temp_dir().join(format!("verve-zoom-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let first = Zooms::default();
        first.open(&dir).expect("no file yet");
        let (_, saved) = first.step("https://a.test/", Step::Out).expect("a site");
        saved.expect("levels are written");
        let again = Zooms::default();
        again.open(&dir).expect("levels load");
        assert_eq!(again.percent("https://a.test/x"), 90);
        fs::write(dir.join(FILE), "7 a.test\n150 b.test\nbroken\n").expect("write fixture");
        again.open(&dir).expect("levels load");
        assert_eq!(again.percent("https://a.test/"), 100);
        assert_eq!(again.percent("https://b.test/"), 150);
        let _ = fs::remove_dir_all(&dir);
    }
}
