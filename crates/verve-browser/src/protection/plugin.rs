//! 只接受声明数据。导入时把域名、路径和资源类型转为内部表示，网页加载不再读文件。

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use verve::browser_net::ResourceType;

const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_RULES: usize = 65_536;
const MAX_PATH: usize = 256;

pub(super) const KINDS: [ResourceType; 12] = [
    ResourceType::SubFrame,
    ResourceType::Stylesheet,
    ResourceType::Script,
    ResourceType::Image,
    ResourceType::Font,
    ResourceType::Object,
    ResourceType::Xhr,
    ResourceType::Ping,
    ResourceType::CspReport,
    ResourceType::Media,
    ResourceType::WebSocket,
    ResourceType::Other,
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plugin {
    name: String,
    pub enabled: bool,
    pub(super) rules: Arc<[Rule]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rule {
    pub domain: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_prefix: Option<Box<str>>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub types: u16,
    #[serde(default, skip_serializing_if = "is_default")]
    pub third_party: bool,
    #[serde(default, skip_serializing_if = "is_default")]
    pub allow: bool,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    name: String,
    rules: Vec<InputRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InputRule {
    domain: String,
    path_prefix: Option<Box<str>>,
    #[serde(default)]
    types: Vec<String>,
    #[serde(default)]
    third_party: bool,
    #[serde(default)]
    allow: bool,
}

impl Plugin {
    /// 子进程只需按规则包区分例外，不需要原始名称或用户选择的文件名。
    #[cfg(feature = "renderer-process")]
    pub(super) fn for_renderer(&self, id: usize) -> Self {
        Self {
            name: id.to_string(),
            enabled: true,
            rules: self.rules.clone(),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// 只读取用户选中的普通文件。目录、设备、管道及超限文件均不可用。
    pub fn load(path: &Path) -> Result<Self, String> {
        let meta = path.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() || meta.len() > MAX_BYTES as u64 {
            return Err("Choose a regular file up to 4 MiB.".into());
        }
        let mut text = String::with_capacity(meta.len() as usize);
        File::open(path)
            .and_then(|f| f.take((MAX_BYTES + 1) as u64).read_to_string(&mut text))
            .map_err(|e| e.to_string())?;
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Local rules");
        Self::parse(name, &text)
    }

    /// JSON 清单使用自身名称；纯文本 hosts/域名列表使用文件名。
    pub fn parse(name: &str, text: &str) -> Result<Self, String> {
        if text.len() > MAX_BYTES {
            return Err("Rule file exceeds 4 MiB.".into());
        }
        let text = text.trim_start_matches('\u{feff}').trim_start();
        let mut rules = Vec::new();
        let name = if text.starts_with('{') {
            let manifest: Manifest = serde_json::from_str(text).map_err(|e| e.to_string())?;
            if manifest.version != 1 {
                return Err("Unsupported plugin version. Expected 1.".into());
            }
            for (i, rule) in manifest.rules.into_iter().enumerate() {
                let rule = rule.compile().map_err(|e| format!("Rule {}: {e}", i + 1))?;
                push(&mut rules, rule)?;
            }
            manifest.name
        } else {
            for (i, line) in text.lines().enumerate() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('!') || line == "[Adblock Plus 2.0]" {
                    continue;
                }
                if line.starts_with('#') {
                    if ["##", "#@#", "#$#", "#?#"]
                        .iter()
                        .any(|p| line.starts_with(*p))
                    {
                        return Err(format!("Line {}: cosmetic filters are unsupported.", i + 1));
                    }
                    continue;
                }
                parse_line(line, &mut rules).map_err(|e| format!("Line {}: {e}", i + 1))?;
            }
            name.to_string()
        };
        let plugin = Self {
            name: name.trim().into(),
            enabled: true,
            rules: rules.into(),
        };
        plugin.validate()?;
        Ok(plugin)
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        if self.name.is_empty()
            || self.name.chars().count() > 80
            || self.name.contains(char::is_control)
        {
            return Err("Plugin names must contain 1–80 printable characters.".into());
        }
        if self.is_empty() || self.len() > MAX_RULES {
            return Err("A plugin must have 1–65,536 rules.".into());
        }
        for (i, rule) in self.rules.iter().enumerate() {
            if !valid_domain(&rule.domain)
                || !valid_prefix(rule.path_prefix.as_deref())
                || rule.types >= 1 << KINDS.len()
            {
                return Err(format!("Invalid stored rule {} in {}.", i + 1, self.name));
            }
        }
        Ok(())
    }
}

fn push(rules: &mut Vec<Rule>, rule: Rule) -> Result<(), String> {
    if rules.len() >= MAX_RULES {
        return Err("Plugin exceeds 65,536 rules.".into());
    }
    rules.push(rule);
    Ok(())
}

impl InputRule {
    fn compile(self) -> Result<Rule, String> {
        let mut types = 0;
        for name in &self.types {
            let Some(i) = KINDS
                .iter()
                .position(|k| k.name().eq_ignore_ascii_case(name))
            else {
                return Err(format!(
                    "Unsupported resource type: {}",
                    &name[..name.floor_char_boundary(40)]
                ));
            };
            types |= 1 << i;
        }
        if !valid_prefix(self.path_prefix.as_deref()) {
            return Err(
                "Use a URL path starting with /, up to 256 ASCII bytes, without ? or #.".into(),
            );
        }
        Ok(Rule {
            domain: domain(&self.domain)?,
            path_prefix: self.path_prefix,
            types,
            third_party: self.third_party,
            allow: self.allow,
        })
    }
}

fn parse_line(line: &str, rules: &mut Vec<Rule>) -> Result<(), String> {
    let mut names = line.split_whitespace();
    let first = names.next().ok_or("Expected domain.")?;
    let mut add = |host: &str, allow: bool| {
        push(
            rules,
            Rule {
                domain: domain(host)?,
                path_prefix: None,
                types: 0,
                third_party: false,
                allow,
            },
        )
    };
    if matches!(first, "0.0.0.0" | "127.0.0.1" | "::" | "::1") {
        let mut added = false;
        for host in names.take_while(|s| !s.starts_with('#')) {
            add(host, false)?;
            added = true;
        }
        if !added {
            return Err("Expected at least one hostname after the hosts address.".into());
        }
        return Ok(());
    }
    let (entry, allow) = line.strip_prefix("@@").map_or((line, false), |s| (s, true));
    if let Some(host) = entry.strip_prefix("||").and_then(|s| s.strip_suffix('^')) {
        add(host, allow)
    } else {
        add(line, false)
    }
}

fn domain(input: &str) -> Result<Arc<str>, String> {
    let host = input
        .strip_suffix('.')
        .unwrap_or(input)
        .to_ascii_lowercase();
    if !valid_domain(&host) {
        return Err("Expected a DNS name, an IPv4 address or a supported domain rule.".into());
    }
    Ok(host.into())
}

fn valid_domain(host: &str) -> bool {
    if host.len() > 253 || !host.contains('.') {
        return false;
    }
    if host
        .as_bytes()
        .iter()
        .all(|c| c.is_ascii_digit() || *c == b'.')
    {
        return host.parse::<std::net::Ipv4Addr>().is_ok();
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

fn valid_prefix(path: Option<&str>) -> bool {
    path.is_none_or(|s| {
        s.starts_with('/')
            && s.len() <= MAX_PATH
            && s.bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b'?' | b'#' | b'\\' | b'*'))
    })
}
