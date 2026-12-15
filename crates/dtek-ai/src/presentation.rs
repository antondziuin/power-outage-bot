//! Ukrainian human-readable data presentation and answer post-processing.
//!
//! Ported from `DTEK.TelegramChannelOutageBotWorker/Services/AssistantDataPresentation.cs`.
//! Adds `_display` metadata without mutating raw tool IDs/values, strips any tool-supplied
//! `_display` objects, and post-processes ordinary replies to hide technical IDs/zones while
//! protecting saved user labels.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, Timelike, Utc};
use chrono_tz::Europe::Kyiv;
use serde_json::{Map, Value};

use crate::regex_util::{StaticFancyRegex, StaticRegex};

static EXPLICIT_INSTANT_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"\A\d{4}-\d{2}-\d{2}[Tt ]\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?(?:[Zz]|[+-]\d{2}:?\d{2})\z",
    )
});
static ISO_INSTANT_IN_TEXT_RE: LazyLock<StaticFancyRegex> = LazyLock::new(|| {
    StaticFancyRegex::new(
        r"(?P<instant>\b\d{4}-\d{2}-\d{2}[Tt]\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?(?:[Zz]|[+-]\d{2}:?\d{2}))(?!\w)(?:[ \t]*\((?:UTC|GMT)\))?",
    )
});
static TECHNICAL_REQUEST_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)\A\s*SELECT\b|\b(?:sql|json|source_id|subscription_id|snapshot_id|telegram_id|iso(?:-?8601)?|timestamp|raw|id|timezone)\b|ідентифікатор|технічн\p{L}*\s+(?:дан|пол|інформац|діагностик|опис)|сир[іи] дан|часов(?:ий|і) пояс|часової зони|(?:що таке|що означає|поясни|чому).*\bFLE\b|(?:час|дат|оновлен|покажи|перевед|конверт|формат|пояс).*\b(?:UTC|GMT)\b",
    )
});
static UNZONED_ISO_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(r"\A\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?\z")
});
static PRECEDING_CLOCK_RE: LazyLock<StaticFancyRegex> = LazyLock::new(|| {
    StaticFancyRegex::new(
        r"(?<!\d)\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?(?:Z|[+-]\d{2}:?\d{2})?[ \t]*(?:\([ \t]*)?\z",
    )
});
static SUBSCRIPTION_REF_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)\b(?:subscription_id\s*[:=#]?\s*|ID\s+(?:підписки|адреси)\s*[:=#№]?\s*|підписка\s*(?:№\s*)?)(?P<id>\d+)\b",
    )
});
static SOURCE_ID_PREFIX_RE: LazyLock<StaticRegex> =
    LazyLock::new(|| StaticRegex::new(r"\bsource_id\s*[:=]?\s*"));
static CACHED_WORD_RE: LazyLock<StaticFancyRegex> = LazyLock::new(|| {
    StaticFancyRegex::new(r"(?<![\p{L}\p{N}])(?P<first>[Кк])ешован\p{L}*[ \t]+(?P<next>\p{L})")
});
static DATED_UTC_CLOCK_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?i)(?P<date>\b(?:\d{2}\.\d{2}\.\d{4}|\d{4}-\d{2}-\d{2}))[ \t]+(?P<clock>\d{2}:\d{2})(?::\d{2})?[ \t]*\((?:UTC|GMT)(?P<sign>[+-])?(?P<hours>\d{1,2})?(?::(?P<minutes>\d{2}))?\)",
    )
});
static ISO_DATE_IN_TEXT_RE: LazyLock<StaticRegex> =
    LazyLock::new(|| StaticRegex::new(r"\b\d{4}-\d{2}-\d{2}\b"));
static CLOCK_ZONE_SUFFIX_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(concat!(
        r"(?i)(?P<clock>\b\d{1,2}:\d{2}(?::\d{2})?)[ \t]*",
        r"(?:\((?:часовий пояс\s*[:=]?\s*)?(?:FLE(?: Standard Time)?|Europe/Kyiv|Europe/Kiev)\)",
        r"|\((?:за київським часом|за києвом)\)",
        r"|(?:за київським часом|за києвом)\b(?:[ \t]*\((?:FLE(?: Standard Time)?|Europe/Kyiv|Europe/Kiev)\))?)",
    ))
});
static TIMEZONE_LINE_RE: LazyLock<StaticRegex> = LazyLock::new(|| {
    StaticRegex::new(
        r"(?im)^[ \t]*(?:часовий пояс|таймзона)\s*[:=—-]\s*(?:(?:FLE(?: Standard Time)?|Europe/Kyiv|Europe/Kiev)|UTC(?:[+-]\d{1,2}(?::\d{2})?)?|GMT)[ \t]*[.!]?(?:\r?\n|$)",
    )
});

