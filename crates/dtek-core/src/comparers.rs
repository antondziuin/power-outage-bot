use std::cmp::Ordering;

/// Case-insensitive Unicode codepoint comparison approximating `.NET` `StringComparer.OrdinalIgnoreCase`.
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

/// Case-insensitive Unicode equality approximating `.NET` `StringComparer.OrdinalIgnoreCase`.
pub fn ordinal_ignore_case_eq(a: &str, b: &str) -> bool {
    ordinal_ignore_case_cmp(a, b) == Ordering::Equal
}

/// Orders outage group/subgroup identifiers (`GPV1.1`, `GPV1.10`, `GAV2.1`, `ГПВ 3.2`, `Група №1.2`, etc.)
/// using arbitrary-precision digit-string comparison, matching `Shared/OutageGroupComparer.cs` exactly.
pub fn compare_outage_groups(x: &str, y: &str) -> Ordering {
    let left = parse_numeric_group_key(x);
    let right = parse_numeric_group_key(y);

    match (left, right) {
        (Some(_), None) => return Ordering::Less,
        (None, Some(_)) => return Ordering::Greater,
        (Some((lg, ls)), Some((rg, rs))) => {
            let group_cmp = compare_digit_strings(lg, rg);
            if group_cmp != Ordering::Equal {
                return group_cmp;
            }
            let sub_cmp = compare_digit_strings(ls, rs);
            if sub_cmp != Ordering::Equal {
                return sub_cmp;
            }
        }
        (None, None) => {}
    }

    let text_cmp = ordinal_ignore_case_cmp(x, y);
    if text_cmp != Ordering::Equal {
        text_cmp
    } else {
        x.cmp(y)
    }
}

/// Matches `\A\s*(?:(?:GPV|GAV|ГПВ|ГАВ|Група|Черга)\s*№?\s*)?(?<group>[0-9]+)(?:\s*[.,]\s*(?<subgroup>[0-9]+))?\s*\z`
/// case-insensitively without regex allocation.
fn parse_numeric_group_key(input: &str) -> Option<(&str, &str)> {
    let mut s = input.trim();
    if s.is_empty() {
        return None;
    }

    const PREFIXES: [&str; 6] = ["GPV", "GAV", "ГПВ", "ГАВ", "ГРУПА", "ЧЕРГА"];
    for prefix in PREFIXES {
        if let Some(rest) = strip_prefix_case_insensitive(s, prefix) {
            let mut after = rest.trim_start();
            if let Some(after_num) = after.strip_prefix('№') {
                after = after_num.trim_start();
            }
            s = after;
            break;
        }
    }

    let group_end = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if group_end == 0 {
        return None;
    }
    let group = &s[..group_end];
    let rest = s[group_end..].trim_start();
    if rest.is_empty() {
        return Some((group, ""));
    }

    let after_sep = rest
        .strip_prefix('.')
        .or_else(|| rest.strip_prefix(','))?
        .trim_start();
    let sub_end = after_sep.bytes().take_while(|b| b.is_ascii_digit()).count();
    if sub_end == 0 || !after_sep[sub_end..].is_empty() {
        return None;
    }
    let subgroup = &after_sep[..sub_end];
    Some((group, subgroup))
}

fn strip_prefix_case_insensitive<'a>(haystack: &'a str, prefix_upper: &str) -> Option<&'a str> {
    let mut h_chars = haystack.char_indices();
    let mut p_chars = prefix_upper.chars();
    let mut end_byte = 0;

    for pc in p_chars.by_ref() {
        let (idx, hc) = h_chars.next()?;
        let mut up = hc.to_uppercase();
        if up.next() != Some(pc) || up.next().is_some() {
            return None;
        }
        end_byte = idx + hc.len_utf8();
    }

    Some(&haystack[end_byte..])
}

fn compare_digit_strings(left: &str, right: &str) -> Ordering {
    let left_trimmed = left.trim_start_matches('0');
    let right_trimmed = right.trim_start_matches('0');
    left_trimmed
        .len()
        .cmp(&right_trimmed.len())
        .then_with(|| left_trimmed.cmp(right_trimmed))
}

/// Orders Ukrainian building/house numbers (`1`, `1-А`, `1/2`, `2`, `10`, `10Б`, etc.),
/// matching `HouseNumberComparer` in `Models/BotState.cs:383-561` exactly.
pub fn compare_house_numbers(x: &str, y: &str) -> Ordering {
    let left: Vec<char> = normalize_house_for_compare(x);
    let right: Vec<char> = normalize_house_for_compare(y);

    let mut li = 0usize;
    let mut ri = 0usize;

    while li < left.len() && ri < right.len() {
        let lc = left[li];
        let rc = right[ri];
        let lk = classify_house_char(lc);
        let rk = classify_house_char(rc);

        if lk == HouseTokenKind::Digit && rk == HouseTokenKind::Digit {
            let num_cmp = compare_house_numeric_tokens(&left, &mut li, &right, &mut ri);
            if num_cmp != Ordering::Equal {
                return num_cmp;
            }
            continue;
        }

        if lk != rk {
            return (lk as u8).cmp(&(rk as u8));
        }

        let char_cmp = lc.cmp(&rc);
        if char_cmp != Ordering::Equal {
            return char_cmp;
        }

        li += 1;
        ri += 1;
    }

    if li < left.len() {
        Ordering::Greater
    } else if ri < right.len() {
        Ordering::Less
    } else {
        Ordering::Equal
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum HouseTokenKind {
    Hyphen = 0,
    Slash = 1,
    Digit = 2,
    Letter = 3,
    Other = 4,
}

fn normalize_house_for_compare(value: &str) -> Vec<char> {
    value
        .trim()
        .chars()
        .flat_map(char::to_uppercase)
        .filter(|c| !c.is_whitespace())
        .collect()
}

fn classify_house_char(ch: char) -> HouseTokenKind {
    if ch == '-' {
        HouseTokenKind::Hyphen
    } else if ch == '/' {
        HouseTokenKind::Slash
    } else if ch.is_numeric() && ch.is_ascii_digit() {
        HouseTokenKind::Digit
    } else if ch.is_alphabetic() {
        HouseTokenKind::Letter
    } else {
        HouseTokenKind::Other
    }
}

fn compare_house_numeric_tokens(
    left: &[char],
    li: &mut usize,
    right: &[char],
    ri: &mut usize,
) -> Ordering {
    let l_start = *li;
    while *li < left.len() && left[*li].is_ascii_digit() {
        *li += 1;
    }
    let r_start = *ri;
    while *ri < right.len() && right[*ri].is_ascii_digit() {
        *ri += 1;
    }

    let l_span = &left[l_start..*li];
    let r_span = &right[r_start..*ri];
    let l_trim = trim_leading_zero_chars(l_span);
    let r_trim = trim_leading_zero_chars(r_span);

    l_trim
        .len()
        .cmp(&r_trim.len())
        .then_with(|| l_trim.cmp(r_trim))
        .then_with(|| l_span.len().cmp(&r_span.len()))
}

fn trim_leading_zero_chars(span: &[char]) -> &[char] {
    let idx = span.iter().position(|&c| c != '0').unwrap_or(span.len());
    &span[idx..]
}
