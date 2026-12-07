//! Spoken Ukrainian calendar-day parsing and clarification locking.
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/AssistantRequestedDay.cs`.
//! A requested calendar day is fixed as an absolute Kyiv date when spoken, so a
//! clarification arriving after Kyiv midnight cannot move it.

use std::collections::HashSet;
use std::sync::LazyLock;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use chrono_tz::Europe::Kyiv;

use crate::regex_util::{StaticFancyRegex, StaticRegex};

static TODAY_RE: LazyLock<StaticFancyRegex> = LazyLock::new(|| {
    StaticFancyRegex::new(r"(?i)(?<!\p{L})(?:сьогодні|насьогодні|сегодня)(?!\p{L})")
});
static TOMORROW_RE: LazyLock<StaticFancyRegex> =
    LazyLock::new(|| StaticFancyRegex::new(r"(?i)(?<!\p{L})(?:завтра|назавтра)(?!\p{L})"));
static AFTER_TOMORROW_RE: LazyLock<StaticFancyRegex> =
    LazyLock::new(|| StaticFancyRegex::new(r"(?i)(?<!\p{L})(?:післязавтра|послезавтра)(?!\p{L})"));
static DATED_RE: LazyLock<StaticFancyRegex> = LazyLock::new(|| {
    StaticFancyRegex::new(r"(?<!\d)(?:\d{4}-\d{2}-\d{2}|\d{1,2}\.\d{1,2}\.\d{4})(?!\d)")
});
static GROUP_ONLY_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)\A\s*(?:(?:ні|нет)\s*[.!,:]?\s*)?(?:(?:а|і|и|тепер|теперь|у\s+нас|в\s+нас|у\s+мене|у\s+меня)\s+)*(?:(?:черга|чергу|черзі|група|групу|групи|групі|очередь|группа|группу|group)\s*[:№]?\s*)?(?P<group>(?:GPV)?[1-9]\d*\.[1-9]\d*)(?:\s*(?:група|черга|группа))?\s*[.!?]?\s*\z",
    )
});
static SCHEDULE_RE: LazyLock<StaticFancyRegex> = LazyLock::new(|| {
    StaticFancyRegex::new(
        r"(?i)графік|график|розклад|расписан|(?<!\p{L})(?:черга|чергу|група|групу|очередь|группа|группу)(?!\p{L})",
    )
});
static CLARIFICATION_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)\A\s*(?:[1-9]\d{0,3}|так|да|ні|нет|цю|ця|цей|це|тут|ту|вона|він|а\s+далі|а\s+для\s+цієї|для\s+неї|для\s+нього|київ|киев|київська\s+область|киевская\s+область|дніпро|днепр|дніпропетровська\s+область|днепропетровская\s+область|одеса|одесса|одеська\s+область|одесская\s+область|миколаїв|николаев|миколаївська\s+область|николаевская\s+область|донецька\s+область|донецкая\s+область)\s*[.!?]?\s*\z",
    )
});
static HOUSE_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)\A\s*[1-9]\d{0,4}(?:\s*[/\-]\s*[\d\p{L}]{1,5})?(?:\s*\p{L}{1,4})?\s*[.!?]?\s*\z",
    )
});
static MULTIPLE_DAYS_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)порівн|зістав|сравн|compare|тижд|недел|кілька\s+дн|декілька\s+дн|(?:усі|всі)\s+дні",
    )
});
static DNIPROPETROVSK_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(r"(?i)\A(?:м\.?\s*)?(?:дніпропетровськ|днепропетровск)\s*[.!?]?\z")
});
static LOCATION_CHARS_RE: LazyLock<StaticRegex> =
    LazyLock::new(|| StaticRegex::new(r"\A[\p{L}\s.'’ʼ-]+[.!?]?\z"));
static LOCATION_EXCLUDED_RE: LazyLock<StaticFancyRegex> = LazyLock::new(|| {
    StaticFancyRegex::new(
        r"(?i)(?<!\p{L})(?:так|ні|да|нет|дякую|спасибі|спасибо|добре|ок|гаразд|допоможи|перевір|перевірити|покажи|розкажи|чому|коли|що|який|яка|які|як|світло|світла|свет|света|графік|график|розклад|адреса|адресу|черга|група|завтра|сьогодні|сьогоднішній|погода|код|далі|додай|збережи|підключи|повідомляй|сповіщення|налаштування|контакти|телефон)(?!\p{L})",
    )
});
static SCHEDULE_REMAINDER_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)\A\s*(?:(?:а|і|на|за|для|буде|є|есть|покажи|покажіть|будь\s+ласка)\s*)*[.!?]*\s*\z",
    )
});

/// A requested calendar day locked to a concrete Kyiv `NaiveDate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AssistantRequestedDay {
    pub date: NaiveDate,
}

