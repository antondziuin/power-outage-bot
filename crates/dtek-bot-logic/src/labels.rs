//! Inline button label formatting, Unicode scalar truncation, and choice row packing.
//!
//! Ported from `TelegramChannelOutageBotHostedService.ButtonLabels.cs`.

/// Default maximum visible character length for mobile Telegram inline buttons.
pub const BUTTON_LABEL_MAX_LENGTH: usize = 28;
const BUTTON_ELLIPSIS: &str = "…";
const SETTLEMENT_TYPE_PREFIXES: &[&str] = &["м. ", "с. ", "смт. ", "смт ", "с-ще ", "сел. "];
const DEFAULT_STREET_TYPE_PREFIXES: &[&str] = &["вул. ", "вулиця "];

/// Normalizes whitespace and truncates `value` to `max_length` Unicode scalars.
#[must_use]
pub fn fit_button_label(value: Option<&str>, max_length: usize) -> String {
    truncate_button_part(&clean_button_text(value), max_length)
}

/// Fits a `(settlement, street, building)` address into an inline button label.
///
/// The building is preserved wherever possible because it distinguishes addresses on the
/// same street; settlement and street lose type prefixes first and are truncated only if needed.
#[must_use]
pub fn fit_address_button_label(
    settlement: Option<&str>,
    street: Option<&str>,
    building: Option<&str>,
    max_length: usize,
) -> String {
    let mut parts = [
        clean_button_text(settlement),
        clean_button_text(street),
        clean_button_text(building),
    ];
    let full = join_button_parts(&parts);
    if button_text_length(&full) <= max_length {
        return full;
    }

    parts[0] = strip_button_prefix(&parts[0], SETTLEMENT_TYPE_PREFIXES);
    parts[1] = strip_button_prefix(&parts[1], DEFAULT_STREET_TYPE_PREFIXES);
    let compact = join_button_parts(&parts);
    if button_text_length(&compact) <= max_length {
        return compact;
    }

    let building_len = button_text_length(&parts[2]);
    let mut budget =
        max_length as isize - building_len as isize - if parts[2].is_empty() { 0 } else { 2 };

    if !parts[0].is_empty() && !parts[1].is_empty() {
        budget -= 2;
        let settlement_len = button_text_length(&parts[0]);
        let street_len = button_text_length(&parts[1]);
        let mut settlement_budget = settlement_len.min((budget / 3).max(6) as usize);
        let mut street_budget = (budget - settlement_budget as isize).max(1) as usize;
        if street_len < street_budget {
            settlement_budget = settlement_budget.saturating_add(street_budget - street_len);
            street_budget = street_len;
        }
        parts[0] = truncate_button_part(&parts[0], settlement_budget);
        parts[1] = truncate_button_part(&parts[1], street_budget);
    } else if !parts[0].is_empty() {
        parts[0] = truncate_button_part(&parts[0], budget.max(1) as usize);
    } else {
        parts[1] = truncate_button_part(&parts[1], budget.max(1) as usize);
    }

    truncate_button_part(&join_button_parts(&parts), max_length)
}

/// Fits a `(chat_name, topic_name)` pair into an inline button label (`"Chat / Topic"`).
#[must_use]
pub fn fit_chat_button_label(
    chat_name: Option<&str>,
    topic_name: Option<&str>,
    max_length: usize,
) -> String {
    let chat = clean_button_text(chat_name);
    let topic = clean_button_text(topic_name);
    if topic.is_empty() {
        return truncate_button_part(&chat, max_length);
    }

    let full = format!("{chat} / {topic}");
    if button_text_length(&full) <= max_length {
        return full;
    }

    let budget = (max_length as isize) - 3;
    let topic_len = button_text_length(&topic);
    let chat_len = button_text_length(&chat);
    let mut topic_budget = topic_len.min(((budget * 2) / 5).max(6) as usize);
    let mut chat_budget = (budget - topic_budget as isize).max(1) as usize;
    if chat_len < chat_budget {
        topic_budget = topic_budget.saturating_add(chat_budget - chat_len);
        chat_budget = chat_len;
    }

    format!(
        "{} / {}",
        truncate_button_part(&chat, chat_budget),
        truncate_button_part(&topic, topic_budget)
    )
}

/// Truncates the middle of a free-form label so both start and trailing building/group remain visible.
#[must_use]
pub fn fit_button_label_keeping_end(value: Option<&str>, max_length: usize) -> String {
    let cleaned = clean_button_text(value);
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() <= max_length {
        return cleaned;
    }
    if max_length <= 1 {
        return BUTTON_ELLIPSIS.to_string();
    }

    let head = (max_length - 1) / 2;
    let tail = max_length - 1 - head;
    let head_str: String = chars.iter().take(head).collect();
    let tail_str: String = chars
        .iter()
        .skip(chars.len().saturating_sub(tail))
        .collect();
    format!(
        "{}{BUTTON_ELLIPSIS}{}",
        head_str.trim_end(),
        tail_str.trim_start()
    )
}

