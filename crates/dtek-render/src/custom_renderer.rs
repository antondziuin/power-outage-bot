use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;

use chrono::{Datelike, TimeZone, Utc, Weekday};
use chrono_tz::Europe::Kyiv;
use ego_tree::{NodeId, NodeRef};
use regex::Regex;
use scraper::{Html, Node};
use serde_json::Value;

use crate::changes::{change_legend_html, compare_halves, half_change_classes, ScheduleDayChanges};
use crate::concept_renderer::ScheduleConceptHtmlRenderer;
use crate::error::Result;
use crate::icons::ScheduleStateIcons;
use crate::markup_renderer::{MarkupGroup, ScheduleMarkupRenderer};
use crate::styles::DEFAULT_CSS;
use crate::templates::ScheduleImageTemplates;
use crate::validator::{
    has_attr, inspect_document_root, parse_html_document, serialize_html_node,
    ScheduleHtmlTemplateValidator,
};

/// Reads "Група / час" by default; a template can split it into the native diagonal corner with CSS.
pub const STANDARD_CORNER_HEADER: &str = "<th class=\"schedule-corner\"><span class=\"schedule-corner-labels\">\
<span class=\"schedule-corner-group\">Група</span><span class=\"schedule-corner-separator\"> / </span>\
<span class=\"schedule-corner-time\">час</span></span></th>";

const UKRAINIAN_GENITIVE_MONTHS: [&str; 12] = [
    "січня",
    "лютого",
    "березня",
    "квітня",
    "травня",
    "червня",
    "липня",
    "серпня",
    "вересня",
    "жовтня",
    "листопада",
    "грудня",
];

/// Renders validated custom or preset static HTML templates with schedule facts, optional change marks,
/// icons, weekday strip, and low-specificity default CSS.
/// Mirrors `DTEK.TelegramChannelOutageBotWorker/Services/CustomScheduleHtmlRenderer.cs`.
pub struct CustomScheduleHtmlRenderer;

impl CustomScheduleHtmlRenderer {
    pub fn render(
        template_html: &str,
        schedule_json: &str,
        group_key: Option<&str>,
        day_epoch: i64,
        address_label: &str,
        changes: Option<&BTreeMap<String, ScheduleDayChanges>>,
    ) -> Result<String> {
        Self::render_with_intervals(
            template_html,
            schedule_json,
            group_key,
            day_epoch,
            address_label,
            changes,
            false,
        )
    }

