use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Canonical 1-hour slot token in DTEK/OE schedule JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HourState {
    Yes,
    No,
    Maybe,
    First,
    Second,
    MFirst,
    MSecond,
    NMFirst,
    NMSecond,
    #[default]
    Unknown,
}

impl HourState {
    pub fn from_token(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "yes" => Self::Yes,
            "no" => Self::No,
            "maybe" => Self::Maybe,
            "first" => Self::First,
            "second" => Self::Second,
            "mfirst" => Self::MFirst,
            "msecond" => Self::MSecond,
            "nmfirst" => Self::NMFirst,
            "nmsecond" => Self::NMSecond,
            _ => Self::Unknown,
        }
    }

    pub fn as_token(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Maybe => "maybe",
            Self::First => "first",
            Self::Second => "second",
            Self::MFirst => "mfirst",
            Self::MSecond => "msecond",
            Self::NMFirst => "nmfirst",
            Self::NMSecond => "nmsecond",
            Self::Unknown => "unknown",
        }
    }

    /// Expands an hourly state into `(first_half_hour, second_half_hour)`.
    pub fn to_halves(self) -> (HalfHourState, HalfHourState) {
        match self {
            Self::Yes => (HalfHourState::Yes, HalfHourState::Yes),
            Self::No => (HalfHourState::No, HalfHourState::No),
            Self::Maybe => (HalfHourState::Maybe, HalfHourState::Maybe),
            Self::First => (HalfHourState::No, HalfHourState::Yes),
            Self::Second => (HalfHourState::Yes, HalfHourState::No),
            Self::MFirst => (HalfHourState::Maybe, HalfHourState::Yes),
            Self::MSecond => (HalfHourState::Yes, HalfHourState::Maybe),
            Self::NMFirst => (HalfHourState::No, HalfHourState::Maybe),
            Self::NMSecond => (HalfHourState::Maybe, HalfHourState::No),
            Self::Unknown => (HalfHourState::Unknown, HalfHourState::Unknown),
        }
    }

    /// Merges two half-hour states back into an hourly state token (`CustomScheduleHtmlRenderer.Merge`).
    pub fn from_halves(first: HalfHourState, second: HalfHourState) -> Self {
        match (first, second) {
            (HalfHourState::No, HalfHourState::Yes) => Self::First,
            (HalfHourState::Yes, HalfHourState::No) => Self::Second,
            (HalfHourState::Maybe, HalfHourState::Yes) => Self::MFirst,
            (HalfHourState::Yes, HalfHourState::Maybe) => Self::MSecond,
            (HalfHourState::No, HalfHourState::Maybe) => Self::NMFirst,
            (HalfHourState::Maybe, HalfHourState::No) => Self::NMSecond,
            (a, b) if a == b => match a {
                HalfHourState::Yes => Self::Yes,
                HalfHourState::No => Self::No,
                HalfHourState::Maybe => Self::Maybe,
                HalfHourState::Unknown => Self::Unknown,
            },
            _ => Self::Unknown,
        }
    }
}

/// Canonical 30-minute slot state (`yes`, `no`, `maybe`, `unknown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HalfHourState {
    Yes,
    No,
    Maybe,
    #[default]
    Unknown,
}

impl HalfHourState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Maybe => "maybe",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_str_token(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "yes" => Self::Yes,
            "no" | "first" | "second" | "nmfirst" | "nmsecond" => Self::No,
            "maybe" | "mfirst" | "msecond" => Self::Maybe,
            _ => Self::Unknown,
        }
    }

    pub fn to_cell_char(self) -> char {
        match self {
            Self::Yes => '0',
            Self::No => '1',
            Self::Maybe => '2',
            Self::Unknown => '3',
        }
    }

    pub fn from_cell_char(ch: char) -> Option<Self> {
        match ch {
            '0' => Some(Self::Yes),
            '1' => Some(Self::No),
            '2' => Some(Self::Maybe),
            '3' => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// Normalized 48-half-hour schedule for one group on one Kyiv calendar day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaySchedule {
    pub day_epoch: i64,
    pub group_key: String,
    pub halves: [HalfHourState; 48],
}

impl DaySchedule {
    pub fn unknown(day_epoch: i64, group_key: impl Into<String>) -> Self {
        Self {
            day_epoch,
            group_key: group_key.into(),
            halves: [HalfHourState::Unknown; 48],
        }
    }

    pub fn has_outages(&self) -> bool {
        self.halves
            .iter()
            .any(|s| matches!(s, HalfHourState::No | HalfHourState::Maybe))
    }

    pub fn encode_cells(&self) -> String {
        self.halves.iter().map(|s| s.to_cell_char()).collect()
    }
}

/// Fresh supplier house-outage observation (`Models/HouseOutageObservation.cs`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HouseOutageObservation {
    pub reported: bool,
    pub kind: String,
    pub reason: String,
    pub sub_type: String,
    pub start_text: String,
    pub end_text: String,
}

