use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{RenderError, Result};
use crate::validator::ScheduleHtmlTemplateValidator;

/// Static preset descriptor (mirrors `Shared/ScheduleImageTemplatePresets.cs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleImageTemplatePreset {
    pub id: String,
    pub label: String,
    pub description: String,
    pub html: String,
}

static PRESET_IDENTITIES: LazyLock<std::collections::HashMap<&'static str, String>> =
    LazyLock::new(|| {
        ALL_PRESETS
            .iter()
            .map(|preset| {
                let content = format!("{}:{}", preset.id, preset.html);
                (
                    preset.id.as_str(),
                    hex::encode(Sha256::digest(content.as_bytes())),
                )
            })
            .collect()
    });

static PRESET_LAYOUTS: LazyLock<std::collections::HashMap<&'static str, &'static str>> =
    LazyLock::new(|| {
        ALL_PRESETS
            .iter()
            .map(|preset| {
                (
                    preset.id.as_str(),
                    ScheduleHtmlTemplateValidator::get_layout(&preset.html),
                )
            })
            .collect()
    });

/// Identities and structural validation for user-supplied and built-in HTML image templates.
/// Mirrors `Shared/ScheduleImageTemplate.cs`.
pub struct ScheduleImageTemplates;

impl ScheduleImageTemplates {
    pub const MAXIMUM_CUSTOM_HTML_BYTES: usize = 256 * 1024;

    #[must_use]
    pub fn normalize_id(id: Option<&str>) -> &'static str {
        let Some(raw) = id else {
            return "standard";
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "numeric" => "numeric",
            "intervals" => "intervals",
            "custom" => "custom",
            "minimal" => "minimal",
            "dark" => "dark",
            "contrast" => "contrast",
            "compact" => "compact",
            "bolt" => "bolt",
            "clean" => "clean",
            "timeline" => "timeline",
            "agenda" => "agenda",
            "radial" | "splitday" => "radial",
            "mosaic" => "mosaic",
            _ => "standard",
        }
    }

    /// Native and shipped personal layouts show a group heading. For a custom
    /// layout, ignore markers in comments, attributes and the document head.
    #[must_use]
    pub fn has_group_heading(id: &str, html: Option<&str>) -> bool {
        if Self::normalize_id(Some(id)) != "custom" {
            return true;
        }
        let Some(html) = html.filter(|s| s.contains("{{group}}")) else {
            return false;
        };
        let document = scraper::Html::parse_document(html);
        let body = document
            .root_element()
            .child_elements()
            .find(|el| el.value().name() == "body");
        body.is_some_and(|element| element.text().any(|text| text.contains("{{group}}")))
    }

    pub fn validate_and_normalize_custom_html(html: &str) -> Result<String> {
        if html.trim().is_empty() || html.len() > Self::MAXIMUM_CUSTOM_HTML_BYTES {
            return Err(RenderError::Validation(
                "Завантажте HTML-шаблон розміром до 256 КіБ.".to_owned(),
            ));
        }
        ScheduleHtmlTemplateValidator::validate_and_normalize(html)
    }

    pub fn get_identity(id: Option<&str>, html: Option<&str>) -> Result<String> {
        let normalized = Self::normalize_id(id);
        if let Some(cached) = PRESET_IDENTITIES.get(normalized) {
            return Ok(cached.clone());
        }
        let content = if normalized == "custom" {
            let valid = Self::validate_and_normalize_custom_html(html.unwrap_or(""))?;
            format!("{normalized}:{valid}")
        } else {
            normalized.to_owned()
        };
        Ok(hex::encode(Sha256::digest(content.as_bytes())))
    }

    pub fn resolve_layout(id: Option<&str>, html: Option<&str>) -> Result<&'static str> {
        let normalized = Self::normalize_id(id);
        if let Some(&layout) = PRESET_LAYOUTS.get(normalized) {
            return Ok(layout);
        }
        if normalized == "custom" {
            let _ = Self::validate_and_normalize_custom_html(html.unwrap_or(""))?;
        }
        Ok(normalized)
    }

    /// Normalizes subscription appearance `(image_template_id, custom_html)`, falling back
    /// safely to `("standard", None)` if previously persisted custom HTML is invalid.
    /// Mirrors `ScheduleImageTemplateOptions.Normalize`.
    #[must_use]
    pub fn normalize_subscription_template(
        image_template_id: Option<&str>,
        custom_html: Option<&str>,
    ) -> (&'static str, Option<String>) {
        let id = Self::normalize_id(image_template_id);
        if id != "custom" {
            return (id, None);
        }
        match Self::validate_and_normalize_custom_html(custom_html.unwrap_or("")) {
            Ok(valid) => (id, Some(valid)),
            Err(_) => ("standard", None),
        }
    }

    /// Computes subscription template identity safely (never fails on stale invalid custom HTML).
    #[must_use]
    pub fn subscription_identity(
        image_template_id: Option<&str>,
        custom_html: Option<&str>,
    ) -> String {
        let (id, html) = Self::normalize_subscription_template(image_template_id, custom_html);
        Self::get_identity(Some(id), html.as_deref())
            .unwrap_or_else(|_| hex::encode(Sha256::digest(b"standard")))
    }
}

/// Static, self-contained built-in presets sharing the exact same contract as uploaded templates.
/// Mirrors `Shared/ScheduleImageTemplatePresets.cs` & `Shared/ScheduleImageTemplateConceptPresets.cs`.
pub struct ScheduleImageTemplatePresets;

impl ScheduleImageTemplatePresets {
    #[must_use]
    pub fn all() -> &'static [ScheduleImageTemplatePreset] {
        &ALL_PRESETS
    }

    #[must_use]
    pub fn try_get_html(id: Option<&str>) -> Option<&'static str> {
        let normalized = ScheduleImageTemplates::normalize_id(id);
        ALL_PRESETS
            .iter()
            .find(|item| item.id == normalized)
            .map(|item| item.html.as_str())
    }

    #[must_use]
    pub fn get_label(id: Option<&str>) -> &'static str {
        let normalized = ScheduleImageTemplates::normalize_id(id);
        if let Some(preset) = ALL_PRESETS.iter().find(|item| item.id == normalized) {
            return preset.label.as_str();
        }
        match normalized {
            "numeric" => "Kyiv Digital: групи колонками",
            "intervals" => "Kyiv Digital: інтервали відключень",
            "custom" => "Власний HTML",
            _ => "Kyiv Digital (стандартний)",
        }
    }
}

