use std::cmp::Ordering;
use std::collections::HashSet;

const MAXIMUM_QUERY_LENGTH: usize = 100;
const MAXIMUM_FUZZY_QUERY_LENGTH: usize = 40;

/// Normalizes Ukrainian/Latin search text matching `DTEK.TelegramAddressWebApp/Program.cs:863-904`.
pub fn normalize_search_text(value: &str) -> String {
    if value.trim().is_empty() {
        return String::new();
    }

    let mut out = String::with_capacity(value.len());
    let mut previous_was_space = false;

    for ch in value.trim().chars().flat_map(char::to_uppercase) {
        if matches!(ch, '\'' | '\u{2019}' | '`' | '\u{02bc}') {
            continue;
        }
        if ch.is_alphanumeric() || ch == '/' || ch == '-' {
            out.push(ch);
            previous_was_space = false;
            continue;
        }
        if !previous_was_space {
            out.push(' ');
            previous_was_space = true;
        }
    }

    out.trim().to_string()
}

/// WebApp-exact `SuggestValues` from `DTEK.TelegramAddressWebApp/Program.cs:776-861`:
/// bounded query lengths (100 max, 40 fuzzy max), exact -> contains -> token-prefix -> fuzzy.
pub fn suggest_values(values: &[String], query: Option<&str>, limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }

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
    if prepared.is_empty() {
        return Vec::new();
    }

    let normalized_query = normalize_search_text(query.unwrap_or(""));
    let query_chars = normalized_query.chars().count();
    if query_chars > MAXIMUM_QUERY_LENGTH {
        return Vec::new();
    }

    if normalized_query.is_empty() {
        prepared.sort_by(|a, b| ordinal_ignore_case_cmp(a, b));
        prepared.truncate(limit);
        return prepared;
    }

    let normalized: Vec<(String, String)> = prepared
        .into_iter()
        .map(|v| {
            let norm = normalize_search_text(&v);
            (v, norm)
        })
        .collect();

    let mut exact: Vec<String> = normalized
        .iter()
        .filter(|(_, norm)| norm == &normalized_query)
        .map(|(v, _)| v.clone())
        .collect();
    if !exact.is_empty() {
        exact.sort_by(|a, b| ordinal_ignore_case_cmp(a, b));
        exact.truncate(limit);
        return exact;
    }

    let mut contains: Vec<String> = normalized
        .iter()
        .filter(|(_, norm)| norm.contains(&normalized_query))
        .map(|(v, _)| v.clone())
        .collect();
    if !contains.is_empty() {
        contains.sort_by(|a, b| ordinal_ignore_case_cmp(a, b));
        contains.truncate(limit);
        return contains;
    }

    let mut token_starts: Vec<String> = normalized
        .iter()
        .filter(|(_, norm)| {
            norm.split(' ')
                .filter(|t| !t.is_empty())
                .any(|t| t.starts_with(&normalized_query))
        })
        .map(|(v, _)| v.clone())
        .collect();
    if !token_starts.is_empty() {
        token_starts.sort_by(|a, b| ordinal_ignore_case_cmp(a, b));
        token_starts.truncate(limit);
        return token_starts;
    }

    if !(3..=MAXIMUM_FUZZY_QUERY_LENGTH).contains(&query_chars) {
        return Vec::new();
    }

    let max_distance = 2.max(query_chars / 3);
    let mut fuzzy: Vec<(usize, String)> = normalized
        .into_iter()
        .filter_map(|(val, norm)| {
            let dist = levenshtein_distance(&normalized_query, &norm);
            (dist <= max_distance).then_some((dist, val))
        })
        .collect();
    fuzzy.sort_by(|(da, va), (db, vb)| da.cmp(db).then_with(|| ordinal_ignore_case_cmp(va, vb)));
    fuzzy.into_iter().take(limit).map(|(_, v)| v).collect()
}

pub fn ordinal_ignore_case_cmp(a: &str, b: &str) -> Ordering {
    let mut left = a.chars().flat_map(char::to_uppercase);
    let mut right = b.chars().flat_map(char::to_uppercase);
    loop {
        match (left.next(), right.next()) {
            (Some(l), Some(r)) => {
                let ord = l.cmp(&r);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
        }
    }
}

fn levenshtein_distance(left: &str, right: &str) -> usize {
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
        if let Some(slot) = current.first_mut() {
            *slot = i + 1;
        }
        for (j, &rc) in right_chars.iter().enumerate() {
            let cost = usize::from(lc != rc);
            let ins = current
                .get(j)
                .copied()
                .unwrap_or(usize::MAX)
                .saturating_add(1);
            let del = previous
                .get(j + 1)
                .copied()
                .unwrap_or(usize::MAX)
                .saturating_add(1);
            let sub = previous
                .get(j)
                .copied()
                .unwrap_or(usize::MAX)
                .saturating_add(cost);
            if let Some(slot) = current.get_mut(j + 1) {
                *slot = ins.min(del).min(sub);
            }
        }
        std::mem::swap(&mut previous, &mut current);
    }

    previous.last().copied().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_ukrainian_apostrophes_and_bounds() {
        let items = vec![
            "вул. Лук'янівська".to_string(),
            "вул. Хрещатик".to_string(),
            "вул. Тестова 01".to_string(),
        ];
        let found = suggest_values(&items, Some("Лукʼянівська"), 10);
        assert_eq!(found, vec!["вул. Лук'янівська".to_string()]);

        // Over 100 chars returns empty immediately.
        let huge_query = "а".repeat(101);
        assert!(suggest_values(&items, Some(&huge_query), 10).is_empty());

        // Fuzzy match works for typo.
        let fuzzy = suggest_values(&items, Some("вул Хрещатік"), 10);
        assert_eq!(fuzzy, vec!["вул. Хрещатик".to_string()]);
    }
}
