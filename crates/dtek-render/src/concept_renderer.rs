use std::collections::{BTreeMap, HashMap};

use crate::changes::ScheduleDayChanges;
use crate::custom_renderer::{hour_change, html_encode, slot_html};

/// Trusted markup generator for the fixed visual concept layouts (`timeline`, `agenda`,
/// `splitday`, `radial`, `mosaic`).
/// Mirrors `DTEK.TelegramChannelOutageBotWorker/Services/ScheduleConceptHtmlRenderer.cs`.
pub struct ScheduleConceptHtmlRenderer;

impl ScheduleConceptHtmlRenderer {
    #[must_use]
    pub fn build(
        layout: &str,
        groups: &[String],
        hours: &HashMap<String, Vec<String>>,
        halves: &HashMap<String, Vec<String>>,
        regional: bool,
        changes: Option<&BTreeMap<String, ScheduleDayChanges>>,
        show_change_intervals: bool,
    ) -> String {
        if groups.is_empty() {
            return "<p class=\"schedule-empty\">Немає даних графіка на обрану дату.</p>"
                .to_owned();
        }
        let mut result = String::with_capacity(4096);
        result.push_str("<div class=\"schedule-concept schedule-");
        result.push_str(layout);
        result.push_str(if regional {
            " schedule-regional\">"
        } else {
            " schedule-individual\">"
        });
        if !regional && layout != "clean" {
            if let Some(first_group) = groups.first() {
                if let Some(group_halves) = halves.get(first_group) {
                    append_summary(&mut result, group_halves);
                }
            }
        }
        result.push_str("<div class=\"schedule-groups\">");
        let empty_hours = vec!["unknown".to_owned(); 24];
        let empty_halves = vec!["unknown".to_owned(); 48];
        for group in groups {
            let label = group.strip_prefix("GPV").unwrap_or(group.as_str());
            result.push_str(
                "<section class=\"schedule-group-card\"><h2 class=\"schedule-group-title\">",
            );
            if layout != "clean" {
                result.push_str("Група ");
            }
            result.push_str(&html_encode(label));
            result.push_str("</h2>");

            let group_hours = hours
                .get(group)
                .map_or(empty_hours.as_slice(), Vec::as_slice);
            let group_halves = halves
                .get(group)
                .map_or(empty_halves.as_slice(), Vec::as_slice);
            let day_changes = changes.and_then(|map| map.get(group));
            let changes_slice = day_changes.map(|c| c.changes.as_slice());

            match layout {
                "clean" => append_clean(
                    &mut result,
                    group_halves,
                    changes_slice,
                    show_change_intervals,
                ),
                "timeline" => append_timeline(&mut result, group_halves, !regional, changes_slice),
                "agenda" => append_intervals(&mut result, group_halves, changes_slice),
                "splitday" => append_dayparts(&mut result, group_hours, group_halves, day_changes),
                "radial" => append_radial(&mut result, group_halves, changes_slice),
                "mosaic" => {
                    result.push_str("<div class=\"schedule-mosaic\">");
                    for hour in 0..24 {
                        let st = group_hours.get(hour).map_or("unknown", String::as_str);
                        append_slot(&mut result, hour, st, group_halves, true, day_changes);
                    }
                    result.push_str("</div>");
                }
                _ => {}
            }
            result.push_str("</section>");
        }
        result.push_str("</div></div>");
        result
    }
}

fn append_summary(result: &mut String, halves: &[String]) {
    result.push_str("<div class=\"schedule-summary\">");
    for state in ["yes", "no", "maybe", "unknown"] {
        let count = halves.iter().filter(|s| s.as_str() == state).count();
        result.push_str("<div class=\"summary-item summary-");
        result.push_str(state);
        result.push_str("\"><strong class=\"summary-value\">");
        result.push_str(&duration_concept(count * 30));
        result.push_str("</strong><span class=\"summary-label\">");
        result.push_str(state_label(state));
        result.push_str("</span></div>");
    }
    result.push_str("</div>");
}