    pub fn render_with_intervals(
        template_html: &str,
        schedule_json: &str,
        group_key: Option<&str>,
        day_epoch: i64,
        address_label: &str,
        changes: Option<&BTreeMap<String, ScheduleDayChanges>>,
        show_change_intervals: bool,
    ) -> Result<String> {
        let mut template =
            ScheduleImageTemplates::validate_and_normalize_custom_html(template_html)?;
        let layout = ScheduleHtmlTemplateValidator::get_layout(&template);

        let parsed_markup_dom: Option<(Html, NodeId)> = if layout == "markup" {
            let dom = parse_html_document(&template);
            let (_, html_root_id) = inspect_document_root(&dom);
            if let Some(root_node) = html_root_id.and_then(|id| dom.tree.get(id)) {
                if let Some(def_id) = find_markup_definition(root_node) {
                    let mut rebuilt = String::with_capacity(template.len());
                    rebuilt.push_str("<!doctype html>\n");
                    serialize_html_node(root_node, Some(def_id), &mut rebuilt);
                    template = rebuilt;
                    Some((dom, def_id))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let root: Value = serde_json::from_str(schedule_json)?;
        let preset = root.get("preset").unwrap_or(&Value::Null);
        let fact = root.get("fact").unwrap_or(&Value::Null);
        let day_key = day_epoch.to_string();
        let day = fact
            .get("data")
            .and_then(|d| d.get(&day_key))
            .unwrap_or(&Value::Null);

        let mut groups: Vec<String> = match day.as_object() {
            Some(obj) => {
                let mut names: Vec<String> = obj
                    .keys()
                    .filter(|name| is_gpv_key(name))
                    .cloned()
                    .collect();
                names.sort_by_key(|name| (group_major(name), group_minor(name)));
                names
            }
            None => Vec::new(),
        };
        if let Some(requested_group) = group_key {
            if groups.iter().any(|g| g == requested_group) {
                groups = vec![requested_group.to_owned()];
            } else {
                groups.clear();
            }
        }

        let entries = read_time_entries(preset);
        let mut states: HashMap<String, Vec<String>> = HashMap::with_capacity(groups.len());
        let mut halves_map: HashMap<String, Vec<String>> = HashMap::with_capacity(groups.len());
        for group in &groups {
            let group_obj = day.get(group).unwrap_or(&Value::Null);
            states.insert(group.clone(), read_hour_states(group_obj, &entries));
            halves_map.insert(group.clone(), read_half_hour_states(group_obj, &entries));
        }

        let kyiv_dt = Utc
            .timestamp_opt(day_epoch, 0)
            .single()
            .unwrap_or_else(Utc::now)
            .with_timezone(&Kyiv);
        let weekdays = build_weekdays(kyiv_dt.weekday());
        let sch_names = preset.get("sch_names").unwrap_or(&Value::Null);

        let mut markup = if let Some((ref dom, def_id)) = parsed_markup_dom {
            if groups.is_empty() {
                "<p class=\"schedule-empty\">Немає даних графіка на обрану дату.</p>".to_owned()
            } else if let Some(def_node) = dom.tree.get(def_id) {
                let markup_groups: Vec<MarkupGroup> = groups
                    .iter()
                    .map(|g| {
                        let raw_name = json_text(sch_names, g);
                        let trimmed = raw_name.trim();
                        let name = if trimmed.is_empty() {
                            format!("Група {}", group_label(g))
                        } else {
                            trimmed.to_owned()
                        };
                        MarkupGroup {
                            key: g.clone(),
                            name,
                            halves: halves_map
                                .get(g)
                                .cloned()
                                .unwrap_or_else(|| vec!["unknown".to_owned(); 48]),
                            changes: changes.and_then(|c| c.get(g)).cloned(),
                        }
                    })
                    .collect();
                ScheduleMarkupRenderer::build(
                    def_node,
                    &markup_groups,
                    group_key.is_some(),
                    &weekdays,
                )?
            } else {
                "<p class=\"schedule-empty\">Немає даних графіка на обрану дату.</p>".to_owned()
            }
        } else if matches!(
            layout,
            "clean" | "timeline" | "agenda" | "splitday" | "radial" | "mosaic"
        ) {
            ScheduleConceptHtmlRenderer::build(
                layout,
                &groups,
                &states,
                &halves_map,
                group_key.is_none(),
                changes,
                show_change_intervals,
            )
        } else if layout == "intervals" {
            build_intervals(&groups, &halves_map, sch_names, changes)
        } else {
            if group_key.is_none() {
                build_table(&groups, &states, layout, changes)
            } else {
                build_grid(&groups, &states, changes)
            }
        };
        markup.push_str(&change_legend(
            &groups,
            changes,
            show_change_intervals && layout != "clean",
        ));

        let date_str = format_ukrainian_date(kyiv_dt.day(), kyiv_dt.month(), kyiv_dt.year());
        let weekday_str = format_ukrainian_weekday(kyiv_dt.weekday()).to_owned();
        let region_str = json_text(&root, "regionAffiliation");
        let group_str = match group_key {
            None if root.get("selectedGroupsOnly").and_then(Value::as_bool) == Some(true) => {
                "Вибрані групи".to_owned()
            }
            None => "Усі групи".to_owned(),
            Some(g) => format!("Група {}", group_label(g)),
        };
        let updated_str = updated_at(&root, fact, preset);

        let mut values: HashMap<&str, String> = HashMap::with_capacity(6);
        values.insert("date", date_str);
        values.insert("weekday", weekday_str);
        values.insert("region", region_str);
        values.insert("group", group_str);
        values.insert("address", address_label.to_owned());
        values.insert("updatedAt", updated_str);

        // Exact C# substitution order:
        // 1. Built-in legend icon markers (while template holds only author-written markup)
        template = ScheduleStateIcons::replace_markers(&template);
        // 2. Built-in weekday strip marker
        let weekday_marker = format!(
            "<div {}=\"\"></div>",
            ScheduleHtmlTemplateValidator::WEEKDAYS_ATTRIBUTE
        );
        template = template.replace(&weekday_marker, &weekdays);
        // 3. Schedule body
        template = template.replace("{{schedule}}", &markup);
        // 4. Single metadata pass escaping HTML so placeholder-like values stay literal text
        if let Some(re) = META_FIELD_RE.as_ref() {
            template = re
                .replace_all(&template, |caps: &regex::Captures<'_>| {
                    let key = caps.get(1).map_or("", |m| m.as_str());
                    values.get(key).map_or_else(String::new, |v| html_encode(v))
                })
                .into_owned();
        }
        // 5. Inject low-specificity default stylesheet at start of <head>
        let style = format!("<style>{DEFAULT_CSS}</style>");
        if let Some(head_match) = HEAD_TAG_RE.as_ref().and_then(|re| re.find(&template)) {
            let idx = head_match.end();
            template.insert_str(idx, &style);
            Ok(template)
        } else if let Some(body_re) = BODY_TAG_RE.as_ref() {
            let replacement = format!("<head>{style}</head><body");
            Ok(body_re
                .replace(&template, replacement.as_str())
                .into_owned())
        } else {
            Ok(template)
        }
    }

    /// Reads every group's 48 half-hour states for `day_epoch` from a schedule JSON string.
    pub fn read_day_halves(
        schedule_json: &str,
        day_epoch: i64,
        group_key: Option<&str>,
    ) -> Result<BTreeMap<String, Vec<String>>> {
        let root: Value = serde_json::from_str(schedule_json)?;
        Ok(read_day_halves_value(&root, day_epoch, group_key))
    }

    /// Computes per-group [`ScheduleDayChanges`] between two complete schedule JSON snapshots for `day_epoch`.
    pub fn changes_from_schedules(
        previous_json: &str,
        current_json: &str,
        day_epoch: i64,
    ) -> Result<BTreeMap<String, ScheduleDayChanges>> {
        let before = Self::read_day_halves(previous_json, day_epoch, None)?;
        let now = Self::read_day_halves(current_json, day_epoch, None)?;
        let mut result = BTreeMap::new();
        for (group, halves) in now {
            if let Some(prev) = before.get(&group) {
                if let Some(changes) = compare_halves(prev, &halves, None) {
                    result.insert(group, changes);
                }
            }
        }
        Ok(result)
    }
}

pub(crate) fn read_day_halves_value(
    schedule: &Value,
    day_epoch: i64,
    group_key: Option<&str>,
) -> BTreeMap<String, Vec<String>> {
    let mut result = BTreeMap::new();
    let day_key = day_epoch.to_string();
    let Some(day) = schedule
        .get("fact")
        .and_then(|f| f.get("data"))
        .and_then(|d| d.get(&day_key))
        .and_then(Value::as_object)
    else {
        return result;
    };
    let entries = read_time_entries(schedule.get("preset").unwrap_or(&Value::Null));
    for (name, val) in day {
        if val.is_object() && group_key.is_none_or(|k| k == name) {
            result.insert(name.clone(), read_half_hour_states(val, &entries));
        }
    }
    result
}

fn find_markup_definition(node: NodeRef<'_, Node>) -> Option<NodeId> {
    if has_attr(node, ScheduleHtmlTemplateValidator::MARKUP_ATTRIBUTE) {
        return Some(node.id());
    }
    for child in node.children() {
        if let Some(found) = find_markup_definition(child) {
            return Some(found);
        }
    }
    None
}

/// Formats Ukrainian genitive date `"d MMMM yyyy"` (e.g. `"9 листопада 2026"`).
#[must_use]
pub fn format_ukrainian_date(day: u32, month: u32, year: i32) -> String {
    let month_name = month
        .checked_sub(1)
        .and_then(|idx| UKRAINIAN_GENITIVE_MONTHS.get(idx as usize))
        .copied()
        .unwrap_or("");
    format!("{day} {month_name} {year}")
}

/// Formats lowercase Ukrainian weekday matching `.NET` ICU `uk-UA` (Friday uses `U+02BC`).
#[must_use]
pub fn format_ukrainian_weekday(weekday: Weekday) -> &'static str {
    match weekday {
        Weekday::Mon => "понеділок",
        Weekday::Tue => "вівторок",
        Weekday::Wed => "середа",
        Weekday::Thu => "четвер",
        Weekday::Fri => "п\u{02BC}ятниця",
        Weekday::Sat => "субота",
        Weekday::Sun => "неділя",
    }
}

/// Builds the 7-day weekday strip with the shown day marked `is-active`.
#[must_use]
pub fn build_weekdays(shown: Weekday) -> String {
    let active = shown.num_days_from_monday() as usize;
    let labels = ["Пн", "Вт", "Ср", "Чт", "Пт", "Сб", "Нд"];
    let mut result = String::from("<div class=\"schedule-weekdays\">");
    for (index, label) in labels.iter().enumerate() {
        result.push_str("<span class=\"schedule-weekday");
        if index == active {
            result.push_str(" is-active");
        }
        result.push_str("\">");
        result.push_str(label);
        result.push_str("</span>");
    }
    result.push_str("</div>");
    result
}

/// One hour's change CSS classes from a group's [`ScheduleDayChanges`].
#[must_use]
pub fn hour_change(changes: Option<&ScheduleDayChanges>, hour: usize) -> String {
    let Some(day) = changes else {
        return String::new();
    };
    let first = day.changes.get(hour * 2).map_or("", String::as_str);
    let second = day.changes.get(hour * 2 + 1).map_or("", String::as_str);
    half_change_classes(first, second, None)
}

fn change_legend(
    groups: &[String],
    changes: Option<&BTreeMap<String, ScheduleDayChanges>>,
    list: bool,
) -> String {
    let Some(changes) = changes else {
        return String::new();
    };
    let mut kinds = BTreeSet::new();
    for group in groups {
        if let Some(day) = changes.get(group) {
            for ch in &day.changes {
                if !ch.is_empty() {
                    kinds.insert(ch.clone());
                }
            }
        }
    }
    let mut html = change_legend_html(&kinds);
    if list {
        for group in groups {
            if let Some(day) = changes.get(group) {
                let ranges = crate::changes::change_ranges(&day.changes);
                if ranges.is_empty() {
                    continue;
                }
                html.push_str("<div class=\"delta-row\">");
                if groups.len() > 1 {
                    html.push_str(&format!(
                        "<strong>{}</strong>",
                        html_encode(group_label(group))
                    ));
                }
                html.push_str(&ranges);
                html.push_str("</div>");
            }
        }
    }
    html
}

fn updated_at(root: &Value, fact: &Value, preset: &Value) -> String {
    for (obj, name) in [
        (fact, "update"),
        (preset, "updateFact"),
        (preset, "update"),
        (root, "updateTimestamp"),
    ] {
        if let Some(val) = obj.get(name) {
            let candidate = match val {
                Value::String(s) => s.trim().to_owned(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            };
            if !candidate.is_empty() {
                return candidate;
            }
        }
    }
    String::new()
}

fn build_grid(
    groups: &[String],
    states: &HashMap<String, Vec<String>>,
    changes: Option<&BTreeMap<String, ScheduleDayChanges>>,
) -> String {
    let Some(first_group) = groups.first() else {
        return "<p class=\"schedule-empty\">Немає даних графіка на обрану дату.</p>".to_owned();
    };
    let mut result = String::from("<div class=\"schedule-grid\">");
    let day_changes = changes.and_then(|c| c.get(first_group));
    let group_states = states.get(first_group);
    for hour in 0..24 {
        let state = group_states
            .and_then(|v| v.get(hour))
            .map_or("unknown", String::as_str);
        let ch = hour_change(day_changes, hour);
        result.push_str(&slot_html(hour, state, None, None, false, &ch));
    }
    result.push_str("</div>");
    result
}

fn build_table(
    groups: &[String],
    states: &HashMap<String, Vec<String>>,
    layout: &str,
    changes: Option<&BTreeMap<String, ScheduleDayChanges>>,
) -> String {
    if groups.is_empty() {
        return "<p class=\"schedule-empty\">Немає даних графіка на обрану дату.</p>".to_owned();
    }
    let mut result = String::from("<table class=\"schedule-table\"><thead><tr>");
    if layout == "standard" {
        result.push_str(STANDARD_CORNER_HEADER);
        for hour in 0..24 {
            result.push_str(&format!(
                "<th scope=\"col\" class=\"schedule-hour\">{hour:02}:00</th>"
            ));
        }
        result.push_str("</tr></thead><tbody>");
        for group in groups {
            result.push_str(
                "<tr><th scope=\"row\" class=\"schedule-group\"><span class=\"schedule-group-prefix\">Група </span>",
            );
            result.push_str(&html_encode(group_label(group)));
            result.push_str("</th>");
            let day_changes = changes.and_then(|c| c.get(group));
            let group_states = states.get(group);
            for hour in 0..24 {
                let state = group_states
                    .and_then(|v| v.get(hour))
                    .map_or("unknown", String::as_str);
                let ch = hour_change(day_changes, hour);
                result.push_str("<td>");
                result.push_str(&slot_html(hour, state, None, None, false, &ch));
                result.push_str("</td>");
            }
            result.push_str("</tr>");
        }
    } else {
        for group in groups {
            result.push_str("<th scope=\"col\" class=\"schedule-group\">");
            result.push_str(&html_encode(group_label(group)));
            result.push_str("</th>");
        }
        result.push_str("</tr></thead><tbody>");
        for hour in 0..24 {
            result.push_str("<tr>");
            for group in groups {
                let state = states
                    .get(group)
                    .and_then(|v| v.get(hour))
                    .map_or("unknown", String::as_str);
                let ch = hour_change(changes.and_then(|c| c.get(group)), hour);
                result.push_str("<td>");
                result.push_str(&slot_html(hour, state, None, None, false, &ch));
                result.push_str("</td>");
            }
            result.push_str("</tr>");
        }
    }
    result.push_str("</tbody></table>");
    result
}

/// Kyiv Digital intervals table: half-hour columns under hour headers, merged runs for `no`/`maybe`.
#[must_use]
pub fn build_intervals(
    groups: &[String],
    halves: &HashMap<String, Vec<String>>,
    names: &Value,
    changes: Option<&BTreeMap<String, ScheduleDayChanges>>,
) -> String {
    if groups.is_empty() {
        return "<p class=\"schedule-empty\">Немає даних графіка на обрану дату.</p>".to_owned();
    }
    let mut result =
        String::from("<table class=\"schedule-table schedule-interval-table\"><thead><tr>");
    result.push_str(STANDARD_CORNER_HEADER);
    for hour in 0..24 {
        result.push_str(&format!(
            "<th scope=\"col\" class=\"schedule-hour\" colspan=\"2\">{hour:02}-{:02}</th>",
            hour + 1
        ));
    }
    result.push_str("</tr></thead><tbody>");
    let empty_halves = vec!["unknown".to_owned(); 48];
    for group in groups {
        let raw_name = json_text(names, group);
        let trimmed = raw_name.trim();
        result.push_str("<tr><th scope=\"row\" class=\"schedule-group\">");
        if trimmed.is_empty() {
            result.push_str("<span class=\"schedule-group-prefix\">Група </span>");
            result.push_str(&html_encode(group_label(group)));
        } else {
            result.push_str(&html_encode(trimmed));
        }
        result.push_str("</th>");
        let group_halves = halves
            .get(group)
            .map_or(empty_halves.as_slice(), Vec::as_slice);
        let group_changes = changes
            .and_then(|c| c.get(group))
            .map(|d| d.changes.as_slice());
        append_interval_row(&mut result, group_halves, group_changes);
        result.push_str("</tr>");
    }
    result.push_str("</tbody></table>");
    result
}

pub fn append_interval_row(result: &mut String, halves: &[String], changes: Option<&[String]>) {
    let change_at =
        |half: usize| -> &str { changes.and_then(|c| c.get(half)).map_or("", String::as_str) };
    let mut start = 0usize;
    while start < 48 {
        let state = halves.get(start).map_or("unknown", String::as_str);
        let mut end = start + 1;
        if matches!(state, "no" | "maybe") {
            while end < 48 && halves.get(end).map_or("unknown", String::as_str) == state {
                end += 1;
            }
            let span = end - start;
            let parts = change_parts(start, end, change_at);
            let uniform = match parts.as_slice() {
                [(0, to, ch)] if *to == span => ch.as_str(),
                _ => "",
            };
            let (text, size) = interval_label(start, end, None);
            result.push_str(&format!(
                "<td colspan=\"{span}\" class=\"schedule-interval schedule-state-{state}"
            ));
            if !size.is_empty() {
                result.push(' ');
                result.push_str(size);
            }
            if !uniform.is_empty() {
                result.push_str(" schedule-change-");
                result.push_str(uniform);
            }
            result.push_str("\" title=\"");
            result.push_str(if state == "no" {
                "Немає світла "
            } else {
                "Можливе відключення "
            });
            result.push_str(&half_time(start));
            result.push('–');
            result.push_str(&half_time(end));
            result.push_str("\">");

            if parts.is_empty() || !uniform.is_empty() {
                if !text.is_empty() {
                    result.push_str("<span class=\"schedule-interval-time\">");
                    result.push_str(&text);
                    result.push_str("</span>");
                }
            } else {
                result.push_str(&format!(
                    "<div class=\"schedule-interval-body\" style=\"grid-template-columns:repeat({span},minmax(0,1fr))\">"
                ));
                for (from, to, kind) in &parts {
                    result.push_str(&format!(
                        "<span class=\"schedule-interval-part schedule-change-{kind}\" style=\"grid-column:{} / span {}\"></span>",
                        from + 1,
                        to - from
                    ));
                }
                let (from, room) = label_room(span, &parts);
                let (placed, placed_size) = interval_label(start, end, Some(room));
                if !placed.is_empty() {
                    result.push_str("<span class=\"schedule-interval-time");
                    if !placed_size.is_empty() {
                        result.push(' ');
                        result.push_str(placed_size);
                    }
                    result.push_str(&format!(
                        "\" style=\"grid-column:{} / span {room}\">{placed}</span>",
                        from + 1
                    ));
                }
                result.push_str("</div>");
            }
            result.push_str("</td>");
        } else {
            let ch = change_at(start);
            if !ch.is_empty() {
                while end < 48
                    && halves.get(end).map_or("unknown", String::as_str) == state
                    && change_at(end) == ch
                {
                    end += 1;
                }
            }
            result.push_str("<td");
            if end - start > 1 {
                result.push_str(&format!(" colspan=\"{}\"", end - start));
            }
            result.push_str(" class=\"schedule-interval-gap schedule-state-");
            result.push_str(if state == "unknown" { "unknown" } else { "yes" });
            if end % 2 == 0 {
                result.push_str(" is-hour-end");
            }
            if !ch.is_empty() {
                result.push_str(" schedule-change-");
                result.push_str(ch);
            }
            result.push_str("\"></td>");
        }
        start = end;
    }
}

fn change_parts<'a>(
    start: usize,
    end: usize,
    change_at: impl Fn(usize) -> &'a str,
) -> Vec<(usize, usize, String)> {
    let mut parts = Vec::new();
    let mut half = start;
    while half < end {
        let kind = change_at(half);
        let mut next = half + 1;
        while next < end && change_at(next) == kind {
            next += 1;
        }
        if !kind.is_empty() {
            parts.push((half - start, next - start, kind.to_owned()));
        }
        half = next;
    }
    parts
}

/// Computes label placement inside a partially-changed interval run so text never crosses a mark edge.
#[must_use]
pub fn label_room(span: usize, parts: &[(usize, usize, String)]) -> (usize, usize) {
    let mut edges: Vec<usize> = parts
        .iter()
        .flat_map(|(from, to, _)| [*from, *to])
        .filter(|&edge| edge > 0 && edge < span)
        .collect();
    edges.sort_unstable();
    edges.dedup();

    let needed = if span >= 6 {
        6
    } else if span >= 4 {
        4
    } else {
        span
    };
    let low = (span as f64 - needed as f64) / 2.0;
    if !edges
        .iter()
        .any(|&edge| (edge as f64) > low && (edge as f64) < low + (needed as f64))
    {
        return (0, span);
    }

    let mut bounds = Vec::with_capacity(edges.len() + 2);
    bounds.push(0);
    bounds.extend_from_slice(&edges);
    bounds.push(span);

    let mut pieces: Vec<(usize, usize, bool)> = bounds
        .windows(2)
        .filter_map(|w| {
            let from = *w.first()?;
            let to = *w.get(1)?;
            let marked = parts.iter().any(|(pf, pt, _)| *pf <= from && *pt >= to);
            Some((from, to - from, marked))
        })
        .collect();

    pieces.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.0.cmp(&b.0))
    });

    pieces.first().map_or((0, span), |p| (p.0, p.1))
}

