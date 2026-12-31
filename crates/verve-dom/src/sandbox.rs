//! HTML `<iframe sandbox>` & CSP `sandbox` directive bitflags with monotonic narrowing.
//!
//! Used both inside `verve-dom` (for local and remote documents) and in the host browser process
//! so a compromised OOPIF renderer can never loosen sandbox restrictions imposed by its ancestors
//! or server CSP headers.

/// Effective HTML sandbox flags for a browsing context.
///
/// When `active == false`, no sandbox restriction is in effect (`SandboxFlags::NONE`).
/// When `active == true`, every capability is **denied by default** unless explicitly allowed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct SandboxFlags {
    active: bool,
    allow_same_origin: bool,
    allow_scripts: bool,
    allow_forms: bool,
    allow_modals: bool,
    allow_popups: bool,
    allow_popups_to_escape_sandbox: bool,
    allow_top_navigation: bool,
    allow_top_navigation_by_user_activation: bool,
    allow_downloads: bool,
    allow_pointer_lock: bool,
}

impl SandboxFlags {
    /// No sandbox restrictions active (ordinary top-level document or unsandboxed frame).
    pub const NONE: Self = Self {
        active: false,
        allow_same_origin: false,
        allow_scripts: false,
        allow_forms: false,
        allow_modals: false,
        allow_popups: false,
        allow_popups_to_escape_sandbox: false,
        allow_top_navigation: false,
        allow_top_navigation_by_user_activation: false,
        allow_downloads: false,
        allow_pointer_lock: false,
    };

    /// Fully locked-down sandbox (equivalent to `<iframe sandbox="">`).
    pub const STRICT: Self = Self {
        active: true,
        ..Self::NONE
    };

    /// Parses an HTML `sandbox` attribute value (space-separated tokens, case-insensitive).
    pub fn from_attr(attr: &str) -> Self {
        let mut flags = Self::STRICT;
        for token in attr.split_ascii_whitespace() {
            if token.eq_ignore_ascii_case("allow-same-origin") {
                flags.allow_same_origin = true;
            } else if token.eq_ignore_ascii_case("allow-scripts") {
                flags.allow_scripts = true;
            } else if token.eq_ignore_ascii_case("allow-forms") {
                flags.allow_forms = true;
            } else if token.eq_ignore_ascii_case("allow-modals") {
                flags.allow_modals = true;
            } else if token.eq_ignore_ascii_case("allow-popups") {
                flags.allow_popups = true;
            } else if token.eq_ignore_ascii_case("allow-popups-to-escape-sandbox") {
                flags.allow_popups_to_escape_sandbox = true;
            } else if token.eq_ignore_ascii_case("allow-top-navigation") {
                flags.allow_top_navigation = true;
            } else if token.eq_ignore_ascii_case("allow-top-navigation-by-user-activation") {
                flags.allow_top_navigation_by_user_activation = true;
            } else if token.eq_ignore_ascii_case("allow-downloads") {
                flags.allow_downloads = true;
            } else if token.eq_ignore_ascii_case("allow-pointer-lock") {
                flags.allow_pointer_lock = true;
            }
        }
        flags
    }

    /// Parses and intersects all `Content-Security-Policy: sandbox ...` response directives.
    pub fn from_csp_headers(headers: &[(String, String)]) -> Self {
        let mut combined = Self::NONE;
        for (name, value) in headers {
            if !name.eq_ignore_ascii_case("content-security-policy") {
                continue;
            }
            for policy in value.split(',') {
                for directive in policy.split(';').map(str::trim) {
                    let mut parts = directive.split_ascii_whitespace();
                    let Some(first) = parts.next() else {
                        continue;
                    };
                    if first.eq_ignore_ascii_case("sandbox") {
                        let rest = directive[first.len()..].trim();
                        combined = combined.restrict(Self::from_attr(rest));
                    }
                }
            }
        }
        combined
    }

    /// Monotonically narrows `self` with `child`: a child frame or response policy may only add
    /// restrictions, never loosen any capability denied by an ancestor.
    #[must_use]
    pub fn restrict(self, child: Self) -> Self {
        match (self.active, child.active) {
            (false, false) => Self::NONE,
            (true, false) => self,
            (false, true) => child,
            (true, true) => Self {
                active: true,
                allow_same_origin: self.allow_same_origin && child.allow_same_origin,
                allow_scripts: self.allow_scripts && child.allow_scripts,
                allow_forms: self.allow_forms && child.allow_forms,
                allow_modals: self.allow_modals && child.allow_modals,
                allow_popups: self.allow_popups && child.allow_popups,
                allow_popups_to_escape_sandbox: self.allow_popups_to_escape_sandbox
                    && child.allow_popups_to_escape_sandbox,
                allow_top_navigation: self.allow_top_navigation && child.allow_top_navigation,
                allow_top_navigation_by_user_activation: self
                    .allow_top_navigation_by_user_activation
                    && child.allow_top_navigation_by_user_activation,
                allow_downloads: self.allow_downloads && child.allow_downloads,
                allow_pointer_lock: self.allow_pointer_lock && child.allow_pointer_lock,
            },
        }
    }

