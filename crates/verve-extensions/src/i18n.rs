//! Chrome extension internationalization (`chrome.i18n`): loads `_locales/<locale>/messages.json`,
//! performs fallback resolution to `default_locale`, and expands `$PLACEHOLDER$`, `$1`–`$9`, and
//! Chromium predefined `@@...` messages.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::id::ExtensionId;

/// One parsed entry in `_locales/<lang>/messages.json`.
#[derive(Clone, Debug, Deserialize)]
struct RawMessage {
    message: String,
    #[serde(default)]
    placeholders: HashMap<String, RawPlaceholder>,
}

#[derive(Clone, Debug, Deserialize)]
struct RawPlaceholder {
    content: String,
}

/// Serializable resolved i18n message entry transferred to out-of-process content scripts and
/// extension workers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerializedI18nMessage {
    pub template: String,
    #[serde(default)]
    pub placeholders: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
struct CompiledMessage {
    template: String,
    placeholders: HashMap<String, String>,
}

/// Per-extension message catalog loaded from `_locales/`.
#[derive(Clone, Debug)]
pub struct I18nCatalog {
    extension_id: ExtensionId,
    ui_locale: String,
    default_locale: Option<String>,
    /// Case-folded locale -> (case-folded key -> compiled message).
    locales: HashMap<String, HashMap<String, CompiledMessage>>,
}

impl I18nCatalog {
    /// Loads `_locales/` from `extension_root` (if present). Missing `_locales/` is valid when
    /// `default_locale` is not set.
    pub fn load(
        extension_id: ExtensionId,
        extension_root: &Path,
        default_locale: Option<String>,
        ui_locale: String,
    ) -> Result<Self, String> {
        let mut locales = HashMap::new();
        let locales_dir = extension_root.join("_locales");
        if locales_dir.is_dir() {
            for entry in fs::read_dir(&locales_dir).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                if !entry.path().is_dir() {
                    continue;
                }
                let lang = entry.file_name().to_string_lossy().to_ascii_lowercase();
                let file = entry.path().join("messages.json");
                if !file.is_file() {
                    continue;
                }
                let text = fs::read_to_string(&file)
                    .map_err(|e| format!("Failed to read _locales/{lang}/messages.json: {e}"))?;
                let parsed: HashMap<String, RawMessage> =
                    serde_json::from_str(text.trim_start_matches('\u{feff}'))
                        .map_err(|e| format!("Invalid _locales/{lang}/messages.json: {e}"))?;
                let compiled = parsed
                    .into_iter()
                    .map(|(k, v)| {
                        let placeholders = v
                            .placeholders
                            .into_iter()
                            .map(|(pk, pv)| (pk.to_ascii_lowercase(), pv.content))
                            .collect();
                        (
                            k.to_ascii_lowercase(),
                            CompiledMessage {
                                template: v.message,
                                placeholders,
                            },
                        )
                    })
                    .collect();
                locales.insert(lang, compiled);
            }
        }
        Ok(Self {
            extension_id,
            ui_locale,
            default_locale,
            locales,
        })
    }

    /// Creates an empty catalog for tests without disk locales.
    pub fn empty(extension_id: ExtensionId, ui_locale: String) -> Self {
        Self {
            extension_id,
            ui_locale,
            default_locale: None,
            locales: HashMap::new(),
        }
    }

    /// Reconstructs a catalog from a pre-resolved message map (for out-of-process content scripts
    /// and extension worker subprocesses).
    pub fn from_resolved(
        extension_id: ExtensionId,
        ui_locale: String,
        messages: BTreeMap<String, SerializedI18nMessage>,
    ) -> Self {
        let mut locales = HashMap::new();
        if !messages.is_empty() {
            let norm = ui_locale.replace('-', "_").to_ascii_lowercase();
            let compiled = messages
                .into_iter()
                .map(|(k, v)| {
                    (
                        k.to_ascii_lowercase(),
                        CompiledMessage {
                            template: v.template,
                            placeholders: v
                                .placeholders
                                .into_iter()
                                .map(|(pk, pv)| (pk.to_ascii_lowercase(), pv))
                                .collect(),
                        },
                    )
                })
                .collect();
            locales.insert(norm, compiled);
        }
        Self {
            extension_id,
            ui_locale,
            default_locale: None,
            locales,
        }
    }

    /// Flattens the active locale fallback chain into a serializable message map.
    pub fn resolved_messages(&self) -> BTreeMap<String, SerializedI18nMessage> {
        let mut out = BTreeMap::new();
        // Walk from lowest-priority fallback to highest-priority locale so higher-priority keys win.
        let chain = self.locale_fallback_chain();
        for loc in chain.iter().rev() {
            if let Some(entries) = self.locales.get(loc) {
                for (key, msg) in entries {
                    out.insert(
                        key.clone(),
                        SerializedI18nMessage {
                            template: msg.template.clone(),
                            placeholders: msg
                                .placeholders
                                .iter()
                                .map(|(k, v)| (k.clone(), v.clone()))
                                .collect(),
                        },
                    );
                }
            }
        }
        out
    }

    /// Returns the active UI locale (e.g. `"en-US"`).
    pub fn ui_language(&self) -> &str {
        &self.ui_locale
    }

    /// Resolves `chrome.i18n.getMessage(messageName, substitutions)`.
    pub fn message(&self, name: &str, substitutions: &[String]) -> String {
        if let Some(predefined) = self.predefined(name) {
            return predefined;
        }
        let key = name.to_ascii_lowercase();
        let candidates = self.locale_fallback_chain();
        let entry = candidates
            .iter()
            .find_map(|loc| self.locales.get(loc)?.get(&key));
        let Some(entry) = entry else {
            return String::new();
        };
        expand_template(&entry.template, &entry.placeholders, substitutions)
    }

    /// Resolves `__MSG_<name>__` placeholders inside manifest strings.
    pub fn localize_manifest_text(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("__MSG_") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 6..];
            if let Some(end) = after.find("__") {
                let key = &after[..end];
                let resolved = self.message(key, &[]);
                if resolved.is_empty() {
                    out.push_str(&rest[start..start + 6 + end + 2]);
                } else {
                    out.push_str(&resolved);
                }
                rest = &after[end + 2..];
            } else {
                out.push_str(&rest[start..]);
                return out;
            }
        }
        out.push_str(rest);
        out
    }

    fn predefined(&self, name: &str) -> Option<String> {
        let rtl = self.ui_locale.starts_with("ar") || self.ui_locale.starts_with("he");
        match name {
            "@@extension_id" => Some(self.extension_id.as_str().to_owned()),
            "@@ui_locale" => Some(self.ui_locale.replace('-', "_")),
            "@@bidi_dir" => Some(if rtl { "rtl" } else { "ltr" }.to_owned()),
            "@@bidi_reversed_dir" => Some(if rtl { "ltr" } else { "rtl" }.to_owned()),
            "@@bidi_start_edge" => Some(if rtl { "right" } else { "left" }.to_owned()),
            "@@bidi_end_edge" => Some(if rtl { "left" } else { "right" }.to_owned()),
            _ => None,
        }
    }

    fn locale_fallback_chain(&self) -> Vec<String> {
        let mut chain = Vec::new();
        let norm = self.ui_locale.replace('-', "_").to_ascii_lowercase();
        chain.push(norm.clone());
        if let Some((base, _)) = norm.split_once('_') {
            chain.push(base.to_owned());
        }
        if let Some(def) = &self.default_locale {
            let def_norm = def.replace('-', "_").to_ascii_lowercase();
            if !chain.contains(&def_norm) {
                chain.push(def_norm);
            }
        }
        chain
    }
}

