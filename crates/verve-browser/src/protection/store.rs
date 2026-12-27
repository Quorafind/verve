//! 规则包单独保存，避免每次调整标签顺序都把数万条规则重新序列化。

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use super::Settings;
use super::index::MAX_PLUGINS;

const MAX_STORED: usize = 24 * 1024 * 1024;
const MAX_TOTAL_RULES: usize = 120_000;

impl Settings {
    pub fn load(dir: &Path) -> io::Result<Self> {
        let file = match File::open(dir.join("protection.json")) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        let mut bytes = Vec::new();
        file.take((MAX_STORED + 1) as u64).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_STORED {
            return Err(invalid("Protection settings exceed 24 MiB."));
        }
        let value: Self = serde_json::from_slice(&bytes)?;
        value.validate().map_err(invalid)?;
        Ok(value)
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        self.validate().map_err(invalid)?;
        let mut bytes = Vec::new();
        serde_json::to_writer(&mut bytes, self)?;
        if bytes.len() > MAX_STORED {
            return Err(invalid("Protection settings exceed 24 MiB."));
        }
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(dir)?;
        let mut options = OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let (temp, mut file) = loop {
            let key = SEQ.fetch_add(1, Ordering::Relaxed);
            let temp = dir.join(format!("protection-{}-{key}.tmp", std::process::id()));
            match options.write(true).create_new(true).open(&temp) {
                Ok(file) => break (temp, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temp, dir.join("protection.json"))
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        if self.plugins.len() > MAX_PLUGINS {
            return Err("A profile supports up to 30 plugins.".into());
        }
        if self.paused.len() > 4096
            || self.paused.iter().any(|s| {
                s.len() > 253
                    || s.is_empty()
                    || !s.is_ascii()
                    || s.bytes()
                        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
            })
        {
            return Err("Invalid paused site or more than 4,096 paused sites.".into());
        }
        let mut names = HashSet::new();
        let mut total = 0;
        for plugin in &self.plugins {
            total += plugin.len();
            if total > MAX_TOTAL_RULES {
                return Err("A profile supports up to 120,000 rules.".into());
            }
            if !names.insert(plugin.name().to_ascii_lowercase()) {
                return Err("A plugin with that name is already installed.".into());
            }
            plugin.validate()?;
        }
        Ok(())
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