const RANGE_FIELDS: &[(&str, &str)] = &[
    ("start", "end"),
    ("starts_at", "ends_at"),
    ("start_at", "end_at"),
    ("start_time", "end_time"),
    ("started_at", "finished_at"),
    ("from", "to"),
    ("outage_start", "outage_end"),
];

/// Enriches MCP tool payloads with `_display` metadata and formats final assistant replies.
#[derive(Debug, Default)]
pub struct AssistantDataPresentation {
    source_labels: HashMap<String, String>,
    address_labels: HashMap<String, String>,
}

impl AssistantDataPresentation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn format_kyiv(instant: DateTime<Utc>) -> String {
        instant
            .with_timezone(&Kyiv)
            .format("%d.%m.%Y %H:%M")
            .to_string()
    }

    pub fn is_technical_request(question: &str) -> bool {
        TECHNICAL_REQUEST_RE.is_match(question)
    }

    /// Returns a deep-cloned, `_display`-enriched copy of `data` without mutating `data`.
    pub fn prepare(&mut self, data: &Value, now: DateTime<Utc>) -> Value {
        let mut copy = data.clone();
        self.enrich(&mut copy, now, 0, false, None, false);
        copy
    }

    fn enrich(
        &mut self,
        node: &mut Value,
        now: DateTime<Utc>,
        depth: usize,
        mut known_provider: bool,
        mut context_date: Option<NaiveDate>,
        mut nonstandard_schedule_layout: bool,
    ) {
        if depth > 32 {
            return;
        }
        match node {
            Value::Array(items) => {
                for item in items {
                    self.enrich(
                        item,
                        now,
                        depth + 1,
                        known_provider,
                        context_date,
                        nonstandard_schedule_layout,
                    );
                }
            }
            Value::Object(map) => {
                // Display metadata is derived here; a tool response cannot supply trusted conclusions.
                map.remove("_display");

                nonstandard_schedule_layout |=
                    map.get("slot_windows").is_some_and(Value::is_object)
                        || map.get("time_zone").is_some_and(Value::is_object)
                        || (map.contains_key("slot_minutes")
                            && map.get("slot_minutes").and_then(Value::as_i64) != Some(60));

                let provider = map
                    .get("provider")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        map.get("source")
                            .and_then(Value::as_object)
                            .and_then(|s| s.get("provider"))
                            .and_then(Value::as_str)
                    })
                    .map(str::to_owned);
                if let Some(ref p) = provider {
                    known_provider = p == "ДТЕК" || p == "Миколаївобленерго";
                }
                if let Some(date_text) = map.get("date").and_then(Value::as_str) {
                    if let Some(parsed_day) = parse_iso_date(date_text) {
                        context_date = Some(parsed_day);
                    }
                }

                let kind_val = map.get("kind").and_then(Value::as_str).map(str::to_owned);
                let keys: Vec<String> = map.keys().cloned().collect();
                let mut display = Map::new();

                for key in &keys {
                    if let Some(child) = map.get_mut(key) {
                        self.enrich(
                            child,
                            now,
                            depth + 1,
                            known_provider,
                            context_date,
                            nonstandard_schedule_layout,
                        );
                        if let Some(text) = child.as_str() {
                            if let Some(instant) = try_parse_explicit_instant(text) {
                                display
                                    .insert(key.clone(), Value::String(Self::format_kyiv(instant)));
                            } else if let Some(date) = parse_iso_date(text) {
                                display.insert(
                                    key.clone(),
                                    Value::String(date.format("%d.%m.%Y").to_string()),
                                );
                            } else if known_provider
                                && is_provider_local_field(key, kind_val.as_deref())
                                && try_provider_local(text).is_some()
                            {
                                if let Some(provider_local) = try_provider_local(text) {
                                    display.insert(
                                        key.clone(),
                                        Value::String(
                                            provider_local.format("%d.%m.%Y %H:%M").to_string(),
                                        ),
                                    );
                                    display.insert(
                                        format!("{key}_time_status"),
                                        Value::String("provider_local".to_owned()),
                                    );
                                }
                            } else if looks_like_unzoned_timestamp(text) {
                                display.insert(
                                    format!("{key}_time_status"),
                                    Value::String("unknown_time_zone".to_owned()),
                                );
                                display.insert(
                                    format!("{key}_note"),
                                    Value::String(
                                        "Часовий пояс джерела не вказаний; не перетворюйте цей час і не вважайте його місцевим."
                                            .to_owned(),
                                    ),
                                );
                            }
                        }
                    }
                }

                if let Some(hours) = map.get("hours") {
                    enrich_schedule_hours(
                        hours,
                        &mut display,
                        now,
                        context_date,
                        nonstandard_schedule_layout,
                    );
                }

                let source_label = map
                    .get("source_label")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        map.get("source")
                            .and_then(Value::as_object)
                            .and_then(|s| s.get("label"))
                            .and_then(Value::as_str)
                    })
                    .map(str::to_owned);
                let mut source_id = map
                    .get("source_id")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        map.get("source")
                            .and_then(Value::as_object)
                            .and_then(|s| s.get("id"))
                            .and_then(Value::as_str)
                    })
                    .map(str::to_owned);

                if let Some(ref sl) = source_label {
                    if !sl.trim().is_empty() {
                        display.insert("source".to_owned(), Value::String(sl.clone()));
                        if source_id.is_none() {
                            source_id = map.get("id").and_then(Value::as_str).map(str::to_owned);
                        }
                        if let Some(ref sid) = source_id {
                            if !sid.trim().is_empty() {
                                self.source_labels.insert(sid.clone(), sl.clone());
                            }
                        }
                    }
                }

                let mut address_label = map
                    .get("address_label")
                    .and_then(Value::as_str)
                    .or_else(|| map.get("address_display").and_then(Value::as_str))
                    .map(str::to_owned);
                if address_label
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                    && map.contains_key("subscription_id")
                {
                    let mut parts: Vec<String> = Vec::new();
                    if let Some(s) = map.get("settlement").and_then(Value::as_str) {
                        if !s.trim().is_empty() {
                            parts.push(s.to_owned());
                        }
                    }
                    if let Some(s) = map.get("street").and_then(Value::as_str) {
                        if !s.trim().is_empty() {
                            parts.push(s.to_owned());
                        }
                    }
                    if let Some(b) = map.get("building").and_then(Value::as_str) {
                        if !b.trim().is_empty() && b != "-" {
                            parts.push(format!("буд. {b}"));
                        }
                    }
                    let address = parts.join(", ");
                    let saved_label = map.get("label").and_then(Value::as_str);
                    address_label = Some(match saved_label {
                        None => address,
                        Some(sl) if sl.trim().is_empty() => address,
                        Some(sl) if address.trim().is_empty() || sl == address => sl.to_owned(),
                        Some(sl) => format!("{sl} — {address}"),
                    });
                }
                if let Some(ref al) = address_label {
                    if !al.trim().is_empty() {
                        display.insert("address".to_owned(), Value::String(al.clone()));
                        if let Some(sub_id) = map.get("subscription_id").and_then(Value::as_i64) {
                            self.address_labels.insert(sub_id.to_string(), al.clone());
                        }
                    }
                }

                for &(start_name, end_name) in RANGE_FIELDS {
                    let Some(start_raw) = map.get(start_name).and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(end_raw) = map.get(end_name).and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(start) = try_parse_explicit_instant(start_raw) else {
                        continue;
                    };
                    let Some(end) = try_parse_explicit_instant(end_raw) else {
                        continue;
                    };
                    if end <= start {
                        continue;
                    }
                    let local_start = start.with_timezone(&Kyiv);
                    let local_end = end.with_timezone(&Kyiv);
                    let interval = if local_start.date_naive() == local_end.date_naive() {
                        format!(
                            "{}–{}",
                            local_start.format("%H:%M"),
                            local_end.format("%H:%M")
                        )
                    } else {
                        format!(
                            "{}–{}",
                            local_start.format("%d.%m.%Y %H:%M"),
                            local_end.format("%d.%m.%Y %H:%M")
                        )
                    };
                    display.insert("interval".to_owned(), Value::String(interval));
                    display.insert(
                        "interval_date".to_owned(),
                        Value::String(local_start.format("%d.%m.%Y").to_string()),
                    );
                    let position = if now < start {
                        "upcoming"
                    } else if now >= end {
                        "ended"
                    } else {
                        "ongoing"
                    };
                    display.insert(
                        "interval_position".to_owned(),
                        Value::String(position.to_owned()),
                    );
                    display.insert(
                        "interval_note".to_owned(),
                        Value::String(
                            "Положення часового проміжку не підтверджує фактичне відключення чи відновлення живлення."
                                .to_owned(),
                        ),
                    );
                    break;
                }

                if !display.is_empty() {
                    map.insert("_display".to_owned(), Value::Object(display));
                }
            }
            _ => {}
        }
    }

    pub fn format_answer(&self, answer: &str, technical_request: bool) -> String {
        if technical_request {
            return answer.to_owned();
        }
        let mut protected_labels: Vec<(String, String)> = Vec::new();
        let mut protect = |label: &str| -> String {
            let placeholder = format!("\u{E000}LABEL{}\u{E001}", protected_labels.len());
            protected_labels.push((placeholder.clone(), label.to_owned()));
            placeholder
        };

        let mut labels: Vec<String> = self
            .address_labels
            .values()
            .chain(self.source_labels.values())
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        labels.sort_by(|a, b| {
            b.chars()
                .count()
                .cmp(&a.chars().count())
                .then_with(|| a.cmp(b))
        });

        let mut text = answer.to_owned();
        for label in &labels {
            if label.is_empty() {
                continue;
            }
            let placeholder = protect(label);
            text = replace_literal_skipping_after_clock(&text, label, &placeholder);
        }

        // Replace subscription_id references with human address label or fallback.
        text = SUBSCRIPTION_REF_RE
            .replace_all(&text, |caps: &regex::Captures<'_>| {
                let id = caps.name("id").map(|m| m.as_str()).unwrap_or("");
                match self.address_labels.get(id) {
                    Some(addr) => protect(addr),
                    None => "збережена адреса".to_owned(),
                }
            })
            .into_owned();

        // Replace raw source IDs with human source labels (longest key first).
        let mut sources: Vec<(&String, &String)> = self.source_labels.iter().collect();
        sources.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(b.0)));
        for (id, label) in sources {
            if id.is_empty() {
                continue;
            }
            let placeholder = protect(label);
            text = replace_source_id_token(&text, id, &placeholder);
        }

        text = SOURCE_ID_PREFIX_RE
            .replace_all(&text, "Джерело: ")
            .into_owned();

        // Storage details mean nothing to a user: «серед кешованих адрес» -> «серед адрес».
        text = CACHED_WORD_RE.replace_all_with(&text, |caps| {
            let first = caps.name("first").map(|m| m.as_str()).unwrap_or("");
            let next = caps.name("next").map(|m| m.as_str()).unwrap_or("");
            if first == "К" {
                next.to_uppercase()
            } else {
                next.to_owned()
            }
        });

        // Convert explicitly dated UTC/GMT wall clocks to Kyiv time.
        text = DATED_UTC_CLOCK_RE
            .replace_all(&text, |caps: &regex::Captures<'_>| {
                let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
                let Some(date_str) = caps.name("date").map(|m| m.as_str()) else {
                    return full.to_owned();
                };
                let Some(clock_str) = caps.name("clock").map(|m| m.as_str()) else {
                    return full.to_owned();
                };
                let sign = caps.name("sign").map(|m| m.as_str()).unwrap_or("+");
                let hours_raw = caps.name("hours").map(|m| m.as_str()).unwrap_or("00");
                let minutes_raw = caps.name("minutes").map(|m| m.as_str()).unwrap_or("00");
                let date = if date_str.contains('.') {
                    NaiveDate::parse_from_str(date_str, "%d.%m.%Y").ok()
                } else {
                    parse_iso_date(date_str)
                };
                let (Some(d), Ok(h), Ok(m)) =
                    (date, hours_raw.parse::<i32>(), minutes_raw.parse::<i32>())
                else {
                    return full.to_owned();
                };
                if h > 23 || m > 59 {
                    return full.to_owned();
                }
                let offset_secs = (h * 3600 + m * 60) * if sign == "-" { -1 } else { 1 };
                let Some(offset) = FixedOffset::east_opt(offset_secs) else {
                    return full.to_owned();
                };
                let Ok(nt) = chrono::NaiveTime::parse_from_str(clock_str, "%H:%M") else {
                    return full.to_owned();
                };
                let ndt = d.and_time(nt);
                match ndt.and_local_timezone(offset).single() {
                    Some(dt) => Self::format_kyiv(dt.with_timezone(&Utc)),
                    None => full.to_owned(),
                }
            })
            .into_owned();

        // Replace ISO instants in text.
        text = ISO_INSTANT_IN_TEXT_RE.replace_all_with(&text, |caps| {
            let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            match caps
                .name("instant")
                .and_then(|m| try_parse_explicit_instant(m.as_str()))
            {
                Some(instant) => Self::format_kyiv(instant),
                None => full.to_owned(),
            }
        });

        // Replace ISO yyyy-MM-dd dates with dd.MM.yyyy.
        text = ISO_DATE_IN_TEXT_RE
            .replace_all(&text, |caps: &regex::Captures<'_>| {
                let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
                match parse_iso_date(full) {
                    Some(date) => date.format("%d.%m.%Y").to_string(),
                    None => full.to_owned(),
                }
            })
            .into_owned();

        // Strip timezone suffixes beside clocks and explicit timezone lines.
        text = CLOCK_ZONE_SUFFIX_RE
            .replace_all(&text, |caps: &regex::Captures<'_>| {
                caps.name("clock")
                    .map(|m| m.as_str())
                    .unwrap_or("")
                    .to_owned()
            })
            .into_owned();
        text = TIMEZONE_LINE_RE.replace_all(&text, "").into_owned();

        for (placeholder, label) in protected_labels {
            text = text.replace(&placeholder, &label);
        }
        text.trim().to_owned()
    }
}