/// Packs short choice buttons 2-per-row and longer labels 1-per-row.
#[must_use]
pub fn pack_choice_button_rows(buttons: &[(String, String)]) -> Vec<Vec<(String, String)>> {
    const HALF_ROW_MAX_LENGTH: usize = BUTTON_LABEL_MAX_LENGTH / 2 - 1;
    let mut rows = Vec::new();
    let mut index = 0;
    while index < buttons.len() {
        if let (Some(left), Some(right)) = (buttons.get(index), buttons.get(index + 1)) {
            if button_text_length(&left.0) <= HALF_ROW_MAX_LENGTH
                && button_text_length(&right.0) <= HALF_ROW_MAX_LENGTH
            {
                rows.push(vec![left.clone(), right.clone()]);
                index += 2;
                continue;
            }
        }
        if let Some(item) = buttons.get(index) {
            rows.push(vec![item.clone()]);
        }
        index += 1;
    }
    rows
}

/// Collapses runs of whitespace into single ASCII spaces and trims ends.
#[must_use]
pub fn clean_button_text(value: Option<&str>) -> String {
    let Some(raw) = value else {
        return String::new();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut last_space = false;
    for ch in trimmed.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() && !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    out
}

fn truncate_button_part(value: &str, max_length: usize) -> String {
    if button_text_length(value) <= max_length {
        return value.to_string();
    }
    if max_length <= 1 {
        return BUTTON_ELLIPSIS.to_string();
    }
    let prefix: String = value.chars().take(max_length - 1).collect();
    let trimmed = prefix.trim_end_matches([' ', ',', '.', '/', '-']);
    format!("{trimmed}{BUTTON_ELLIPSIS}")
}

fn strip_button_prefix(value: &str, prefixes: &[&str]) -> String {
    let value_lower = value.to_lowercase();
    for prefix in prefixes {
        let prefix_lower = prefix.to_lowercase();
        if value_lower.len() > prefix_lower.len() && value_lower.starts_with(&prefix_lower) {
            let prefix_chars = prefix.chars().count();
            let stripped: String = value.chars().skip(prefix_chars).collect();
            return stripped.trim_start().to_string();
        }
    }
    value.to_string()
}

fn join_button_parts(parts: &[String]) -> String {
    parts
        .iter()
        .filter(|part| !part.is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

#[must_use]
pub fn button_text_length(value: &str) -> usize {
    value.chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_short_and_long_labels_on_char_boundaries() {
        assert_eq!(fit_button_label(Some("  Київ   центр  "), 28), "Київ центр");
        let long = fit_button_label(Some("Дуже довга назва вулиці Шевченка"), 12);
        assert!(long.ends_with('…'));
        assert!(button_text_length(&long) <= 12);
    }

    #[test]
    fn address_label_preserves_building_and_strips_prefixes() {
        let label = fit_address_button_label(
            Some("м. Дніпро"),
            Some("вул. Набережна Перемоги"),
            Some("118Б"),
            28,
        );
        assert!(label.contains("118Б"));
        assert!(!label.starts_with("м. "));
        assert!(button_text_length(&label) <= 28);
    }

    #[test]
    fn chat_label_balances_chat_and_topic() {
        let label = fit_chat_button_label(
            Some("Мій дуже довгий канал міста"),
            Some("Графік світла корпус 2"),
            28,
        );
        assert!(label.contains(" / "));
        assert!(button_text_length(&label) <= 28);
    }

    #[test]
    fn keeping_end_retains_trailing_group() {
        let label = fit_button_label_keeping_end(
            Some("Київська область, Бровари, Незалежності 12, Група 3.2"),
            28,
        );
        assert!(label.contains('…'));
        assert!(label.ends_with("3.2"));
        assert!(button_text_length(&label) <= 28);
    }

    #[test]
    fn packs_short_choices_two_per_row_and_long_alone() {
        let buttons = vec![
            ("1.1".into(), "g:1.1".into()),
            ("1.2".into(), "g:1.2".into()),
            ("Дуже довга кнопка вибору".into(), "g:long".into()),
            ("2.1".into(), "g:2.1".into()),
        ];
        let rows = pack_choice_button_rows(&buttons);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].len(), 2);
        assert_eq!(rows[1].len(), 1);
        assert_eq!(rows[2].len(), 1);
    }
}