impl HouseOutageObservation {
    /// Deterministic lowercase SHA-256 event key matching `HouseOutageObservation.EventKey` byte-for-byte.
    /// Encodes `[kind, reason, sub_type, start_text, end_text]` using `.NET` `System.Text.Json`
    /// default `JavaScriptEncoder.Default` escaping (`\uXXXX` uppercase for Cyrillic/HTML-sensitive chars).
    pub fn event_key(&self) -> String {
        if !self.reported {
            return "none".to_string();
        }
        let arr = [
            self.kind.as_str(),
            self.reason.as_str(),
            self.sub_type.as_str(),
            self.start_text.as_str(),
            self.end_text.as_str(),
        ];
        let json = encode_dotnet_json_string_array(&arr);
        let digest = Sha256::digest(json.as_bytes());
        hex::encode(digest)
    }

    pub fn is_emergency(&self) -> bool {
        self.reported && self.kind == "emergency"
    }

    pub fn is_only_restoration_time_change_from(
        &self,
        previous: Option<&HouseOutageObservation>,
    ) -> bool {
        let Some(prev) = previous else {
            return false;
        };
        prev.reported
            && self.reported
            && self.kind == prev.kind
            && self.reason == prev.reason
            && self.sub_type == prev.sub_type
            && self.start_text == prev.start_text
            && self.end_text != prev.end_text
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HouseOutageNotificationClaim {
    pub publication_id: String,
    pub target_fingerprint: String,
    pub token: String,
    pub observation: HouseOutageObservation,
    pub previously_delivered: Option<HouseOutageObservation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HouseOutageTargetReservation {
    Reserved,
    AlreadySent,
    InFlight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HouseOutageTargetReservationResult {
    pub status: HouseOutageTargetReservation,
    pub retry_at: DateTime<Utc>,
}

/// Upcoming definite outage transition reminder (`Models/ScheduleReminder.cs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleReminderOccurrence {
    pub group: String,
    pub start_utc: DateTime<Utc>,
    pub end_utc: DateTime<Utc>,
    pub minutes: i32,
}

impl ScheduleReminderOccurrence {
    pub fn event_key(&self) -> String {
        format!(
            "{}:{}:{}",
            self.group,
            self.start_utc.timestamp(),
            self.minutes
        )
    }

    pub fn due_at_utc(&self) -> DateTime<Utc> {
        self.start_utc - Duration::minutes(i64::from(self.minutes))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleReminderClaim {
    pub publication_id: String,
    pub target_fingerprint: String,
    pub token: String,
    pub occurrence: ScheduleReminderOccurrence,
}

/// Serializes a string slice matching `.NET` `System.Text.Json.JsonSerializer.Serialize(string[])`
/// with `JavaScriptEncoder.Default` (empirically verified against `.NET 10.0.15`).
pub fn encode_dotnet_json_string_array(items: &[&str]) -> String {
    let mut out = String::from("[");
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        encode_dotnet_json_string_into(item, &mut out);
    }
    out.push(']');
    out
}

/// Encodes a single JSON string literal matching `.NET` `System.Text.Json` `JavaScriptEncoder.Default`.
pub fn encode_dotnet_json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    encode_dotnet_json_string_into(value, &mut out);
    out
}

fn encode_dotnet_json_string_into(value: &str, out: &mut String) {
    use std::fmt::Write as _;
    out.push('"');
    let mut utf16 = [0u16; 2];
    for ch in value.chars() {
        match ch {
            '\u{0008}' => out.push_str(r"\b"),
            '\t' => out.push_str(r"\t"),
            '\n' => out.push_str(r"\n"),
            '\u{000C}' => out.push_str(r"\f"),
            '\r' => out.push_str(r"\r"),
            '\\' => out.push_str(r"\\"),
            '"' | '&' | '\'' | '+' | '<' | '>' | '`' | '\u{007F}' => {
                let _ = write!(out, "\\u{:04X}", ch as u32);
            }
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c if c.is_ascii() => out.push(c),
            c => {
                for unit in c.encode_utf16(&mut utf16) {
                    let _ = write!(out, "\\u{:04X}", unit);
                }
            }
        }
    }
    out.push('"');
}
