//! Spoken Ukrainian calendar-day parsing and clarification locking.
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/AssistantRequestedDay.cs`.
//! A requested calendar day is fixed as an absolute Kyiv date when spoken, so a
//! clarification arriving after Kyiv midnight cannot move it.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use chrono_tz::Europe::Kyiv;

use crate::regex_util::{StaticFancyRegex, StaticRegex};

static YESTERDAY_RE: LazyLock<StaticFancyRegex> =
    LazyLock::new(|| StaticFancyRegex::new(r"(?i)(?<!\p{L})(?:вчора|учора|вчера)(?!\p{L})"));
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
static GROUP_NUMBER_RE: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"(?i)\b(?:gpv)?[0-9]+\.[0-9]+\b").ok());
static MONTH_DATE_RE: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)\b([0-9]{1,2})\s+(січня|января|лютого|февраля|березня|марта|квітня|апреля|травня|мая|червня|июня|липня|июля|серпня|августа|вересня|сентября|жовтня|октября|листопада|ноября|грудня|декабря)\b(?:\s+([0-9]{4})\b)?").ok()
});
static CONFLICTING_DAYS_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)\b(?:(?:вчора|учора|вчера)\s+(?:сьогодні|сегодня|завтра|післязавтра|послезавтра)|(?:сьогодні|сегодня|завтра|післязавтра|послезавтра)\s+(?:вчора|учора|вчера))\b",
    )
});
static GROUP_ONLY_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)\A\s*(?:(?:ні|нет)\s*[.!,:]?\s*)?(?:(?:а|і|и|тепер|теперь|у\s+нас|в\s+нас|у\s+мене|у\s+меня)\s+)*(?:(?:підключи|підключіть|додай|додайте|підпиши|підпишіть|подключи|добавь|подпиши)(?:\s+(?:мене|мені|меня|мне))?(?:\s+(?:на|до|к))?\s+)?(?:(?:черга|чергу|черзі|група|групу|групи|групі|очередь|группа|группу|группы|group)\s*[:№]?\s*)?(?P<group>(?:GPV)?[1-9]\d*\.[1-9]\d*)(?:\s*(?:група|черга|группа))?\s*[.!?]?\s*\z",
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
        r"(?i)\A\s*(?:(?:а|і|й|та|и|на|за|для|буде|є|есть|покажи|покажіть|будь\s+ласка)\s*)*[.!?]*\s*\z",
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
        let dates = Self::explicit_dates(text, today)?;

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

    /// Keep all requested days for a verified group reply, even when no single
    /// date can be used to filter the data supplied to the model.
    pub(crate) fn explicit_dates(text: &str, today: NaiveDate) -> Option<BTreeSet<NaiveDate>> {
        let mut dates = BTreeSet::new();
        for (matcher, offset) in [
            (&YESTERDAY_RE, -1),
            (&TODAY_RE, 0),
            (&TOMORROW_RE, 1),
            (&AFTER_TOMORROW_RE, 2),
        ] {
            if matcher.is_match(text) {
                dates.insert(today.checked_add_signed(Duration::days(offset))?);
            }
        }
        dates.extend(calendar_dates(text, today)?);
        Some(dates)
    }

    pub(crate) fn needs_date_clarification(question: &str, now: DateTime<Utc>) -> bool {
        if CONFLICTING_DAYS_RE.is_match(question) {
            return true;
        }
        let today = now.with_timezone(&Kyiv).date_naive();
        let Some(dates) = calendar_dates(question, today) else {
            return true;
        };
        // A date immediately following a relative day is an apposition. Preserve
        // comparisons and ranges ("сьогодні і завтра", "з ... до ...").
        if dates.len() != 1
            || [
                YESTERDAY_RE.is_match(question),
                TODAY_RE.is_match(question),
                TOMORROW_RE.is_match(question),
                AFTER_TOMORROW_RE.is_match(question),
            ]
            .into_iter()
            .filter(|v| *v)
            .count()
                != 1
        {
            return false;
        }
        let relative = if YESTERDAY_RE.is_match(question) {
            today.pred_opt()
        } else if TODAY_RE.is_match(question) {
            Some(today)
        } else if TOMORROW_RE.is_match(question) {
            today.succ_opt()
        } else if AFTER_TOMORROW_RE.is_match(question) {
            today.succ_opt().and_then(|date| date.succ_opt())
        } else {
            None
        };
        static ADJACENT: LazyLock<StaticRegex> = LazyLock::new(|| {
            StaticRegex::new(
                r"(?i)\b(?:вчора|учора|вчера|сьогодні|сегодня|завтра|післязавтра|послезавтра)[ ,(]+[0-9]",
            )
        });
        ADJACENT.is_match(question) && relative.is_some_and(|day| !dates.contains(&day))
    }

    pub(crate) fn multiple_group_numbers(question: &str) -> bool {
        let rest = DATED_RE.replace_all(question, " ");
        let Some(numbers) = GROUP_NUMBER_RE.as_ref() else {
            return false;
        };
        let mut found = numbers.find_iter(&rest).filter_map(|m| {
            let before = rest[..m.start()]
                .split_whitespace()
                .next_back()
                .unwrap_or("");
            if matches!(
                before.to_lowercase().as_str(),
                "на" | "за" | "до" | "від" | "з"
            ) {
                return None;
            }
            let raw = m.as_str();
            Some(if raw.starts_with(['g', 'G']) {
                &raw[3..]
            } else {
                raw
            })
        });
        let Some(first) = found.next() else {
            return false;
        };
        found.any(|next| next != first)
    }

    pub fn read_group_choice(question: &str) -> Option<String> {
        GROUP_ONLY_RE
            .captures(question.trim())
            .and_then(|caps| caps.name("group").map(|m| m.as_str().to_owned()))
            .or_else(|| crate::spoken::queue_only(question))
    }

    /// A named queue can be part of a longer question whose next turn is just
    /// a region. Do not mistake a date, comparison or house number for a queue.
    pub(crate) fn single_named_group(question: &str) -> Option<String> {
        static NAMED: LazyLock<StaticRegex> = LazyLock::new(|| {
            StaticRegex::new(
                r"(?i)\b(?:груп(?:а|у|і|и|ою|па|пу|пы|пе)|черг(?:а|у|і|и|ою)|черзі|очеред[ьи]|group)\s*[:№]?\s*(?:gpv)?(?P<number>[1-9]\d*\.[1-9]\d*)\b",
            )
        });
        let rest = DATED_RE.replace_all(question, " ");
        if Self::multiple_group_numbers(question) {
            return None;
        }
        NAMED
            .captures(&rest)?
            .name("number")
            .map(|m| m.as_str().to_owned())
    }

    /// Short city + number requests need no extra "група" keyword. Keep
    /// dates, time ranges and unrelated decimal values out of this shortcut.
    pub(crate) fn city_group(question: &str) -> Option<(&'static str, String)> {
        static PAIR: LazyLock<StaticRegex> = LazyLock::new(|| {
            StaticRegex::new(
                r"(?i)\b(?P<city>київ|киев|дніпро|днепр|одеса|одесса|миколаїв|николаев)[ ,:]+(?:gpv)?(?P<number>[1-9][0-9]*\.[1-9][0-9]?)\b",
            )
        });
        let rest = DATED_RE.replace_all(question, " ");
        if let Some(number) = crate::spoken::queue(&rest) {
            return Some((crate::spoken::source(&rest)?, number));
        }
        let matched = PAIR.captures(&rest)?;
        let source = match matched.name("city")?.as_str().to_lowercase().as_str() {
            "київ" | "киев" => "dtek-kyiv",
            "дніпро" | "днепр" => "dtek-dnipro",
            "одеса" | "одесса" => "dtek-odesa",
            "миколаїв" | "николаев" => "mykolaiv",
            _ => return None,
        };
        let number = matched.name("number")?.as_str();
        Some((source, number.to_owned()))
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
            && !Self::has_explicit_day(text)
            && LOCATION_CHARS_RE.is_match(text)
            && !LOCATION_EXCLUDED_RE.is_match(text)
    }

    pub fn is_comparison_or_period_request(question: &str) -> bool {
        MULTIPLE_DAYS_RE.is_match(question)
    }

    pub fn has_explicit_day(question: &str) -> bool {
        YESTERDAY_RE.is_match(question)
            || TODAY_RE.is_match(question)
            || TOMORROW_RE.is_match(question)
            || AFTER_TOMORROW_RE.is_match(question)
            || DATED_RE.is_match(question)
            || MONTH_DATE_RE
                .as_ref()
                .is_some_and(|re| re.is_match(question))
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
        SCHEDULE_RE.is_match(text) || GROUP_ONLY_RE.is_match(text) || Self::is_day_only(text)
    }

    pub(crate) fn is_day_only(text: &str) -> bool {
        if text.chars().count() > 64 {
            return false;
        }
        let without_yesterday = YESTERDAY_RE.replace_all(text, "");
        let s1 = TODAY_RE.replace_all(&without_yesterday, "");
        let s2 = TOMORROW_RE.replace_all(&s1, "");
        let s3 = AFTER_TOMORROW_RE.replace_all(&s2, "");
        let without_date = DATED_RE.replace_all(&s3, "");
        let Some(months) = MONTH_DATE_RE.as_ref() else {
            return false;
        };
        let remainder = months.replace_all(&without_date, "");
        remainder.as_ref() != text && SCHEDULE_REMAINDER_RE.is_match(&remainder)
    }
}

fn calendar_dates(question: &str, today: NaiveDate) -> Option<Vec<NaiveDate>> {
    let mut dates = Vec::new();
    for date in DATED_RE.find_all(question) {
        dates.push(parse_explicit_date(date.as_str())?);
    }
    for date in MONTH_DATE_RE.as_ref()?.captures_iter(question) {
        let day = date.get(1)?.as_str().parse().ok()?;
        let month = match date.get(2)?.as_str().to_lowercase().as_str() {
            "січня" | "января" => 1,
            "лютого" | "февраля" => 2,
            "березня" | "марта" => 3,
            "квітня" | "апреля" => 4,
            "травня" | "мая" => 5,
            "червня" | "июня" => 6,
            "липня" | "июля" => 7,
            "серпня" | "августа" => 8,
            "вересня" | "сентября" => 9,
            "жовтня" | "октября" => 10,
            "листопада" | "ноября" => 11,
            "грудня" | "декабря" => 12,
            _ => return None,
        };
        let year = if let Some(year) = date.get(3) {
            year.as_str().parse().ok()?
        } else if today.month() == 12 && month == 1 {
            today.year() + 1
        } else {
            today.year()
        };
        dates.push(NaiveDate::from_ymd_opt(year, month, day)?);
    }
    Some(dates)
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
        assert!(YESTERDAY_RE.is_compiled());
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
    fn named_months_and_multi_day_schedules_keep_their_calendar_meaning() {
        let now = utc("2026-12-31T21:55:00Z");
        for valid in [
            "Сьогодні і завтра",
            "Сьогодні й завтра 1 січня",
            "Графік з 23:00 до 02:00",
            "Вчора і завтра",
            "Завтра 1 січня",
            "Сегодня 31 декабря",
            "На 29 лютого 2028",
        ] {
            assert!(
                !AssistantRequestedDay::needs_date_clarification(valid, now),
                "{valid}"
            );
        }
        for invalid in [
            "Завтра 31 грудня",
            "Сегодня 32 декабря",
            "31 квітня",
            "29 лютого 2027",
        ] {
            assert!(
                AssistantRequestedDay::needs_date_clarification(invalid, now),
                "{invalid}"
            );
        }
        assert_eq!(
            AssistantRequestedDay::resolve("Графік на 1 січня", None, now, false)
                .unwrap()
                .date,
            NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()
        );
        assert!(!AssistantRequestedDay::multiple_group_numbers(
            "Група 3.2 на 12.12.2026"
        ));
        assert!(!AssistantRequestedDay::multiple_group_numbers(
            "Група 3.2, GPV3.2"
        ));
    }

    #[test]
    fn resolves_requested_kyiv_calendar_date() {
        let cases = [
            ("Графік на вчора", "2026-11-03"),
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