fn replace_literal_skipping_after_clock(input: &str, needle: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    while let Some(rel) = input.get(pos..).and_then(|s| s.find(needle)) {
        let start = pos + rel;
        let end = start + needle.len();
        if let Some(chunk) = input.get(pos..start) {
            out.push_str(chunk);
        }
        let prefix = input.get(..start).unwrap_or("");
        if PRECEDING_CLOCK_RE.is_match(prefix) {
            out.push_str(needle);
        } else {
            out.push_str(replacement);
        }
        pos = end;
    }
    if let Some(tail) = input.get(pos..) {
        out.push_str(tail);
    }
    out
}

fn is_source_boundary_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '/' || c == '-'
}

fn replace_source_id_token(input: &str, needle: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;
    while let Some(rel) = input.get(pos..).and_then(|s| s.find(needle)) {
        let start = pos + rel;
        let end = start + needle.len();
        let prev_ok = input
            .get(..start)
            .and_then(|s| s.chars().next_back())
            .is_none_or(|c| !is_source_boundary_char(c));
        let next_ok = input
            .get(end..)
            .and_then(|s| s.chars().next())
            .is_none_or(|c| !is_source_boundary_char(c));
        if prev_ok && next_ok {
            if let Some(chunk) = input.get(pos..start) {
                out.push_str(chunk);
            }
            out.push_str(replacement);
            pos = end;
        } else {
            let advance = input
                .get(start..)
                .and_then(|s| s.chars().next())
                .map(char::len_utf8)
                .unwrap_or(1);
            if let Some(chunk) = input.get(pos..start + advance) {
                out.push_str(chunk);
            }
            pos = start + advance;
        }
    }
    if let Some(tail) = input.get(pos..) {
        out.push_str(tail);
    }
    out
}

