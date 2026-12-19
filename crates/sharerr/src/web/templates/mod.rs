//! Askama template structs and the one place they are turned into responses.
//!
//! Askama escapes `{{ }}` for HTML by default, which is what keeps a username or
//! an error message containing `<` from becoming markup. Nothing here should ever
//! reach for `|safe`.

use askama::Template;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};

mod items;
mod peers;
mod settings;
mod status;
mod topology;
pub use items::*;
pub use peers::*;
pub use settings::*;
pub use status::*;
pub use topology::*;

/// Render a template, or fail loudly rather than silently serving a blank page.
///
/// A template error is a bug in this crate — a missing field or a bad expression —
/// not something a visitor caused, so it is logged at `error` with the detail and
/// the page says only that it failed.
pub fn render<T: Template>(template: &T) -> Response {
    match template.render() {
        Ok(html) => Html(html).into_response(),
        Err(err) => {
            tracing::error!(error = %err, "failed to render a template");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "the page could not be rendered",
            )
                .into_response()
        }
    }
}

/// The running binary's version, for the page footer — so a bug report or a
/// "which build has that fix" question can be answered from any page.
pub fn version() -> &'static str {
    crate::VERSION
}

#[derive(Debug, Template)]
#[template(path = "setup.html")]
pub struct SetupPage {
    /// Drives the nav in `layout.html`. Always false here: nobody can be signed in
    /// on an instance that has no account yet.
    signed_in: bool,
    username: String,
    error: Option<String>,
    min_password_len: usize,
}

impl SetupPage {
    pub fn blank() -> Self {
        Self {
            signed_in: false,
            username: String::new(),
            error: None,
            min_password_len: super::auth::MIN_PASSWORD_LEN,
        }
    }

    /// Re-render with the username preserved.
    ///
    /// Losing what they typed on a mismatched-password error is a small thing that
    /// makes a first-run form feel broken.
    pub fn rejected(username: &str, error: &str) -> Self {
        Self {
            username: username.to_owned(),
            error: Some(error.to_owned()),
            ..Self::blank()
        }
    }
}

#[derive(Debug, Template)]
#[template(path = "login.html")]
pub struct LoginPage {
    signed_in: bool,
    username: String,
    error: Option<String>,
}

impl LoginPage {
    pub fn blank() -> Self {
        Self {
            signed_in: false,
            username: String::new(),
            error: None,
        }
    }

    pub fn rejected(username: &str, error: &str) -> Self {
        Self {
            signed_in: false,
            username: username.to_owned(),
            error: Some(error.to_owned()),
        }
    }
}

/// The sign-in step after the password, for an account with TOTP on.
#[derive(Debug, Template)]
#[template(path = "login_totp.html")]
pub struct TotpLoginPage {
    pub signed_in: bool,
    pub error: Option<String>,
}

/// Settings → Account → two-step sign-in: the enrolment QR and key while it
/// is off, the switch-off form while it is on.
#[derive(Debug, Template)]
#[template(path = "totp.html")]
pub struct TotpPage {
    pub signed_in: bool,
    pub username: String,
    pub enabled: bool,
    /// The secret being enrolled, carried by the form; empty once enabled.
    pub secret: String,
    /// Inline SVG of the enrolment URI; empty once enabled.
    pub qr_svg: String,
    pub otpauth_uri: String,
    pub saved: Option<String>,
    pub error: Option<String>,
}

/// One `<option>` in a `<select>`: the wire value and the text shown for it.
#[derive(Debug)]
pub struct SelectOption {
    pub value: &'static str,
    pub label: String,
}

impl SelectOption {
    /// An option labelled with its own value, capitalised.
    pub fn named(value: &'static str) -> Self {
        Self {
            value,
            label: crate::web::settings::title_case(value),
        }
    }
}

