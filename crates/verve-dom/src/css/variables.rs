//! Custom properties (CSS Variables 1): how the value of one is kept, and how a `var()` or an
//! `if()` is replaced by what it stands for.

use std::collections::{HashMap, HashSet};

use super::media::Environment;
use super::style::Style;
use super::syntax::split_slices;

/// A custom property's value as it is kept: without the white space around it, or one space
/// when that is all there is (CSS Variables 1 §2.1).
pub(crate) fn custom_value(value: &str) -> &str {
    match value.trim() {
        "" => " ",
        trimmed => trimmed,
    }
}

// One substitution yields at most 64 KiB; a cycle or an overrun makes the value invalid, so
// the blow-up is never passed on to descendants.
pub(super) const MAX_VARIABLE_BYTES: usize = 64 * 1024;

fn next_var(value: &str, from: usize) -> Option<usize> {
    next_substitution(value, from).and_then(|(at, is_if)| (!is_if).then_some(at))
}

/// The next place in `value`, from `from` on, where `var(` or `if(` starts: its index and
/// whether it is `if(`.
fn next_substitution(value: &str, from: usize) -> Option<(usize, bool)> {
    let mut quote = None;
    let mut escaped = false;
    for (offset, c) in value[from..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
        } else if matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if value[..from + offset].ends_with(is_name_char) {
            // In the middle of a name: `myvar(` is no `var(`.
        } else if value[from + offset..].starts_with("var(") {
            return Some((from + offset, false));
        } else if value[from + offset..].starts_with("if(") {
            return Some((from + offset, true));
        }
    }
    None
}

/// Whether a character may stand inside a name or a number, so that two of them side by side
/// would be one token.
fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_') || !c.is_ascii()
}

/// Appends `text` to `out`. Substitution replaces whole tokens and never makes one out of two
/// (CSS Variables 1 §3): what would read as one token with what stands before it is kept apart.
fn push_tokens(out: &mut String, text: &str) {
    let (Some(last), Some(first)) = (out.chars().last(), text.chars().next()) else {
        out.push_str(text);
        return;
    };
    let starts_one = is_name_char(first) || matches!(first, '.' | '%' | '(');
    if starts_one && (is_name_char(last) || matches!(last, '.' | '#' | '@' | '+')) {
        out.push(' ');
    }
    out.push_str(text);
}

/// What stands between a pair of braces around the whole of `text`: an argument may be wrapped
/// in them so that the commas inside are its own (CSS Values 5 §2.2).
fn unbraced(text: &str) -> &str {
    text.strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .map_or(text, str::trim)
}

/// The two arguments of a `var()` whose inside is `inner`, as written: only the first comma, and
/// none between braces, parts them.
fn split_arguments(inner: &str) -> (&str, Option<&str>) {
    let braced = inner.trim_start().starts_with('{');
    let from = braced
        .then(|| inner.find('}'))
        .flatten()
        .unwrap_or_default();
    match split_slices(&inner[from..], |c| c == ',').first() {
        Some(name) if from + name.len() < inner.len() => {
            let comma = from + name.len();
            (&inner[..comma], Some(&inner[comma + 1..]))
        }
        _ => (inner, None),
    }
}

/// The name of a `var()` whose inside is `inner`, and its fallback.
fn var_arguments(inner: &str) -> (&str, Option<&str>) {
    let (name, fallback) = split_arguments(inner);
    (unbraced(name.trim()), fallback.map(|f| unbraced(f.trim())))
}

fn is_custom_name(name: &str) -> bool {
    name.len() > 2 && name.starts_with("--") && !name.contains([' ', '\t', '\n', '(', '{'])
}

