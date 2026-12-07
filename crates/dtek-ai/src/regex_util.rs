//! Panic-free static regex wrappers for `regex` and `fancy_regex`.
//!
//! Static patterns are compiled once via `std::sync::LazyLock` without `.unwrap()`,
//! `.expect()`, or `unreachable!()`. Every static pattern is asserted compiled in tests.

use std::borrow::Cow;

/// Wrapper around `regex::Regex` that compiles without panicking.
pub(crate) struct StaticRegex(Option<regex::Regex>);

impl StaticRegex {
    pub(crate) fn new(pattern: &str) -> Self {
        Self(regex::Regex::new(pattern).ok())
    }

    pub(crate) fn is_match(&self, text: &str) -> bool {
        self.0.as_ref().is_some_and(|re| re.is_match(text))
    }

    pub(crate) fn captures<'t>(&self, text: &'t str) -> Option<regex::Captures<'t>> {
        self.0.as_ref().and_then(|re| re.captures(text))
    }

    pub(crate) fn replace_all<'t, R: regex::Replacer>(
        &self,
        text: &'t str,
        rep: R,
    ) -> Cow<'t, str> {
        match &self.0 {
            Some(re) => re.replace_all(text, rep),
            None => Cow::Borrowed(text),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_compiled(&self) -> bool {
        self.0.is_some()
    }
}

/// Wrapper around `fancy_regex::Regex` (used ONLY where lookarounds or backreferences are needed).
pub(crate) struct StaticFancyRegex(Option<fancy_regex::Regex>);

impl StaticFancyRegex {
    pub(crate) fn new(pattern: &str) -> Self {
        Self(fancy_regex::Regex::new(pattern).ok())
    }

    pub(crate) fn is_match(&self, text: &str) -> bool {
        self.0
            .as_ref()
            .is_some_and(|re| re.is_match(text).unwrap_or(false))
    }

    pub(crate) fn find_all<'t>(&self, text: &'t str) -> Vec<fancy_regex::Match<'t>> {
        match &self.0 {
            Some(re) => re.find_iter(text).filter_map(Result::ok).collect(),
            None => Vec::new(),
        }
    }

    pub(crate) fn replace_all<'t>(&self, text: &'t str, replacement: &str) -> Cow<'t, str> {
        match &self.0 {
            Some(re) => re.replace_all(text, replacement),
            None => Cow::Borrowed(text),
        }
    }

    pub(crate) fn replace_all_with<F>(&self, text: &str, mut replacer: F) -> String
    where
        F: FnMut(&fancy_regex::Captures<'_>) -> String,
    {
        let Some(re) = &self.0 else {
            return text.to_owned();
        };
        let mut out = String::with_capacity(text.len());
        let mut last_end = 0usize;
        for cap_res in re.captures_iter(text) {
            let Ok(caps) = cap_res else {
                break;
            };
            let Some(m) = caps.get(0) else {
                continue;
            };
            if let Some(prefix) = text.get(last_end..m.start()) {
                out.push_str(prefix);
            }
            out.push_str(&replacer(&caps));
            last_end = m.end();
        }
        if let Some(suffix) = text.get(last_end..) {
            out.push_str(suffix);
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn is_compiled(&self) -> bool {
        self.0.is_some()
    }
}

/// Safely truncates a UTF-8 string to at most `max_chars` Unicode scalar values.
pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => text.get(..byte_idx).unwrap_or(text),
        None => text,
    }
}

/// Returns true if the string contains any Unicode control character (`char::is_control`).
pub(crate) fn has_control_chars(text: &str) -> bool {
    text.chars().any(char::is_control)
}