static ALL_PRESETS: LazyLock<Vec<ScheduleImageTemplatePreset>> = LazyLock::new(|| {
    vec![
        create_palette_preset(
            "minimal",
            "Світлий мінімалізм",
            "Світлі картки, темно-сині відключення. Групи колонками, години вниз.",
            Palette {
                background: "#eef2f6",
                panel: "#ffffff",
                text: "#17243b",
                muted: "#68758a",
                accent: "#355c91",
                yes: "#ffffff",
                yes_text: "#17243b",
                no: "#22345b",
                no_text: "#ffffff",
                maybe: "#f2d89a",
                maybe_text: "#493b18",
                unknown: "#e4e9f0",
                border: "#d8e0eb",
            },
        ),
        create_palette_preset(
            "dark",
            "Темний",
            "Темне тло, м’ятні години зі світлом та бордові відключення. Групи колонками.",
            Palette {
                background: "#111827",
                panel: "#1f2937",
                text: "#f8fafc",
                muted: "#b8c4d4",
                accent: "#9ce6bc",
                yes: "#d9fbe5",
                yes_text: "#143723",
                no: "#672e38",
                no_text: "#ffffff",
                maybe: "#d8ab51",
                maybe_text: "#35280e",
                unknown: "#374151",
                border: "#4b5563",
            },
        ),
        create_palette_preset(
            "contrast",
            "Високий контраст",
            "Великі цифри, чіткі рамки та чорно-біло-жовті стани. Групи колонками.",
            Palette {
                background: "#ffffff",
                panel: "#ffffff",
                text: "#111827",
                muted: "#394354",
                accent: "#111827",
                yes: "#ffffff",
                yes_text: "#111827",
                no: "#111827",
                no_text: "#ffffff",
                maybe: "#ffe066",
                maybe_text: "#111827",
                unknown: "#e5e7eb",
                border: "#111827",
            },
        ),
        create_palette_preset(
            "compact",
            "Компактна таблиця",
            "Усі 24 години по горизонталі, групи рядками. Для огляду всієї області.",
            Palette {
                background: "#edf1f5",
                panel: "#ffffff",
                text: "#1c2b3f",
                muted: "#64748b",
                accent: "#356167",
                yes: "#ffffff",
                yes_text: "#1c2b3f",
                no: "#244c55",
                no_text: "#ffffff",
                maybe: "#f3d89e",
                maybe_text: "#4a3816",
                unknown: "#e4e9ef",
                border: "#cbd5e1",
            },
        ),
        create_bolt_preset(),
        create_intervals_preset(),
        create_clean_preset(),
        create_timeline_preset(),
        create_agenda_preset(),
        create_radial_preset(),
        create_mosaic_preset(),
    ]
});

fn normalize_builtin(html: &str) -> String {
    ScheduleHtmlTemplateValidator::validate_and_normalize(html).unwrap_or_else(|_| html.to_owned())
}

struct Palette {
    background: &'static str,
    panel: &'static str,
    text: &'static str,
    muted: &'static str,
    accent: &'static str,
    yes: &'static str,
    yes_text: &'static str,
    no: &'static str,
    no_text: &'static str,
    maybe: &'static str,
    maybe_text: &'static str,
    unknown: &'static str,
    border: &'static str,
}

fn create_palette_preset(
    id: &str,
    label: &str,
    description: &str,
    colors: Palette,
) -> ScheduleImageTemplatePreset {
    let compact = id == "compact";
    let contrast = id == "contrast";
    let layout = if compact { "standard" } else { "numeric" };
    let radius = if contrast {
        "4px"
    } else if compact {
        "5px"
    } else {
        "9px"
    };
    let sheet_radius = if contrast { "4px" } else { "24px" };
    let border_width = if contrast { "2px" } else { "1px" };
    let max_width = if compact { "none" } else { "100%" };
    let spacing = if compact { "2px" } else { "5px" };
    let slot_height = if contrast {
        "38px"
    } else if compact {
        "36px"
    } else {
        "34px"
    };
    let font_size = if contrast {
        "18px"
    } else if compact {
        "14px"
    } else {
        "15px"
    };
    let header_font = if compact {
        "12px"
    } else if contrast {
        "18px"
    } else {
        "16px"
    };
    let time_weight = if contrast { "700" } else { "600" };
    let grid_cols = if compact { "6" } else { "4" };
    let grid_gap = if compact { "8px" } else { "12px" };
    let grid_slot_h = if compact { "56px" } else { "76px" };
    let grid_time_size = if compact { "22px" } else { "26px" };
    let compact_extra = if compact {
        ".schedule-table th:first-child{width:70px}.schedule-table .schedule-group{font-size:14px}.schedule-table th{padding:5px 0}"
    } else {
        ""
    };
    let Palette {
        background,
        panel,
        text,
        muted,
        accent,
        yes,
        yes_text,
        no,
        no_text,
        maybe,
        maybe_text,
        unknown,
        border,
    } = colors;

    let html = format!(
        "<!doctype html>\n\
<html lang=\"uk\"><head><meta charset=\"utf-8\"><title>Графік відключень</title><style>\n\
*{{box-sizing:border-box}}\n\
body{{margin:0;background:{background};color:{text};font-family:Arial,sans-serif;font-size:16px}}\n\
.sheet{{width:1120px;max-width:{max_width};padding:26px;background:{panel};border:1px solid {border};border-radius:{sheet_radius}}}\n\
.header{{padding:0 3px 19px;border-bottom:{border_width} solid {border};margin-bottom:15px}}\n\
.eyebrow{{margin:0 0 8px;color:{accent};font-size:13px;font-weight:700;letter-spacing:1px;text-transform:uppercase}}\n\
h1{{margin:0 0 8px;font-size:27px;line-height:1.2;overflow-wrap:anywhere}}\n\
.region{{margin:0;color:{muted};font-size:16px;line-height:1.5}}\n\
.address{{margin:4px 0 0;font-size:15px;overflow-wrap:anywhere}}\n\
.schedule-table{{width:100%;table-layout:fixed;border-spacing:{spacing};border-collapse:separate}}\n\
.schedule-table th{{padding:6px 0 9px;font-size:{header_font};font-weight:700;text-align:center;color:{text}}}\n\
.schedule-table td{{padding:0}}\n\
.schedule-slot{{height:{slot_height};display:flex;align-items:center;justify-content:center;border:{border_width} solid {border};border-radius:{radius};background:{yes};color:{yes_text}}}\n\
.schedule-time{{display:flex;justify-content:center;width:100%;font-size:{font_size};font-weight:{time_weight};line-height:1;font-variant-numeric:tabular-nums;white-space:nowrap}}\n\
.schedule-time-half-left,.schedule-time-half-right{{width:50%}}\n\
.schedule-time-half-left{{text-align:right}}\n\
.schedule-time-half-right{{text-align:left}}\n\
.schedule-state-yes{{background:{yes};color:{yes_text}}}\n\
.schedule-state-no{{background:{no};color:{no_text};border-color:{no}}}\n\
.schedule-state-maybe{{background:{maybe};color:{maybe_text}}}\n\
.schedule-state-unknown{{background:{unknown};color:{muted};border-style:dashed}}\n\
.schedule-state-first{{background:linear-gradient(90deg,{no} 0 50%,{yes} 50% 100%)}}\n\
.schedule-state-second{{background:linear-gradient(90deg,{yes} 0 50%,{no} 50% 100%)}}\n\
.schedule-state-mfirst{{background:linear-gradient(90deg,{maybe} 0 50%,{yes} 50% 100%)}}\n\
.schedule-state-msecond{{background:linear-gradient(90deg,{yes} 0 50%,{maybe} 50% 100%)}}\n\
.schedule-state-nmfirst{{background:linear-gradient(90deg,{no} 0 50%,{maybe} 50% 100%)}}\n\
.schedule-state-nmsecond{{background:linear-gradient(90deg,{maybe} 0 50%,{no} 50% 100%)}}\n\
.schedule-state-first .schedule-time-half-left,.schedule-state-second .schedule-time-half-right,.schedule-state-nmfirst .schedule-time-half-left,.schedule-state-nmsecond .schedule-time-half-right{{color:{no_text}}}\n\
.schedule-state-second .schedule-time-half-left,.schedule-state-first .schedule-time-half-right,.schedule-state-msecond .schedule-time-half-left,.schedule-state-mfirst .schedule-time-half-right{{color:{yes_text}}}\n\
.schedule-state-mfirst .schedule-time-half-left,.schedule-state-msecond .schedule-time-half-right,.schedule-state-nmsecond .schedule-time-half-left,.schedule-state-nmfirst .schedule-time-half-right{{color:{maybe_text}}}\n\
.schedule-grid{{display:grid;grid-template-columns:repeat({grid_cols},minmax(0,1fr));gap:{grid_gap}}}\n\
.schedule-grid .schedule-slot{{height:{grid_slot_h}}}\n\
.schedule-grid .schedule-time{{font-size:{grid_time_size}}}\n\
.schedule-empty{{padding:24px;border:1px dashed {border};border-radius:8px}}\n\
.footer{{margin-top:19px;padding-top:16px;border-top:{border_width} solid {border}}}\n\
.legend{{display:flex;align-items:center;flex-wrap:wrap;gap:12px 24px;font-size:14px}}\n\
.legend-item{{display:flex;align-items:center;gap:8px}}\n\
.legend-swatch{{display:inline-block;width:22px;height:22px;border:{border_width} solid {border};border-radius:{radius}}}\n\
.legend-yes{{background:{yes}}}\n\
.legend-no{{background:{no};border-color:{no}}}\n\
.legend-maybe{{background:{maybe}}}\n\
.note{{margin:13px 0 0;font-size:12px;line-height:1.5;color:{muted}}}\n\
.updated{{margin:7px 0 0;font-size:12px;color:{muted}}}\n\
{compact_extra}\n\
</style></head><body data-schedule-layout=\"{layout}\">\n\
<main class=\"sheet\" data-schedule-container>\n\
<header class=\"header\"><p class=\"eyebrow\">Графік відключень</p><h1>{{{{group}}}} · {{{{date}}}}</h1><p class=\"region\">{{{{region}}}} · {{{{weekday}}}}</p><p class=\"address\">{{{{address}}}}</p></header>\n\
<section class=\"graph\">{{{{schedule}}}}</section>\n\
<footer class=\"footer\"><div class=\"legend\"><span class=\"legend-item\"><span class=\"legend-swatch legend-yes\"></span>Є світло</span><span class=\"legend-item\"><span class=\"legend-swatch legend-no\"></span>Немає світла</span><span class=\"legend-item\"><span class=\"legend-swatch legend-maybe\"></span>Можливе відключення</span></div><p class=\"note\">Кожна клітинка — одна година. Поділ навпіл показує зміну стану о 30 хвилин. Пунктир — немає даних.</p><p class=\"updated\">Оновлено: {{{{updatedAt}}}}</p></footer>\n\
</main></body></html>"
    );

    ScheduleImageTemplatePreset {
        id: id.to_owned(),
        label: label.to_owned(),
        description: description.to_owned(),
        html: normalize_builtin(&html),
    }
}