/// Formats an interval's label text and CSS size class based on available half-hour width.
#[must_use]
pub fn interval_label(start: usize, end: usize, room: Option<usize>) -> (String, &'static str) {
    let full = format!("{}–{}", half_time(start), half_time(end));
    let brief = format!("{}–{}", short_half_time(start), short_half_time(end));
    match room.unwrap_or(end - start) {
        6.. => (full, ""),
        4..=5 => (full, "is-small"),
        3 => (brief, "is-small"),
        2 if start % 2 == 0 && end % 2 == 0 => (brief, "is-tiny"),
        _ => (String::new(), ""),
    }
}

fn half_time(half: usize) -> String {
    format!(
        "{:02}:{}",
        half / 2,
        if half % 2 == 0 { "00" } else { "30" }
    )
}

fn short_half_time(half: usize) -> String {
    if half % 2 == 0 {
        format!("{:02}", half / 2)
    } else {
        half_time(half)
    }
}

/// Emits a single `.schedule-slot` element with its hidden SVG state icon and optional caption/title/change.
#[must_use]
pub fn slot_html(
    hour: usize,
    state: &str,
    caption: Option<&str>,
    title: Option<&str>,
    force_split: bool,
    change: &str,
) -> String {
    let label = format!("{hour:02}");
    let split = force_split
        || matches!(
            state,
            "first" | "second" | "mfirst" | "msecond" | "nmfirst" | "nmsecond"
        );
    let mut out = String::with_capacity(256);
    out.push_str("<div class=\"schedule-slot schedule-state-");
    out.push_str(state);
    if !change.is_empty() {
        out.push(' ');
        out.push_str(change);
    }
    out.push('"');
    if let Some(t) = title {
        out.push_str(" title=\"");
        out.push_str(&html_encode(t));
        out.push('"');
    }
    out.push('>');
    out.push_str(&ScheduleStateIcons::for_state(state));
    out.push_str("<span class=\"schedule-time\">");
    if split {
        out.push_str("<span class=\"schedule-time-half-left\">");
        out.push_str(&label);
        out.push_str(":</span><span class=\"schedule-time-half-right\">00</span>");
    } else {
        out.push_str(&label);
        out.push_str(":00");
    }
    out.push_str("</span>");
    if let Some(cap) = caption {
        out.push_str("<span class=\"slot-caption\">");
        out.push_str(&html_encode(cap));
        out.push_str("</span>");
    }
    out.push_str("</div>");
    out
}

