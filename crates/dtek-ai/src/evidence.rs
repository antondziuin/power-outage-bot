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
        r"(?i)повідомля|сповіщ|підпис|підключ|налашту|увімкн|вимкн|увімк|вимк|сообща|уведомл|подпис|подключ|настро",
    )
});
static POWER_STATUS_INTENT_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)(?:зараз|тепер|досі|вже|сейчас|теперь|до\s+сих\s+пор|уже).*(?:світл|свет|електр|электр|живлен|питани|відключ|отключ)|(?:світл|свет|електр|электр|живлен|питани).*(?:зараз|тепер|досі|вже|сейчас|теперь|уже)|(?:коли|когда|чому|почему).*(?:світл|свет|увімк|включ|відключ|отключ)|(?:є|немає|нема|есть|нет)\s+(?:світло|світла|свет|света|електроенергія|електроенергії)",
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
            let slot_minutes = root
                .get("slot_minutes")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok())
                .unwrap_or(60);
            lines.push(ScheduleLine {
                label: human_label(&label),
                hours: detail.get("hours").and_then(Value::as_object),
                windows: root.get("slot_windows").and_then(Value::as_object),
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
                    windows: schedule.get("time_zone").and_then(Value::as_object),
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
            return render_schedule_lines(root, &borrowed, requested, now);
        }

        if lines.is_empty() {
            return None;
        }
        if lines.iter().all(|l| l.hours.is_none_or(Map::is_empty)) {
            return Some(missing_day_text(requested.date, now));
        }
        render_schedule_lines(root, &lines, requested, now)
    }

    pub fn is_power_status_request(question: &str) -> bool {
        if AssistantOperatorContacts::is_contact_request(question)
            || POWER_SETUP_EXCLUDE_RE.is_match(question)
        {
            return false;
        }
        POWER_STATUS_INTENT_RE.is_match(question)
    }

    pub fn try_build_power_status_reply(data: &Value, now: DateTime<Utc>) -> Option<String> {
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
        if let Some(source) = text(root.get("source_label")) {
            result.push_str(&human_label(source));
            result.push('\n');
        }

        if unreliable(root) || state.is_some_and(unreliable) {
            result.push_str(Self::UNKNOWN_POWER_STATUS);
            return Some(result.trim().to_owned());
        }

        struct OwnedLine<'a> {
            label: String,
            hours: Option<Map<String, Value>>,
            windows: Option<&'a Map<String, Value>>,
            slot_minutes: i32,
        }
        let mut lines: Vec<OwnedLine<'_>> = Vec::new();

        if let Some(state_obj) = state {
            if let Some(address_lines) = state_obj.get("lines").and_then(Value::as_array) {
                if !address_lines.is_empty()
                    && address_lines.len() <= 8
                    && !is_true(state_obj.get("context_only"))
                    && state_obj
                        .get("schedule_applicable")
                        .and_then(Value::as_bool)
                        != Some(false)
                    && state_obj
                        .get("schedule_status")
                        .and_then(Value::as_object)
                        .and_then(|s| text(s.get("availability")))
                        != Some("context_only")
                {
                    for (index, item) in address_lines.iter().enumerate() {
                        let Some(line_obj) = item.as_object() else {
                            continue;
                        };
                        let schedule = line_obj.get("schedule").and_then(Value::as_object);
                        let mut label = text(line_obj.get("label"))
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("Лінія {}", index + 1));
                        let grp = text(line_obj.get("group_name"))
                            .map(str::to_owned)
                            .unwrap_or_else(|| group_label(text(line_obj.get("group"))));
                        if !grp.trim().is_empty()
                            && !label.to_lowercase().contains(&grp.to_lowercase())
                        {
                            label.push_str(" · ");
                            label.push_str(&grp);
                        }
                        let mut hours: Option<Map<String, Value>> = None;
                        if let Some(sched) = schedule {
                            if !unreliable(sched) {
                                if let Some(days) = sched.get("days").and_then(try_days) {
                                    let selected: Vec<ParsedDay> =
                                        days.into_iter().filter(|d| d.date == today).collect();
                                    if selected.len() == 1 {
                                        hours = selected
                                            .into_iter()
                                            .next()
                                            .and_then(|mut d| d.node.remove("hours"))
                                            .and_then(|v| match v {
                                                Value::Object(m) => Some(m),
                                                _ => None,
                                            });
                                    }
                                }
                            }
                        }
                        lines.push(OwnedLine {
                            label: human_label(&label),
                            hours,
                            windows: schedule
                                .and_then(|s| s.get("time_zone"))
                                .and_then(Value::as_object),
                            slot_minutes: 60,
                        });
                    }
                }
            }
        } else {
            let group = text(root.get("selected_group")).filter(|g| !g.is_empty())?;
            let days = try_days(root.get("days")?)?;
            let selected: Vec<ParsedDay> = days.into_iter().filter(|d| d.date == today).collect();
            let detail = if selected.len() == 1 {
                selected
                    .into_iter()
                    .next()
                    .and_then(|mut d| d.node.remove("groups"))
                    .and_then(|g| match g {
                        Value::Object(mut gm) => gm
                            .remove(group)
                            .or_else(|| gm.remove(&format!("GPV{group}")))
                            .and_then(|v| match v {
                                Value::Object(m) => Some(m),
                                _ => None,
                            }),
                        _ => None,
                    })
            } else {
                None
            };
            let detail_name = detail
                .as_ref()
                .and_then(|d| text(d.get("name")))
                .map(str::to_owned);
            let label = text(root.get("selected_group_label"))
                .map(str::to_owned)
                .or(detail_name)
                .unwrap_or_else(|| group_label(Some(group)));
            let hours = detail
                .and_then(|mut d| d.remove("hours"))
                .and_then(|v| match v {
                    Value::Object(m) => Some(m),
                    _ => None,
                });
            let slot_minutes = root
                .get("slot_minutes")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok())
                .unwrap_or(60);
            lines.push(OwnedLine {
                label: human_label(&label),
                hours,
                windows: root.get("slot_windows").and_then(Value::as_object),
                slot_minutes,
            });
        }

        let minute = (local_now.hour() * 60 + local_now.minute()) as i32;
        if lines.is_empty() {
            result.push_str("Зараз не вдалося підтвердити стан за погодинним графіком.\n");
        }
        for line in &lines {
            if !line.label.trim().is_empty() {
                result.push_str(&line.label);
                result.push_str(": ");
            }
            let sched_line = ScheduleLine {
                label: line.label.clone(),
                hours: line.hours.as_ref(),
                windows: line.windows,
                slot_minutes: line.slot_minutes,
            };
            let Some((outages, possible)) = (if line.hours.as_ref().is_none_or(Map::is_empty) {
                None
            } else {
                try_ranges(&sched_line)
            }) else {
                result.push_str(
                    "підтвердженого повного графіка на сьогодні немає; стан за графіком невідомий.\n",
                );
                continue;
            };
            if let Some(ongoing) = outages.iter().find(|r| r.start <= minute && minute < r.end) {
                result.push_str("за графіком зараз триває планове відключення ");
                result.push_str(&format_range(*ongoing));
                result.push_str(".\n");
            } else if let Some(possible_now) = possible
                .iter()
                .find(|r| r.start <= minute && minute < r.end)
            {
                result.push_str("за графіком зараз можливе відключення ");
                result.push_str(&format_range(*possible_now));
                result.push_str(".\n");
            } else {
                result.push_str("за графіком зараз відключення не заплановане.\n");
                if let Some(next) = outages.iter().find(|r| r.start > minute) {
                    result.push_str("Наступне планове відключення: ");
                    result.push_str(&format_range(*next));
                    result.push_str(".\n");
                }
            }
        }

        if let Some(outage) = state
            .and_then(|s| s.get("outage"))
            .and_then(Value::as_object)
        {
            if is_true(outage.get("reported")) {
                result.push_str("Оператор також повідомляє про окреме відключення.\n");
                if let Some(start) = try_outage_instant(outage.get("start_at")) {
                    result.push_str("Повідомлений початок: ");
                    result.push_str(&start);
                    result.push_str(".\n");
                }
                if let Some(end) = try_outage_instant(outage.get("end_at")) {
                    result.push_str("Орієнтовне відновлення за повідомленням оператора: ");
                    result.push_str(&end);
                    result.push_str(". Це не гарантія фактичного відновлення.\n");
                }
            } else if outage.get("reported").and_then(Value::as_bool) == Some(false) {
                result.push_str(
                    "Оператор не повідомляє про окреме поточне відключення; це не підтверджує наявність світла.\n",
                );
            }
        }
        result.push_str("Фактичну наявність живлення ці дані не підтверджують.");
        Some(result.trim().to_owned())
    }
}