fn create_intervals_preset() -> ScheduleImageTemplatePreset {
    const HTML: &str = r#"<!doctype html><html lang="uk"><head><meta charset="utf-8"><title>Графік відключень</title><style>
body{margin:0;padding:22px;background:#e5e5e7;color:#1d2129;font-family:"Segoe UI",Roboto,Arial,sans-serif}
.page{display:inline-block}
.panel{background:#f8f8f9;border:1px solid #d9d9dd;border-radius:24px;box-shadow:0 1px 2px rgba(20,24,40,0.05)}
.info{padding:26px 28px;margin-bottom:18px}
.info-label{margin:0 0 8px;color:#85878f;font-size:17px;line-height:1.2}
.info-title{margin:0;font-size:22px;line-height:1.1;font-weight:700}
.info-region{margin:6px 0 0;color:#85878f;font-size:15px;line-height:1.2}
.info-address{margin:0;color:#4e525e;font-size:15px;line-height:1.2}
.info-weekday{margin:6px 0 0;color:#4e525e;font-size:17px;line-height:1.2;font-weight:500;text-transform:capitalize}
.table-panel{padding:20px}
.table-wrap{display:inline-block;border:1px solid #cbd5e1;border-radius:10px;overflow:hidden;background:#ffffff}
.schedule-table{border-collapse:collapse;border-spacing:0;width:auto}
.schedule-table th{border-right:1px solid #e2e8f0;border-bottom:1px solid #e2e8f0;padding:0;font-size:12px;font-weight:600;color:#0e1624}
.schedule-table thead th{height:55px;background:#f1f5f9}
.schedule-table .schedule-hour{width:30px;min-width:30px;writing-mode:vertical-rl;text-orientation:mixed;letter-spacing:0.3px;padding:0;font-size:12px}
.schedule-table .schedule-corner{width:84px;padding:6px 10px;background:linear-gradient(27.5deg,rgba(203,213,225,0) 49.5%,#cbd5e1 50%,rgba(203,213,225,0) 50.5%),#f1f5f9}
.schedule-table .schedule-corner-labels{display:flex;flex-direction:column-reverse;justify-content:space-between;height:42px}
.schedule-table .schedule-corner-separator{display:none}
.schedule-table .schedule-corner-group{text-align:left}
.schedule-table .schedule-corner-time{text-align:right;text-transform:capitalize}
.schedule-table tbody th{height:38px;padding:0 10px;text-align:left;white-space:nowrap;background:linear-gradient(90deg,#f1f5f9,#ffffff)}
.schedule-table .schedule-group-prefix{display:inline}
.schedule-table td{width:15px;height:38px;padding:0;border-bottom:1px solid #e2e8f0}
.schedule-interval-gap{border-right:0}
.schedule-interval-gap.is-hour-end{border-right:1px solid #e2e8f0}
.schedule-interval{border-right:1px solid #e2e8f0;text-align:center;white-space:nowrap;overflow:hidden;font-size:12px;font-weight:700;font-variant-numeric:tabular-nums}
.schedule-interval-time{display:block;width:0;min-width:100%;overflow:hidden}
.schedule-interval.is-small{font-size:10px}
.schedule-interval.is-tiny{font-size:9px;letter-spacing:-0.2px}
.schedule-state-yes{background:#ffffff}
.schedule-state-unknown{background:#f1f2f4}
.schedule-state-maybe{background:#c9ccd3;color:#1d2129}
.schedule-state-no{background:#2b2d33;color:#ffffff}
.schedule-state-first{background:linear-gradient(90deg,#2b2d33 0 50%,#ffffff 50% 100%)}
.schedule-state-second{background:linear-gradient(90deg,#ffffff 0 50%,#2b2d33 50% 100%)}
.schedule-state-mfirst{background:linear-gradient(90deg,#c9ccd3 0 50%,#ffffff 50% 100%)}
.schedule-state-msecond{background:linear-gradient(90deg,#ffffff 0 50%,#c9ccd3 50% 100%)}
.schedule-state-nmfirst{background:linear-gradient(90deg,#2b2d33 0 50%,#c9ccd3 50% 100%)}
.schedule-state-nmsecond{background:linear-gradient(90deg,#c9ccd3 0 50%,#2b2d33 50% 100%)}
.legend{width:0;min-width:100%;margin-top:18px;display:flex;align-items:center;flex-wrap:wrap;gap:12px 18px}
.legend-item{display:flex;align-items:center;gap:8px;color:#2f333c;font-size:14px;line-height:1.2}
.swatch{display:flex;align-items:center;justify-content:center;width:64px;height:22px;font-size:10px;font-weight:700;border:1px solid #e2e8f0}
.updated{margin-left:auto;text-align:right;color:#737784;font-size:13px;line-height:1.35}
</style></head><body data-schedule-layout="intervals"><main class="page" data-schedule-container>
<section class="panel info"><p class="info-label">Графік відключень</p><h1 class="info-title">{{group}} на {{date}}</h1>
<p class="info-region">{{region}}</p><p class="info-address">{{address}}</p><p class="info-weekday">{{weekday}}</p></section>
<section class="panel table-panel"><div class="table-wrap">{{schedule}}</div>
<div class="legend"><div class="legend-item"><span class="swatch legend-yes schedule-state-yes"></span>є світло</div>
<div class="legend-item"><span class="swatch legend-no schedule-state-no">08–11</span>немає світла</div>
<div class="legend-item"><span class="swatch legend-maybe schedule-state-maybe">08–11</span>можливе відключення</div>
<div class="updated">Дата та час останнього оновлення інформації на графіку: {{updatedAt}}</div></div></section>
</main></body></html>"#;

    ScheduleImageTemplatePreset {
        id: "intervals".to_owned(),
        label: "Kyiv Digital: інтервали відключень".to_owned(),
        description: "Як стандартний, але кожен проміжок без світла — одна смуга з часом початку й кінця. Для графіка області.".to_owned(),
        html: normalize_builtin(HTML),
    }
}

fn create_bolt_preset() -> ScheduleImageTemplatePreset {
    const LINE: &str = "#c4c8ce";
    const HEADING: &str =
        "linear-gradient(180deg,#f6f7f9 0 82px,#c4c8ce 82px 83px,rgba(255,255,255,0) 83px 100%)";
    const HATCH: &str = "linear-gradient(135deg,rgba(255,255,255,0) 0 22%,#b9bec6 22% 27%,rgba(255,255,255,0) 27% 47%,\
#b9bec6 47% 52%,rgba(255,255,255,0) 52% 72%,#b9bec6 72% 77%,rgba(255,255,255,0) 77% 100%)";

    fn fill(state: &str) -> &'static str {
        match state {
            "no" => "#d3d4d5",
            "maybe" => "#eeefef",
            "unknown" => "#f2f3f5",
            _ => "#ffffff",
        }
    }

    let mut states = String::new();
    for (state, left, right) in [
        ("yes", "yes", "yes"),
        ("no", "no", "no"),
        ("maybe", "maybe", "maybe"),
        ("unknown", "unknown", "unknown"),
        ("first", "no", "yes"),
        ("second", "yes", "no"),
        ("mfirst", "maybe", "yes"),
        ("msecond", "yes", "maybe"),
        ("nmfirst", "no", "maybe"),
        ("nmsecond", "maybe", "no"),
    ] {
        let fill_css = if left == right {
            fill(left).to_owned()
        } else {
            format!(
                "linear-gradient(90deg,{} 0 50%,{} 50% 100%)",
                fill(left),
                fill(right)
            )
        };
        let hatch_prefix = if state == "unknown" {
            format!("{HATCH},")
        } else {
            String::new()
        };
        states.push_str(&format!(
            ".schedule-grid .schedule-state-{state}{{background:{HEADING},{hatch_prefix}{fill_css}}}\n\
             .schedule-state-{state}{{background:{fill_css}}}\n"
        ));
    }

    let half_left_no = "<span class=\"legend-half legend-half-left legend-tone-no\"><i data-schedule-icon=\"no\"></i></span>";
    let half_right_yes = "<span class=\"legend-half legend-half-right legend-tone-yes\"><i data-schedule-icon=\"no\"></i></span>";
    let half_left_yes = "<span class=\"legend-half legend-half-left legend-tone-yes\"><i data-schedule-icon=\"no\"></i></span>";
    let half_right_no = "<span class=\"legend-half legend-half-right legend-tone-no\"><i data-schedule-icon=\"no\"></i></span>";

    let html = format!(
        "<!doctype html>\n\
<html lang=\"uk\"><head><meta charset=\"utf-8\"><title>Графік відключень</title><style>\n\
*{{box-sizing:border-box}}\n\
body{{margin:0;background:#ffffff;color:#11203e;font-family:system-ui,-apple-system,Segoe UI,Roboto,Helvetica Neue,Arial,sans-serif;font-size:16px;line-height:1.5}}\n\
.sheet{{width:1120px;max-width:none;padding:24px;background:#ffffff}}\n\
.header{{margin-bottom:16px}}\n\
h1{{margin:0 0 4px;font-size:24px;line-height:1.25;overflow-wrap:anywhere}}\n\
.region{{margin:0;color:#667080;font-size:15px}}\n\
.address{{margin:2px 0 0;font-size:15px;overflow-wrap:anywhere}}\n\
.day-row{{display:flex;align-items:stretch;border:1px solid {LINE};border-radius:10px;overflow:hidden;background:#ffffff;font-variant-numeric:tabular-nums}}\n\
.day-label{{display:none}}\n\
.schedule-grid + .day-label{{display:flex;flex-direction:column;flex:none;order:-1;width:170px;border-right:1px solid {LINE}}}\n\
.day-corner{{display:flex;align-items:center;height:83px;padding:5px 12px;background:#f6f7f9;border-bottom:1px solid {LINE};color:#667080;font-size:15px;font-weight:600}}\n\
.day-name{{display:flex;flex-direction:column;justify-content:center;height:58px;padding:0 12px;line-height:1.3}}\n\
.day-name strong{{font-size:16px;font-weight:700;text-transform:capitalize}}\n\
.day-name small{{color:#667080;font-size:14px}}\n\
.schedule-slot{{display:flex;align-items:center;justify-content:center;border:0;border-radius:0;color:#11203e}}\n\
.schedule-time-half-left,.schedule-time-half-right{{color:#11203e}}\n\
.schedule-icon{{display:block;width:24px;height:24px}}\n\
.schedule-icon-yes{{display:none}}\n\
.schedule-icon-no,.schedule-icon-tone-no{{color:#11203e}}\n\
.schedule-icon-maybe,.schedule-icon-tone-maybe{{color:#898e96}}\n\
.schedule-icon-tone-yes{{color:#ffe500}}\n\
{states}\n\
.schedule-grid{{flex:1;min-width:0;display:grid;grid-template-columns:repeat(24,minmax(0,1fr));gap:0}}\n\
.schedule-grid .schedule-slot{{height:141px;flex-direction:column;justify-content:flex-start;border-right:1px solid {LINE}}}\n\
.schedule-grid .schedule-slot:last-child{{border-right:0}}\n\
.schedule-grid .schedule-time{{display:block;order:-1;width:auto;height:83px;writing-mode:vertical-rl;text-align:center;font-size:18px;font-weight:600;line-height:1;white-space:nowrap}}\n\
.schedule-grid .schedule-icon{{width:26px;height:26px;margin-top:16px}}\n\
.schedule-table{{flex:1;width:100%;table-layout:fixed;border-collapse:separate;border-spacing:0}}\n\
.schedule-table th,.schedule-table td{{padding:0;border-right:1px solid {LINE};border-bottom:1px solid {LINE};text-align:center;vertical-align:middle}}\n\
.schedule-table tr > :last-child{{border-right:0}}\n\
.schedule-table tbody tr:last-child > *{{border-bottom:0}}\n\
.schedule-table thead th{{height:82px;background:#f6f7f9;font-size:18px;font-weight:600;line-height:1}}\n\
.schedule-table .schedule-hour{{writing-mode:vertical-rl;white-space:nowrap}}\n\
.schedule-table .schedule-corner{{width:170px;padding:5px 12px;text-align:left;color:#667080;font-size:15px}}\n\
.schedule-corner-separator,.schedule-corner-time{{display:none}}\n\
.schedule-table tbody .schedule-group{{padding:5px 12px;background:#ffffff;text-align:left;font-size:16px;font-weight:700}}\n\
.schedule-group-prefix{{display:inline}}\n\
.schedule-table .schedule-slot{{height:46px}}\n\
.schedule-table .schedule-time{{display:none}}\n\
.schedule-table .schedule-state-unknown{{background-image:{HATCH}}}\n\
.schedule-empty{{flex:1;margin:0;padding:24px;color:#667080}}\n\
.legend{{display:flex;align-items:center;flex-wrap:wrap;gap:10px 24px;margin-top:18px;color:#667085;font-size:16px}}\n\
.legend-item{{display:inline-flex;align-items:center;gap:9px}}\n\
.legend-swatch{{display:flex;align-items:center;justify-content:center;flex:none;width:36px;height:36px;border:1px solid {LINE};border-radius:7px;overflow:hidden}}\n\
.legend-swatch .schedule-legend-icon{{flex:none;width:22px;height:22px}}\n\
.legend-yes{{background:#ffffff}}\n\
.legend-no{{background:#d3d4d5}}\n\
.legend-maybe{{background:#eeefef}}\n\
.legend-first{{background:linear-gradient(90deg,#d3d4d5 0 50%,#ffffff 50% 100%)}}\n\
.legend-second{{background:linear-gradient(90deg,#ffffff 0 50%,#d3d4d5 50% 100%)}}\n\
.legend-half{{display:flex;align-items:center;justify-content:flex-start;flex:none;width:17px;height:22px;overflow:hidden}}\n\
.legend-half-left .schedule-legend-icon{{margin-left:6px}}\n\
.legend-half-right .schedule-legend-icon{{margin-left:-11px}}\n\
.legend-tone-yes .schedule-icon-no{{color:#ffe500}}\n\
.updated{{margin:12px 0 0;color:#667080;font-size:13px}}\n\
</style></head><body data-schedule-layout=\"standard\">\n\
<main class=\"sheet\" data-schedule-container>\n\
<header class=\"header\"><h1>{{{{group}}}} · {{{{date}}}}</h1><p class=\"region\">{{{{region}}}}</p><p class=\"address\">{{{{address}}}}</p></header>\n\
<div class=\"day-row\">{{{{schedule}}}}<div class=\"day-label\"><span class=\"day-corner\">День</span><span class=\"day-name\"><strong>{{{{weekday}}}}</strong><small>{{{{date}}}}</small></span></div></div>\n\
<footer class=\"footer\"><div class=\"legend\"><span class=\"legend-item\"><span class=\"legend-swatch legend-yes\"></span>Світло є</span><span class=\"legend-item\"><span class=\"legend-swatch legend-first\">{half_left_no}{half_right_yes}</span>Без світла перші 30 хв</span><span class=\"legend-item\"><span class=\"legend-swatch legend-second\">{half_left_yes}{half_right_no}</span>Без світла останні 30 хв</span><span class=\"legend-item\"><span class=\"legend-swatch legend-no\"><i data-schedule-icon=\"no\"></i></span>Світла немає</span><span class=\"legend-item\"><span class=\"legend-swatch legend-maybe\"><i data-schedule-icon=\"maybe\"></i></span>Можливе відключення</span></div><p class=\"updated\">Оновлено: {{{{updatedAt}}}}</p></footer>\n\
</main></body></html>"
    );

    ScheduleImageTemplatePreset {
        id: "bolt".to_owned(),
        label: "Стиль ДТЕК".to_owned(),
        description: "Світла таблиця: години колонками, сірі клітинки з перекресленою блискавкою. Клітинка, поділена навпіл, — зміна о 30 хвилин.".to_owned(),
        html: normalize_builtin(&html),
    }
}

struct StatePalette {
    yes: &'static str,
    yes_text: &'static str,
    no: &'static str,
    no_text: &'static str,
    maybe: &'static str,
    maybe_text: &'static str,
    unknown: &'static str,
    unknown_text: &'static str,
    border: &'static str,
}

fn create_concept_preset(
    id: &str,
    label: &str,
    description: &str,
    css: &str,
    header: &str,
    note: &str,
    palette: StatePalette,
) -> ScheduleImageTemplatePreset {
    let ring_legend = if id == "radial" {
        "<div class=\"radial-ring-legend\"><span class=\"radial-ring-label\"><span class=\"radial-ring-symbol\"></span>Внутрішнє: 00:00–12:00</span><span class=\"radial-ring-label\"><span class=\"radial-ring-symbol radial-ring-symbol-outer\"></span>Зовнішнє: 12:00–24:00</span></div>"
    } else {
        ""
    };
    let StatePalette {
        yes,
        yes_text,
        no,
        no_text,
        maybe,
        maybe_text,
        unknown,
        unknown_text,
        border,
    } = palette;

    let html = format!(
        "<!doctype html><html lang=\"uk\"><head><meta charset=\"utf-8\"><title>Графік відключень</title><style>\n\
*{{box-sizing:border-box}}\n\
body{{margin:0;font-family:Arial,sans-serif;font-size:16px}}\n\
.sheet{{width:1120px;max-width:none}}\n\
h1{{overflow-wrap:anywhere}}\n\
.legend{{display:flex;align-items:center;flex-wrap:wrap;gap:13px 24px;font-size:13px}}\n\
.legend-item{{display:flex;align-items:center;gap:8px}}\n\
.legend-swatch{{display:inline-block;border:1px solid {border}}}\n\
.legend-yes{{background:{yes}}}\n\
.legend-no{{background:{no};border-color:{no}}}\n\
.legend-maybe{{background:{maybe}}}\n\
.note{{margin:13px 0 0;font-size:12px;line-height:1.5}}\n\
.updated{{margin:7px 0 0;font-size:12px}}\n\
.schedule-time-half-left,.schedule-time-half-right{{width:50%}}\n\
.schedule-time-half-left{{text-align:right}}.schedule-time-half-right{{text-align:left}}\n\
.schedule-state-yes{{background:{yes};color:{yes_text};border-color:{yes}}}\n\
.schedule-state-no{{background:{no};color:{no_text};border-color:{no}}}\n\
.schedule-state-maybe{{background:{maybe};color:{maybe_text};border-color:{maybe}}}\n\
.schedule-state-unknown{{background:{unknown};color:{unknown_text};border-style:dashed}}\n\
.schedule-state-first{{background:linear-gradient(90deg,{no} 0 50%,{yes} 50% 100%)}}\n\
.schedule-state-second{{background:linear-gradient(90deg,{yes} 0 50%,{no} 50% 100%)}}\n\
.schedule-state-mfirst{{background:linear-gradient(90deg,{maybe} 0 50%,{yes} 50% 100%)}}\n\
.schedule-state-msecond{{background:linear-gradient(90deg,{yes} 0 50%,{maybe} 50% 100%)}}\n\
.schedule-state-nmfirst{{background:linear-gradient(90deg,{no} 0 50%,{maybe} 50% 100%)}}\n\
.schedule-state-nmsecond{{background:linear-gradient(90deg,{maybe} 0 50%,{no} 50% 100%)}}\n\
.schedule-state-yes-unknown{{background:linear-gradient(90deg,{yes} 0 50%,{unknown} 50% 100%);border-style:dashed}}\n\
.schedule-state-no-unknown{{background:linear-gradient(90deg,{no} 0 50%,{unknown} 50% 100%);border-style:dashed}}\n\
.schedule-state-maybe-unknown{{background:linear-gradient(90deg,{maybe} 0 50%,{unknown} 50% 100%);border-style:dashed}}\n\
.schedule-state-unknown-yes{{background:linear-gradient(90deg,{unknown} 0 50%,{yes} 50% 100%);border-style:dashed}}\n\
.schedule-state-unknown-no{{background:linear-gradient(90deg,{unknown} 0 50%,{no} 50% 100%);border-style:dashed}}\n\
.schedule-state-unknown-maybe{{background:linear-gradient(90deg,{unknown} 0 50%,{maybe} 50% 100%);border-style:dashed}}\n\
.schedule-state-first .schedule-time-half-left,.schedule-state-second .schedule-time-half-right,.schedule-state-nmfirst .schedule-time-half-left,.schedule-state-nmsecond .schedule-time-half-right{{color:{no_text}}}\n\
.schedule-state-second .schedule-time-half-left,.schedule-state-first .schedule-time-half-right,.schedule-state-msecond .schedule-time-half-left,.schedule-state-mfirst .schedule-time-half-right{{color:{yes_text}}}\n\
.schedule-state-mfirst .schedule-time-half-left,.schedule-state-msecond .schedule-time-half-right,.schedule-state-nmsecond .schedule-time-half-left,.schedule-state-nmfirst .schedule-time-half-right{{color:{maybe_text}}}\n\
.schedule-state-yes-unknown .schedule-time-half-left,.schedule-state-unknown-yes .schedule-time-half-right{{color:{yes_text}}}\n\
.schedule-state-no-unknown .schedule-time-half-left,.schedule-state-unknown-no .schedule-time-half-right{{color:{no_text}}}\n\
.schedule-state-maybe-unknown .schedule-time-half-left,.schedule-state-unknown-maybe .schedule-time-half-right{{color:{maybe_text}}}\n\
.schedule-state-yes-unknown .schedule-time-half-right,.schedule-state-no-unknown .schedule-time-half-right,.schedule-state-maybe-unknown .schedule-time-half-right,.schedule-state-unknown-yes .schedule-time-half-left,.schedule-state-unknown-no .schedule-time-half-left,.schedule-state-unknown-maybe .schedule-time-half-left{{color:{unknown_text}}}\n\
.schedule-empty{{padding:24px;border:1px dashed {border};border-radius:12px}}\n\
{css}\n\
</style></head><body data-schedule-layout=\"{id}\"><main class=\"sheet\" data-schedule-container>\n\
{header}\n\
<section class=\"graph\">{{{{schedule}}}}</section>\n\
<footer class=\"footer\">{ring_legend}<div class=\"legend\"><span class=\"legend-item\"><span class=\"legend-swatch legend-yes\"></span>Є світло</span><span class=\"legend-item\"><span class=\"legend-swatch legend-no\"></span>Немає світла</span><span class=\"legend-item\"><span class=\"legend-swatch legend-maybe\"></span>Можливе відключення</span></div><p class=\"note\">{note}</p><p class=\"updated\">Оновлено: {{{{updatedAt}}}}</p></footer>\n\
</main></body></html>"
    );

    ScheduleImageTemplatePreset {
        id: id.to_owned(),
        label: label.to_owned(),
        description: description.to_owned(),
        html: normalize_builtin(&html),
    }
}

fn create_clean_preset() -> ScheduleImageTemplatePreset {
    let html = r#"<!doctype html><html lang="uk"><head><meta charset="utf-8"><title>Графік відключень</title><style>
body,.sheet,.schedule-segment{box-sizing:border-box}
body{margin:0;color:#192d42;background:#fff;font-family:"Segoe UI",Arial,sans-serif;font-variant-numeric:tabular-nums}
.sheet{width:1120px;padding:32px 38px;background:#fff}
.hero{display:flex;align-items:flex-start;justify-content:space-between;gap:22px}
h1{font-size:41px;line-height:1.15;margin:0 0 10px}
.meta{font-size:24px;color:#50647a}.stamp{font-size:20px;text-align:right;color:#50647a}.stamp strong{display:block;font-size:24px;color:#192d42}
.legend{display:flex;gap:32px;align-items:center;flex-wrap:wrap;font-size:22px;margin:22px 0 26px}
.legend-item{display:flex;gap:10px;align-items:center}.legend-swatch{width:30px;height:18px;border-radius:4px}
.schedule-group-card,.clean-head{display:grid;grid-template-columns:105px minmax(0,1fr);align-items:center}
.clean-head{color:#50647a;font-size:22px;padding-bottom:12px}
.timeline-axis{display:flex;justify-content:space-between}
.schedule-group-card{border-top:1px solid #d6e0eb;padding:14px 0}
.schedule-group-title{font-size:31px;margin:0}
.timeline-track{display:grid;grid-template-columns:repeat(48,minmax(0,1fr));overflow:hidden;border-radius:7px}
.schedule-segment{height:28px;min-width:0}.segment-label{display:none}
.schedule-state-yes,.legend-yes{background:#e6edf5}
.schedule-state-no,.legend-no{background:#253f60}
.schedule-state-maybe,.legend-maybe{background:#e9ba60}
.schedule-state-unknown,.legend-unknown{background:#fff;border:1px dashed #8396a8}
.schedule-state-yes{border-right:1px solid #c8d5e2}
.clean-times{display:flex;gap:5px 28px;flex-wrap:wrap;font-size:24px;font-weight:600;margin-top:7px}
.clean-times span{white-space:nowrap}.clean-times .maybe{color:#855800}.clean-times .unknown{color:#526579}
.schedule-individual .schedule-group-card{padding:26px 0 6px}.schedule-individual .schedule-segment{height:46px}
.schedule-individual .clean-times{font-size:29px;margin-top:16px}
</style></head><body data-schedule-layout="clean"><main class="sheet" data-schedule-container>
<header class="hero"><div><h1>{{group}} · {{date}}</h1><div class="meta">{{region}} · {{weekday}}</div><div class="meta">{{address}}</div></div><div class="stamp">Оновлено<strong>{{updatedAt}}</strong></div></header>
<div class="legend"><span class="legend-item"><span class="legend-swatch legend-no"></span>Без світла</span><span class="legend-item"><span class="legend-swatch legend-yes"></span>Без відключень</span><span class="legend-item"><span class="legend-swatch legend-maybe"></span>Можливі</span></div>
<div class="clean-head"><span>Черга</span><div class="timeline-axis"><span>00</span><span>03</span><span>06</span><span>09</span><span>12</span><span>15</span><span>18</span><span>21</span><span>24</span></div></div>
<section class="graph">{{schedule}}</section></main></body></html>"#;
    ScheduleImageTemplatePreset {
        id: "clean".to_owned(),
        label: "Шкала доби з інтервалами".to_owned(),
        description: "Шкала доби й точні години під кожною чергою.".to_owned(),
        html: normalize_builtin(html),
    }
}

fn create_timeline_preset() -> ScheduleImageTemplatePreset {
    create_concept_preset(
        "timeline",
        "Часові смуги",
        "Горизонтальні смуги з кроком 30 хвилин. Для адреси — додатковий погодинний огляд і підсумки доби.",
        r#"body{background:#eaf0f3;color:#142b36}
.sheet{background:#f9fcfd;padding:32px;border-top:8px solid #176b76}
.hero{display:flex;justify-content:space-between;align-items:flex-start;gap:28px;padding-bottom:26px;border-bottom:1px solid #bdcfd5}
.eyebrow{color:#176b76;letter-spacing:3px;font-size:12px;font-weight:700;text-transform:uppercase;margin:0 0 14px}
h1{font-size:43px;line-height:1.05;letter-spacing:-1px;margin:0 0 12px}
.hero-meta{min-width:240px;max-width:340px;padding:16px 20px;background:#e4eff1;border-radius:4px;text-align:right}
.hero-date{font-size:20px;font-weight:700;margin:0 0 7px}.hero-weekday{font-size:14px;color:#47616b;margin:0}
.region{font-size:16px;color:#47616b;margin:0;line-height:1.5}.address{font-size:14px;color:#47616b;margin:6px 0 0;overflow-wrap:anywhere}
.graph{margin-top:24px}.schedule-summary{display:grid;grid-template-columns:repeat(4,minmax(0,1fr));gap:12px;margin-bottom:26px}
.summary-item{padding:14px 18px;border-left:3px solid #176b76;background:#eaf2f4}.summary-value{display:block;font-size:29px;font-weight:700;line-height:1.2}.summary-label{display:block;font-size:12px;color:#47616b;margin-top:7px}
.schedule-groups{display:grid;gap:8px}.schedule-group-card{display:grid;grid-template-columns:100px minmax(0,1fr);gap:16px;align-items:center;padding:12px 0;border-bottom:1px solid #d7e3e7}
.schedule-group-title{font-size:17px;margin:0;line-height:1.3}.timeline-axis{display:flex;justify-content:space-between;font-size:10px;color:#526d78;margin-bottom:6px;font-variant-numeric:tabular-nums}
.timeline-track,.hour-track{display:grid;grid-template-columns:repeat(48,minmax(0,1fr));gap:1px;background:#e3ebee;border:1px solid #d2dfe4;border-radius:5px;overflow:hidden}
.schedule-segment{min-width:0;height:26px}.segment-label{display:none}.timeline-hours{display:grid;grid-template-columns:repeat(12,minmax(0,1fr));gap:18px 8px;margin-top:28px}
.timeline-hour{min-width:0}.hour-label{display:block;text-align:center;font-size:15px;font-weight:700;margin-bottom:9px;font-variant-numeric:tabular-nums}.hour-track{grid-template-columns:repeat(2,minmax(0,1fr));gap:2px;border-radius:8px}.hour-track .schedule-segment{height:66px}
.schedule-individual .schedule-group-card{display:block;padding:0;border:0}.schedule-individual .schedule-group-title{margin:0 0 16px;color:#47616b;font-size:13px;text-transform:uppercase;letter-spacing:2px}
.footer{margin-top:28px;padding-top:20px;border-top:1px solid #bdcfd5}.legend{gap:22px}.legend-swatch{width:26px;height:10px;border-radius:2px}.note{color:#526d78}.updated{color:#526d78}"#,
        r#"<header class="hero"><div><p class="eyebrow">Енергія протягом доби</p><h1>{{group}}</h1><p class="region">{{region}}</p><p class="address">{{address}}</p></div><div class="hero-meta"><p class="hero-date">{{date}}</p><p class="hero-weekday">{{weekday}} · 00:00–24:00</p></div></header>"#,
        "Кожен сегмент смуги — 30 хвилин. Погодинні деталі читаються зліва направо, потім наступний ряд. Сірий пунктир — немає даних.",
        StatePalette {
            yes: "#b8e5db",
            yes_text: "#153c37",
            no: "#244954",
            no_text: "#ffffff",
            maybe: "#f3c86b",
            maybe_text: "#493813",
            unknown: "#dbe3e7",
            unknown_text: "#61717b",
            border: "#b3c9cf",
        },
    )
}

fn create_agenda_preset() -> ScheduleImageTemplatePreset {
    create_concept_preset(
        "agenda",
        "Список інтервалів",
        "Розклад списком без повторення однакових годин: часові інтервали, стан і тривалість. Групи області — окремими картками.",
        r#"body{background:#f2eee8;color:#2f253c}
.sheet{background:#fffdf8;padding:32px;border-radius:16px}
.hero{display:grid;grid-template-columns:minmax(0,1fr) 260px;gap:28px;margin-bottom:26px;padding-bottom:24px;border-bottom:2px solid #ded6e7}
.eyebrow{margin:0 0 15px;font-size:12px;font-weight:700;letter-spacing:2px;text-transform:uppercase;color:#76559a}
h1{font-size:39px;line-height:1.1;margin:0 0 12px;letter-spacing:-1px}.region{font-size:16px;color:#766a80;margin:0;line-height:1.5}.address{font-size:14px;color:#766a80;margin:6px 0 0;overflow-wrap:anywhere}
.hero-date{font-size:23px;line-height:1.3;font-weight:700;margin:0 0 8px}.hero-weekday{font-size:14px;color:#766a80;margin:0}.hero-meta{padding:18px 22px;border-left:5px solid #b698d1;background:#f1ebf7;border-radius:0 12px 12px 0}
.schedule-summary{display:flex;gap:22px;flex-wrap:wrap;padding:0 0 22px;margin-bottom:22px;border-bottom:1px solid #e4dbe9}.summary-item{display:flex;align-items:center;gap:9px}.summary-value{font-size:25px;font-weight:700}.summary-label{font-size:12px;color:#766a80}
.schedule-group-title{margin:0 0 12px;font-size:15px;text-transform:uppercase;letter-spacing:1px;color:#76559a}.schedule-intervals{display:grid;gap:8px}
.schedule-interval{display:grid;grid-template-columns:190px minmax(0,1fr) 110px;gap:12px;align-items:center;padding:13px 18px;border-left:5px solid #76559a;border-radius:4px 12px 12px 4px;min-height:54px}
.interval-range{font-size:23px;font-weight:700;white-space:nowrap;font-variant-numeric:tabular-nums}.interval-label{font-size:16px}.interval-duration{font-size:14px;text-align:right;white-space:nowrap}
.schedule-regional .schedule-groups{display:grid;grid-template-columns:repeat(3,minmax(0,1fr));gap:14px;align-items:start}.schedule-regional .schedule-group-card{padding:14px 12px;background:#faf6fc;border:1px solid #e3d9e8;border-radius:12px;min-width:0}
.schedule-regional .schedule-group-title{margin-bottom:9px}.schedule-regional .schedule-intervals{gap:2px}.schedule-regional .schedule-interval{grid-template-columns:87px minmax(0,1fr) 62px;min-height:15px;padding:1px 4px;gap:4px;border-width:0 0 0 3px;border-radius:2px 5px 5px 2px;line-height:1.15}
.schedule-regional .interval-range{font-size:10px}.schedule-regional .interval-label{font-size:10px}.schedule-regional .interval-duration{font-size:9px}
.schedule-regional .schedule-state-unknown{border-width:1px 0 1px 3px}
.footer{margin-top:26px;padding-top:20px;border-top:2px solid #ded6e7}.legend-swatch{width:12px;height:19px;border-radius:1px 5px 5px 1px}.note{color:#766a80}.updated{color:#766a80}"#,
        r#"<header class="hero"><div><p class="eyebrow">План дня · інтервали</p><h1>{{group}}</h1><p class="region">{{region}}</p><p class="address">{{address}}</p></div><div class="hero-meta"><p class="hero-date">{{date}}</p><p class="hero-weekday">{{weekday}}</p></div></header>"#,
        "Один рядок — безперервний інтервал з однаковим станом. Межі вказані з точністю до 30 хвилин; 24:00 — кінець доби. Пунктир — немає даних.",
        StatePalette {
            yes: "#e4eddb",
            yes_text: "#31432c",
            no: "#5b4378",
            no_text: "#ffffff",
            maybe: "#f4dfae",
            maybe_text: "#4c3917",
            unknown: "#e8e1eb",
            unknown_text: "#6e6177",
            border: "#d9cce2",
        },
    )
}

fn create_radial_preset() -> ScheduleImageTemplatePreset {
    create_concept_preset(
        "radial",
        "Радіальний графік",
        "Два концентричні кільця: внутрішнє 00:00–12:00, зовнішнє 12:00–24:00. Кожен сегмент — 30 хвилин; читання за годинниковою стрілкою.",
        r#"body{background:#dde9f3;color:#19304c;--radial-yes:#d9f1fc;--radial-no:#a03946;--radial-maybe:#f2cb78;--radial-unknown:#d9e1e9;--radial-label:#19304c;--radial-panel:#ffffff;--radial-tick:#c7ddea}
.sheet{background:#ffffff;padding:30px;border-radius:28px}
.hero{display:flex;justify-content:space-between;align-items:flex-start;gap:24px;margin-bottom:26px}
.eyebrow{margin:0 0 12px;font-size:12px;letter-spacing:2px;font-weight:700;text-transform:uppercase;color:#376c91}
h1{font-size:38px;line-height:1.1;margin:0 0 12px;letter-spacing:-1px}.region{font-size:16px;color:#607a93;line-height:1.5;margin:0}.address{font-size:14px;color:#607a93;margin:6px 0 0;overflow-wrap:anywhere}
.hero-meta{text-align:right;padding:12px 0 12px 22px;border-left:2px solid #c8dfee;min-width:240px}.hero-date{font-size:22px;line-height:1.25;font-weight:700;margin:0 0 8px}.hero-weekday{font-size:14px;color:#607a93;margin:0}
.schedule-summary{display:grid;grid-template-columns:repeat(4,minmax(0,1fr));gap:12px;margin-bottom:22px}.summary-item{padding:13px 16px;border-radius:12px;background:#f0f6fa}.summary-value{font-size:27px;font-weight:700;display:block;line-height:1.2}.summary-label{font-size:12px;color:#607a93;display:block;margin-top:6px}
.schedule-group-title{font-size:14px;letter-spacing:1px;text-transform:uppercase;color:#607a93;margin:0 0 13px}
.schedule-radial-chart{display:flex;justify-content:center;align-items:center;width:100%}.radial-dial{width:100%;max-width:680px;height:auto;display:block}
.schedule-individual .schedule-group-card{padding:18px;background:#f5f9fc;border-radius:22px}.schedule-individual .schedule-group-title{text-align:center;margin-bottom:4px}
.schedule-regional .schedule-groups{display:grid;grid-template-columns:repeat(3,minmax(0,1fr));gap:16px}.schedule-regional .schedule-group-card{min-width:0;padding:14px;border:1px solid #d7e5ef;border-radius:18px;background:#f5f9fc}.schedule-regional .schedule-group-title{font-size:13px;margin-bottom:6px;text-align:center}
.radial-ring-legend{display:flex;justify-content:center;flex-wrap:wrap;gap:12px 28px;margin-bottom:20px;font-size:13px;color:#376c91}.radial-ring-label{display:flex;align-items:center;gap:8px}.radial-ring-symbol{display:inline-block;border:2px solid #376c91;border-radius:50%;width:16px;height:16px}.radial-ring-symbol-outer{width:22px;height:22px;border-width:3px}
.footer{margin-top:26px;padding-top:20px;border-top:1px solid #c8dfee}.legend-swatch{width:21px;height:21px;border-radius:6px}.note{color:#607a93}.updated{color:#607a93}"#,
        r#"<header class="hero"><div><p class="eyebrow">Годинник енергії</p><h1>{{group}}</h1><p class="region">{{region}}</p><p class="address">{{address}}</p></div><div class="hero-meta"><p class="hero-date">{{date}}</p><p class="hero-weekday">{{weekday}}</p></div></header>"#,
        "Внутрішнє кільце: 00:00–12:00; зовнішнє: 12:00–24:00. Кожне кільце починається зверху й читається за годинниковою стрілкою. Один сегмент — 30 хвилин. Сірий — немає даних.",
        StatePalette {
            yes: "#d9f1fc",
            yes_text: "#193d56",
            no: "#a03946",
            no_text: "#ffffff",
            maybe: "#f2cb78",
            maybe_text: "#493613",
            unknown: "#d9e1e9",
            unknown_text: "#5a7088",
            border: "#c7ddea",
        },
    )
}

fn create_mosaic_preset() -> ScheduleImageTemplatePreset {
    create_concept_preset(
        "mosaic",
        "Мозаїка годин",
        "Округлі годинні плитки з великими цифрами й підписом стану. Свіжа помаранчева обкладинка та повний огляд доби.",
        r#"body{background:#f4ede7;color:#252b35}
.sheet{background:#fffaf5;padding:28px;border-radius:30px}
.hero{display:grid;grid-template-columns:minmax(0,1fr) 260px;gap:26px;align-items:center;margin-bottom:25px;padding:28px;background:#ffbc7a;border-radius:23px 23px 8px 23px}
.eyebrow{margin:0 0 13px;font-size:12px;letter-spacing:2px;font-weight:700;text-transform:uppercase;color:#65350f}
h1{font-size:43px;line-height:1.05;margin:0 0 12px;letter-spacing:-1px}.region{margin:0;font-size:16px;line-height:1.4;color:#563e2a}.address{font-size:14px;color:#563e2a;margin:6px 0 0;overflow-wrap:anywhere}
.hero-meta{padding:20px;border:1px solid #a76c36;border-radius:17px;background:#ffd3a8}.hero-date{font-size:25px;line-height:1.25;font-weight:700;margin:0 0 9px}.hero-weekday{font-size:14px;color:#65350f;margin:0}
.schedule-summary{display:flex;flex-wrap:wrap;gap:12px;margin-bottom:24px}.summary-item{display:flex;align-items:center;gap:10px;padding:10px 16px;border:1px solid #e4d7ca;border-radius:25px;background:#ffffff}.summary-value{font-size:22px;line-height:1;font-weight:700}.summary-label{font-size:12px;color:#746b63}
.schedule-group-title{font-size:13px;text-transform:uppercase;letter-spacing:2px;color:#746b63;margin:0 0 14px}.schedule-group-card .schedule-mosaic{display:grid;grid-template-columns:repeat(6,minmax(0,1fr));gap:12px}
.schedule-slot{height:116px;display:flex;flex-direction:column;align-items:center;justify-content:center;gap:12px;border:2px solid #e4d7ca;border-radius:22px 22px 7px 22px;box-shadow:0 3px 0 #eaded2}
.schedule-time{display:flex;justify-content:center;width:100%;font-size:30px;font-weight:700;line-height:1;letter-spacing:-1px;font-variant-numeric:tabular-nums;white-space:nowrap}.slot-caption{font-size:11px;line-height:1.1;text-align:center;max-width:100%;padding:3px 6px;background:#fffaf5;color:#252b35;border-radius:8px}
.schedule-regional .schedule-groups{display:grid;grid-template-columns:repeat(3,minmax(0,1fr));gap:16px}.schedule-regional .schedule-group-card{padding:14px;background:#ffffff;border:1px solid #e4d7ca;border-radius:18px;min-width:0}.schedule-regional .schedule-group-title{font-size:12px;margin-bottom:12px;letter-spacing:1px}
.schedule-regional .schedule-mosaic{grid-template-columns:repeat(4,minmax(0,1fr));gap:7px}.schedule-regional .schedule-slot{height:44px;gap:5px;border-width:1px;border-radius:9px 9px 3px 9px;box-shadow:0 2px 0 #eaded2}.schedule-regional .schedule-time{font-size:14px;letter-spacing:0}.schedule-regional .slot-caption{display:none}
.footer{margin-top:27px;padding-top:20px;border-top:1px solid #e4d7ca}.legend-swatch{width:22px;height:22px;border-radius:8px 8px 2px 8px}.note{color:#746b63}.updated{color:#746b63}"#,
        r#"<header class="hero"><div><p class="eyebrow">24 години · одна мозаїка</p><h1>{{group}}</h1><p class="region">{{region}}</p><p class="address">{{address}}</p></div><div class="hero-meta"><p class="hero-date">{{date}}</p><p class="hero-weekday">{{weekday}}</p></div></header>"#,
        "Кожна плитка — одна година; читайте зліва направо, рядок за рядком. Два кольори означають зміну стану о 30 хвилин. Пунктир — немає даних.",
        StatePalette {
            yes: "#dce9d8",
            yes_text: "#29442e",
            no: "#3d4b42",
            no_text: "#ffffff",
            maybe: "#f2d273",
            maybe_text: "#493a17",
            unknown: "#e5dfd8",
            unknown_text: "#736d66",
            border: "#d3c8bc",
        },
    )
}
