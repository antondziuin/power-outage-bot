use std::collections::HashSet;

use crate::comparers::ordinal_ignore_case_cmp;

/// Normalizes Ukrainian/Latin search text for address and catalog matching:
/// trims, uppercases, removes all apostrophe variants (`'`, `’`, `` ` ``, `ʼ`),
/// keeps alphanumeric chars plus `/` and `-`, and collapses other separators to single spaces.
///
/// Exact port of `NormalizeSearchText` in `TelegramChannelOutageBotHostedService.cs:5028-5069`.
pub fn normalize_search_text(value: &str) -> String {
    if value.trim().is_empty() {
        return String::new();
    }

    let mut sb = String::with_capacity(value.len());
    let mut previous_was_space = false;

    for ch in value.trim().chars().flat_map(char::to_uppercase) {
        if matches!(ch, '\'' | '\u{2019}' | '`' | '\u{02bc}') {
            continue;
        }
        if ch.is_alphanumeric() || ch == '/' || ch == '-' {
            sb.push(ch);
            previous_was_space = false;
            continue;
        }
        if !previous_was_space {
            sb.push(' ');
            previous_was_space = true;
        }
    }

    sb.trim().to_string()
}

/// Compact search normalization removing spaces, `/`, `.`, and `-`.
///
/// Exact port of `NormalizeCompactSearchText` in `TelegramChannelOutageBotHostedService.cs:5071-5096`.
pub fn normalize_compact_search_text(value: &str) -> String {
    let normalized = normalize_search_text(value);
    if normalized.is_empty() {
        return String::new();
    }
    normalized
        .chars()
        .filter(|&c| !c.is_whitespace() && !matches!(c, '/' | '.' | '-'))
        .collect()
}

/// Character-level (Unicode scalar) Levenshtein edit distance, matching
/// `ComputeLevenshteinDistance` in `TelegramChannelOutageBotHostedService.cs:5098-5139`.
pub fn compute_levenshtein_distance(left: &str, right: &str) -> usize {
    if left == right {
        return 0;
    }
    let left_chars: Vec<char> = left.chars().collect();
    let right_chars: Vec<char> = right.chars().collect();

    if left_chars.is_empty() {
        return right_chars.len();
    }
    if right_chars.is_empty() {
        return left_chars.len();
    }

    let mut previous: Vec<usize> = (0..=right_chars.len()).collect();
    let mut current: Vec<usize> = vec![0; right_chars.len() + 1];

    for (i, &lc) in left_chars.iter().enumerate() {
        current[0] = i + 1;
        for (j, &rc) in right_chars.iter().enumerate() {
            let cost = usize::from(lc != rc);
            current[j + 1] = (current[j] + 1)
                .min(previous[j + 1] + 1)
                .min(previous[j] + cost);
        }
        std::mem::swap(&mut previous, &mut current);
    }

    previous[right_chars.len()]
}

struct NormalizedCandidate {
    value: String,
    normalized: String,
    compact: String,
}

fn prepare_candidates<'a, I>(values: I) -> Vec<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut seen = HashSet::new();
    let mut prepared = Vec::new();
    for raw in values {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key: String = trimmed.chars().flat_map(char::to_uppercase).collect();
        if seen.insert(key) {
            prepared.push(trimmed.to_string());
        }
    }
    prepared
}

fn push_unique(ordered: &mut Vec<String>, seen: &mut HashSet<String>, value: &str) {
    let key: String = value.chars().flat_map(char::to_uppercase).collect();
    if seen.insert(key) {
        ordered.push(value.to_string());
    }
}

