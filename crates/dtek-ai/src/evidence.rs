//! Structured schedule & current power-status evidence guardrails.
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/AssistantReplyEvidence.cs`
//! and `AssistantReplyEvidence.PowerStatus.cs`.
//! Calendar selection and wording come strictly from verified structured schedule evidence,
//! never from rewriting model prose.

use std::sync::LazyLock;

use chrono::{DateTime, Duration, NaiveDate, Timelike, Utc};
use chrono_tz::Europe::Kyiv;
use serde_json::{Map, Value};

use crate::operator_contacts::AssistantOperatorContacts;
use crate::presentation::{parse_iso_date, try_parse_explicit_instant};
use crate::regex_util::{truncate_chars, StaticRegex};
use crate::requested_day::AssistantRequestedDay;

static WINDOW_LABEL_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"\A\s*(?P<start>\d{1,2}(?::\d{2})?)\s*[-–—]\s*(?P<end>\d{1,2}(?::\d{2})?)\s*\z",
    )
});
static GROUP_KEY_RE: LazyLock<StaticRegex> =
    LazyLock::new(|| StaticRegex::new(r"\A(?:GPV)?\d+\.\d+\z"));
static WHITESPACE_RE: LazyLock<StaticRegex> = LazyLock::new(|| StaticRegex::new(r"\s+"));
static POWER_SETUP_EXCLUDE_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)повідомля|сповіщ|нагадув|підпис|підключ|налашту|сообща|уведомл|подпис|подключ|настро",
    )
});
static RESTORATION_QUESTION_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)(?:час|термін|коли|прогноз|когда|время).{0,48}(?:віднов|восстанов|поверн\p{L}*\s+світл|увімкн|вимкн)",
    )
});
// Reject explicit requests for unrelated work before opening a model or MCP session.
// Do not require keywords for ordinary questions: short location and day replies
// depend on the existing conversation.
static UNRELATED_TASK_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?ix)\b(?:
            (?:склади|скласти|зроби|напиши|створи|составь|сделай)\s+(?:(?:мені|мне|мій|мой|особистий)\s+)?
                (?:план\s+(?:на\s+)?(?:день|дня|тиждень|неделю)|(?:план|розклад|графік|расписание)\s+(?:справ|роботи|дел|тренувань|навчання|зарядки)|вірш|код\s+(?:для|на|бота)|рецепт|стих|есе) |
            (?:за|роз|с)?плану(?:й|вати)\s+(?:(?:мені|мій|свій|робочий)\s+)?(?:день|тиждень|справи|роботу|зарядку|прання) |
            (?:коли\s+(?:мені\s+)?(?:краще|зручніше|варто)|порадь\s+коли)\s+(?:прати|готувати|заряджати|працювати) |
            (?:запланируй|распланируй)\s+(?:мой\s+)?(?:день|неделю|дела)
        )\b",
    )
});
// Anchor standalone queries. A slash, a hyphen or a decimal alone is
// ambiguous with a house number, an outage interval or a group key.
static OFF_TOPIC_QUESTION_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?ix)^\s*(?:
            (?:(?:скільки|сколько)(?:\s+буде|\s+будет)?|обчисли|порахуй|посчитай|what\s+is)?\s*
            \d+(?:[.,]\d+)?\s*(?:\+|×|\*|÷|плюс|мінус|минус|поділити\s+на|помножити\s+на|plus|times)\s*
            \d+(?:[.,]\d+)?\s*[=?!.]*\s*$ |
            (?:(?:яка|какая|покажи|скажи)\s+)?(?:зараз\s+|сьогодні\s+)?(?:погода|прогноз\s+погоди|прогноз\s+погоды)\b |
            (?:(?:порадь|дай|покажи|розкажи|расскажи)\s+(?:мені\s+|мне\s+)?)?(?:рецепт|анекдот|жарт|шутку)\b |
            (?:(?:яка|какая|назви|назови)\s+)?столиц[яаую]\s+ |
            (?:what(?:'s|\s+is)\s+(?:the\s+)?(?:capital|weather|price)|who\s+is\s+the\s+president)\b |
            (?:write|tell\s+me)\s+(?:a\s+)?(?:poem|joke|story)\b
        )",
    )
});
static UNSUPPORTED_POWER_CLAIM_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?ix)\b(?:
            (?:світло|живлення|електропостачання|свет|электричество)\s+
                (?:(?:точно|вже|уже|зараз|гарантовано|має|повинно|сейчас)\s+)*
                (?:є|буде|будет|есть|бути|з'явиться|з’явиться|відновлено|відновили|повернули|увімкнули|включили) |
            (?:світла|живлення|електропостачання|света)\s+(?:(?:зараз|сейчас|уже|вже|точно)\s+)*(?:немає|нема|нет|не\s+(?:буде|будет)) |
            (?:є|буде|немає|нема|есть|будет|нет)\s+(?:світло|світла|живлення|свет|света) |
            (?:відновлення|відновлять|увімкнуть|відключення|вимкнення|вимкнуть|отключение|включат)\b[^\n.]{0,65}\d{1,2}:\d{2} |
            (?:план\s+(?:вашого\s+)?дня|(?:раджу|рекомендую)\s+(?:прати|заряджати|готувати|працювати))
        )\b",
    )
});
static POWER_STATUS_INTENT_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)(?:зараз|тепер|досі|вже|сейчас|теперь|до\s+сих\s+пор|уже).*(?:світл|свет|електр|электр|живлен|питани|відключ|отключ)|(?:світл|свет|електр|электр|живлен|питани).*(?:зараз|тепер|досі|вже|сейчас|теперь|уже)|(?:коли|когда|чому|почему|через\s+(?:скільки|сколько)|о\s+котрій|во\s+сколько).*(?:світл|свет|увімк|вимк|включ|выключ|відключ|отключ)|(?:є|немає|нема|есть|нет)\s+(?:світло|світла|свет|света|електроенергія|електроенергії)",
    )
});
static OUTAGE_END_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)\b(?:(?:до\s+(?:коли|котрої|скольки)|доки|скільки\s+ще|сколько\s+ещ[её]).{0,48}(?:відключ|вимкн|отключ|без\s+св|не\s+буде(?:т)?\s+св)|(?:закінч|заверш|законч).{0,32}(?:відключ|вимкн|отключ)|(?:відключення|вимкнення|отключение).{0,32}(?:закінч|заверш|законч))",
    )
});
static NEXT_OUTAGE_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?ix)\b(?:
        (?:коли|когда|о\s+котрій|во\s+сколько|через\s+скільки|через\s+сколько|чи\s+буд|наступн\p{L}*|найближч\p{L}*|следующ\p{L}*|ближайш\p{L}*).{0,70}
            (?:вимкн|вимик|відключ|виключ|відруб|зникн|пропад|отключ|выключ|отруб|не\s+буде(?:т)?\s+св(?:іт|ет))|
        (?:вимкнуть|відключать|відключення|вимкнення|выключат|отключат|отключение|світло\s+зникне)\s+(?:коли|когда|о\s+котрій|через\s+скільки)|
        до\s+(?:котрої|скольки)\s+(?:буде\s+|будет\s+)?(?:світло|свет)
        )",
    )
});
static RESTORE_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)\b(?:(?:коли|когда|о котрій|через скільки|во сколько|до котрої|скільки ще).{0,60}(?:увімкн|ввімкн|включ|з'яв|з’яв|поверн|віднов|дадут|світл|свет)|(?:світло|свет).{0,15}(?:коли|когда)|(?:нема(?:є)?|нет)\s+(?:світла|света))",
    )
});
static CASUAL_STATUS_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?ix)\b(?:
            (?:де|где|як\s+там|що\s+(?:зі?|по)|что\s+(?:с|по)|є|есть|чи\s+буде)\s+
                (?:(?:[ув]\s+(?:нас|мене|меня)|вдома|дома)\s+)?(?:світл|свет|електроенергі)|
            (?:світло|світла|света?|електрика)\s+(?:де|где|є|есть|нема(?:є)?|нет|зникло|пропало)|
            (?:вимкнули|відключили|зникло|пропало|отключили)\s+(?:світло|свет)
        )\p{L}*\b",
    )
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PowerQuestion {
    Next,
    Restore,
    #[default]
    Current,
}

impl PowerQuestion {
    pub(crate) fn storage_key(self) -> Option<&'static str> {
        match self {
            Self::Next => Some("next"),
            Self::Restore => Some("restore"),
            Self::Current => None,
        }
    }

    pub(crate) fn from_storage_key(key: Option<&str>) -> Self {
        match key {
            Some("next") => Self::Next,
            Some("restore") => Self::Restore,
            _ => Self::Current,
        }
    }

    pub(crate) fn parse(question: &str) -> Self {
        if OUTAGE_END_RE.is_match(question) {
            Self::Restore
        } else if NEXT_OUTAGE_RE.is_match(question) {
            Self::Next
        } else if RESTORE_RE.is_match(question) || RESTORATION_QUESTION_RE.is_match(question) {
            Self::Restore
        } else {
            Self::Current
        }
    }
}

static SCHEDULE_CHANGES_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)(?:що\s+змінил|чи\s+змінився|які\s+зміни|історі\p{L}*\s+змін|що\s+помінял|что\s+изменил).{0,70}(?:графі|графи|відключ|отключ|черг|адрес|груп\p{L}*\s*[:№]?\s*(?:gpv\s*)?\d+\.\d+\b)|(?:графі|графи)\p{L}*\s+(?:змінився|помінявся)",
    )
});
static OUTAGE_INSTANT_SUFFIX_RE: LazyLock<StaticRegex> =
    LazyLock::new(|| StaticRegex::new(r"(?:[zZ]|[+-]\d{2}:?\d{2})\z"));

#[derive(Debug, Clone)]
struct ScheduleLine<'a> {
    label: String,
    hours: Option<&'a Map<String, Value>>,
    windows: Option<&'a Map<String, Value>>,
    slot_minutes: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MinuteRange {
    start: i32,
    end: i32,
}

#[derive(Debug, Clone)]
struct ParsedDay {
    date: NaiveDate,
    key: Option<String>,
    node: Map<String, Value>,
}

/// Anti-hallucination evidence verifier for scheduled intervals and current power status.
pub struct AssistantReplyEvidence;

impl AssistantReplyEvidence {
    pub const SCOPE_REPLY: &'static str = "Можу показати графік і повідомлення оператора або допомогти налаштувати сповіщення про відключення.";

    pub fn is_unrelated_task(question: &str) -> bool {
        UNRELATED_TASK_RE.is_match(question) || OFF_TOPIC_QUESTION_RE.is_match(question)
    }

    pub fn request_kind(question: &str) -> &'static str {
        if Self::is_changes_request(question) {
            "changes"
        } else if Self::is_power_status_request(question) {
            "status"
        } else if AssistantOperatorContacts::is_contact_request(question) {
            "operator"
        } else if AssistantRequestedDay::looks_like_schedule_request(question) {
            "schedule"
        } else if POWER_SETUP_EXCLUDE_RE.is_match(question) {
            "setup"
        } else {
            "other"
        }
    }

    pub fn is_changes_request(question: &str) -> bool {
        SCHEDULE_CHANGES_RE.is_match(question) && !POWER_SETUP_EXCLUDE_RE.is_match(question)
    }

    pub(crate) fn unsupported_power_claim(answer: &str) -> bool {
        UNSUPPORTED_POWER_CLAIM_RE.is_match(answer)
    }

    pub const UNKNOWN_POWER_STATUS: &'static str =
        "Зараз не вдалося підтвердити стан за графіком. Фактична наявність світла невідома. Спробуйте оновити пізніше.";

    /// Filters nested `days` collections to the single requested Kyiv calendar date
    /// and appends `_requested_day` status metadata without mutating `data`.
    pub fn prepare_for_requested_day(
        data: &Value,
        requested: Option<AssistantRequestedDay>,
    ) -> Value {
        let Some(requested) = requested else {
            return data.clone();
        };
        if !data.is_object() {
            return data.clone();
        }
        let mut root = data.clone();
        let mut collections = 0usize;
        let mut found = false;

        fn visit(
            node: &mut Value,
            requested: NaiveDate,
            depth: usize,
            collections: &mut usize,
            found: &mut bool,
        ) {
            if depth > 32 {
                return;
            }
            match node {
                Value::Array(items) => {
                    for item in items {
                        visit(item, requested, depth + 1, collections, found);
                    }
                }
                Value::Object(map) => {
                    let keys: Vec<String> = map.keys().cloned().collect();
                    for key in keys {
                        if key == "days" {
                            if let Some(days_val) = map.get(&key) {
                                if let Some(days) = try_days(days_val) {
                                    *collections += 1;
                                    let selected: Vec<ParsedDay> =
                                        days.into_iter().filter(|d| d.date == requested).collect();
                                    if !selected.is_empty() {
                                        *found = true;
                                    }
                                    if days_val.is_array() {
                                        map.insert(
                                            key,
                                            Value::Array(
                                                selected
                                                    .into_iter()
                                                    .map(|d| Value::Object(d.node))
                                                    .collect(),
                                            ),
                                        );
                                    } else {
                                        let mut filtered = Map::new();
                                        for mut day in selected {
                                            day.node.insert(
                                                "date".to_owned(),
                                                Value::String(
                                                    day.date.format("%Y-%m-%d").to_string(),
                                                ),
                                            );
                                            if let Some(k) = day.key {
                                                filtered.insert(k, Value::Object(day.node));
                                            }
                                        }
                                        map.insert(key, Value::Object(filtered));
                                    }
                                    continue;
                                }
                                // Inconsistent dates must not leak another day's hours
                                // into the model prompt when the filter fails closed.
                                map.insert(key, Value::Null);
                                continue;
                            }
                        }
                        if let Some(child) = map.get_mut(&key) {
                            visit(child, requested, depth + 1, collections, found);
                        }
                    }
                }
                _ => {}
            }
        }

        visit(&mut root, requested.date, 0, &mut collections, &mut found);
        if let Some(root_obj) = root.as_object_mut() {
            let status = if collections == 0 {
                "unknown"
            } else if found {
                "available"
            } else {
                "missing"
            };
            let mut req_meta = Map::new();
            req_meta.insert(
                "date".to_owned(),
                Value::String(requested.date.format("%Y-%m-%d").to_string()),
            );
            req_meta.insert(
                "display_date".to_owned(),
                Value::String(requested.date.format("%d.%m.%Y").to_string()),
            );
            req_meta.insert("status".to_owned(), Value::String(status.to_owned()));
            req_meta.insert(
                "physical_power_state".to_owned(),
                Value::String("unknown".to_owned()),
            );
            req_meta.insert(
                "note".to_owned(),
                Value::String(
                    "Інші дати не відповідають запиту. Погодинний розклад не підтверджує фактичний стан живлення."
                        .to_owned(),
                ),
            );
            root_obj.insert("_requested_day".to_owned(), Value::Object(req_meta));
        }
        root
    }

    pub fn try_build_schedule_reply(
        data: &Value,
        requested: AssistantRequestedDay,
        now: DateTime<Utc>,
    ) -> Option<String> {
        Self::schedule_reply(data, requested, now, false)
    }

    pub(crate) fn asks_group_duration(question: &str) -> bool {
        Self::duration_question(question, false)
    }

    // A standalone follow-up may reuse the selected group only when the whole
    // message matches. When the user explicitly gives a city and group, the
    // same request may occur before or after that selection.
    pub(crate) fn duration_question(question: &str, explicit_group: bool) -> bool {
        static DURATION: LazyLock<StaticRegex> = LazyLock::new(|| {
            StaticRegex::new(
                r"(?ix)\b(?:а\s+)?(?:(?:загалом|всього|всего|сьогодні|сегодня|завтра|вчора|вчера)\s+)?(?:скільки\s+годин|сколько\s+часов)\s+
              (?:(?:сьогодні|сегодня|завтра|вчора|вчера|всього|всего|загалом)\s+)?
              (?:без\s+(?:світла|света)|(?:не\s+буде|не\s+будет)\s+(?:світла|света)|відключень|отключений)
              (?:\s+(?:всього|всего|загалом|сумарно|сьогодні|сегодня|завтра|вчора|вчера|за\s+день))*\b",
            )
        });
        let text = question.trim().trim_end_matches(['?', '!', '.']).trim_end();
        DURATION
            .captures(text)
            .and_then(|m| m.get(0))
            .is_some_and(|matched| explicit_group || matched.as_str() == text)
    }

    pub(crate) fn schedule_reply(
        data: &Value,
        requested: AssistantRequestedDay,
        now: DateTime<Utc>,
        include_duration: bool,
    ) -> Option<String> {
        let root = data.as_object()?;
        if is_true(root.get("isError"))
            || is_true(root.get("ambiguous"))
            || is_true(root.get("selection_required"))
            || root.contains_key("matches")
            || root.contains_key("results")
        {
            return None;
        }
        // A stale or pending read cannot establish even the absence of a published day.
        if unreliable(root)
            || root
                .get("state")
                .and_then(Value::as_object)
                .is_some_and(unreliable)
        {
            return None;
        }

        let mut lines: Vec<ScheduleLine<'_>> = Vec::new();
        let owned_days_storage: Vec<ParsedDay>;

        if let Some(days_val) = root.get("days") {
            let days = try_days(days_val)?;
            // A regional catalogue cannot establish a missing day for an unselected group.
            let group = text(root.get("selected_group"))?;
            if group.trim().is_empty() {
                return None;
            }
            let selected: Vec<ParsedDay> = days
                .into_iter()
                .filter(|d| d.date == requested.date)
                .collect();
            if selected.is_empty() {
                return Some(missing_day_text(requested.date, now));
            }
            if selected.len() != 1 {
                return None;
            }
            owned_days_storage = selected;
            let day_obj = &owned_days_storage.first()?.node;
            let groups = day_obj.get("groups").and_then(Value::as_object)?;
            let detail = groups.get(group).and_then(Value::as_object).or_else(|| {
                if !group.to_ascii_uppercase().starts_with("GPV") {
                    groups
                        .get(&format!("GPV{group}"))
                        .and_then(Value::as_object)
                } else {
                    None
                }
            })?;
            let label = text(root.get("selected_group_label"))
                .or_else(|| text(detail.get("name")))
                .map(str::to_owned)
                .unwrap_or_else(|| group_label(Some(group)));
            let slot_minutes = declared_slot_minutes(root)?;
            lines.push(ScheduleLine {
                label: human_label(&label),
                hours: detail.get("hours").and_then(Value::as_object),
                windows: source_windows(root.get("slot_windows"))?,
                slot_minutes,
            });
        } else {
            let state = root.get("state").and_then(Value::as_object)?;
            let address_lines = state.get("lines").and_then(Value::as_array)?;
            if address_lines.is_empty() || address_lines.len() > 8 {
                return None;
            }
            if state.get("schedule_applicable").and_then(Value::as_bool) == Some(false)
                || is_true(state.get("context_only"))
                || state
                    .get("schedule_status")
                    .and_then(Value::as_object)
                    .and_then(|s| text(s.get("availability")))
                    == Some("context_only")
            {
                return None;
            }

            // Collect per-line metadata and selected day's hours cleanly.
            struct AddressLineParsed<'a> {
                label: String,
                hours: Option<Map<String, Value>>,
                windows: Option<&'a Map<String, Value>>,
            }
            let mut parsed_lines: Vec<AddressLineParsed<'_>> =
                Vec::with_capacity(address_lines.len());
            for (index, item) in address_lines.iter().enumerate() {
                let line_obj = item.as_object()?;
                let schedule = line_obj.get("schedule").and_then(Value::as_object)?;
                if is_true(schedule.get("context_only")) || unreliable(schedule) {
                    return None;
                }
                let days = try_days(schedule.get("days")?)?;
                let selected: Vec<ParsedDay> = days
                    .into_iter()
                    .filter(|d| d.date == requested.date)
                    .collect();
                if selected.len() > 1 {
                    return None;
                }
                let grp_label = text(line_obj.get("group_name"))
                    .map(str::to_owned)
                    .unwrap_or_else(|| group_label(text(line_obj.get("group"))));
                let mut label = text(line_obj.get("label"))
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("Лінія {}", index + 1));
                if !grp_label.trim().is_empty()
                    && !label.to_lowercase().contains(&grp_label.to_lowercase())
                {
                    label.push_str(" · ");
                    label.push_str(&grp_label);
                }
                let hours = selected
                    .into_iter()
                    .next()
                    .and_then(|mut d| d.node.remove("hours"))
                    .and_then(|v| match v {
                        Value::Object(m) => Some(m),
                        _ => None,
                    });
                parsed_lines.push(AddressLineParsed {
                    label: human_label(&label),
                    hours,
                    windows: source_windows(schedule.get("time_zone"))?,
                });
            }

            if parsed_lines.is_empty() {
                return None;
            }
            if parsed_lines
                .iter()
                .all(|l| l.hours.as_ref().is_none_or(Map::is_empty))
            {
                return Some(missing_day_text(requested.date, now));
            }
            let borrowed: Vec<ScheduleLine<'_>> = parsed_lines
                .iter()
                .map(|l| ScheduleLine {
                    label: l.label.clone(),
                    hours: l.hours.as_ref(),
                    windows: l.windows,
                    slot_minutes: 60,
                })
                .collect();
            return render_schedule_lines(root, &borrowed, requested, now, include_duration);
        }

        if lines.is_empty() {
            return None;
        }
        if lines.iter().all(|l| l.hours.is_none_or(Map::is_empty)) {
            return Some(missing_day_text(requested.date, now));
        }
        render_schedule_lines(root, &lines, requested, now, include_duration)
    }

    pub fn is_power_status_request(question: &str) -> bool {
        if AssistantOperatorContacts::is_contact_request(question)
            || POWER_SETUP_EXCLUDE_RE.is_match(question)
        {
            return false;
        }
        POWER_STATUS_INTENT_RE.is_match(question)
            || CASUAL_STATUS_RE.is_match(question)
            || PowerQuestion::parse(question) != PowerQuestion::Current
    }

    pub fn try_build_power_status_reply(data: &Value, now: DateTime<Utc>) -> Option<String> {
        Self::power_reply(data, now, PowerQuestion::Current)
    }

    pub(crate) fn power_reply(
        data: &Value,
        now: DateTime<Utc>,
        focus: PowerQuestion,
    ) -> Option<String> {
        let root = data.as_object()?;
        if is_true(root.get("isError"))
            || is_true(root.get("ambiguous"))
            || is_true(root.get("selection_required"))
            || root.contains_key("matches")
            || root.contains_key("results")
        {
            return None;
        }

        let state = root.get("state").and_then(Value::as_object);
        let local_now = now.with_timezone(&Kyiv);
        let today = local_now.date_naive();

        let mut result = String::new();
        let identity =
            text(root.get("address_label")).or_else(|| text(root.get("address_display")));
        if let Some(id) = identity {
            if !id.trim().is_empty() {
                result.push_str(&human_label(id));
                result.push('\n');
            }
        }
        if let Some(source) = text(root.get("source_label")).filter(|_| identity.is_none()) {
            result.push_str(&human_label(source));
            result.push('\n');
        }

        if unreliable(root) || state.is_some_and(unreliable) {
            result.push_str(Self::UNKNOWN_POWER_STATUS);
            return Some(result.trim().to_owned());
        }

        // Read both days from the same verified payload. Missing, partial or duplicate
        // days cannot establish a clear interval or a next outage across midnight.
        let mut lines = Vec::new();
        if let Some(state_obj) = state {
            if let Some(items) = state_obj.get("lines").and_then(Value::as_array) {
                if items.len() <= 8
                    && state_obj
                        .get("schedule_applicable")
                        .and_then(Value::as_bool)
                        != Some(false)
                    && !state_obj
                        .get("schedule_status")
                        .and_then(Value::as_object)
                        .is_some_and(unreliable)
                {
                    for (index, item) in items.iter().enumerate() {
                        let line = item.as_object()?;
                        let schedule = line
                            .get("schedule")
                            .and_then(Value::as_object)
                            .filter(|s| !unreliable(s) && !unreliable(line));
                        let mut label = text(line.get("label"))
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("Лінія {}", index + 1));
                        let group = text(line.get("group_name"))
                            .map(str::to_owned)
                            .unwrap_or_else(|| group_label(text(line.get("group"))));
                        if !group.trim().is_empty()
                            && !label.to_lowercase().contains(&group.to_lowercase())
                        {
                            label.push_str(" · ");
                            label.push_str(&group);
                        }
                        let days = schedule
                            .and_then(|s| s.get("days"))
                            .and_then(try_days)
                            .unwrap_or_default();
                        let windows = source_windows(schedule.and_then(|s| s.get("time_zone")))?;
                        let minutes = match schedule {
                            Some(s) => declared_slot_minutes(s)?,
                            None => 60,
                        };
                        lines.push((human_label(&label), days, windows, minutes, None));
                    }
                }
            }
        } else {
            let group = text(root.get("selected_group")).filter(|g| !g.is_empty())?;
            let days = try_days(root.get("days")?)?;
            let label = text(root.get("selected_group_label"))
                .or_else(|| power_day(&days, today, Some(group)).and_then(|d| text(d.get("name"))))
                .map(str::to_owned)
                .unwrap_or_else(|| group_label(Some(group)));
            lines.push((
                human_label(&label),
                days,
                source_windows(root.get("slot_windows"))?,
                declared_slot_minutes(root)?,
                Some(group),
            ));
        }

        let minute = (local_now.hour() * 60 + local_now.minute()) as i32;
        if lines.is_empty() {
            result.push_str("Зараз не вдалося підтвердити стан за погодинним графіком.\n");
        }
        let mut planned = None;
        let reported = state
            .and_then(|s| s.get("outage"))
            .is_some_and(|o| is_true(o.get("reported")));
        for (label, days, windows, minutes, group) in &lines {
            if !label.trim().is_empty() {
                result.push_str(label);
                result.push_str(": ");
            }
            let ranges = |date| {
                let day = power_day(days, date, *group)?;
                try_ranges(&ScheduleLine {
                    label: String::new(),
                    hours: day.get("hours").and_then(Value::as_object),
                    windows: *windows,
                    slot_minutes: *minutes,
                })
            };
            let Some((outages, possible)) = ranges(today) else {
                result.push_str(
                    "підтвердженого повного графіка на сьогодні немає; стан за графіком невідомий.\n",
                );
                continue;
            };
            if let Some(ongoing) = outages.iter().find(|r| r.start <= minute && minute < r.end) {
                if lines.len() == 1 {
                    planned = Some(*ongoing);
                }
                if focus == PowerQuestion::Restore && !reported {
                    if ongoing.end == 1440 {
                        result.push_str("за графіком відключення триває до кінця дня.\n");
                        match today.succ_opt().and_then(ranges) {
                            Some((next, _)) if next.first().is_some_and(|r| r.start == 0) => {
                                result.push_str(&format!(
                                    "Завтра відключення продовжується до {}.\n",
                                    format_clock(next[0].end)
                                ));
                            }
                            None => result.push_str("Графік на завтра ще не підтверджено.\n"),
                            _ => {}
                        }
                    } else {
                        result.push_str(&format!(
                            "за графіком відключення до {}.\n",
                            format_clock(ongoing.end)
                        ));
                    }
                } else {
                    result.push_str(&format!(
                        "за графіком зараз триває планове відключення {}.\n",
                        format_range(*ongoing)
                    ));
                }
            } else if let Some(current) = possible
                .iter()
                .find(|r| r.start <= minute && minute < r.end)
            {
                result.push_str(&format!(
                    "за графіком зараз можливе відключення {}.\n",
                    format_range(*current)
                ));
            } else if focus != PowerQuestion::Next {
                result.push_str("за графіком зараз відключення не заплановане.\n");
            }
            if focus == PowerQuestion::Next {
                if let Some(next) = outages.iter().find(|r| r.start > minute) {
                    result.push_str(&format!(
                        "Наступне планове відключення сьогодні — {}.\n",
                        format_range(*next)
                    ));
                } else {
                    result.push_str("До кінця дня нових планових відключень немає.\n");
                    match today.succ_opt().and_then(ranges) {
                        Some((next, maybe)) => {
                            if let Some(r) = next.first() {
                                let continued =
                                    r.start == 0 && outages.last().is_some_and(|o| o.end == 1440);
                                if continued {
                                    result.push_str(&format!(
                                        "Завтра відключення триватиме до {}.\n",
                                        format_clock(r.end)
                                    ));
                                    if let Some(later) = next.get(1) {
                                        result.push_str(&format!(
                                            "Наступне планове відключення завтра — {}.\n",
                                            format_range(*later)
                                        ));
                                    }
                                } else {
                                    result.push_str(&format!(
                                        "Завтра за графіком — {}.\n",
                                        format_range(*r)
                                    ));
                                }
                            } else {
                                result.push_str("На завтра планових відключень немає.\n");
                            }
                            if let Some(r) = maybe.first() {
                                result.push_str(&format!(
                                    "Можливе відключення завтра — {}.\n",
                                    format_range(*r)
                                ));
                            }
                        }
                        None => result.push_str("Графік на завтра ще не підтверджено.\n"),
                    }
                }
                if let Some(r) = possible.iter().find(|r| r.start > minute) {
                    result.push_str(&format!(
                        "Можливе відключення сьогодні — {}.\n",
                        format_range(*r)
                    ));
                }
            } else if !outages.iter().any(|r| r.start <= minute && minute < r.end) {
                if let Some(next) = outages.iter().find(|r| r.start > minute) {
                    result.push_str(&format!(
                        "Наступне планове відключення: {}.\n",
                        format_range(*next)
                    ));
                }
            }
        }

        if let Some(outage) = state
            .and_then(|s| s.get("outage"))
            .and_then(Value::as_object)
        {
            if is_true(outage.get("reported")) {
                let start = try_outage_instant(outage.get("start_at"));
                let end = try_outage_instant(outage.get("end_at"))
                    .filter(|end| *end > now && start.is_none_or(|start| start < *end));
                let matches_schedule = match (planned, start, end) {
                    (Some(range), Some(start), Some(end)) => {
                        let midnight = today.and_time(chrono::NaiveTime::MIN);
                        let at = |minute: i32| midnight + Duration::minutes(i64::from(minute));
                        start.with_timezone(&Kyiv).naive_local() == at(range.start)
                            && end.with_timezone(&Kyiv).naive_local() == at(range.end)
                    }
                    _ => false,
                };
                if matches_schedule {
                    result.push_str("За даними оператора, час відновлення збігається з графіком і є орієнтовним.\n");
                } else {
                    result.push_str("Оператор повідомляє про відключення.\n");
                    if let Some(start) = start {
                        result.push_str("Повідомлений початок: ");
                        result.push_str(
                            &start
                                .with_timezone(&Kyiv)
                                .format("%d.%m.%Y %H:%M")
                                .to_string(),
                        );
                        result.push_str(".\n");
                    }
                    if let Some(end) = end {
                        result.push_str("Орієнтовне відновлення за повідомленням оператора: ");
                        result.push_str(
                            &end.with_timezone(&Kyiv)
                                .format("%d.%m.%Y %H:%M")
                                .to_string(),
                        );
                        result.push_str(". Це не гарантія фактичного відновлення.\n");
                    } else {
                        result.push_str(
                            "Підтвердженого прогнозу часу відновлення в даних оператора немає.\n",
                        );
                    }
                }
            } else if focus == PowerQuestion::Current
                && outage.get("reported").and_then(Value::as_bool) == Some(false)
            {
                result.push_str("Оператор не повідомляє про поточне відключення.\n");
            }
        }
        if focus == PowerQuestion::Restore && !reported && planned.is_none() && state.is_some() {
            result.push_str("Оператор не вказав час відновлення.\n");
        }
        if focus == PowerQuestion::Current {
            result.push_str("Фактичну наявність живлення ці дані не підтверджують.");
        }
        Some(result.trim().to_owned())
    }
}

fn power_day<'a>(
    days: &'a [ParsedDay],
    date: NaiveDate,
    group: Option<&str>,
) -> Option<&'a Map<String, Value>> {
    let mut matching = days.iter().filter(|d| d.date == date);
    let day = &matching.next()?.node;
    if matching.next().is_some() || unreliable(day) {
        return None;
    }
    if let Some(group) = group {
        let groups = day.get("groups")?.as_object()?;
        let detail = groups
            .get(group)
            .or_else(|| groups.get(&format!("GPV{group}")))?
            .as_object()?;
        return (!unreliable(detail)).then_some(detail);
    }
    Some(day)
}

fn render_schedule_lines(
    root: &Map<String, Value>,
    lines: &[ScheduleLine<'_>],
    requested: AssistantRequestedDay,
    now: DateTime<Utc>,
    include_duration: bool,
) -> Option<String> {
    let mut result = String::new();
    if let Some(identity) =
        text(root.get("address_label")).or_else(|| text(root.get("address_display")))
    {
        result.push_str(&human_label(identity));
        result.push('\n');
    }
    if let Some(source) = text(root.get("source_label")) {
        result.push_str(&human_label(source));
        result.push('\n');
    }
    result.push_str(&day_label(requested.date, now));
    result.push_str(":\n");

    let local_now = now.with_timezone(&Kyiv);
    let is_today = requested.date == local_now.date_naive();
    let minute = (local_now.hour() * 60 + local_now.minute()) as i32;

    for line in lines {
        if !line.label.trim().is_empty() {
            result.push_str(&line.label);
            result.push_str(": ");
        }
        if line.hours.is_none_or(Map::is_empty) {
            result.push_str("погодинний графік ще не опублікований.\n");
            continue;
        }
        let (outages, possible) = try_ranges(line)?;
        if include_duration {
            // Only sum verified, merged planned windows. Possible outages and
            // emergency updates cannot establish the duration without power.
            let total: i32 = outages.iter().map(|r| r.end - r.start).sum();
            let hours = total / 60;
            let minutes = total % 60;
            let duration = if minutes == 0 {
                format!("{hours} год")
            } else if hours == 0 {
                format!("{minutes} хв")
            } else {
                format!("{hours} год {minutes} хв")
            };
            result.push_str(&format!("за графіком без світла загалом {duration}.\n"));
            if outages.is_empty() && possible.is_empty() {
                continue;
            }
        }
        if outages.is_empty() {
            result.push_str("планові відключення не зазначені.\n");
        } else {
            let joined: Vec<String> = outages.iter().map(|r| format_range(*r)).collect();
            result.push_str(&joined.join(", "));
            result.push_str(" — планові відключення.\n");
        }
        if !possible.is_empty() {
            let joined: Vec<String> = possible.iter().map(|r| format_range(*r)).collect();
            result.push_str("Можливі відключення: ");
            result.push_str(&joined.join(", "));
            result.push_str(".\n");
        }
        if is_today {
            if let Some(current) = outages.iter().find(|r| r.start <= minute && minute < r.end) {
                result.push_str("За графіком зараз триває планове відключення ");
                result.push_str(&format_range(*current));
                result.push_str(".\n");
            } else if possible.iter().any(|r| r.start <= minute && minute < r.end) {
                result.push_str("За графіком зараз можливе відключення.\n");
            } else {
                result.push_str("За графіком зараз відключення не заплановане.\n");
            }
        }
    }

    if is_today
        && root
            .get("state")
            .and_then(Value::as_object)
            .and_then(|s| s.get("outage"))
            .and_then(Value::as_object)
            .is_some_and(|o| is_true(o.get("reported")))
    {
        result.push_str(
            "Постачальник повідомляє про відключення. Погодинний графік не визначає час його завершення.\n",
        );
    }
    result.push_str("Фактичну наявність живлення цей розклад не підтверджує.");
    Some(result.trim().to_owned())
}

fn declared_slot_minutes(root: &Map<String, Value>) -> Option<i32> {
    match root.get("slot_minutes") {
        None => Some(60),
        Some(value) => match value.as_i64()? {
            30 => Some(30),
            60 => Some(60),
            _ => None,
        },
    }
}

fn source_windows(value: Option<&Value>) -> Option<Option<&Map<String, Value>>> {
    match value {
        None => Some(None),
        Some(value) => Some(Some(value.as_object()?)),
    }
}

fn try_ranges(line: &ScheduleLine<'_>) -> Option<(Vec<MinuteRange>, Vec<MinuteRange>)> {
    let hours = line.hours?;
    if line
        .windows
        .is_some_and(|windows| windows.len() != hours.len())
    {
        return None;
    }
    let mut outages = Vec::new();
    let mut possible = Vec::new();
    let mut slots = Vec::with_capacity(hours.len());

    for (key, val) in hours {
        let (start, end) = try_window(line, key)?;
        if !matches!(end - start, 30 | 60) {
            return None;
        }
        let status = val.as_str()?;
        slots.push(MinuteRange { start, end });
        match status {
            "yes" => {}
            "no" => outages.push(MinuteRange { start, end }),
            "maybe" => possible.push(MinuteRange { start, end }),
            "first" if end - start == 60 => outages.push(MinuteRange {
                start,
                end: start + 30,
            }),
            "second" if end - start == 60 => outages.push(MinuteRange {
                start: start + 30,
                end,
            }),
            "mfirst" if end - start == 60 => possible.push(MinuteRange {
                start,
                end: start + 30,
            }),
            "msecond" if end - start == 60 => possible.push(MinuteRange {
                start: start + 30,
                end,
            }),
            "nmfirst" | "nmsecond" if end - start == 60 => {
                let first = MinuteRange {
                    start,
                    end: start + 30,
                };
                let second = MinuteRange {
                    start: start + 30,
                    end,
                };
                let (planned, probable) = if status == "nmfirst" {
                    (first, second)
                } else {
                    (second, first)
                };
                outages.push(planned);
                possible.push(probable);
            }
            _ => return None,
        }
    }

    slots.sort_unstable_by_key(|r| r.start);
    let mut cursor = 0i32;
    for slot in slots {
        if slot.start != cursor {
            return None; // Partial or overlapping schedules cannot establish a clear period.
        }
        cursor = slot.end;
    }
    if cursor != 1440 {
        return None;
    }
    Some((merge_ranges(outages), merge_ranges(possible)))
}

fn try_window(line: &ScheduleLine<'_>, key: &str) -> Option<(i32, i32)> {
    if let Some(windows) = line.windows {
        let window = windows.get(key)?.as_array()?;
        let parsed_start = match window.get(1) {
            Some(value) => Some(try_clock(value.as_str()?)?),
            None => None,
        };
        if let Some(value) = window.get(2) {
            let start = parsed_start?;
            let mut end = try_clock(value.as_str()?)?;
            if end == 0 && start > 0 {
                end = 1440;
            }
            return (start < end).then_some((start, end));
        }
        let first_str = window.first().and_then(Value::as_str).unwrap_or("");
        let caps = WINDOW_LABEL_RE.captures(first_str)?;
        let label_start = try_clock(caps.name("start")?.as_str())?;
        let mut end = try_clock(caps.name("end")?.as_str())?;
        if let Some(start) = parsed_start {
            if label_start != start {
                return None;
            }
        }
        if end == 0 && label_start > 0 {
            end = 1440;
        }
        return (label_start < end).then_some((label_start, end));
    }
    if line.slot_minutes != 60 {
        return None;
    }
    if !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let slot: i32 = key.parse().ok()?;
    if !(1..=24).contains(&slot) || key != slot.to_string() {
        return None;
    }
    Some(((slot - 1) * 60, slot * 60))
}

fn try_clock(raw: &str) -> Option<i32> {
    let trimmed = raw.trim();
    let mut parts = trimmed.split(':');
    let h_str = parts.next()?;
    let m_str = parts.next();
    if parts.next().is_some() {
        return None;
    }
    if !(1..=2).contains(&h_str.len()) || !h_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hour: i32 = h_str.parse().ok()?;
    if !(0..=24).contains(&hour) {
        return None;
    }
    let minute: i32 = match m_str {
        None => 0,
        Some(ms) => {
            if ms.len() != 2 || !ms.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let m: i32 = ms.parse().ok()?;
            if !(0..=59).contains(&m) {
                return None;
            }
            m
        }
    };
    if hour == 24 && minute != 0 {
        return None;
    }
    Some(hour * 60 + minute)
}

fn merge_ranges(mut ranges: Vec<MinuteRange>) -> Vec<MinuteRange> {
    ranges.sort_unstable_by_key(|r| r.start);
    let mut result: Vec<MinuteRange> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if let Some(last) = result.last_mut() {
            if last.end == range.start {
                last.end = range.end;
                continue;
            }
        }
        result.push(range);
    }
    result
}

fn format_range(r: MinuteRange) -> String {
    format!("{}–{}", format_clock(r.start), format_clock(r.end))
}

fn format_clock(minute: i32) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

fn missing_day_text(date: NaiveDate, now: DateTime<Utc>) -> String {
    if date < now.with_timezone(&Kyiv).date_naive() {
        return format!(
            "У доступних даних немає погодинного графіка за {}.",
            date.format("%d.%m.%Y")
        );
    }
    format!(
        "Підтверджений погодинний графік на {} у доступних даних ще не опублікований.",
        day_label(date, now).to_lowercase()
    )
}

fn day_label(date: NaiveDate, now: DateTime<Utc>) -> String {
    let today = now.with_timezone(&Kyiv).date_naive();
    let label = if date == today {
        "Сьогодні"
    } else if today.checked_add_signed(Duration::days(1)) == Some(date) {
        "Завтра"
    } else {
        ""
    };
    if label.is_empty() {
        date.format("%d.%m.%Y").to_string()
    } else {
        format!("{label} · {}", date.format("%d.%m.%Y"))
    }
}

fn group_label(group: Option<&str>) -> String {
    match group {
        Some(g) if GROUP_KEY_RE.is_match(g) => {
            let trimmed = g.strip_prefix("GPV").unwrap_or(g);
            format!("Черга {trimmed}")
        }
        _ => String::new(),
    }
}

fn human_label(value: &str) -> String {
    let cleaned = WHITESPACE_RE.replace_all(value, " ");
    let trimmed = cleaned.trim();
    truncate_chars(trimmed, 240).to_owned()
}

fn unreliable(value: &Map<String, Value>) -> bool {
    is_true(value.get("is_stale"))
        || is_true(value.get("context_only"))
        || is_true(value.get("pending"))
        || matches!(
            text(value.get("availability")),
            Some("stale" | "pending" | "missing" | "unavailable" | "context_only" | "partial")
        )
        || matches!(
            text(value.get("lookup_status")),
            Some("pending" | "unavailable" | "not_found")
        )
        || value
            .get("freshness")
            .and_then(Value::as_object)
            .is_some_and(|f| is_true(f.get("is_stale")))
        || value
            .get("data_status")
            .and_then(Value::as_object)
            .is_some_and(|ds| {
                matches!(
                    text(ds.get("status")),
                    Some("retained" | "stale" | "pending" | "unavailable" | "missing" | "error")
                )
            })
}

fn try_days(node: &Value) -> Option<Vec<ParsedDay>> {
    match node {
        Value::Array(items) => {
            let mut days = Vec::with_capacity(items.len());
            for item in items {
                let obj = item.as_object()?;
                let date = try_date(obj, None)?;
                days.push(ParsedDay {
                    date,
                    key: None,
                    node: obj.clone(),
                });
            }
            Some(days)
        }
        Value::Object(map) => {
            let mut days = Vec::with_capacity(map.len());
            for (k, v) in map {
                let obj = v.as_object()?;
                let date = try_date(obj, Some(k))?;
                days.push(ParsedDay {
                    date,
                    key: Some(k.clone()),
                    node: obj.clone(),
                });
            }
            Some(days)
        }
        _ => None,
    }
}

fn try_date(day: &Map<String, Value>, key: Option<&str>) -> Option<NaiveDate> {
    let explicit = match day.get("date") {
        Some(value) => Some(parse_iso_date(value.as_str()?)?),
        None => None,
    };
    let Some(key) = key else { return explicit };
    let keyed = if let Some(date) = parse_iso_date(key) {
        date
    } else {
        let epoch: i64 = key.parse().ok()?;
        if epoch <= 0 || key != epoch.to_string() {
            return None;
        }
        let local = DateTime::<Utc>::from_timestamp(epoch, 0)?.with_timezone(&Kyiv);
        if local.time() != chrono::NaiveTime::MIN {
            return None;
        }
        local.date_naive()
    };
    explicit.is_none_or(|date| date == keyed).then_some(keyed)
}

fn try_outage_instant(node: Option<&Value>) -> Option<DateTime<Utc>> {
    text(node)
        .filter(|value| OUTAGE_INSTANT_SUFFIX_RE.is_match(value))
        .and_then(try_parse_explicit_instant)
}

fn text(node: Option<&Value>) -> Option<&str> {
    node.and_then(Value::as_str)
}

fn is_true(node: Option<&Value>) -> bool {
    node.and_then(Value::as_bool).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn hours_with(outage_slot: i32) -> Value {
        let mut map = Map::new();
        for slot in 1..=24 {
            map.insert(
                slot.to_string(),
                Value::String(if slot == outage_slot { "no" } else { "yes" }.to_owned()),
            );
        }
        Value::Object(map)
    }

    fn schedule(dates: &[&str]) -> Value {
        json!({
            "source_id": "dtek-fixture",
            "source_label": "Test source",
            "selected_group": "GPV1.1",
            "selected_group_label": "Черга 1.1",
            "days": dates.iter().map(|d| json!({
                "date": d,
                "groups": { "GPV1.1": { "name": "Черга 1.1", "hours": hours_with(9) } }
            })).collect::<Vec<_>>()
        })
    }

    #[test]
    fn group_duration_sums_only_verified_planned_windows() {
        assert!(AssistantReplyEvidence::asks_group_duration(
            "Скільки годин без світла загалом"
        ));
        assert!(AssistantReplyEvidence::asks_group_duration(
            "А скільки годин завтра не буде світла?"
        ));
        assert!(!AssistantReplyEvidence::asks_group_duration(
            "Скільки годин без світла за всіма адресами?"
        ));
        let now = utc("2026-11-05T10:00:00Z");
        let day = AssistantRequestedDay::new(now.date_naive());
        let mut data = schedule(&["2026-11-05"]);
        let hours = &mut data["days"][0]["groups"]["GPV1.1"]["hours"];
        hours["10"] = json!("first");
        hours["11"] = json!("maybe");
        let render = |data: &Value| AssistantReplyEvidence::schedule_reply(data, day, now, true);
        assert!(render(&data).unwrap().contains("загалом 1 год 30 хв"));
        data["days"][0]["groups"]["GPV1.1"]["hours"] = json!({"9":"no"});
        assert!(render(&data).is_none());
    }

    #[test]
    fn all_static_regexes_compile() {
        assert!(WINDOW_LABEL_RE.is_compiled());
        assert!(GROUP_KEY_RE.is_compiled());
        assert!(WHITESPACE_RE.is_compiled());
        assert!(POWER_SETUP_EXCLUDE_RE.is_compiled());
        assert!(RESTORATION_QUESTION_RE.is_compiled());
        assert!(UNRELATED_TASK_RE.is_compiled());
        assert!(OFF_TOPIC_QUESTION_RE.is_compiled());
        assert!(UNSUPPORTED_POWER_CLAIM_RE.is_compiled());
        assert!(POWER_STATUS_INTENT_RE.is_compiled());
        assert!(OUTAGE_INSTANT_SUFFIX_RE.is_compiled());
    }

    #[test]
    fn filters_only_schedule_days_and_missing_tomorrow_does_not_reuse_today() {
        let now = utc("2026-11-04T12:00:00Z");
        let tomorrow = AssistantRequestedDay::new(NaiveDate::from_ymd_opt(2026, 11, 5).unwrap());

        let mut orig = schedule(&["2026-11-04", "2026-11-05"]);
        orig.as_object_mut()
            .unwrap()
            .insert("history".into(), json!([{ "date": "2026-11-04" }]));
        let filtered = AssistantReplyEvidence::prepare_for_requested_day(&orig, Some(tomorrow));
        assert_eq!(1, filtered["days"].as_array().unwrap().len());
        assert_eq!("2026-11-05", filtered["days"][0]["date"]);
        assert_eq!("2026-11-04", filtered["history"][0]["date"]);
        assert_eq!("available", filtered["_requested_day"]["status"]);

        let today_only = schedule(&["2026-11-04"]);
        let filtered_missing =
            AssistantReplyEvidence::prepare_for_requested_day(&today_only, Some(tomorrow));
        assert_eq!("missing", filtered_missing["_requested_day"]["status"]);
        let reply =
            AssistantReplyEvidence::try_build_schedule_reply(&today_only, tomorrow, now).unwrap();
        assert!(reply.contains("05.11.2026"));
        assert!(reply.contains("не опублікований"));
        assert!(!reply.contains("08:00"));
        assert!(!reply.contains("світло є"));
    }

    #[test]
    fn unreliable_or_partial_or_unselected_schedule_refuses_definitive_reply() {
        let now = utc("2026-11-04T12:00:00Z");
        let tomorrow = AssistantRequestedDay::new(NaiveDate::from_ymd_opt(2026, 11, 5).unwrap());

        for (marker, val) in [
            ("is_stale", json!(true)),
            ("availability", json!("pending")),
            ("data_status", json!({ "status": "retained" })),
            ("freshness", json!({ "is_stale": true })),
        ] {
            let mut data = schedule(&["2026-11-05"]);
            data.as_object_mut().unwrap().insert(marker.into(), val);
            assert!(
                AssistantReplyEvidence::try_build_schedule_reply(&data, tomorrow, now).is_none(),
                "marker={marker}"
            );
        }

        let mut unselected = schedule(&["2026-11-04"]);
        unselected.as_object_mut().unwrap().remove("selected_group");
        assert!(
            AssistantReplyEvidence::try_build_schedule_reply(&unselected, tomorrow, now).is_none()
        );

        let mut partial = schedule(&["2026-11-05"]);
        partial["days"][0]["groups"]["GPV1.1"]["hours"] = json!({ "9": "no" });
        assert!(
            AssistantReplyEvidence::try_build_schedule_reply(&partial, tomorrow, now).is_none()
        );
    }

    #[test]
    fn date_keys_must_be_consistent_with_kyiv_midnight() {
        let epoch = utc("2026-03-28T22:00:00Z").timestamp();
        let expected = NaiveDate::from_ymd_opt(2026, 3, 29).unwrap();
        let day = json!({"date": "2026-03-29", "hours": hours_with(9)});
        let keyed = json!({epoch.to_string(): day.clone()});
        assert_eq!(try_days(&keyed).unwrap()[0].date, expected);
        let day_request = AssistantRequestedDay::new(expected);
        for key in [
            "2026-03-30".to_owned(),
            (epoch + 3600).to_string(),
            (epoch + 82800).to_string(),
        ] {
            let wrong = json!({key: day.clone()});
            assert!(try_days(&wrong).is_none());
            let payload = json!({"days": wrong});
            let filtered =
                AssistantReplyEvidence::prepare_for_requested_day(&payload, Some(day_request));
            assert!(filtered["days"].is_null());
            assert_eq!(filtered["_requested_day"]["status"], "unknown");
        }
    }

    #[test]
    fn malformed_windows_cannot_confirm_a_clear_day() {
        let now = utc("2026-11-04T12:00:00Z");
        let requested = AssistantRequestedDay::new(now.with_timezone(&Kyiv).date_naive());
        let mut data = schedule(&["2026-11-04"]);
        data["days"][0]["groups"]["GPV1.1"]["hours"] = json!({"1":"yes"});
        data["slot_windows"] = json!({"1":["00:00-24:00","00:00","24:00"]});
        assert!(AssistantReplyEvidence::try_build_schedule_reply(&data, requested, now).is_none());
        let status = AssistantReplyEvidence::try_build_power_status_reply(&data, now).unwrap();
        assert!(status.contains("стан за графіком невідомий"));
        assert!(!status.contains("зараз відключення не заплановане"));
        data["days"][0]["groups"]["GPV1.1"]["hours"] = hours_with(0);
        let mut windows = Map::new();
        for hour in 0..24 {
            windows.insert(
                (hour + 1).to_string(),
                json!([
                    format!("{hour}-{}", hour + 1),
                    format_clock(hour * 60),
                    format_clock((hour + 1) * 60)
                ]),
            );
        }
        data["slot_windows"] = Value::Object(windows);
        assert!(AssistantReplyEvidence::try_build_schedule_reply(&data, requested, now).is_some());
        data["slot_windows"]["1"][2] = json!("01:99");
        assert!(AssistantReplyEvidence::try_build_schedule_reply(&data, requested, now).is_none());
        data["slot_windows"]["1"][2] = json!("01:00");
        data["slot_windows"]["25"] = json!(["00:00-01:00"]);
        assert!(AssistantReplyEvidence::try_build_schedule_reply(&data, requested, now).is_none());
    }

    #[test]
    fn supports_explicit_half_hour_slot_windows() {
        let now = utc("2026-11-04T12:00:00Z");
        let tomorrow = AssistantRequestedDay::new(NaiveDate::from_ymd_opt(2026, 11, 5).unwrap());
        let mut hours = Map::new();
        let mut windows = Map::new();
        for slot in 1..=48 {
            hours.insert(
                slot.to_string(),
                json!(if slot == 17 { "no" } else { "yes" }),
            );
            windows.insert(
                slot.to_string(),
                json!([
                    "label",
                    format_clock((slot - 1) * 30),
                    format_clock(slot * 30)
                ]),
            );
        }
        let mut data = schedule(&["2026-11-05"]);
        data.as_object_mut()
            .unwrap()
            .insert("slot_minutes".into(), json!(30));
        data.as_object_mut()
            .unwrap()
            .insert("slot_windows".into(), Value::Object(windows));
        data["days"][0]["groups"]["GPV1.1"]["hours"] = Value::Object(hours);

        let reply = AssistantReplyEvidence::try_build_schedule_reply(&data, tomorrow, now).unwrap();
        assert!(reply.contains("08:00–08:30"));

        data.as_object_mut().unwrap().remove("slot_windows");
        assert!(AssistantReplyEvidence::try_build_schedule_reply(&data, tomorrow, now).is_none());
    }

    #[test]
    fn current_power_status_distinguishes_planned_possible_clear_and_provider_notice() {
        let now = utc("2026-11-11T15:27:00Z"); // 17:27 Kyiv (slot 18)
        for (cell, expected) in [
            ("maybe", "зараз можливе відключення 17:00–18:00"),
            ("no", "зараз триває планове відключення 17:00–18:00"),
            ("yes", "зараз відключення не заплановане"),
        ] {
            let mut hours = Map::new();
            for h in 1..=24 {
                hours.insert(h.to_string(), json!(if h == 18 { cell } else { "yes" }));
            }
            let data = json!({
                "address_label": "с. Новоселівка, вул. Спортивна, 120",
                "source_label": "ДТЕК — Дніпро та Дніпропетровська область",
                "state": {
                    "schedule_applicable": true,
                    "lines": [{
                        "label": "Лінія 1",
                        "group_name": "Черга 3.2",
                        "schedule": { "days": { "2026-11-11": { "hours": hours } } }
                    }],
                    "outage": { "reported": false }
                }
            });
            let reply = AssistantReplyEvidence::try_build_power_status_reply(&data, now).unwrap();
            assert!(reply.contains(expected), "cell={cell} reply={reply}");
            assert!(reply.contains("Фактичну наявність живлення ці дані не підтверджують"));
        }

        // Exact end boundary (18:00 Kyiv = 16:00Z)
        let mut hours = Map::new();
        for h in 1..=24 {
            hours.insert(h.to_string(), json!(if h == 18 { "no" } else { "yes" }));
        }
        let data = json!({
            "state": {
                "schedule_applicable": true,
                "lines": [{
                    "label": "Лінія 1",
                    "schedule": { "days": { "2026-11-11": { "hours": hours } } }
                }],
                "outage": {
                    "reported": true,
                    "start_at": "2026-11-11T15:02:00Z",
                    "end_at": "2026-11-11T22:00:00Z"
                }
            }
        });
        let at_1727 = AssistantReplyEvidence::try_build_power_status_reply(&data, now).unwrap();
        assert!(at_1727.contains("планове відключення 17:00–18:00"));
        assert!(!at_1727.contains("окреме відключення"));
        let mut aligned = data.clone();
        aligned["state"]["outage"]["start_at"] = json!("2026-11-11T15:00:00Z");
        aligned["state"]["outage"]["end_at"] = json!("2026-11-11T16:00:00Z");
        let reply = AssistantReplyEvidence::try_build_power_status_reply(&aligned, now).unwrap();
        assert!(reply.contains("час відновлення збігається з графіком"));
        assert_eq!(reply.matches("18:00").count(), 1);
        assert!(!reply.contains("Повідомлений початок"));
        assert!(at_1727.contains("Повідомлений початок: 11.11.2026 17:02"));
        assert!(
            at_1727.contains("Орієнтовне відновлення за повідомленням оператора: 12.11.2026 00:00")
        );
        let at_1800 = AssistantReplyEvidence::try_build_power_status_reply(
            &data,
            now + Duration::minutes(33),
        )
        .unwrap();
        assert!(at_1800.contains("зараз відключення не заплановане"));
        assert!(!at_1800.contains("зараз триває"));
    }

    #[test]
    fn scope_keeps_ordinary_schedule_and_setup_requests() {
        assert!(AssistantReplyEvidence::unsupported_power_claim(
            "Орієнтовне відновлення о 20:30"
        ));
        assert!(AssistantReplyEvidence::unsupported_power_claim(
            "Відключення з 18:00"
        ));
        for q in [
            "Склади мені план дня з урахуванням відключень",
            "Коли краще заряджати ноутбук?",
            "Сплануй мій день",
            "Напиши вірш про світло",
            "2 плюс 2",
            "Скільки буде 3 × 5?",
            "2+2=?",
            "Порадь рецепт борщу",
            "Яка погода в Одесі?",
            "Какая столица Италии?",
            "Tell me a joke",
            "What is the capital of France?",
        ] {
            assert!(AssistantReplyEvidence::is_unrelated_task(q), "{q}");
        }
        for q in [
            "Покажи графік на день для черги 2.1",
            "Як змінити сповіщення?",
            "Напиши код підтвердження",
            "8.1",
            "13/Б",
            "1/2",
            "12-14",
            "Київ, вул. Столична, 1",
            "Чи зміниться графік через погоду?",
            "Коли планове відключення?",
            "А завтра?",
        ] {
            assert!(!AssistantReplyEvidence::is_unrelated_task(q), "{q}");
        }
        assert!(AssistantReplyEvidence::unsupported_power_claim(
            "Світло точно буде о 12:00"
        ));
        assert!(AssistantReplyEvidence::unsupported_power_claim(
            "Світла зараз немає"
        ));
        assert!(AssistantReplyEvidence::unsupported_power_claim(
            "У вас є світло."
        ));
        assert!(!AssistantReplyEvidence::unsupported_power_claim(
            "За графіком зараз відключення не заплановане."
        ));
    }

    #[test]
    fn change_questions_and_expired_estimates_are_distinguished() {
        assert_eq!(
            AssistantReplyEvidence::request_kind("Що змінилося в графіку?"),
            "changes"
        );
        for question in [
            "Що змінилося для групи 2.1?",
            "Які зміни у групі GPV12.2?",
            "Що змінилося для групи № 2.1?",
            "Что изменилось для группы 3.1?",
        ] {
            assert_eq!(AssistantReplyEvidence::request_kind(question), "changes");
        }
        for question in [
            "Що змінилося для групи в Telegram?",
            "Як змінити сповіщення для групи 2.1?",
        ] {
            assert!(!AssistantReplyEvidence::is_changes_request(question));
        }
        assert_eq!(
            AssistantReplyEvidence::request_kind("Чи назвав оператор час відновлення?"),
            "status"
        );
        assert!(!AssistantReplyEvidence::is_changes_request(
            "Як змінити сповіщення?"
        ));
        let data =
            json!({"state": {"outage": {"reported": true, "end_at": "2026-11-11T15:27:00Z"}}});
        let answer = AssistantReplyEvidence::try_build_power_status_reply(
            &data,
            utc("2026-11-11T15:27:00Z"),
        )
        .unwrap();
        assert!(answer.contains("прогнозу часу відновлення"));
        assert!(!answer.contains("Орієнтовне відновлення"));
    }

    #[test]
    fn reported_outage_without_estimate_does_not_reuse_schedule_end() {
        let now = utc("2026-11-11T15:27:00Z");
        let data = json!({
            "state": {
                "outage": {"reported": true, "end_at": null},
                "lines": [{"schedule": {"days": {"2026-11-11": {"hours": hours_with(18)}}}}]
            }
        });
        let text = AssistantReplyEvidence::try_build_power_status_reply(&data, now).unwrap();
        assert!(text.contains("17:00–18:00"));
        assert!(text.contains("прогнозу часу відновлення"));
        assert!(!text.contains("Орієнтовне відновлення за повідомленням"));
    }

    #[test]
    fn next_outage_uses_the_next_blackout_not_the_current_available_hour() {
        let hours: Map<String, Value> = (1..=24)
            .map(|h| {
                (
                    h.to_string(),
                    json!(match h {
                        12..=15 | 22..=24 => "no",
                        16 => "first",
                        21 => "second",
                        _ => "yes",
                    }),
                )
            })
            .collect();
        let data = json!({"state":{
            "schedule_applicable":true,
            "lines":[{"label":"Лінія 1","group_name":"Черга 40.1",
                "schedule":{"days":{"2026-12-13":{"hours":hours}}}}],
            "outage":{"reported":false}
        }});
        let answer = AssistantReplyEvidence::try_build_power_status_reply(
            &data,
            utc("2026-12-13T14:10:00Z"),
        )
        .unwrap();
        assert!(
            answer.contains("Наступне планове відключення: 20:30–24:00"),
            "{answer}"
        );
        assert!(!answer.contains("16:00–17:00"));
    }

    #[test]
    fn next_power_answer_respects_boundary_and_rejects_unconfirmed_tomorrow() {
        let now = utc("2026-11-11T16:00:00Z");
        let mut data = json!({"state":{"lines":[{"schedule":{"days":{
            "2026-11-11":{"hours":hours_with(18)},
            "2026-11-12":{"hours":hours_with(9)}
        }}}]}});
        let answer =
            |v: &Value| AssistantReplyEvidence::power_reply(v, now, PowerQuestion::Next).unwrap();
        let res = answer(&data);
        assert!(
            res.contains("Завтра") && res.contains("08:00–09:00") && !res.contains("17:00"),
            "{res}"
        );
        let days = &mut data["state"]["lines"][0]["schedule"]["days"];
        days["2026-11-12"]["is_stale"] = json!(true);
        let res = answer(&data);
        assert!(
            res.contains("не підтверджено") && !res.contains("08:00"),
            "{res}"
        );
        data["state"]["lines"][0]["schedule"]["days"]["2026-11-11"]["hours"]["22"] = json!("maybe");
        let res = answer(&data);
        assert!(
            res.contains("Можливе відключення сьогодні — 21:00–22:00") && !res.contains("08:00"),
            "{res}"
        );
        data["state"]["lines"][0]["schedule"]["days"]["2026-11-11"]["hours"]["1"] = Value::Null;
        let res = answer(&data);
        assert!(
            !res.contains("нових планових") && !res.contains("21:00"),
            "{res}"
        );
    }

    #[test]
    fn midnight_continuation_is_not_a_new_outage() {
        let now = utc("2026-11-11T21:45:00Z");
        let mut data = json!({"state":{"lines":[{"schedule":{"days":{
            "2026-11-11":{"hours":hours_with(24)},
            "2026-11-12":{"hours":hours_with(1)}
        }}}]}});
        data["state"]["lines"][0]["schedule"]["days"]["2026-11-12"]["hours"]["9"] = json!("no");
        let answer = |focus| AssistantReplyEvidence::power_reply(&data, now, focus).unwrap();
        let next = answer(PowerQuestion::Next);
        assert!(
            next.contains("до 01:00") && next.contains("08:00–09:00"),
            "{next}"
        );
        let end = answer(PowerQuestion::Restore);
        assert!(end.contains("до 01:00") && !end.contains("08:00"), "{end}");
    }

    #[test]
    fn power_status_intent_matches_and_excludes_setup_and_contacts() {
        for q in [
            "Зараз Є світло?",
            "А через скільки вимкнуть світло на Вишняківській 13-Б?",
            "О котрій вимкнуть?",
            "Через сколько выключат свет?",
            "Коли увімкнуть світло?",
            "Чи назвав оператор час відновлення?",
            "Вже повинно бути світло, а досі немає. Чому?",
            "Коли включать світло?",
            "Свет сейчас есть?",
        ] {
            assert!(AssistantReplyEvidence::is_power_status_request(q), "q={q}");
        }
        for q in [
            "Що на завтра?",
            "Який номер куди звернутися?",
            "Повідомляй, коли буде світло",
            "Як підключити сповіщення про світло?",
        ] {
            assert!(!AssistantReplyEvidence::is_power_status_request(q), "q={q}");
        }
    }
}