    /// Whether any sandbox restriction is active on this frame.
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Checks whether the HTML sandbox keyword `allow` is permitted (fail-closed on unknown tokens
    /// when sandbox is active).
    pub fn allows(&self, allow: &str) -> bool {
        if !self.active {
            return true;
        }
        if allow.eq_ignore_ascii_case("allow-same-origin") {
            self.allow_same_origin
        } else if allow.eq_ignore_ascii_case("allow-scripts") {
            self.allow_scripts
        } else if allow.eq_ignore_ascii_case("allow-forms") {
            self.allow_forms
        } else if allow.eq_ignore_ascii_case("allow-modals") {
            self.allow_modals
        } else if allow.eq_ignore_ascii_case("allow-popups") {
            self.allow_popups
        } else if allow.eq_ignore_ascii_case("allow-popups-to-escape-sandbox") {
            self.allow_popups_to_escape_sandbox
        } else if allow.eq_ignore_ascii_case("allow-top-navigation") {
            self.allow_top_navigation
        } else if allow.eq_ignore_ascii_case("allow-top-navigation-by-user-activation") {
            self.allow_top_navigation_by_user_activation
        } else if allow.eq_ignore_ascii_case("allow-downloads") {
            self.allow_downloads
        } else if allow.eq_ignore_ascii_case("allow-pointer-lock") {
            self.allow_pointer_lock
        } else {
            false
        }
    }

    pub const fn allows_same_origin(&self) -> bool {
        !self.active || self.allow_same_origin
    }

    pub const fn allows_scripts(&self) -> bool {
        !self.active || self.allow_scripts
    }

    pub const fn allows_forms(&self) -> bool {
        !self.active || self.allow_forms
    }

    pub const fn allows_modals(&self) -> bool {
        !self.active || self.allow_modals
    }

    pub const fn allows_popups(&self) -> bool {
        !self.active || self.allow_popups
    }

    pub const fn allows_downloads(&self) -> bool {
        !self.active || self.allow_downloads
    }

    pub const fn allows_top_navigation(&self, user_activated: bool) -> bool {
        !self.active
            || self.allow_top_navigation
            || (user_activated && self.allow_top_navigation_by_user_activation)
    }

    /// Flags inherited by a newly opened auxiliary popup window (`allow-popups-to-escape-sandbox`).
    #[must_use]
    pub const fn for_popup(self) -> Self {
        if self.active && self.allow_popups_to_escape_sandbox {
            Self::NONE
        } else {
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SandboxFlags;

    #[test]
    fn restrict_is_strictly_monotonic_and_fail_closed() {
        let parent = SandboxFlags::from_attr("allow-scripts allow-forms");
        assert!(parent.is_active());
        assert!(parent.allows_scripts());
        assert!(parent.allows_forms());
        assert!(!parent.allows_same_origin());
        assert!(!parent.allows_popups());
        assert!(!parent.allows("unknown-token"));

        // Child tries to escalate by adding `allow-same-origin` and `allow-popups`.
        let child = SandboxFlags::from_attr("allow-same-origin allow-popups allow-scripts");
        let effective = parent.restrict(child);
        assert!(effective.allows_scripts());
        assert!(!effective.allows_same_origin());
        assert!(!effective.allows_popups());
        assert!(!effective.allows_forms());

        // Unsandboxed child inside sandboxed parent inherits parent's restrictions.
        assert_eq!(parent.restrict(SandboxFlags::NONE), parent);
    }

    #[test]
    fn csp_sandbox_header_intersects_multiple_policies() {
        let headers = vec![
            (
                "Content-Security-Policy".to_owned(),
                "default-src 'self'; sandbox allow-scripts allow-forms".to_owned(),
            ),
            (
                "content-security-policy".to_owned(),
                "sandbox allow-scripts allow-same-origin".to_owned(),
            ),
        ];
        let parsed = SandboxFlags::from_csp_headers(&headers);
        assert!(parsed.is_active());
        assert!(parsed.allows_scripts());
        assert!(!parsed.allows_forms());
        assert!(!parsed.allows_same_origin());
    }
}
