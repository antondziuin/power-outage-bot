use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

/// Compiled regex matching valid GPV keys like `GPV1.1` or `GPV10.2`.
static GPV_KEY_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    // INFALLIBLE: static ASCII regex pattern is verified at compile/test time.
    match Regex::new(r"(?i)^GPV(?:\d+\.\d+|[1-9]|1[0-2])$") {
        Ok(re) => re,
        Err(_) => unreachable!("static GPV_KEY_REGEX failed to compile"),
    }
});

#[derive(Debug, Clone)]
pub struct SnapshotRenderRequest {
    pub region_id: String,
    pub schedule_json: String,
    pub group_key: String,
    pub day_epoch: i64,
    pub is_tomorrow: bool,
    pub is_all_groups: bool,
}

#[derive(Debug, Clone)]
pub struct SnapshotRenderResult {
    pub png_bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct RegionScheduleSnapshot {
    pub region_id: String,
    pub schedule_json: Option<String>,
    pub fetch_error: Option<String>,
    pub render_requests: Vec<SnapshotRenderRequest>,
}

impl RegionScheduleSnapshot {
    pub fn is_success(&self) -> bool {
        self.schedule_json.is_some()
    }
}

/// Builds render requests (all-groups + per-group for today and optional tomorrow)
/// matching `ScheduleFetcher.BuildRenderRequests`.
pub fn build_render_requests(region_id: &str, schedule_json: &str) -> Vec<SnapshotRenderRequest> {
    let group_keys = extract_group_keys(schedule_json);
    let (today_epoch, tomorrow_epoch) = resolve_epochs(schedule_json);

    let mut requests = Vec::new();
    if today_epoch <= 0 {
        return requests;
    }

    requests.push(SnapshotRenderRequest {
        region_id: region_id.to_string(),
        schedule_json: schedule_json.to_string(),
        group_key: String::new(),
        day_epoch: today_epoch,
        is_tomorrow: false,
        is_all_groups: true,
    });

    if let Some(tomorrow) = tomorrow_epoch {
        requests.push(SnapshotRenderRequest {
            region_id: region_id.to_string(),
            schedule_json: schedule_json.to_string(),
            group_key: String::new(),
            day_epoch: tomorrow,
            is_tomorrow: true,
            is_all_groups: true,
        });
    }

    for group_key in group_keys {
        requests.push(SnapshotRenderRequest {
            region_id: region_id.to_string(),
            schedule_json: schedule_json.to_string(),
            group_key: group_key.clone(),
            day_epoch: today_epoch,
            is_tomorrow: false,
            is_all_groups: false,
        });

        if let Some(tomorrow) = tomorrow_epoch {
            requests.push(SnapshotRenderRequest {
                region_id: region_id.to_string(),
                schedule_json: schedule_json.to_string(),
                group_key,
                day_epoch: tomorrow,
                is_tomorrow: true,
                is_all_groups: false,
            });
        }
    }

    requests
}

/// Extracts GPV group keys from a schedule JSON payload matching `ScheduleFetcher.ExtractGroupKeys`.
pub fn extract_group_keys(schedule_json: &str) -> Vec<String> {
    let Ok(root) = serde_json::from_str::<Value>(schedule_json) else {
        return Vec::new();
    };

    let mut seen_lower = HashSet::new();
    let mut keys = Vec::new();
    let insert_key = |seen: &mut HashSet<String>, out: &mut Vec<String>, name: &str| {
        if GPV_KEY_REGEX.is_match(name) && seen.insert(name.to_ascii_lowercase()) {
            out.push(name.to_string());
        }
    };

    if let Some(preset) = root.get("preset").and_then(Value::as_object) {
        if let Some(preset_data) = preset.get("data").and_then(Value::as_object) {
            for name in preset_data.keys() {
                insert_key(&mut seen_lower, &mut keys, name);
            }
        } else if let Some(sch_names) = preset.get("sch_names").and_then(Value::as_object) {
            for name in sch_names.keys() {
                insert_key(&mut seen_lower, &mut keys, name);
            }
        }
    }

    if keys.is_empty() {
        if let Some(fact_data) = root
            .get("fact")
            .and_then(|f| f.get("data"))
            .and_then(Value::as_object)
        {
            if let Some((_, first_day)) = fact_data.iter().next() {
                if let Some(day_obj) = first_day.as_object() {
                    for name in day_obj.keys() {
                        insert_key(&mut seen_lower, &mut keys, name);
                    }
                }
            }
        }
    }

    keys.sort_by_key(|k| k.to_ascii_lowercase());
    keys
}

/// Resolves `(today_epoch, tomorrow_epoch)` from `fact.today` and `fact.data` keys,
/// matching `ScheduleFetcher.ResolveEpochs`.
pub fn resolve_epochs(schedule_json: &str) -> (i64, Option<i64>) {
    let Ok(root) = serde_json::from_str::<Value>(schedule_json) else {
        return (0, None);
    };

    let Some(fact) = root.get("fact").and_then(Value::as_object) else {
        return (0, None);
    };
    let Some(fact_data) = fact.get("data").and_then(Value::as_object) else {
        return (0, None);
    };

    let mut all_epochs: Vec<i64> = fact_data
        .keys()
        .filter_map(|k| k.parse::<i64>().ok())
        .filter(|&e| e > 0)
        .collect();
    all_epochs.sort_unstable();
    all_epochs.dedup();

    let Some(&first_epoch) = all_epochs.first() else {
        return (0, None);
    };

    let mut today_epoch: i64 = match fact.get("today") {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.parse::<i64>().unwrap_or(0),
        _ => 0,
    };

    if today_epoch <= 0 || !all_epochs.contains(&today_epoch) {
        today_epoch = first_epoch;
    }

    let tomorrow_epoch = all_epochs.into_iter().find(|&e| e > today_epoch);
    (today_epoch, tomorrow_epoch)
}

/// Sanitizes a group key for PNG filename (`GPV1.1` -> `GPV1_1`).
pub fn safe_group_file_stem(group_key: &str) -> String {
    group_key.replace(['.', '/'], "_")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_all_groups_and_per_group_requests_for_today_and_tomorrow() {
        let json = r#"{
            "fact": {
                "today": 1700000000,
                "data": {
                    "1700000000": { "GPV2.1": {}, "GPV1.1": {} },
                    "1700086400": { "GPV2.1": {}, "GPV1.1": {} }
                }
            },
            "preset": {
                "sch_names": {
                    "GPV2.1": "Група 2.1",
                    "GPV1.1": "Група 1.1",
                    "ignored": "bad"
                }
            }
        }"#;

        let reqs = build_render_requests("kyiv", json);
        assert_eq!(reqs.len(), 6);
        assert!(reqs[0].is_all_groups && !reqs[0].is_tomorrow && reqs[0].day_epoch == 1700000000);
        assert!(reqs[1].is_all_groups && reqs[1].is_tomorrow && reqs[1].day_epoch == 1700086400);
        assert_eq!(reqs[2].group_key, "GPV1.1");
        assert!(!reqs[2].is_tomorrow);
        assert_eq!(reqs[3].group_key, "GPV1.1");
        assert!(reqs[3].is_tomorrow);
        assert_eq!(reqs[4].group_key, "GPV2.1");
        assert_eq!(reqs[5].group_key, "GPV2.1");
        assert_eq!(safe_group_file_stem("GPV1.1"), "GPV1_1");
    }
}