fn append_clean(
    out: &mut String,
    halves: &[String],
    changes: Option<&[String]>,
    show_change_intervals: bool,
) {
    out.push_str("<div><div class=\"timeline-track\">");
    for (i, state) in halves.iter().take(48).enumerate() {
        append_segment(
            out,
            i,
            state,
            changes.and_then(|d| d.get(i)).map(String::as_str),
        );
    }
    out.push_str("</div><div class=\"clean-times\">");
    let diff = changes
        .filter(|_| show_change_intervals)
        .map(crate::changes::change_ranges)
        .unwrap_or_default();
    if diff.is_empty() {
        let mut start = 0;
        let mut empty = true;
        while start < 48 {
            let state = halves.get(start).map_or("unknown", String::as_str);
            let mut end = start + 1;
            while end < 48 && halves.get(end).map_or("unknown", String::as_str) == state {
                end += 1;
            }
            if state != "yes" {
                empty = false;
                let (class, label) = match state {
                    "no" => ("off", ""),
                    "maybe" => ("maybe", "Можливо "),
                    _ => ("unknown", "Немає даних "),
                };
                out.push_str(&format!(
                    "<span class=\"{class}\">{label}{}–{}</span>",
                    time_hm(start * 30),
                    time_hm(end * 30)
                ));
            }
            start = end;
        }
        if empty {
            out.push_str("Без відключень");
        }
    } else {
        out.push_str(&diff);
    }
    out.push_str("</div></div>");
}

fn append_timeline(
    result: &mut String,
    halves: &[String],
    detailed: bool,
    changes: Option<&[String]>,
) {
    result.push_str("<div class=\"schedule-timeline\"><div class=\"timeline-axis\">");
    for hour in [0usize, 6, 12, 18, 24] {
        result.push_str("<span>");
        result.push_str(&time_hm(hour * 60));
        result.push_str("</span>");
    }
    result.push_str("</div><div class=\"timeline-track\">");
    for half in 0..48 {
        let state = halves.get(half).map_or("unknown", String::as_str);
        let ch = changes.and_then(|c| c.get(half)).map(String::as_str);
        append_segment(result, half, state, ch);
    }
    result.push_str("</div></div>");
    if !detailed {
        return;
    }
    result.push_str("<div class=\"timeline-hours\">");
    for hour in 0..24 {
        result.push_str("<div class=\"timeline-hour\"><span class=\"hour-label\">");
        result.push_str(&time_hm(hour * 60));
        result.push_str("</span><div class=\"hour-track\">");
        let h1 = hour * 2;
        let h2 = hour * 2 + 1;
        append_segment(
            result,
            h1,
            halves.get(h1).map_or("unknown", String::as_str),
            changes.and_then(|c| c.get(h1)).map(String::as_str),
        );
        append_segment(
            result,
            h2,
            halves.get(h2).map_or("unknown", String::as_str),
            changes.and_then(|c| c.get(h2)).map(String::as_str),
        );
        result.push_str("</div></div>");
    }
    result.push_str("</div>");
}

fn append_segment(result: &mut String, half: usize, state: &str, change: Option<&str>) {
    result.push_str("<span class=\"schedule-segment schedule-state-");
    result.push_str(state);
    result.push_str(&change_class(change));
    result.push_str("\" title=\"");
    result.push_str(&time_hm(half * 30));
    result.push('–');
    result.push_str(&time_hm((half + 1) * 30));
    result.push_str(" · ");
    result.push_str(state_label(state));
    result.push_str("\"><span class=\"segment-label\">");
    result.push_str(&time_hm(half * 30));
    result.push_str("</span></span>");
}

fn append_intervals(result: &mut String, halves: &[String], changes: Option<&[String]>) {
    result.push_str("<div class=\"schedule-intervals\">");
    let mut start = 0usize;
    while start < 48 {
        let start_state = halves.get(start).map_or("unknown", String::as_str);
        let start_change = changes.and_then(|c| c.get(start)).map(String::as_str);
        let mut end = start + 1;
        while end < 48 {
            let next_state = halves.get(end).map_or("unknown", String::as_str);
            let next_change = changes.and_then(|c| c.get(end)).map(String::as_str);
            if next_state == start_state && next_change == start_change {
                end += 1;
            } else {
                break;
            }
        }
        result.push_str("<div class=\"schedule-interval schedule-state-");
        result.push_str(start_state);
        result.push_str(&change_class(start_change));
        result.push_str("\"><strong class=\"interval-range\">");
        result.push_str(&time_hm(start * 30));
        result.push('–');
        result.push_str(&time_hm(end * 30));
        result.push_str("</strong><span class=\"interval-label\">");
        result.push_str(state_label(start_state));
        result.push_str("</span><span class=\"interval-duration\">");
        result.push_str(&duration_concept((end - start) * 30));
        result.push_str("</span></div>");
        start = end;
    }
    result.push_str("</div>");
}