fn read_time_entries(preset: &Value) -> Vec<(String, usize)> {
    static START_TIME_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"\A([0-9]{1,2})(?::([0-5][0-9]))?").ok());

    let Some(tz) = preset.get("time_zone").and_then(Value::as_object) else {
        return (0..24).map(|h| ((h + 1).to_string(), h * 60)).collect();
    };
    let mut entries = Vec::with_capacity(tz.len());
    for (key, val) in tz {
        let strings: Vec<&str> = val
            .as_array()
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let chosen = match strings.get(1).copied() {
            Some(s) if !s.trim().is_empty() => s,
            _ => strings.first().copied().unwrap_or(""),
        };
        if let Some(caps) = START_TIME_RE.as_ref().and_then(|re| re.captures(chosen)) {
            let h: usize = caps
                .get(1)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(usize::MAX);
            let m: usize = caps
                .get(2)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(0);
            if let Some(total) = h.checked_mul(60).and_then(|v| v.checked_add(m)) {
                if total < 1440 {
                    entries.push((key.clone(), total));
                }
            }
        }
    }
    entries.sort_by_key(|(_, start)| *start);
    entries
}

fn read_half_hour_states(schedule: &Value, entries: &[(String, usize)]) -> Vec<String> {
    let mut result = vec!["unknown".to_owned(); 48];
    let half_hourly = entries.iter().any(|(_, start)| start % 60 == 30);
    for hour in 0..24 {
        let mut first_key: Option<&str> = None;
        let mut second_key: Option<&str> = None;
        for (key, start) in entries {
            if start / 60 == hour {
                if start % 60 == 0 && first_key.is_none() {
                    first_key = Some(key.as_str());
                } else if start % 60 == 30 && second_key.is_none() {
                    second_key = Some(key.as_str());
                }
            }
        }
        if first_key.is_none() && second_key.is_none() {
            continue;
        }
        let state = first_key.map_or("unknown", |k| normalize_state(&json_text(schedule, k)));
        if half_hourly {
            if let Some(slot) = result.get_mut(hour * 2) {
                *slot = merged_state(state).to_owned();
            }
            let second_state = second_key.map_or("unknown", |k| {
                merged_state(normalize_state(&json_text(schedule, k)))
            });
            if let Some(slot) = result.get_mut(hour * 2 + 1) {
                *slot = second_state.to_owned();
            }
        } else {
            let (s1, s2) = match state {
                "first" => ("no", "yes"),
                "second" => ("yes", "no"),
                "mfirst" => ("maybe", "yes"),
                "msecond" => ("yes", "maybe"),
                "nmfirst" => ("no", "maybe"),
                "nmsecond" => ("maybe", "no"),
                other => (other, other),
            };
            if let Some(slot) = result.get_mut(hour * 2) {
                *slot = s1.to_owned();
            }
            if let Some(slot) = result.get_mut(hour * 2 + 1) {
                *slot = s2.to_owned();
            }
        }
    }
    result
}