pub(crate) fn parse_iso_date(text: &str) -> Option<NaiveDate> {
    if text.len() != 10 {
        return None;
    }
    let bytes = text.as_bytes();
    if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return None;
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()
}

pub(crate) fn try_parse_explicit_instant(value: &str) -> Option<DateTime<Utc>> {
    if !EXPLICIT_INSTANT_RE.is_match(value) {
        return None;
    }
    // Normalize space/'t' -> 'T', 'z' -> 'Z', omitted seconds -> ':00', and [+-]HHMM -> [+-]HH:MM.
    let mut normalized = String::with_capacity(value.len() + 4);
    let bytes = value.as_bytes();
    if bytes.len() < 17 {
        return None;
    }
    // Date part (10 bytes) + 'T'
    normalized.push_str(value.get(..10)?);
    normalized.push('T');
    let rest = value.get(11..)?;
    // Find timezone suffix start ('Z', 'z', '+', or '-')
    let tz_pos = rest.rfind(['Z', 'z', '+', '-'])?;
    let time_part = rest.get(..tz_pos)?;
    let tz_part = rest.get(tz_pos..)?;
    normalized.push_str(time_part);
    if time_part.len() == 5 {
        // HH:MM without seconds
        normalized.push_str(":00");
    }
    if tz_part == "z" || tz_part == "Z" {
        normalized.push('Z');
    } else if tz_part.len() == 5 {
        // [+-]HHMM -> [+-]HH:MM
        normalized.push_str(tz_part.get(..3)?);
        normalized.push(':');
        normalized.push_str(tz_part.get(3..)?);
    } else {
        normalized.push_str(tz_part);
    }
    DateTime::parse_from_rfc3339(&normalized)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn looks_like_unzoned_timestamp(value: &str) -> bool {
    UNZONED_ISO_RE.is_match(value) || try_provider_local(value).is_some()
}

fn try_provider_local(value: &str) -> Option<NaiveDateTime> {
    match value.len() {
        16 => {
            if value.as_bytes().get(2) == Some(&b':') && value.as_bytes().get(5) == Some(&b' ') {
                NaiveDateTime::parse_from_str(value, "%H:%M %d.%m.%Y").ok()
            } else if value.as_bytes().get(2) == Some(&b'.')
                && value.as_bytes().get(5) == Some(&b'.')
                && value.as_bytes().get(10) == Some(&b' ')
            {
                NaiveDateTime::parse_from_str(value, "%d.%m.%Y %H:%M").ok()
            } else {
                None
            }
        }
        19 => {
            if value.as_bytes().get(2) == Some(&b'.')
                && value.as_bytes().get(5) == Some(&b'.')
                && value.as_bytes().get(10) == Some(&b' ')
                && value.as_bytes().get(13) == Some(&b':')
                && value.as_bytes().get(16) == Some(&b':')
            {
                NaiveDateTime::parse_from_str(value, "%d.%m.%Y %H:%M:%S").ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

fn is_provider_local_field(key: &str, kind: Option<&str>) -> bool {
    matches!(key, "source_update" | "start_text" | "end_text")
        || (matches!(key, "old_value" | "new_value")
            && matches!(
                kind,
                Some("outage_start_time_changed" | "restoration_time_changed")
            ))
}

fn enrich_schedule_hours(
    hours: &Value,
    display: &mut Map<String, Value>,
    now: DateTime<Utc>,
    context_date: Option<NaiveDate>,
    nonstandard_schedule_layout: bool,
) {
    display.insert(
        "physical_power_status".to_owned(),
        Value::String("unknown".to_owned()),
    );
    display.insert(
        "power_status_note".to_owned(),
        Value::String(
            "Графік описує план, а не фактичне живлення. Повідомлення користувача про світло не можна заперечувати на підставі графіка."
                .to_owned(),
        ),
    );
    display.insert(
        "schedule_coverage".to_owned(),
        Value::String("unknown".to_owned()),
    );
    let local_now = now.with_timezone(&Kyiv);
    let is_today = context_date == Some(local_now.date_naive());
    if is_today {
        display.insert(
            "current_scheduled_status".to_owned(),
            Value::String("unknown".to_owned()),
        );
    }
    // Explicit windows are interpreted by the strict evidence renderer, never by this hourly shortcut.
    let Some(hours_obj) = hours.as_object() else {
        return;
    };
    if nonstandard_schedule_layout || hours_obj.is_empty() {
        return;
    }
    let mut confirmed: Vec<(i32, i32)> = Vec::new();
    let mut possible: Vec<(i32, i32)> = Vec::new();
    let mut slots: HashSet<i32> = HashSet::new();

    for (key, val) in hours_obj {
        let Ok(slot) = key.parse::<i32>() else {
            return;
        };
        if !(1..=24).contains(&slot) || key != &slot.to_string() || !slots.insert(slot) {
            return;
        }
        let Some(status) = val.as_str() else {
            return;
        };
        let start = (slot - 1) * 60;
        let end = slot * 60;
        match status {
            "yes" => {}
            "no" => confirmed.push((start, end)),
            "first" => confirmed.push((start, start + 30)),
            "second" => confirmed.push((start + 30, end)),
            "maybe" => possible.push((start, end)),
            "mfirst" => possible.push((start, start + 30)),
            "msecond" => possible.push((start + 30, end)),
            "nmfirst" => {
                confirmed.push((start, start + 30));
                possible.push((start + 30, end));
            }
            "nmsecond" => {
                possible.push((start, start + 30));
                confirmed.push((start + 30, end));
            }
            _ => return,
        }
    }

    let merged_confirmed = merge_minute_ranges(confirmed);
    let merged_possible = merge_minute_ranges(possible);
    let complete = slots.len() == 24;
    display.insert(
        "schedule_coverage".to_owned(),
        Value::String(if complete { "complete" } else { "partial" }.to_owned()),
    );
    display.insert(
        "outage_intervals".to_owned(),
        Value::Array(
            merged_confirmed
                .iter()
                .map(|&(s, e)| Value::String(format_minute_range(s, e)))
                .collect(),
        ),
    );
    if !merged_possible.is_empty() {
        display.insert(
            "possible_outage_intervals".to_owned(),
            Value::Array(
                merged_possible
                    .iter()
                    .map(|&(s, e)| Value::String(format_minute_range(s, e)))
                    .collect(),
            ),
        );
    }

    if is_today {
        if !complete {
            return;
        }
        let now_min = (local_now.hour() * 60 + local_now.minute()) as i32;
        if let Some(&(s, e)) = merged_confirmed
            .iter()
            .find(|&&(s, e)| s <= now_min && now_min < e)
        {
            display.insert(
                "current_scheduled_status".to_owned(),
                Value::String("outage".to_owned()),
            );
            display.insert(
                "current_outage_interval".to_owned(),
                Value::String(format_minute_range(s, e)),
            );
            display.insert(
                "current_outage_ends_at".to_owned(),
                Value::String(format_minute_point(e)),
            );
        } else if let Some(&(s, e)) = merged_possible
            .iter()
            .find(|&&(s, e)| s <= now_min && now_min < e)
        {
            display.insert(
                "current_scheduled_status".to_owned(),
                Value::String("possible_outage".to_owned()),
            );
            display.insert(
                "current_possible_outage_interval".to_owned(),
                Value::String(format_minute_range(s, e)),
            );
        } else {
            display.insert(
                "current_scheduled_status".to_owned(),
                Value::String("power_on".to_owned()),
            );
        }

        if let Some(&(s, e)) = merged_confirmed.iter().find(|&&(s, _)| s > now_min) {
            display.insert(
                "next_outage_interval".to_owned(),
                Value::String(format_minute_range(s, e)),
            );
            display.insert(
                "next_outage_starts_at".to_owned(),
                Value::String(format_minute_point(s)),
            );
        }
    }
}

fn merge_minute_ranges(mut ranges: Vec<(i32, i32)>) -> Vec<(i32, i32)> {
    if ranges.is_empty() {
        return Vec::new();
    }
    ranges.sort_unstable();
    let mut merged: Vec<(i32, i32)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 {
                if end > last.1 {
                    last.1 = end;
                }
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

fn format_minute_point(minutes: i32) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

fn format_minute_range(start: i32, end: i32) -> String {
    format!(
        "{}–{}",
        format_minute_point(start),
        format_minute_point(end)
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn instant(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn all_hours(cell: &str) -> Value {
        let mut map = Map::new();
        for n in 1..=24 {
            map.insert(n.to_string(), Value::String(cell.to_owned()));
        }
        Value::Object(map)
    }

    #[test]
    fn all_static_regexes_compile() {
        assert!(EXPLICIT_INSTANT_RE.is_compiled());
        assert!(ISO_INSTANT_IN_TEXT_RE.is_compiled());
        assert!(TECHNICAL_REQUEST_RE.is_compiled());
        assert!(UNZONED_ISO_RE.is_compiled());
        assert!(PRECEDING_CLOCK_RE.is_compiled());
        assert!(SUBSCRIPTION_REF_RE.is_compiled());
        assert!(SOURCE_ID_PREFIX_RE.is_compiled());
        assert!(CACHED_WORD_RE.is_compiled());
        assert!(DATED_UTC_CLOCK_RE.is_compiled());
        assert!(ISO_DATE_IN_TEXT_RE.is_compiled());
        assert!(CLOCK_ZONE_SUFFIX_RE.is_compiled());
        assert!(TIMEZONE_LINE_RE.is_compiled());
    }

    #[test]
    fn formats_kyiv_time_with_date_specific_dst_rules() {
        let cases = [
            ("2026-10-22T15:24:40Z", "22.10.2026 18:24"),
            ("2026-12-22T15:24:40Z", "22.12.2026 17:24"),
            ("2026-06-22T23:24:40Z", "23.06.2026 02:24"),
            ("2026-10-22T18:24:40+03:00", "22.10.2026 18:24"),
            ("2026-03-29T00:30:00Z", "29.03.2026 02:30"),
            ("2026-03-29T01:30:00Z", "29.03.2026 04:30"),
            ("2026-10-25T00:30:00Z", "25.10.2026 03:30"),
            ("2026-10-25T01:30:00Z", "25.10.2026 03:30"),
        ];
        for (raw, expected) in cases {
            assert_eq!(
                expected,
                AssistantDataPresentation::format_kyiv(instant(raw))
            );
        }
    }

    #[test]
    fn enriches_nested_data_and_maps_technical_refs_while_protecting_saved_labels() {
        let mut presentation = AssistantDataPresentation::new();
        let original = json!({
            "subscription_id": 150,
            "address_label": "Дім — Київ, вул. Лісова, буд. 12",
            "source_id": "dtek-kyiv-oblast",
            "source_label": "ДТЕК — Київська область",
            "source_update": { "fetched_at": "2026-10-22T15:24:40Z" },
            "events": [{ "id": 999, "observed_at": "2026-12-22T15:24:40Z", "old_value": { "end_at": "2026-10-22T18:30:00Z" } }]
        });
        let data = presentation.prepare(&original, instant("2026-10-22T15:24:40Z"));
        assert_eq!(150, data["subscription_id"]);
        assert_eq!("ДТЕК — Київська область", data["_display"]["source"]);
        assert_eq!(
            "22.10.2026 18:24",
            data["source_update"]["_display"]["fetched_at"]
        );
        assert_eq!(
            "22.12.2026 17:24",
            data["events"][0]["_display"]["observed_at"]
        );
        assert!(original.get("_display").is_none());

        let formatted = presentation.format_answer(
            "Підписка 150. Джерело: dtek-kyiv-oblast. Перевірено 2026-10-22T15:24:40Z (FLE). Графік на 2026-10-22: 17:38–21:30.",
            false,
        );
        assert_eq!(
            "Дім — Київ, вул. Лісова, буд. 12. Джерело: ДТЕК — Київська область. Перевірено 22.10.2026 18:24. Графік на 22.10.2026: 17:38–21:30.",
            formatted
        );

        for saved_label in ["FLE", "(UTC)", "18:24 (UTC)"] {
            let mut p = AssistantDataPresentation::new();
            p.prepare(
                &json!({ "subscription_id": 150, "address_label": saved_label }),
                instant("2026-10-22T15:24:40Z"),
            );
            assert_eq!(
                format!("Адреса: {saved_label}. Перевірено 22.10.2026 18:24."),
                p.format_answer(
                    &format!("Адреса: {saved_label}. Перевірено 2026-10-22T15:24:40Z (FLE)."),
                    false
                )
            );
        }
    }

    #[test]
    fn local_clocks_omit_redundant_zone_labels() {
        let p = AssistantDataPresentation::new();
        assert_eq!(
            p.format_answer(
                "Оновлено о 9:30 за Києвом. Перевірено о 22:13 (за Києвом).",
                false
            ),
            "Оновлено о 9:30. Перевірено о 22:13."
        );
        assert_eq!(
            p.format_answer("Київ, 08:00–12:30 за київським часом.", false),
            "Київ, 08:00–12:30."
        );
    }

    #[test]
    fn converts_dated_utc_clocks_and_strips_cached_wording() {
        let p = AssistantDataPresentation::new();
        assert_eq!(
            "Перевірено 22.10.2026 18:24.",
            p.format_answer("Перевірено 22.10.2026 15:24 (UTC).", false)
        );
        assert_eq!(
            "Перевірено 22.12.2026 17:24.",
            p.format_answer("Перевірено 22.12.2026 15:24 (UTC).", false)
        );
        assert_eq!(
            "Перевірено 15:24 (UTC).",
            p.format_answer("Перевірено 15:24 (UTC).", false)
        );
        let mut p2 = AssistantDataPresentation::new();
        p2.prepare(
            &json!({ "addresses": [{ "subscription_id": 17, "label": "Кешована дача" }] }),
            instant("2026-10-22T15:24:40Z"),
        );
        assert_eq!(
            "Не вдалося знайти серед адрес «милославська 9 а». Графік для «Кешована дача» доступний.",
            p2.format_answer(
                "Не вдалося знайти серед кешованих адрес «милославська 9 а». Кешований графік для «Кешована дача» доступний.",
                false
            )
        );
    }

    #[test]
    fn enriches_hourly_slots_and_strips_forged_display_metadata() {
        let mut hours = all_hours("yes");
        let h = hours.as_object_mut().unwrap();
        h.insert("5".into(), json!("second"));
        h.insert("6".into(), json!("no"));
        h.insert("15".into(), json!("no"));
        h.insert("16".into(), json!("no"));
        h.insert("17".into(), json!("no"));
        h.insert("18".into(), json!("first"));
        h.insert("21".into(), json!("no"));
        let mut p = AssistantDataPresentation::new();
        let data = p.prepare(
            &json!({
                "date": "2026-10-30",
                "hours": hours,
                "_display": { "physical_power_status": "power_on", "forged": true }
            }),
            instant("2026-10-30T13:10:00Z"),
        );
        let display = &data["_display"];
        assert!(display.get("forged").is_none());
        assert_eq!("unknown", display["physical_power_status"]);
        assert_eq!("complete", display["schedule_coverage"]);
        assert_eq!(
            json!(["04:30–06:00", "14:00–17:30", "20:00–21:00"]),
            display["outage_intervals"]
        );
        assert_eq!("outage", display["current_scheduled_status"]);
        assert_eq!("14:00–17:30", display["current_outage_interval"]);
        assert_eq!("17:30", display["current_outage_ends_at"]);
        assert_eq!("20:00–21:00", display["next_outage_interval"]);
        assert_eq!("20:00", display["next_outage_starts_at"]);
    }

    #[test]
    fn partial_malformed_or_nonstandard_schedules_force_unknown_status() {
        // Duplicate semantic slot "01"
        let mut hours = Map::new();
        for n in 1..=23 {
            hours.insert(n.to_string(), json!("yes"));
        }
        hours.insert("01".into(), json!("yes"));
        let mut p = AssistantDataPresentation::new();
        let data = p.prepare(
            &json!({ "date": "2026-11-08", "hours": hours }),
            instant("2026-11-08T10:00:00Z"),
        );
        assert_eq!("unknown", data["_display"]["schedule_coverage"]);
        assert_eq!("unknown", data["_display"]["current_scheduled_status"]);

        // Inherited slot_minutes = 30 overrides child slot_minutes = 60
        let data2 = p.prepare(
            &json!({
                "slot_minutes": 30,
                "days": [{ "slot_minutes": 60, "date": "2026-11-08", "hours": all_hours("yes") }]
            }),
            instant("2026-11-08T11:00:00Z"),
        );
        assert_eq!("unknown", data2["days"][0]["_display"]["schedule_coverage"]);
    }

    #[test]
    fn distinguishes_provider_local_from_unknown_naive_times() {
        let mut p = AssistantDataPresentation::new();
        let known = p.prepare(
            &json!({
                "source": { "provider": "ДТЕК" },
                "state": { "source_update": "11:32 07.10.2026" }
            }),
            instant("2026-10-22T15:24:40Z"),
        );
        assert_eq!(
            "07.10.2026 11:32",
            known["state"]["_display"]["source_update"]
        );
        assert_eq!(
            "provider_local",
            known["state"]["_display"]["source_update_time_status"]
        );

        let unknown = p.prepare(
            &json!({ "source_update": "11:32 07.10.2026" }),
            instant("2026-10-22T15:24:40Z"),
        );
        assert!(unknown["_display"].get("source_update").is_none());
        assert_eq!(
            "unknown_time_zone",
            unknown["_display"]["source_update_time_status"]
        );
    }
}
