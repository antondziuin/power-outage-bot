use std::sync::LazyLock;

use regex::Regex;

/// Inline state icons emitted with every generic schedule slot.
/// Mirrors `Shared/ScheduleStateIcons.cs` and `wwwroot/schedule-template-core.js`.
pub struct ScheduleStateIcons;

impl ScheduleStateIcons {
    /// The shipped `icons/no.svg` glyph (a crossed-out bolt in a 20×20 box).
    pub const CROSSED_BOLT_PATH: &'static str = "M18.75 17.87L2.13 1.25L1.25 2.13L5.25 6.14L4.38 9.86C4.35 9.95 4.35 10.05 4.37 10.14C4.4 10.23 4.44 10.32 4.5 10.39C4.56 10.47 4.64 10.53 4.72 10.57C4.81 10.61 4.9 10.63 5 10.63H8.02L6.88 18.03C6.85 18.17 6.88 18.31 6.95 18.43C7.02 18.55 7.12 18.65 7.25 18.7C7.33 18.73 7.41 18.75 7.5 18.75C7.6 18.75 7.69 18.73 7.78 18.69C7.86 18.64 7.94 18.58 7.99 18.51L12.17 13.05L17.87 18.75L18.75 17.87ZM14.08 10.54L16.12 7.88C16.18 7.79 16.23 7.69 16.24 7.58C16.25 7.47 16.23 7.36 16.19 7.26C16.14 7.15 16.06 7.05 15.96 6.98C15.86 6.91 15.75 6.88 15.63 6.87H12.66L13.75 2.01C13.77 1.92 13.77 1.82 13.75 1.73C13.73 1.64 13.68 1.55 13.63 1.48C13.56 1.41 13.49 1.35 13.4 1.31C13.32 1.27 13.22 1.25 13.13 1.25H6.88C6.73 1.25 6.59 1.29 6.48 1.38C6.36 1.47 6.28 1.59 6.25 1.73L6.06 2.54L14.08 10.54Z";

    /// The shipped `icons/yes.svg` glyph (a bolt in a 16×16 box).
    pub const BOLT_PATH: &'static str = "M11.9 8.5L4.43 1.18L3.75 4.47L3.02 7.87C3 7.95 3 8.04 3.02 8.13C3.04 8.21 3.08 8.29 3.14 8.36C3.2 8.43 3.27 8.48 3.35 8.52C3.43 8.55 3.52 8.57 3.6 8.57H6.36L5.45 15.34C5.44 15.47 5.46 15.59 5.53 15.7C5.59 15.81 5.69 15.9 5.81 15.95C5.88 15.98 5.96 16 6.04 16C6.12 16 6.21 15.98 6.29 15.94C6.37 15.9 6.43 15.84 6.48 15.77L10.2 10.79L11.9 8.5ZM11.9 8.5L13.72 6.06C13.78 5.98 13.81 5.88 13.82 5.78C13.83 5.68 13.81 5.58 13.77 5.49C13.72 5.39 13.65 5.3 13.56 5.24C13.47 5.18 13.36 5.14 13.25 5.14H10.53L11.44 0.7C11.46 0.61 11.46 0.53 11.44 0.44C11.42 0.36 11.38 0.28 11.32 0.21C11.26 0.14 11.19 0.09 11.11 0.05C11.03 0.02 10.95 0 10.86 0H5.14C5.01 0 4.89 0.04 4.78 0.12C4.68 0.2 4.61 0.31 4.58 0.44L4.43 1.18L11.9 8.5Z";

    /// The only attribute of a template's legend icon marker: `<i data-schedule-icon="no"></i>`.
    pub const MARKER_ATTRIBUTE: &'static str = "data-schedule-icon";

    #[must_use]
    pub fn is_marker_state(state: Option<&str>) -> bool {
        matches!(state, Some("yes" | "no" | "maybe"))
    }

    /// Returns the icon markup for a normalized slot state, or an empty string for unknown data.
    #[must_use]
    pub fn for_state(state: &str) -> String {
        match state {
            "yes" => whole("yes", "0 0 16 16", Self::BOLT_PATH, "schedule-icon"),
            "no" | "maybe" => whole(state, "0 0 20 20", Self::CROSSED_BOLT_PATH, "schedule-icon"),
            "first" => split(state, "no", "yes"),
            "second" => split(state, "yes", "no"),
            "mfirst" => split(state, "maybe", "yes"),
            "msecond" => split(state, "yes", "maybe"),
            "nmfirst" => split(state, "no", "maybe"),
            "nmsecond" => split(state, "maybe", "no"),
            _ => String::new(),
        }
    }

    /// Returns a visible legend icon sharing the slot icon's state class.
    #[must_use]
    pub fn legend(state: &str) -> String {
        match state {
            "yes" => whole("yes", "0 0 16 16", Self::BOLT_PATH, "schedule-legend-icon"),
            "no" | "maybe" => whole(
                state,
                "0 0 20 20",
                Self::CROSSED_BOLT_PATH,
                "schedule-legend-icon",
            ),
            _ => String::new(),
        }
    }

    /// Swaps canonical `<i data-schedule-icon="yes|no|maybe"></i>` markers for built-in SVGs.
    #[must_use]
    pub fn replace_markers(normalized_template: &str) -> String {
        static MARKER_RE: LazyLock<Option<Regex>> =
            LazyLock::new(|| Regex::new(r#"<i data-schedule-icon="(yes|no|maybe)"></i>"#).ok());
        match MARKER_RE.as_ref() {
            Some(re) => re
                .replace_all(normalized_template, |caps: &regex::Captures<'_>| {
                    caps.get(1)
                        .map_or_else(String::new, |m| Self::legend(m.as_str()))
                })
                .into_owned(),
            None => normalized_template.to_owned(),
        }
    }
}

fn whole(state: &str, view_box: &str, path: &str, role: &str) -> String {
    format!(
        "<svg class=\"{role} schedule-icon-{state}\" viewBox=\"{view_box}\" aria-hidden=\"true\"><path fill=\"currentColor\" d=\"{path}\"/></svg>"
    )
}

fn split(state: &str, left: &str, right: &str) -> String {
    let path = ScheduleStateIcons::CROSSED_BOLT_PATH;
    format!(
        "<svg class=\"schedule-icon schedule-icon-split schedule-icon-{state}\" viewBox=\"0 0 20 20\" aria-hidden=\"true\">\
<svg class=\"schedule-icon-tone-{left}\" width=\"10\" height=\"20\" viewBox=\"0 0 10 20\"><path fill=\"currentColor\" d=\"{path}\"/></svg>\
<svg class=\"schedule-icon-tone-{right}\" x=\"10\" width=\"10\" height=\"20\" viewBox=\"10 0 10 20\"><path fill=\"currentColor\" d=\"{path}\"/></svg></svg>"
    )
}