fn append_dayparts(
    result: &mut String,
    hours: &[String],
    halves: &[String],
    changes: Option<&ScheduleDayChanges>,
) {
    result.push_str("<div class=\"schedule-halves\">");
    for part in 0..2 {
        result.push_str("<section class=\"schedule-daypart\"><h3 class=\"daypart-title\">");
        result.push_str(&time_hm(part * 720));
        result.push('–');
        result.push_str(&time_hm((part + 1) * 720));
        result.push_str("</h3><div class=\"daypart-grid\">");
        for hour in (part * 12)..((part + 1) * 12) {
            let st = hours.get(hour).map_or("unknown", String::as_str);
            append_slot(result, hour, st, halves, false, changes);
        }
        result.push_str("</div></section>");
    }
    result.push_str("</div>");
}

fn append_radial(result: &mut String, halves: &[String], changes: Option<&[String]>) {
    // Generated entirely after template validation; user-uploaded SVG remains forbidden.
    result.push_str("<div class=\"schedule-radial-chart\"><svg class=\"radial-dial\" xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 700 700\" role=\"img\" aria-label=\"Доба за годинниковою стрілкою: внутрішнє кільце 00:00–12:00, зовнішнє 12:00–24:00. Кожен сектор — 30 хвилин.\">");
    append_radial_ring(
        result,
        halves,
        RadialRingSpec {
            offset: 0,
            inner_radius: 180.0,
            outer_radius: 224.0,
            label_radius: 156.0,
            name: "inner",
        },
        changes,
    );
    append_radial_ring(
        result,
        halves,
        RadialRingSpec {
            offset: 24,
            inner_radius: 260.0,
            outer_radius: 300.0,
            label_radius: 326.0,
            name: "outer",
        },
        changes,
    );
    result.push_str("<text class=\"radial-center-value\" x=\"350\" y=\"335\" text-anchor=\"middle\" dominant-baseline=\"central\" font-family=\"Arial,sans-serif\" font-size=\"68\" font-weight=\"700\" fill=\"var(--radial-label,#19304c)\">24</text>");
    result.push_str("<text class=\"radial-center-label\" x=\"350\" y=\"383\" text-anchor=\"middle\" dominant-baseline=\"central\" font-family=\"Arial,sans-serif\" font-size=\"22\" fill=\"var(--radial-label,#19304c)\">години</text></svg></div>");
}

struct RadialRingSpec {
    offset: usize,
    inner_radius: f64,
    outer_radius: f64,
    label_radius: f64,
    name: &'static str,
}

fn append_radial_ring(
    result: &mut String,
    halves: &[String],
    spec: RadialRingSpec,
    changes: Option<&[String]>,
) {
    let RadialRingSpec {
        offset,
        inner_radius,
        outer_radius,
        label_radius,
        name,
    } = spec;
    result.push_str("<g class=\"radial-ring radial-ring-");
    result.push_str(name);
    result.push_str("\">");

    let outer_r_str = format_svg_number(outer_radius);
    let inner_r_str = format_svg_number(inner_radius);

    for index in 0..24 {
        let state = halves.get(offset + index).map_or("unknown", String::as_str);
        let start = (index as f64) * 15.0 + 0.55;
        let end = ((index + 1) as f64) * 15.0 - 0.55;
        let path = format!(
            "M{} A{},{} 0 0 1 {} L{} A{},{} 0 0 0 {} Z",
            radial_point(outer_radius, start),
            outer_r_str,
            outer_r_str,
            radial_point(outer_radius, end),
            radial_point(inner_radius, end),
            inner_r_str,
            inner_r_str,
            radial_point(inner_radius, start),
        );
        let fill = match state {
            "yes" => "#d9f1fc",
            "no" => "#a03946",
            "maybe" => "#f2cb78",
            _ => "#d9e1e9",
        };
        let stroke = if state == "unknown" {
            "var(--radial-label,#19304c)"
        } else {
            "var(--radial-panel,#ffffff)"
        };
        let ch = changes
            .and_then(|c| c.get(offset + index))
            .map(String::as_str);

        result.push_str("<path class=\"radial-segment schedule-state-");
        result.push_str(state);
        result.push_str(&change_class(ch));
        result.push_str("\" d=\"");
        result.push_str(&path);
        result.push_str("\" fill=\"var(--radial-");
        result.push_str(state);
        result.push(',');
        result.push_str(fill);
        result.push_str(")\" stroke=\"");
        result.push_str(stroke);
        result.push_str("\" stroke-width=\"1.5\"");
        if state == "unknown" {
            result.push_str(" stroke-dasharray=\"2 2\"");
        }
        result.push_str("><title>");
        result.push_str(&time_hm((offset + index) * 30));
        result.push('–');
        result.push_str(&time_hm((offset + index + 1) * 30));
        result.push_str(" · ");
        result.push_str(state_label(state));
        result.push_str("</title></path>");
    }

    for hour in 0..12 {
        let angle = (hour as f64) * 30.0;
        let (lx, ly) = radial_coordinates(label_radius, angle);
        let (tx1, ty1) = radial_coordinates(outer_radius, angle);
        let (tx2, ty2) = radial_coordinates(outer_radius + 8.0, angle);
        result.push_str("<line class=\"radial-hour-tick\" x1=\"");
        result.push_str(&format_svg_number(tx1));
        result.push_str("\" y1=\"");
        result.push_str(&format_svg_number(ty1));
        result.push_str("\" x2=\"");
        result.push_str(&format_svg_number(tx2));
        result.push_str("\" y2=\"");
        result.push_str(&format_svg_number(ty2));
        result.push_str(
            "\" stroke=\"var(--radial-label,#19304c)\" stroke-width=\"1.5\" opacity=\"0.5\"></line>",
        );
        result.push_str("<text class=\"radial-hour-label\" x=\"");
        result.push_str(&format_svg_number(lx));
        result.push_str("\" y=\"");
        result.push_str(&format_svg_number(ly));
        result.push_str("\" text-anchor=\"middle\" dominant-baseline=\"central\" font-family=\"Arial,sans-serif\" font-size=\"24\" font-weight=\"600\" fill=\"var(--radial-label,#19304c)\">");
        result.push_str(&format!("{:02}", hour + offset / 2));
        result.push_str("</text>");
    }
    result.push_str("</g>");
}