/// This instance's own addresses plus a copy-pasteable script for checking
/// them from another machine — see [`crate::web::debug`] for why the script
/// exists rather than a button that runs the check here.
#[derive(Debug, Template)]
#[template(path = "debug.html")]
pub struct DebugPage {
    pub signed_in: bool,
    pub tracker_base: Option<String>,
    pub client_base: Option<String>,
    pub feed_base: String,
    pub bind: String,
    pub tracker_bind: Option<String>,
    pub script: String,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn a_hostile_username_is_escaped_rather_than_rendered() {
        // The username is echoed back into the form after a failed attempt, which
        // makes it the one attacker-controlled string on these pages.
        let page = LoginPage::rejected("<script>alert(1)</script>", "nope");
        let html = page.render().unwrap();

        assert!(!html.contains("<script>alert(1)</script>"), "{html}");
        assert!(html.contains("&#60;script&#62;"), "{html}");
    }

    #[test]
    fn an_error_message_is_escaped_too() {
        let page = SetupPage::rejected("operator", "<b>bad</b>");
        let html = page.render().unwrap();
        assert!(!html.contains("<b>bad</b>"), "{html}");
    }

    #[test]
    fn the_setup_page_states_the_password_rule_it_enforces() {
        // The form's `minlength` and the server-side check are the same number, so
        // a user is never told one thing and refused by another.
        let html = SetupPage::blank().render().unwrap();
        assert!(html.contains(&format!(
            "minlength=\"{}\"",
            super::super::auth::MIN_PASSWORD_LEN
        )));
        assert!(html.contains(&format!(
            "At least {} characters",
            super::super::auth::MIN_PASSWORD_LEN
        )));
    }

    #[test]
    fn signed_out_pages_do_not_offer_navigation() {
        let html = LoginPage::blank().render().unwrap();
        assert!(!html.contains("Sign out"), "{html}");
        assert!(!html.contains("/settings"), "{html}");
    }

    /// Every settings path named in `settings.html` must be one the code actually
    /// writes.
    ///
    /// The template decides whether to disable a field by looking its dotted path
    /// up in a map whose keys are *generated* at runtime from `SHARERR_*`
    /// environment variables. Nothing tied those hand-typed literals to the schema,
    /// so a typo here compiled cleanly and simply never matched — rendering a field
    /// as editable while the environment had it pinned, and silently discarding the
    /// save. This is the check that closes that gap from the template side;
    /// `sharerr_core::config` covers the Rust side.
    #[test]
    fn every_lock_key_in_the_template_is_a_known_config_path() {
        use sharerr_core::config::config_paths;

        let templates = [include_str!("settings.html"), include_str!("macros.html")];
        let mut found = std::collections::BTreeSet::new();

        // No `ui::` prefix: `macros.html` calls its own macros unqualified.
        for line in templates.iter().flat_map(|template| template.lines()) {
            let mut rest = line;
            while let Some(at) = rest
                .find("lock_attr(locks, \"")
                .or_else(|| rest.find("locked(locks, \""))
                .or_else(|| rest.find("text_field(locks, \""))
                .or_else(|| rest.find("check_field(locks, \""))
            {
                let after = &rest[at..];
                let Some(open) = after.find('"') else { break };
                let Some(close) = after[open + 1..].find('"') else {
                    break;
                };
                found.insert(after[open + 1..open + 1 + close].to_owned());
                rest = &after[open + 1 + close..];
            }
        }

        assert!(
            !found.is_empty(),
            "parsed no lock keys — the macro syntax changed and this test went blind"
        );

        for key in &found {
            assert!(
                config_paths::ALL.contains(&key.as_str()),
                "settings.html locks {key:?}, which is not in config_paths::ALL — \
                 a typo here disables nothing and the save is discarded silently"
            );
        }
    }

    /// Every variant of the two topology enums renders to something the
    /// template can use: a status maps to a CSS class, and every drawn edge
    /// style has both a dash pattern and a tooltip, while `None` has neither
    /// (no line, so nothing to explain).
    #[test]
    fn every_node_status_and_edge_style_renders() {
        assert_eq!(NodeStatus::Ok.css_class(), "ok");
        assert_eq!(NodeStatus::Warn.css_class(), "warn");
        assert_eq!(NodeStatus::Error.css_class(), "error");
        assert_eq!(NodeStatus::Unknown.css_class(), "hint");

        for style in [
            EdgeStyle::Solid,
            EdgeStyle::Dashed,
            EdgeStyle::Dotted,
            EdgeStyle::Sparse,
        ] {
            assert!(!style.dasharray().is_empty(), "{style:?}");
            assert!(!style.describe().is_empty(), "{style:?}");
        }
    }
}