impl AssistantRequestedDay {
    pub fn new(date: NaiveDate) -> Self {
        Self { date }
    }

    /// Resolves the requested Kyiv calendar day for `question` given an optional locked
    /// `previous` day and current UTC instant `now`.
    pub fn resolve(
        question: &str,
        previous: Option<Self>,
        now: DateTime<Utc>,
        continuing_address: bool,
    ) -> Option<Self> {
        let text = question.trim();
        let today = now.with_timezone(&Kyiv).date_naive();
        let mut dates: HashSet<NaiveDate> = HashSet::new();
        if TODAY_RE.is_match(text) {
            dates.insert(today);
        }
        if TOMORROW_RE.is_match(text) {
            if let Some(d) = today.checked_add_signed(Duration::days(1)) {
                dates.insert(d);
            }
        }
        if AFTER_TOMORROW_RE.is_match(text) {
            if let Some(d) = today.checked_add_signed(Duration::days(2)) {
                dates.insert(d);
            }
        }
        for m in DATED_RE.find_all(text) {
            if let Some(day) = parse_explicit_date(m.as_str()) {
                dates.insert(day);
            }
        }

        // A comparison needs both days. A single-day guard must not erase one half of it.
        if dates.len() > 1 {
            return None;
        }
        if dates.len() == 1 {
            return dates.into_iter().next().map(Self::new);
        }
        if MULTIPLE_DAYS_RE.is_match(text) {
            return None;
        }
        if let Some(prev) = previous {
            if continuing_address || GROUP_ONLY_RE.is_match(text) || Self::is_clarification(text) {
                return Some(prev);
            }
        }
        // An ordinary graph request means today's Kyiv calendar day unless another day was explicit.
        if Self::looks_like_schedule_request(text) {
            Some(Self::new(today))
        } else {
            None
        }
    }

    pub fn read_group_choice(question: &str) -> Option<String> {
        let caps = GROUP_ONLY_RE.captures(question.trim())?;
        caps.name("group").map(|m| m.as_str().to_owned())
    }

    pub fn is_clarification(question: &str) -> bool {
        let trimmed = question.trim();
        CLARIFICATION_RE.is_match(trimmed)
            || HOUSE_RE.is_match(trimmed)
            || DNIPROPETROVSK_RE.is_match(trimmed)
            || Self::read_group_choice(trimmed).is_some()
            || Self::is_location_clarification(trimmed)
    }

    pub fn is_location_clarification(question: &str) -> bool {
        let text = question.trim();
        let len = text.chars().count();
        (2..=100).contains(&len)
            && LOCATION_CHARS_RE.is_match(text)
            && !LOCATION_EXCLUDED_RE.is_match(text)
    }

    pub fn is_comparison_or_period_request(question: &str) -> bool {
        MULTIPLE_DAYS_RE.is_match(question)
    }

    pub fn has_explicit_day(question: &str) -> bool {
        TODAY_RE.is_match(question)
            || TOMORROW_RE.is_match(question)
            || AFTER_TOMORROW_RE.is_match(question)
            || DATED_RE.is_match(question)
    }

    pub fn build_context(&self) -> String {
        format!(
            "\nЗапитана календарна дата графіка (дані застосунку): {} ({}). Уточнення номера черги не змінює цю дату. \
Не підміняй її сьогоднішнім графіком. Якщо потрібної дати немає в отриманих days, прямо скажи, що підтвердженого графіка на цю дату немає; не стверджуй наявність живлення.\n",
            self.date.format("%Y-%m-%d"),
            self.date.format("%d.%m.%Y")
        )
    }