fn read_hour_states(schedule: &Value, entries: &[(String, usize)]) -> Vec<String> {
    let mut result = vec!["unknown".to_owned(); 24];
    let half_hourly = entries.iter().any(|(_, start)| start % 60 == 30);
    for hour in 0..24 {
        let mut first_key: Option<&str> = None;
        let mut second_key: Option<&str> = None;
        for (key, start) in entries {
            if start / 60 == hour {
                if start % 60 == 0 && first_key.is_none() {
                    first_key = Some(key.as_str());
                } else if start % 60 == 30 && second_key.is_none() {
                    second_key = Some(key.as_str());
                }
            }
        }
        if first_key.is_none() && second_key.is_none() {
            continue;
        }
        let first_state = first_key.map_or("unknown", |k| normalize_state(&json_text(schedule, k)));
        let combined = if half_hourly {
            let second_state =
                second_key.map_or("unknown", |k| normalize_state(&json_text(schedule, k)));
            merge_states(first_state, second_state)
        } else {
            first_state
        };
        if let Some(slot) = result.get_mut(hour) {
            *slot = combined.to_owned();
        }
    }
    result
}

/// Merges two half-hour states into a single hourly state token (`first`, `second`, `mfirst`, etc.).
#[must_use]
pub fn merge_states(first: &str, second: &str) -> &'static str {
    let f = merged_state(first);
    let s = merged_state(second);
    match (f, s) {
        ("no", "yes") => "first",
        ("yes", "no") => "second",
        ("maybe", "yes") => "mfirst",
        ("yes", "maybe") => "msecond",
        ("no", "maybe") => "nmfirst",
        ("maybe", "no") => "nmsecond",
        (a, b) if a == b => a,
        _ => "unknown",
    }
}

