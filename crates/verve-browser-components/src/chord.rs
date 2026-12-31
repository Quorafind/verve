//! 快捷键的平台写法。共享代码统一书写 `Ctrl+Shift+N`，其中 `Ctrl` 代表主修饰键。
//! macOS 按系统菜单的顺序显示为 `⇧⌘N`，其他平台原样显示。

/// 当前平台上展示给用户的写法。
pub fn chord(keys: &str) -> String {
    display(keys, cfg!(target_os = "macos"))
}

fn display(keys: &str, mac: bool) -> String {
    if !mac {
        return keys.to_owned();
    }
    let (mut alt, mut shift, mut primary) = (false, false, false);
    let mut key = keys;
    // `Ctrl++` 中最后的加号是按键本身。
    while let Some((modifier, rest)) = key.split_once('+').filter(|(_, rest)| !rest.is_empty()) {
        match modifier {
            "Ctrl" => primary = true,
            "Shift" => shift = true,
            "Alt" => alt = true,
            _ => break,
        }
        key = rest;
    }
    let mut out = String::with_capacity(keys.len());
    for (held, symbol) in [(alt, '⌥'), (shift, '⇧'), (primary, '⌘')] {
        if held {
            out.push(symbol);
        }
    }
    out.push_str(match key {
        "Enter" => "↩",
        "Tab" => "⇥",
        "Backspace" => "⌫",
        "Esc" => "esc",
        key => key,
    });
    out
}

#[cfg(test)]
mod tests {
    use super::display;

    #[test]
    fn mac_uses_the_system_symbols_and_order() {
        for (keys, mac) in [
            ("Ctrl+T", "⌘T"),
            ("Ctrl+Shift+N", "⇧⌘N"),
            ("Alt+D", "⌥D"),
            ("Ctrl+Alt+Shift+I", "⌥⇧⌘I"),
            ("Ctrl+Shift+←/→", "⇧⌘←/→"),
            ("Ctrl+1–9", "⌘1–9"),
            ("Ctrl++", "⌘+"),
            ("Ctrl+Shift+Enter", "⇧⌘↩"),
            ("Esc", "esc"),
        ] {
            assert_eq!(display(keys, true), mac);
            assert_eq!(display(keys, false), keys);
        }
    }
}
