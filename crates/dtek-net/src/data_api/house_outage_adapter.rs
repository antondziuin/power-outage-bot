use chrono::DateTime;
use dtek_core::models::data_api::DtekDataApiSubscription;
use dtek_core::models::schedule::HouseOutageObservation;
use serde_json::Value;

/// Adapts fresh central Data API house state into a `HouseOutageObservation`.
///
/// Faithfully ports `DtekDataApiHouseOutageAdapter.cs`:
/// - Retained, stale, pending, disabled, or unmonitored rows NEVER create an outage or clearance.
/// - `schedule_applicable` and `lines` intentionally do NOT gate a house report, because
///   emergency outages explicitly make the hourly graph inapplicable.
pub struct DtekDataApiHouseOutageAdapter;

impl DtekDataApiHouseOutageAdapter {
    pub fn read(row: &DtekDataApiSubscription) -> Option<HouseOutageObservation> {
        if !row.enabled
            || !row.monitoring_active
            || row.is_stale
            || row.data_status.as_ref().map(|d| d.status.as_str()) != Some("current")
        {
            return None;
        }
        let last_checked = row.last_checked_at.as_deref()?;
        DateTime::parse_from_rfc3339(last_checked).ok()?;

        let state = row.state.as_ref().filter(|v| v.is_object())?;
        if state.get("address_available").and_then(Value::as_bool) != Some(true) {
            return None;
        }
        let address = state.get("address").filter(|v| v.is_object())?;
        if (
            json_text(address, "source_id").as_deref(),
            json_text(address, "settlement").as_deref(),
            json_text(address, "street").as_deref(),
            json_text(address, "building").as_deref(),
        ) != (
            Some(row.source_id.as_str()),
            Some(row.settlement.as_str()),
            Some(row.street.as_str()),
            Some(row.building.as_str()),
        ) {
            return None;
        }

        let outage = state.get("outage").filter(|v| v.is_object())?;
        let reported = outage.get("reported").and_then(Value::as_bool)?;
        let kind = json_text(outage, "kind")?;
        let reason = json_text(outage, "reason")?;
        let sub_type = json_text(outage, "sub_type")?;
        let start = json_text(outage, "start_text")?;
        let end = json_text(outage, "end_text")?;

        if !matches!(
            kind.as_str(),
            "none" | "planned" | "emergency" | "stabilization" | "unknown"
        ) {
            return None;
        }

        if !reported {
            return if kind == "none" {
                Some(HouseOutageObservation {
                    reported: false,
                    kind: "none".to_owned(),
                    reason: String::new(),
                    sub_type: String::new(),
                    start_text: String::new(),
                    end_text: String::new(),
                })
            } else {
                None
            };
        }

        if kind == "none"
            || (sub_type.trim().is_empty() && start.trim().is_empty() && end.trim().is_empty())
        {
            return None;
        }

        Some(HouseOutageObservation {
            reported: true,
            kind,
            reason: reason.trim().to_owned(),
            sub_type: sub_type.trim().to_owned(),
            start_text: start.trim().to_owned(),
            end_text: end.trim().to_owned(),
        })
    }
}

fn json_text(obj: &Value, name: &str) -> Option<String> {
    let field = obj.get(name)?;
    if let Some(s) = field.as_str() {
        Some(s.to_owned())
    } else if field.is_number() {
        Some(field.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dtek_core::models::data_api::{
        DtekDataApiCatalogPresence, DtekDataApiDataStatus, DtekDataApiTelegramCompat,
    };
    use serde_json::json;

    fn sample_row(
        reported: bool,
        kind: &str,
        stale: bool,
        status: &str,
    ) -> DtekDataApiSubscription {
        let state = json!({
            "address_available": true,
            "schedule_applicable": false,
            "address": {
                "source_id": "dtek-kyiv",
                "settlement": "",
                "street": "вул. Ліс, Озеро",
                "building": "1-А/2"
            },
            "outage": {
                "reported": reported,
                "kind": if reported { kind } else { "none" },
                "reason": if reported { "Аварійні ремонтні роботи" } else { "" },
                "sub_type": if reported { "Аварійні ремонтні роботи" } else { "" },
                "start_text": if reported { "08:00" } else { "" },
                "end_text": if reported { "12:00" } else { "" },
                "source_update": "09:00"
            },
            "lines": []
        });
        DtekDataApiSubscription {
            id: 17,
            user_subscription_id: 17,
            source_id: "dtek-kyiv".to_owned(),
            settlement: String::new(),
            street: "вул. Ліс, Озеро".to_owned(),
            building: "1-А/2".to_owned(),
            enabled: true,
            monitoring_active: true,
            is_stale: stale,
            data_status: Some(DtekDataApiDataStatus {
                status: status.to_owned(),
                ..Default::default()
            }),
            last_checked_at: Some("2026-10-16T10:00:00Z".to_owned()),
            state: Some(state),
            catalog_presence: Some(DtekDataApiCatalogPresence {
                status: "present".to_owned(),
            }),
            telegram_compat: Some(DtekDataApiTelegramCompat {
                version: 1,
                verified: true,
                outage_type: Some("1".to_owned()),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn fresh_house_report_reads_all_valid_kinds_even_without_hourly_schedule() {
        for kind in ["planned", "emergency", "stabilization", "unknown"] {
            let obs =
                DtekDataApiHouseOutageAdapter::read(&sample_row(true, kind, false, "current"))
                    .unwrap();
            assert!(obs.reported);
            assert_eq!(obs.kind, kind);
            assert_eq!(obs.sub_type, "Аварійні ремонтні роботи");
        }
    }

    #[test]
    fn retained_stale_or_clear_states_behave_strictly() {
        assert!(DtekDataApiHouseOutageAdapter::read(&sample_row(
            true,
            "emergency",
            true,
            "current"
        ))
        .is_none());
        assert!(DtekDataApiHouseOutageAdapter::read(&sample_row(
            true,
            "emergency",
            false,
            "retained"
        ))
        .is_none());
        let clear =
            DtekDataApiHouseOutageAdapter::read(&sample_row(false, "none", false, "current"))
                .unwrap();
        assert!(!clear.reported);
        assert_eq!(clear.kind, "none");
        assert_eq!(clear.event_key(), "none");
    }
}