fn radial_coordinates(radius: f64, degrees: f64) -> (f64, f64) {
    let angle = (degrees - 90.0) * std::f64::consts::PI / 180.0;
    (350.0 + radius * angle.cos(), 350.0 + radius * angle.sin())
}

fn radial_point(radius: f64, degrees: f64) -> String {
    let (x, y) = radial_coordinates(radius, degrees);
    format!("{},{}", format_svg_number(x), format_svg_number(y))
}

/// Formats a floating-point coordinate matching C# `value.ToString("0.###", CultureInfo.InvariantCulture)`.
fn format_svg_number(value: f64) -> String {
    let rounded = (value * 1000.0).round() / 1000.0;
    let normalized = if rounded == 0.0 { 0.0 } else { rounded };
    let formatted = format!("{normalized:.3}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" || trimmed.is_empty() {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn append_slot(
    result: &mut String,
    hour: usize,
    state: &str,
    halves: &[String],
    with_caption: bool,
    changes: Option<&ScheduleDayChanges>,
) {
    let first = halves.get(hour * 2).map_or("unknown", String::as_str);
    let second = halves.get(hour * 2 + 1).map_or("unknown", String::as_str);
    let partial_unknown = first != second && (first == "unknown" || second == "unknown");
    let effective_state = if partial_unknown {
        format!("{first}-{second}")
    } else {
        state.to_owned()
    };
    let caption_text = if first == second {
        state_label(first).to_owned()
    } else if partial_unknown {
        "Частково немає даних".to_owned()
    } else {
        format!("Зміна о {}", time_hm(hour * 60 + 30))
    };
    let title = format!(
        "{}–{} · {}; {}–{} · {}",
        time_hm(hour * 60),
        time_hm(hour * 60 + 30),
        state_label(first),
        time_hm(hour * 60 + 30),
        time_hm((hour + 1) * 60),
        state_label(second),
    );
    let ch = hour_change(changes, hour);
    result.push_str(&slot_html(
        hour,
        &effective_state,
        if with_caption {
            Some(caption_text.as_str())
        } else {
            None
        },
        Some(&title),
        partial_unknown,
        &ch,
    ));
}

fn change_class(change: Option<&str>) -> String {
    match change {
        Some(c) if !c.is_empty() => format!(" schedule-change-{c}"),
        _ => String::new(),
    }
}

fn time_hm(minutes: usize) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

fn duration_concept(minutes: usize) -> String {
    if minutes == 0 {
        "0 год".to_owned()
    } else if minutes < 60 {
        format!("{minutes} хв")
    } else if minutes % 60 == 0 {
        format!("{} год", minutes / 60)
    } else {
        format!("{} год {} хв", minutes / 60, minutes % 60)
    }
}

fn state_label(state: &str) -> &'static str {
    match state {
        "yes" => "Є світло",
        "no" => "Немає світла",
        "maybe" => "Можливе відключення",
        _ => "Немає даних",
    }
}