    pub fn looks_like_schedule_request(question: &str) -> bool {
        let text = question.trim();
        if SCHEDULE_RE.is_match(text) || GROUP_ONLY_RE.is_match(text) {
            return true;
        }
        if text.chars().count() > 64 {
            return false;
        }
        let s1 = TODAY_RE.replace_all(text, "");
        let s2 = TOMORROW_RE.replace_all(&s1, "");
        let s3 = AFTER_TOMORROW_RE.replace_all(&s2, "");
        let without_date = DATED_RE.replace_all(&s3, "");
        without_date.as_ref() != text && SCHEDULE_REMAINDER_RE.is_match(&without_date)
    }
}

fn parse_explicit_date(raw: &str) -> Option<NaiveDate> {
    if raw.contains('-') {
        if raw.len() != 10 {
            return None;
        }
        NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()
    } else {
        // Strictly validate d.M.yyyy / dd.MM.yyyy with ASCII digits only.
        let mut parts = raw.split('.');
        let d_str = parts.next()?;
        let m_str = parts.next()?;
        let y_str = parts.next()?;
        if parts.next().is_some()
            || !(1..=2).contains(&d_str.len())
            || !(1..=2).contains(&m_str.len())
            || y_str.len() != 4
            || !d_str.bytes().all(|b| b.is_ascii_digit())
            || !m_str.bytes().all(|b| b.is_ascii_digit())
            || !y_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let day: u32 = d_str.parse().ok()?;
        let month: u32 = m_str.parse().ok()?;
        let year: i32 = y_str.parse().ok()?;
        NaiveDate::from_ymd_opt(year, month, day)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn all_static_regexes_compile() {
        assert!(TODAY_RE.is_compiled());
        assert!(TOMORROW_RE.is_compiled());
        assert!(AFTER_TOMORROW_RE.is_compiled());
        assert!(DATED_RE.is_compiled());
        assert!(GROUP_ONLY_RE.is_compiled());
        assert!(SCHEDULE_RE.is_compiled());
        assert!(CLARIFICATION_RE.is_compiled());
        assert!(HOUSE_RE.is_compiled());
        assert!(MULTIPLE_DAYS_RE.is_compiled());
        assert!(DNIPROPETROVSK_RE.is_compiled());
        assert!(LOCATION_CHARS_RE.is_compiled());
        assert!(LOCATION_EXCLUDED_RE.is_compiled());
        assert!(SCHEDULE_REMAINDER_RE.is_compiled());
    }

    #[test]
    fn resolves_requested_kyiv_calendar_date() {
        let cases = [
            ("Графік на завтра", "2026-11-05"),
            ("є графік назавтра?", "2026-11-05"),
            ("сегодня", "2026-11-04"),
            ("Покажи графік післязавтра", "2026-11-06"),
            ("А послезавтра?", "2026-11-06"),
            ("На 05.11.2026", "2026-11-05"),
            ("На 5.1.2026", "2026-01-05"),
            ("Графік 2026-11-07", "2026-11-07"),
        ];
        let now = utc("2026-11-04T12:00:00Z");
        for (input, expected) in cases {
            let actual = AssistantRequestedDay::resolve(input, None, now, false).unwrap();
            assert_eq!(
                NaiveDate::parse_from_str(expected, "%Y-%m-%d").unwrap(),
                actual.date,
                "input={input}"
            );
            assert!(actual.build_context().contains(expected));
        }
    }

    #[test]
    fn clarifications_keep_original_absolute_day_after_kyiv_midnight() {
        let previous = AssistantRequestedDay::resolve(
            "Графік на завтра",
            None,
            utc("2026-11-04T21:59:00Z"),
            false,
        );
        let after_midnight = utc("2026-11-04T22:01:00Z");
        for clarification in ["1.1", "У нас група 2.2", "2", "Київська область", "так"]
        {
            let continued =
                AssistantRequestedDay::resolve(clarification, previous, after_midnight, false)
                    .unwrap();
            assert_eq!(
                NaiveDate::from_ymd_opt(2026, 11, 5).unwrap(),
                continued.date,
                "clarification={clarification}"
            );
            let without_previous =
                AssistantRequestedDay::resolve(clarification, None, after_midnight, false);
            if AssistantRequestedDay::looks_like_schedule_request(clarification) {
                assert_eq!(
                    NaiveDate::from_ymd_opt(2026, 11, 5).unwrap(),
                    without_previous.unwrap().date
                );
            } else {
                assert!(without_previous.is_none());
            }
        }
    }

    #[test]
    fn house_clarification_preserves_future_day_across_midnight() {
        let previous = Some(AssistantRequestedDay::new(
            NaiveDate::from_ymd_opt(2026, 11, 7).unwrap(),
        ));
        let now = utc("2026-11-04T22:01:00Z");
        for house in ["13б", "13/Б", "13-Б"] {
            assert_eq!(
                previous,
                AssistantRequestedDay::resolve(house, previous, now, false)
            );
            assert!(AssistantRequestedDay::resolve(house, None, now, false).is_none());
        }
    }

    #[test]
    fn general_schedule_defaults_to_kyiv_today_and_dst_transition() {
        let now = utc("2026-11-04T22:01:00Z");
        assert_eq!(
            NaiveDate::from_ymd_opt(2026, 11, 5).unwrap(),
            AssistantRequestedDay::resolve("який графік по тестовій", None, now, false)
                .unwrap()
                .date
        );
        let prev = Some(AssistantRequestedDay::new(
            NaiveDate::from_ymd_opt(2026, 11, 7).unwrap(),
        ));
        assert_eq!(
            prev,
            AssistantRequestedDay::resolve("вул. Тестова 13Б", prev, now, true)
        );
        assert!(
            AssistantRequestedDay::resolve("порівняй сьогодні й завтра", prev, now, true).is_none()
        );
        // DST transition: 2026-03-28T22:30Z is 2026-03-29 00:30 EET in Kyiv -> tomorrow is 2026-03-30.
        assert_eq!(
            NaiveDate::from_ymd_opt(2026, 3, 30).unwrap(),
            AssistantRequestedDay::resolve("завтра", None, utc("2026-03-28T22:30:00Z"), false)
                .unwrap()
                .date
        );
    }

    #[test]
    fn explicit_today_replaces_tomorrow_and_unrelated_topics_clear_it() {
        let prev = Some(AssistantRequestedDay::new(
            NaiveDate::from_ymd_opt(2026, 11, 5).unwrap(),
        ));
        let now = utc("2026-11-04T12:00:00Z");
        assert_eq!(
            NaiveDate::from_ymd_opt(2026, 11, 4).unwrap(),
            AssistantRequestedDay::resolve("А сьогодні?", prev, now, false)
                .unwrap()
                .date
        );
        assert!(AssistantRequestedDay::resolve(
            "Як прибрати кнопку команд у групі?",
            prev,
            now,
            false
        )
        .is_none());
        assert!(AssistantRequestedDay::resolve("Покажи код на C#", prev, now, false).is_none());
    }

    #[test]
    fn comparisons_keep_both_days_and_location_clarification_handles_ukrainian() {
        let now = utc("2026-11-04T12:00:00Z");
        for q in [
            "Порівняй сьогодні й завтра",
            "Порівняй 04.11.2026 і 05.11.2026",
            "Порівняй завтра і післязавтра",
            "сегодня и послезавтра",
            "порівняй два графіки",
            "покажи графік на тиждень",
        ] {
            assert!(
                AssistantRequestedDay::resolve(q, None, now, false).is_none(),
                "q={q}"
            );
        }

        for locality in [
            "Кривий Ріг",
            "Бориспіль",
            "Новоселівка",
            "Кам'янське",
            "Кам’янське",
            "Камʼянське",
        ] {
            assert!(
                AssistantRequestedDay::is_location_clarification(locality),
                "locality={locality}"
            );
            assert!(AssistantRequestedDay::is_clarification(locality));
        }
    }

    #[test]
    fn looks_like_schedule_request_matches_csharp_matrix() {
        let cases = [
            ("А завтра?", true),
            ("А післязавтра?", true),
            ("послезавтра", true),
            ("1.1", true),
            ("У нас група 2.2", true),
            ("Ні. Група 4.2", true),
            ("покажи графік на сьогодні", true),
            ("Світло вже дали", false),
            ("Коли буде світло?", false),
            ("Як прибрати кнопку?", false),
            ("так", false),
        ];
        for (input, expected) in cases {
            assert_eq!(
                expected,
                AssistantRequestedDay::looks_like_schedule_request(input),
                "input={input}"
            );
        }
    }
}