/// Whether every `var()` in `value` is one that parses: something stands where the name goes,
/// and braces, if any, are around the whole of an argument. What stands there is read as a name
/// only once it is substituted (CSS Variables 2 §3).
pub(crate) fn substitutions_parse(value: &str) -> bool {
    let braces_whole = |argument: &str| {
        let argument = argument.trim();
        !argument.contains(['{', '}']) || unbraced(argument).len() < argument.len()
    };
    let mut from = 0;
    while let Some((start, is_if)) = next_substitution(value, from) {
        from = start + if is_if { 3 } else { 4 };
        if is_if {
            continue;
        }
        // The end of the sheet closes a `var(` left open.
        let end = super::if_fn::matching_close(value, from).unwrap_or(value.len());
        let (name, fallback) = split_arguments(&value[from..end]);
        if unbraced(name.trim()).is_empty()
            || !braces_whole(name)
            || !fallback.is_none_or(braces_whole)
        {
            return false;
        }
    }
    true
}

/// Whether `value` can only be worked out once the custom properties it may read are: it has an
/// `if()`, or a `var()` whose name another one gives.
fn waits(value: &str) -> bool {
    let mut from = 0;
    while let Some((start, is_if)) = next_substitution(value, from) {
        if is_if {
            return true;
        }
        from = start + 4;
        if next_substitution(value, from)
            .is_some_and(|(next, _)| value[from..next].trim().is_empty())
        {
            return true;
        }
    }
    false
}

/// `custom`, worked out among themselves and against what `resolved` holds already, which they
/// are added to as they come out: the ones that read each other in a cycle, or a `var()` that
/// cannot be filled, are left out.
///
/// A value with an `if()` in it is worked out after the others: which branch it takes may read
/// them, and only the branch taken is read at all, so a cycle in a branch not taken is none.
pub(super) fn resolve_custom_into(
    custom: &HashMap<String, String>,
    resolved: &mut Style,
    env: &Environment,
) {
    let plain: HashMap<String, String> = custom
        .iter()
        .filter(|(_, value)| !waits(value))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let dependencies = var_dependencies(&plain);
    let order = finishing_order(&plain, &dependencies);
    let invalid = cyclic_names(&order, &dependencies);
    for name in order {
        if !invalid.contains(&name)
            && let Some(value) = substitute(&plain[&name], &*resolved, 0)
        {
            resolved.insert(name, value);
        }
    }
    let mut pending: Vec<&String> = custom
        .iter()
        .filter_map(|(name, value)| (waits(value) && resolved.get(name).is_none()).then_some(name))
        .collect();
    loop {
        let mut progress = false;
        let mut still = Vec::new();
        for name in pending {
            match substitute_env(&custom[name], &*resolved, env, 0) {
                Some(value) => {
                    resolved.insert(name.clone(), value);
                    progress = true;
                }
                None => still.push(name),
            }
        }
        pending = still;
        if !progress {
            break;
        }
    }
}

/// For each custom property, the custom properties its value reads through `var()`.
fn var_dependencies(custom: &HashMap<String, String>) -> HashMap<String, Vec<String>> {
    custom
        .iter()
        .map(|(name, value)| {
            let mut dependencies = Vec::new();
            let mut from = 0;
            while let Some(start) = next_var(value, from) {
                from = start + 4;
                let name = value[from..].split([',', ')']).next().unwrap_or("").trim();
                if custom.contains_key(name) {
                    dependencies.push(name.to_owned());
                }
            }
            (name.clone(), dependencies)
        })
        .collect()
}

/// The names in the order a depth-first walk over `dependencies` finishes them: what a name
/// reads before it, unless they read each other.
fn finishing_order(
    custom: &HashMap<String, String>,
    dependencies: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    let mut visited = HashSet::new();
    let mut order = Vec::new();
    for name in custom.keys() {
        if visited.insert(name.clone()) {
            finish_from(name, dependencies, &mut visited, &mut order);
        }
    }
    order
}

/// The depth-first walk from `start`: each name is pushed on `order` once all it reads is.
fn finish_from(
    start: &str,
    dependencies: &HashMap<String, Vec<String>>,
    visited: &mut HashSet<String>,
    order: &mut Vec<String>,
) {
    let mut stack = vec![(start.to_owned(), 0)];
    while let Some((name, index)) = stack.last().cloned() {
        let Some(next) = dependencies[&name].get(index) else {
            stack.pop();
            order.push(name);
            continue;
        };
        stack.last_mut().expect("the stack was just read from").1 += 1;
        if visited.insert(next.clone()) {
            stack.push((next.clone(), 0));
        }
    }
}

