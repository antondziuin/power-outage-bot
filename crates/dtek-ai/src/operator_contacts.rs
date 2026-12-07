//! Verified operator contact directory reply enforcement.
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/AssistantOperatorContacts.cs`.
//! Only contact details returned by the scoped, verified operator directory become a reply;
//! the assistant never invents phone numbers from model prose.

use std::collections::HashSet;
use std::sync::LazyLock;

use chrono::NaiveDate;
use serde_json::Value;
use url::{Host, Url};

use crate::regex_util::{has_control_chars, StaticRegex};

static CONTACT_KEYWORD_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)телефон|контакт|гаряч\p{L}*\s+ліні|горяч\p{L}*\s+лини|кол[ -]?центр|call[ -]?cent",
    )
});
static CONTACT_INTENT_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)(?:куди|до\s+кого|кому|куда).*(?:зверн|зверт|писати|написати|дзвон|зателефон|обрат|звон|писать)|(?:який|какой)\s+номер\s*[?!.,]*\s*\z",
    )
});
static PHONE_RE: LazyLock<StaticRegex> =
    LazyLock::new(|| StaticRegex::new(r"\A\+?[0-9 ()-]{7,32}\z"));

/// Static helper matching `AssistantOperatorContacts`.
pub struct AssistantOperatorContacts;

impl AssistantOperatorContacts {
    pub fn is_contact_request(question: &str) -> bool {
        CONTACT_KEYWORD_RE.is_match(question) || CONTACT_INTENT_RE.is_match(question)
    }

    pub fn try_build_reply(data: &Value, expected_source: &str) -> Option<String> {
        let obj = data.as_object()?;
        if field(obj, "source_id", 64)? != expected_source {
            return None;
        }
        let status = field(obj, "status", 32)?;
        if status == "not_available" {
            return Some(
                "Перевірених контактів оператора для цього регіону зараз немає. \
Скористайтеся офіційними контактами вашого оператора розподілу з рахунку за електроенергію."
                    .to_owned(),
            );
        }
        if status != "available" {
            return None;
        }
        let verified_at = field(obj, "verified_at", 10)?;
        if verified_at.len() != 10 || NaiveDate::parse_from_str(verified_at, "%Y-%m-%d").is_err() {
            return None;
        }
        let contact_url_raw = field(obj, "contact_page_url", 1024)?;
        let contact = Url::parse(contact_url_raw).ok()?;
        if contact.scheme() != "https"
            || !contact.username().is_empty()
            || contact.password().is_some()
        {
            return None;
        }
        match contact.host() {
            Some(Host::Domain(domain))
                if !domain.is_empty()
                    && !domain.eq_ignore_ascii_case("localhost")
                    && !domain.eq_ignore_ascii_case("loopback") => {}
            _ => return None,
        }

        let name = field(obj, "operator_name", 240)
            .or_else(|| field(obj, "source_label", 240))
            .unwrap_or("ваш оператор розподілу");
        let mut result = format!("Зверніться до оператора розподілу: {name}.\n");
        if let Some(numbers) = obj.get("phones").and_then(Value::as_array) {
            let mut seen = HashSet::new();
            let mut phones: Vec<&str> = Vec::new();
            for number in numbers {
                if let Some(s) = number.as_str() {
                    if PHONE_RE.is_match(s) && seen.insert(s) {
                        phones.push(s);
                        if phones.len() == 5 {
                            break;
                        }
                    }
                }
            }
            if !phones.is_empty() {
                result.push_str("Телефони: ");
                result.push_str(&phones.join(", "));
                result.push_str(".\n");
            }
        }
        result.push_str("Офіційні контакти: ");
        result.push_str(contact.as_str());
        Some(result)
    }
}

fn field<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
    max_chars: usize,
) -> Option<&'a str> {
    let text = obj.get(key)?.as_str()?;
    if text.is_empty() || text.chars().count() > max_chars || has_control_chars(text) {
        return None;
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn sample_contacts() -> Value {
        json!({
            "source_id": "dtek-dnipro",
            "status": "available",
            "verified_at": "2026-11-11",
            "operator_name": "Оператор тестового регіону",
            "contact_page_url": "https://operator.example/contacts",
            "phones": ["0800000000"]
        })
    }

    #[test]
    fn all_static_regexes_compile() {
        assert!(CONTACT_KEYWORD_RE.is_compiled());
        assert!(CONTACT_INTENT_RE.is_compiled());
        assert!(PHONE_RE.is_compiled());
    }

    #[test]
    fn recognizes_contact_followups_and_rejects_building_number() {
        for q in [
            "До кого звернутися?",
            "Який номер куди звернутися?",
            "Який номер?",
            "Контакти оператора",
            "Куда звонить?",
        ] {
            assert!(AssistantOperatorContacts::is_contact_request(q), "q={q}");
        }
        assert!(!AssistantOperatorContacts::is_contact_request(
            "Який номер будинку?"
        ));
    }

    #[test]
    fn uses_only_verified_numbers_from_correct_source() {
        let reply =
            AssistantOperatorContacts::try_build_reply(&sample_contacts(), "dtek-dnipro").unwrap();
        assert!(reply.contains("Оператор тестового регіону"));
        assert!(reply.contains("0800000000"));
        assert!(reply.contains("https://operator.example/contacts"));
        assert!(!reply.contains("Напишіть адресу"));
    }

    #[test]
    fn rejects_wrong_region_and_unverified_or_invalid_contact_pages() {
        for (field, val) in [
            ("source_id", "dtek-kyiv"),
            ("verified_at", "unverified"),
            ("contact_page_url", "http://operator.example/contacts"),
            (
                "contact_page_url",
                "https://login:password@operator.example/contacts",
            ),
            ("contact_page_url", "https://127.0.0.1/contacts"),
            ("contact_page_url", "https://localhost/contacts"),
        ] {
            let mut data = sample_contacts();
            data.as_object_mut()
                .unwrap()
                .insert(field.to_owned(), json!(val));
            assert!(
                AssistantOperatorContacts::try_build_reply(&data, "dtek-dnipro").is_none(),
                "field={field} val={val}"
            );
        }
    }

    #[test]
    fn missing_directory_does_not_invent_phone() {
        let data = json!({ "source_id": "dtek-dnipro", "status": "not_available" });
        let reply = AssistantOperatorContacts::try_build_reply(&data, "dtek-dnipro").unwrap();
        assert!(reply.contains("Перевірених контактів"));
        assert!(!reply.contains("0800"));
    }
}
