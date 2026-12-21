//! What the analyst hands a kernel when it runs on a release, and the model
//! version that records it (NEX-365).
//!
//! A kernel's result depends on two things that change over time: the agent
//! definition it was written from (`agent_version`, baked into the prep image
//! and sent with its upload) and what the analyst gives it to read
//! (`input_version`, [`KERNEL_INPUT_VERSION`]). Together they are the model
//! version, `<agent_version>/i<input_version>`, stored on every kernel, test
//! run and decision.
//!
//! Every path that runs a kernel on a release builds its input here, so the
//! golden test in `tests/kernel_input.rs` sees exactly what a kernel gets.
//! Change anything a kernel reads (a field, the text's layout, the language
//! code) and that test fails until [`KERNEL_INPUT_VERSION`] is bumped.

use serde_json::{json, Value};
use verdict_sdk::Lang;

/// The version of the kernel input's format and content. Bump it whenever what
/// a kernel gets changes, then refresh the snapshot of `tests/kernel_input.rs`
/// (`REFRESH_KERNEL_INPUT_SNAPSHOT=1`).
pub const KERNEL_INPUT_VERSION: i32 = 1;

/// The `agent_version` of a kernel whose upload did not say: a prep image from
/// before NEX-365, or a value that is not a version.
pub const UNKNOWN_AGENT_VERSION: &str = "unknown";

/// The longest `agent_version` accepted from an upload.
pub const MAX_AGENT_VERSION_CHARS: usize = 64;

/// What a kernel is run on: the bytes written into its `verdict_input` buffer
/// and the language code passed to `verdict_run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelInput {
    /// The release text, UTF-8.
    pub text: Vec<u8>,
    /// The release's language.
    pub lang: Lang,
}

impl KernelInput {
    /// The input of a release whose text is already composed (the release
    /// path's `special.events` text) and whose language tag is `lang`.
    pub fn new(text: String, lang: &str) -> KernelInput {
        KernelInput {
            text: text.into_bytes(),
            lang: Lang::from_tag(lang),
        }
    }

    /// The input of an MFN feed item: its title and text as
    /// [`release_text`] composes them.
    pub fn from_mfn(title: Option<&str>, text: Option<&str>, lang: &str) -> KernelInput {
        KernelInput::new(release_text(title, text), lang)
    }

    /// Everything the kernel gets, as JSON, for the golden snapshot. A field
    /// added to [`KernelInput`] does not compile until it is added here.
    pub fn snapshot(&self) -> Value {
        let KernelInput { text, lang } = self;
        json!({
            "lang_code": lang.code(),
            "text": String::from_utf8_lossy(text),
        })
    }
}

/// The release text a kernel reads from an MFN item: the title, a blank line,
/// MFN's text.
pub fn release_text(title: Option<&str>, text: Option<&str>) -> String {
    format!(
        "{}\n\n{}",
        title.unwrap_or_default(),
        text.unwrap_or_default()
    )
}

/// The `agent_version` to store for an upload's value: the value when it looks
/// like a version (at most [`MAX_AGENT_VERSION_CHARS`] of ASCII letters,
/// digits, `.`, `-`, `_`, `+`), else [`UNKNOWN_AGENT_VERSION`]. Never rejects.
pub fn agent_version_of(value: Option<&str>) -> String {
    value
        .map(str::trim)
        .filter(|v| {
            !v.is_empty()
                && v.chars().count() <= MAX_AGENT_VERSION_CHARS
                && v.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
        })
        .unwrap_or(UNKNOWN_AGENT_VERSION)
        .to_owned()
}

/// The model version shown for a stored pair: `unknown` for a row from before
/// NEX-365 (both absent), `no kernel` for a decision no kernel made (an empty
/// agent version), else `<agent_version>/i<input_version>`.
pub fn model_version(agent_version: Option<&str>, input_version: Option<i32>) -> String {
    match (agent_version, input_version) {
        (None, None) => UNKNOWN_AGENT_VERSION.to_owned(),
        (Some(""), _) => "no kernel".to_owned(),
        (agent, input) => format!(
            "{}/i{}",
            agent.unwrap_or(UNKNOWN_AGENT_VERSION),
            input.map_or_else(|| "?".to_owned(), |v| v.to_string())
        ),
    }
}

/// [`model_version`] as SQL over the `agent_version` and `input_version`
/// columns of `alias`, for filters that must agree with it.
pub fn model_version_sql(alias: &str) -> String {
    format!(
        "CASE WHEN {a}.agent_version IS NULL AND {a}.input_version IS NULL THEN 'unknown' \
         WHEN {a}.agent_version = '' THEN 'no kernel' \
         ELSE coalesce({a}.agent_version, 'unknown') || '/i' || coalesce({a}.input_version::text, '?') END",
        a = alias
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_versions_read_the_way_the_dashboards_show_them() {
        assert_eq!(
            model_version(Some("2026-12-20.a1b2c3d"), Some(1)),
            "2026-12-20.a1b2c3d/i1"
        );
        assert_eq!(model_version(None, None), "unknown");
        assert_eq!(model_version(Some(""), Some(0)), "no kernel");
        assert_eq!(model_version(Some("unknown"), Some(1)), "unknown/i1");
        assert_eq!(model_version(None, Some(2)), "unknown/i2");
        assert_eq!(model_version(Some("x"), None), "x/i?");
    }

    #[test]
    fn an_upload_without_a_usable_agent_version_is_unknown() {
        assert_eq!(agent_version_of(None), "unknown");
        assert_eq!(agent_version_of(Some("  ")), "unknown");
        assert_eq!(agent_version_of(Some("a b")), "unknown");
        assert_eq!(agent_version_of(Some(&"a".repeat(65))), "unknown");
        assert_eq!(
            agent_version_of(Some(" 2026-12-20.a1b2c3d ")),
            "2026-12-20.a1b2c3d"
        );
    }

    #[test]
    fn the_mfn_text_is_the_title_a_blank_line_and_the_text() {
        assert_eq!(release_text(Some("T"), Some("body")), "T\n\nbody");
        assert_eq!(release_text(None, None), "\n\n");
    }
}