/// The names that read themselves, directly or through others: each strongly connected component
/// of more than one name, or of one that reads itself. Walks back over the whole component, not
/// only the path one back edge came along.
fn cyclic_names(order: &[String], dependencies: &HashMap<String, Vec<String>>) -> HashSet<String> {
    let mut reversed = HashMap::<String, Vec<String>>::new();
    for (name, dependencies) in dependencies {
        for dependency in dependencies {
            reversed
                .entry(dependency.clone())
                .or_default()
                .push(name.clone());
        }
    }
    let mut visited = HashSet::new();
    let mut invalid = HashSet::new();
    for name in order.iter().rev() {
        if !visited.insert(name.clone()) {
            continue;
        }
        let component = component_of(name, &reversed, &mut visited);
        if component.len() > 1 || dependencies[name].contains(name) {
            invalid.extend(component);
        }
    }
    invalid
}

/// Everything that can reach `start` by reading, not yet `visited`: its strongly connected
/// component, when the walk goes in finishing order.
fn component_of(
    start: &str,
    reversed: &HashMap<String, Vec<String>>,
    visited: &mut HashSet<String>,
) -> Vec<String> {
    let mut component = Vec::new();
    let mut stack = vec![start.to_owned()];
    while let Some(at) = stack.pop() {
        component.push(at.clone());
        for next in reversed.get(&at).into_iter().flatten() {
            if visited.insert(next.clone()) {
                stack.push(next.clone());
            }
        }
    }
    component
}

/// Where a custom property is looked up when a `var()` is read: a style, or a map of them.
pub(super) trait Lookup {
    fn custom(&self, name: &str) -> Option<&String>;
}

impl Lookup for HashMap<String, String> {
    fn custom(&self, name: &str) -> Option<&String> {
        self.get(name)
    }
}

impl Lookup for Style {
    fn custom(&self, name: &str) -> Option<&String> {
        self.get(name)
    }
}

pub(super) fn substitute<L: Lookup + ?Sized>(
    value: &str,
    custom: &L,
    depth: usize,
) -> Option<String> {
    substitute_env(value, custom, &Environment::default(), depth)
}

/// [`substitute`], with the environment an `if()`'s `media()` tests are asked of: `var()` is
/// filled in from `custom`, and `if()` is replaced by the branch of its first test that holds.
pub(super) fn substitute_env<L: Lookup + ?Sized>(
    value: &str,
    custom: &L,
    env: &Environment,
    depth: usize,
) -> Option<String> {
    if value.len() > MAX_VARIABLE_BYTES || depth >= 64 {
        return None;
    }
    let mut out = String::new();
    let mut from = 0;
    while let Some((start, is_if)) = next_substitution(value, from) {
        push_tokens(&mut out, &value[from..start]);
        let inner_start = start + if is_if { 3 } else { 4 };
        let end = super::if_fn::matching_close(value, inner_start)?;
        let inner = &value[inner_start..end];
        let replacement = if is_if {
            let chosen = super::if_fn::choose_branch(inner, custom, env, depth)?;
            substitute_env(&chosen, custom, env, depth + 1)?
        } else {
            let (written, fallback) = var_arguments(inner);
            // The name may itself be substituted, and one that comes to no name is not set.
            let name = if next_substitution(written, 0).is_some() {
                substitute_env(written, custom, env, depth + 1).unwrap_or_default()
            } else {
                written.to_owned()
            };
            let name = unbraced(name.trim());
            match custom.custom(name).filter(|_| is_custom_name(name)) {
                Some(value) => value.clone(),
                None => substitute_env(fallback?, custom, env, depth + 1)?,
            }
        };
        if out.len().saturating_add(replacement.len()) > MAX_VARIABLE_BYTES {
            return None;
        }
        push_tokens(&mut out, &replacement);
        from = end + 1;
    }
    if out.len().saturating_add(value.len() - from) > MAX_VARIABLE_BYTES {
        return None;
    }
    push_tokens(&mut out, &value[from..]);
    Some(out)
}