fn expand_template(
    template: &str,
    placeholders: &HashMap<String, String>,
    substitutions: &[String],
) -> String {
    let mut out = String::with_capacity(template.len());
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        if i + 1 < chars.len() && chars[i + 1] == '$' {
            out.push('$');
            i += 2;
            continue;
        }
        if i + 1 < chars.len() && chars[i + 1].is_ascii_digit() && chars[i + 1] != '0' {
            let idx = (chars[i + 1] as usize) - ('1' as usize);
            if let Some(sub) = substitutions.get(idx) {
                out.push_str(sub);
            }
            i += 2;
            continue;
        }
        if let Some(end) = chars[i + 1..].iter().position(|&c| c == '$') {
            let name: String = chars[i + 1..i + 1 + end].iter().collect();
            if !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'@')
            {
                if let Some(content) = placeholders.get(&name.to_ascii_lowercase()) {
                    out.push_str(&expand_positional(content, substitutions));
                }
                i += end + 2;
                continue;
            }
        }
        out.push('$');
        i += 1;
    }
    out
}

fn expand_positional(content: &str, substitutions: &[String]) -> String {
    let mut out = String::with_capacity(content.len());
    let chars: Vec<char> = content.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '$' && i + 1 < chars.len() {
            if chars[i + 1] == '$' {
                out.push('$');
                i += 2;
                continue;
            }
            if chars[i + 1].is_ascii_digit() && chars[i + 1] != '0' {
                let idx = (chars[i + 1] as usize) - ('1' as usize);
                if let Some(sub) = substitutions.get(idx) {
                    out.push_str(sub);
                }
                i += 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}