/// Suggests matching catalog values prioritizing exact -> prefix -> token-prefix -> contains -> fuzzy Levenshtein.
///
/// Exact port of `SuggestValues` in `TelegramChannelOutageBotHostedService.cs:4758-4869`.
pub fn suggest_values<'a, I>(values: I, query: &str, limit: usize) -> Vec<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut prepared = prepare_candidates(values);
    if prepared.is_empty() || limit == 0 {
        return Vec::new();
    }

    let normalized_query = normalize_search_text(query);
    if normalized_query.is_empty() {
        prepared.sort_by(|a, b| ordinal_ignore_case_cmp(a, b));
        prepared.truncate(limit);
        return prepared;
    }

    let compact_query = normalize_compact_search_text(query);
    let mut candidates: Vec<NormalizedCandidate> = prepared
        .iter()
        .map(|v| NormalizedCandidate {
            value: v.clone(),
            normalized: normalize_search_text(v),
            compact: normalize_compact_search_text(v),
        })
        .collect();
    candidates.sort_by(|a, b| ordinal_ignore_case_cmp(&a.value, &b.value));

    let mut ordered = Vec::new();
    let mut seen = HashSet::new();

    for item in &candidates {
        if item.normalized == normalized_query
            || (!compact_query.is_empty() && item.compact == compact_query)
        {
            push_unique(&mut ordered, &mut seen, &item.value);
        }
    }
    for item in &candidates {
        if item.normalized.starts_with(&normalized_query)
            || (!compact_query.is_empty() && item.compact.starts_with(&compact_query))
        {
            push_unique(&mut ordered, &mut seen, &item.value);
        }
    }
    if !ordered.is_empty() {
        ordered.truncate(limit);
        return ordered;
    }

    for item in &candidates {
        if item
            .normalized
            .split([' ', '/', '.', '-'])
            .filter(|t| !t.is_empty())
            .any(|token| {
                token.starts_with(&normalized_query)
                    || (!compact_query.is_empty() && token.starts_with(&compact_query))
            })
        {
            push_unique(&mut ordered, &mut seen, &item.value);
        }
    }
    if !ordered.is_empty() {
        ordered.truncate(limit);
        return ordered;
    }

    for item in &candidates {
        if item.normalized.contains(&normalized_query)
            || (!compact_query.is_empty() && item.compact.contains(&compact_query))
        {
            push_unique(&mut ordered, &mut seen, &item.value);
        }
    }
    if !ordered.is_empty() {
        ordered.truncate(limit);
        return ordered;
    }

    fuzzy_fallback(&candidates, &normalized_query, limit)
}

/// Suggests matching catalog values prioritizing exact -> contains -> token-prefix -> fuzzy Levenshtein.
///
/// Exact port of `SuggestValuesPreferContains` in `TelegramChannelOutageBotHostedService.cs:4871-4964`.
pub fn suggest_values_prefer_contains<'a, I>(values: I, query: &str, limit: usize) -> Vec<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut prepared = prepare_candidates(values);
    if prepared.is_empty() || limit == 0 {
        return Vec::new();
    }

    let normalized_query = normalize_search_text(query);
    if normalized_query.is_empty() {
        prepared.sort_by(|a, b| ordinal_ignore_case_cmp(a, b));
        prepared.truncate(limit);
        return prepared;
    }

    let compact_query = normalize_compact_search_text(query);
    let mut candidates: Vec<NormalizedCandidate> = prepared
        .iter()
        .map(|v| NormalizedCandidate {
            value: v.clone(),
            normalized: normalize_search_text(v),
            compact: normalize_compact_search_text(v),
        })
        .collect();
    candidates.sort_by(|a, b| ordinal_ignore_case_cmp(&a.value, &b.value));

    let mut ordered = Vec::new();
    let mut seen = HashSet::new();

    for item in &candidates {
        if item.normalized == normalized_query
            || (!compact_query.is_empty() && item.compact == compact_query)
        {
            push_unique(&mut ordered, &mut seen, &item.value);
        }
    }
    for item in &candidates {
        if item.normalized.contains(&normalized_query)
            || (!compact_query.is_empty() && item.compact.contains(&compact_query))
        {
            push_unique(&mut ordered, &mut seen, &item.value);
        }
    }
    for item in &candidates {
        if item
            .normalized
            .split([' ', '/', '.', '-'])
            .filter(|t| !t.is_empty())
            .any(|token| {
                token.starts_with(&normalized_query)
                    || (!compact_query.is_empty() && token.starts_with(&compact_query))
            })
        {
            push_unique(&mut ordered, &mut seen, &item.value);
        }
    }
    if !ordered.is_empty() {
        ordered.truncate(limit);
        return ordered;
    }

    fuzzy_fallback(&candidates, &normalized_query, limit)
}

fn fuzzy_fallback(
    candidates: &[NormalizedCandidate],
    normalized_query: &str,
    limit: usize,
) -> Vec<String> {
    let query_len = normalized_query.chars().count();
    if query_len < 3 {
        return Vec::new();
    }
    let max_distance = 2.max(query_len / 3);
    let mut scored: Vec<(usize, &str)> = candidates
        .iter()
        .filter_map(|item| {
            let dist = compute_levenshtein_distance(normalized_query, &item.normalized);
            (dist <= max_distance).then_some((dist, item.value.as_str()))
        })
        .collect();
    scored.sort_by(|(da, va), (db, vb)| da.cmp(db).then_with(|| ordinal_ignore_case_cmp(va, vb)));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, v)| v.to_string())
        .collect()
}