fn render_schedule_lines(
    root: &Map<String, Value>,
    lines: &[ScheduleLine<'_>],
    requested: AssistantRequestedDay,
    now: DateTime<Utc>,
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
            "Постачальник також повідомляє про окреме відключення; погодинний графік не визначає час його завершення.\n",
        );
    }
    result.push_str("Фактичну наявність живлення цей розклад не підтверджує.");
    Some(result.trim().to_owned())
}

fn try_ranges(line: &ScheduleLine<'_>) -> Option<(Vec<MinuteRange>, Vec<MinuteRange>)> {
    let hours = line.hours?;
    let mut outages = Vec::new();
    let mut possible = Vec::new();
    let mut slots = Vec::with_capacity(hours.len());

    for (key, val) in hours {
        let (start, end) = try_window(line, key)?;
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
    if let Some(windows) = line.windows.filter(|w| !w.is_empty()) {
        let window = windows.get(key)?.as_array()?;
        let parsed_start = window.get(1).and_then(Value::as_str).and_then(try_clock);
        if let (Some(start), Some(mut end)) = (
            parsed_start,
            window.get(2).and_then(Value::as_str).and_then(try_clock),
        ) {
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
    if !(1..=24).contains(&slot) {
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
    if h_str.is_empty() || !h_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hour: i32 = h_str.parse().ok()?;
    if !(0..=24).contains(&hour) {
        return None;
    }
    let minute: i32 = match m_str {
        None => 0,
        Some(ms) => {
            if ms.is_empty() || !ms.bytes().all(|b| b.is_ascii_digit()) {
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
    if day.contains_key("date") {
        return text(day.get("date")).and_then(parse_iso_date);
    }
    let key = key?;
    if let Some(d) = parse_iso_date(key) {
        return Some(d);
    }
    let epoch: i64 = key.parse().ok()?;
    let dt = DateTime::<Utc>::from_timestamp(epoch, 0)?;
    Some(dt.with_timezone(&Kyiv).date_naive())
}

fn try_outage_instant(node: Option<&Value>) -> Option<String> {
    let raw = text(node)?;
    if !OUTAGE_INSTANT_SUFFIX_RE.is_match(raw) {
        return None;
    }
    let instant = try_parse_explicit_instant(raw)?;
    Some(
        instant
            .with_timezone(&Kyiv)
            .format("%d.%m.%Y %H:%M")
            .to_string(),
    )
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
    fn all_static_regexes_compile() {
        assert!(WINDOW_LABEL_RE.is_compiled());
        assert!(GROUP_KEY_RE.is_compiled());
        assert!(WHITESPACE_RE.is_compiled());
        assert!(POWER_SETUP_EXCLUDE_RE.is_compiled());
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
    fn power_status_intent_matches_and_excludes_setup_and_contacts() {
        for q in [
            "Зараз Є світло?",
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