fn merged_state(state: &str) -> &'static str {
    match state {
        "first" | "second" | "no" => "no",
        "mfirst" | "msecond" | "maybe" => "maybe",
        "yes" => "yes",
        _ => "unknown",
    }
}

fn normalize_state(state: &str) -> &'static str {
    match state {
        "yes" => "yes",
        "no" => "no",
        "maybe" => "maybe",
        "first" => "first",
        "second" => "second",
        "mfirst" => "mfirst",
        "msecond" => "msecond",
        "nmfirst" => "nmfirst",
        "nmsecond" => "nmsecond",
        _ => "unknown",
    }
}

fn is_gpv_key(name: &str) -> bool {
    static GPV_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\AGPV\d+\.\d+\z").ok());
    dtek_core::regions::is_whole_queue(name) || GPV_RE.as_ref().is_some_and(|re| re.is_match(name))
}

fn group_major(group: &str) -> i32 {
    group
        .strip_prefix("GPV")
        .and_then(|rest| rest.split('.').next())
        .and_then(|part| part.parse::<i32>().ok())
        .unwrap_or(i32::MAX)
}

fn group_minor(group: &str) -> i32 {
    group
        .split_once('.')
        .and_then(|(_, minor)| minor.parse::<i32>().ok())
        .unwrap_or(i32::MAX)
}

fn group_label(key: &str) -> &str {
    key.strip_prefix("GPV").unwrap_or(key)
}

fn json_text(obj: &Value, name: &str) -> String {
    obj.get(name)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

/// HTML-encodes text matching .NET `WebUtility.HtmlEncode` (`&`, `<`, `>`, `"`, `'`).
#[must_use]
pub fn html_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

static META_FIELD_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\{\{(date|weekday|region|group|address|updatedAt)\}\}").ok());
static HEAD_TAG_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)<head\b[^>]*>").ok());
static BODY_TAG_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)<body\b").ok());
