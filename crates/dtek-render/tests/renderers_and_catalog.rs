use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use chrono::Weekday;
use dtek_render::{
    cell_change_classes, changes_from_summaries, decode_halves, encode_halves,
    format_ukrainian_weekday, halves_from_summary, CustomScheduleHtmlRenderer,
    PreviewCatalogOptions, PreviewSubscriptionInfo, ScheduleHtmlTemplateValidator,
    ScheduleImageTemplatePresets, ScheduleStateIcons, ScheduleTemplatePreviewCatalog, DEFAULT_CSS,
    STANDARD_CORNER_HEADER,
};
use regex::Regex;
use scraper::{Html, Selector};
use serde_json::{json, Value};

const DAY_MONDAY: i64 = 1_794_175_200; // Monday, 9 November 2026 00:00 Europe/Kyiv

const BASE_TEMPLATE: &str = "<!doctype html><html><head><style>h1{color:#123456;}</style></head>\
<body data-schedule-layout=\"numeric\"><main data-schedule-container><h1>{{region}}</h1>\
<p>{{date}} {{weekday}} {{group}} {{address}} {{updatedAt}}</p>{{schedule}}</main></body></html>";

fn build_schedule(
    groups: BTreeMap<&str, Vec<&str>>,
    region: &str,
    half_hours: bool,
    names: Option<BTreeMap<&str, &str>>,
) -> String {
    let slot_count = if half_hours { 48 } else { 24 };
    let mut tz = serde_json::Map::new();
    for idx in 0..slot_count {
        let h = if half_hours { idx / 2 } else { idx };
        let m = if half_hours && idx % 2 == 1 { 30 } else { 0 };
        let t = format!("{h:02}:{m:02}");
        tz.insert((idx + 1).to_string(), json!([t, t]));
    }
    let mut day_obj = serde_json::Map::new();
    for (group, states) in groups {
        let mut g_obj = serde_json::Map::new();
        for (idx, state) in states.into_iter().enumerate() {
            g_obj.insert((idx + 1).to_string(), Value::String(state.to_owned()));
        }
        day_obj.insert(group.to_owned(), Value::Object(g_obj));
    }
    let sch_names = names
        .map(|n| {
            n.into_iter()
                .map(|(k, v)| (k.to_owned(), Value::String(v.to_owned())))
                .collect()
        })
        .unwrap_or_default();

    json!({
        "regionAffiliation": region,
        "preset": {
            "time_zone": tz,
            "sch_names": Value::Object(sch_names),
        },
        "fact": {
            "today": DAY_MONDAY - 86_400,
            "update": "09.11.2026 13:21",
            "data": {
                DAY_MONDAY.to_string(): day_obj
            }
        }
    })
    .to_string()
}

fn hours_runs<'a>(runs: &[(usize, usize, &'a str)]) -> Vec<&'a str> {
    (0..24)
        .map(|hour| {
            runs.iter()
                .find(|(from, to, _)| hour >= *from && hour < *to)
                .map_or("yes", |(_, _, st)| *st)
        })
        .collect()
}

#[test]
fn custom_renderer_escapes_metadata_and_preserves_layout() {
    let mut groups = BTreeMap::new();
    groups.insert("GPV1.1", vec!["no"; 24]);
    let json = build_schedule(groups, "<script>bad</script>", false, None);
    let output = CustomScheduleHtmlRenderer::render(
        BASE_TEMPLATE,
        &json,
        Some("GPV1.1"),
        DAY_MONDAY,
        "Дім <img src=x> {{schedule}}",
        None,
    )
    .unwrap();

    assert!(output.contains("h1{color:#123456;}"));
    assert!(output.contains(DEFAULT_CSS));
    assert!(output.contains("&lt;script&gt;bad&lt;/script&gt;"));
    assert!(output.contains("&lt;img src=x&gt; {{schedule}}"));
    assert!(output.contains("9 листопада 2026"));
    assert!(output.contains("понеділок"));
    assert!(output.contains("class=\"schedule-grid\""));
    assert_eq!(24, output.matches("class=\"schedule-slot ").count());
    assert_eq!(
        24,
        output
            .matches("class=\"schedule-slot schedule-state-no\"")
            .count()
    );
    assert!(!output.contains("<script>"));
    assert_eq!("п\u{02BC}ятниця", format_ukrainian_weekday(Weekday::Fri));
}

#[test]
fn updated_at_falls_back_from_fact_to_preset_and_envelope() {
    let template = "<!doctype html><html><head></head><body><main><p>Оновлено: {{updatedAt}}.</p>{{schedule}}</main></body></html>";
    let cases = [
        (
            r#"{"fact":{"update":"09.11.2026 13:21","data":{}},"preset":{"updateFact":"01.01.2026 00:00"},"updateTimestamp":"02.02.2026 00:00"}"#,
            "09.11.2026 13:21",
        ),
        (
            r#"{"fact":{"update":"  ","data":{}},"preset":{"updateFact":"09.11.2026 13:22"}}"#,
            "09.11.2026 13:22",
        ),
        (
            r#"{"fact":{"data":{}},"preset":{"update":"09.11.2026 13:23"}}"#,
            "09.11.2026 13:23",
        ),
        (
            r#"{"fact":{"data":{}},"updateTimestamp":"09.11.2026 13:24"}"#,
            "09.11.2026 13:24",
        ),
        (r#"{"fact":{"data":{}}}"#, ""),
    ];
    for (json, expected) in cases {
        let html =
            CustomScheduleHtmlRenderer::render(template, json, None, DAY_MONDAY, "", None).unwrap();
        assert!(html.contains(&format!("<p>Оновлено: {expected}.</p>")));
    }
}

#[test]
fn regional_ordering_half_hours_standard_layout_icons_and_weekdays() {
    let mut groups = BTreeMap::new();
    let keys: Vec<String> = (1..=6)
        .rev()
        .flat_map(|n| [format!("GPV{n}.2"), format!("GPV{n}.1")])
        .collect();
    for k in &keys {
        groups.insert(k.as_str(), vec!["yes"; 24]);
    }
    let json = build_schedule(groups, "Дніпропетровська обл.", false, None);
    let out = CustomScheduleHtmlRenderer::render(BASE_TEMPLATE, &json, None, DAY_MONDAY, "", None)
        .unwrap();
    let doc = Html::parse_document(&out);
    let headers: Vec<String> = doc
        .select(&Selector::parse("th.schedule-group").unwrap())
        .map(|el| el.text().collect())
        .collect();
    let expected: Vec<String> = (1..=6)
        .flat_map(|n| [format!("{n}.1"), format!("{n}.2")])
        .collect();
    assert_eq!(expected, headers);
    assert_eq!(
        288,
        doc.select(&Selector::parse(".schedule-slot.schedule-state-yes").unwrap())
            .count()
    );

    // Standard regional layout
    let std_tpl = BASE_TEMPLATE.replace("layout=\"numeric\"", "layout=\"standard\"");
    let mut one = BTreeMap::new();
    one.insert("GPV1.1", vec!["yes"; 24]);
    let std_out = CustomScheduleHtmlRenderer::render(
        &std_tpl,
        &build_schedule(one, "Обл.", false, None),
        None,
        DAY_MONDAY,
        "",
        None,
    )
    .unwrap();
    assert!(std_out.contains(&format!(
        "{STANDARD_CORNER_HEADER}<th scope=\"col\" class=\"schedule-hour\">00:00</th>"
    )));
    assert_eq!(24, std_out.matches("<td>").count());

    // Legend icon markers + lookalike text stays literal
    let icon_tpl = BASE_TEMPLATE.replace(
        "<h1>",
        "<p class=\"legend\"><i data-schedule-icon=\"no\"></i> <i data-schedule-icon=\"maybe\"></i> <i data-schedule-icon=\"yes\"></i> \
        <span title='&lt;i data-schedule-icon=\"no\"&gt;&lt;/i&gt;'>&lt;i data-schedule-icon=\"no\"&gt;&lt;/i&gt;</span></p><h1>",
    );
    let mut single = BTreeMap::new();
    single.insert("GPV1.1", vec!["yes"; 24]);
    let icon_out = CustomScheduleHtmlRenderer::render(
        &icon_tpl,
        &build_schedule(single, "Обл.", false, None),
        Some("GPV1.1"),
        DAY_MONDAY,
        "<i data-schedule-icon=\"no\"></i>",
        None,
    )
    .unwrap();
    assert!(icon_out.contains(&ScheduleStateIcons::legend("no")));
    assert_eq!(3, icon_out.matches("&lt;i data-schedule-icon=").count());
    assert!(!icon_out.contains("<i data-schedule-icon"));

    // Weekday strip marker
    let week_tpl = BASE_TEMPLATE.replace("<h1>", "<div data-schedule-weekdays></div><h1>");
    for (offset, expected_day) in [(0, "Пн"), (1, "Вт"), (5, "Сб"), (6, "Нд")] {
        let day = DAY_MONDAY + offset * 86_400;
        let out = CustomScheduleHtmlRenderer::render(
            &week_tpl,
            r#"{"fact":{"data":{}}}"#,
            Some("GPV1.1"),
            day,
            "",
            None,
        )
        .unwrap();
        assert!(out.contains(&format!(
            "<span class=\"schedule-weekday is-active\">{expected_day}</span>"
        )));
    }
}

#[test]
fn markup_layout_intervals_cards_changes_escaping_and_limits() {
    fn markup_tpl(markup: &str) -> String {
        format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><style>.x{{color:#111}}</style></head>\
<body data-schedule-layout=\"markup\"><main data-schedule-container><h1>{{{{group}}}}</h1>{{{{schedule}}}}</main>\
<div data-schedule-markup>{markup}</div></body></html>"
        )
    }

    let mut groups = BTreeMap::new();
    groups.insert("GPV1.1", hours_runs(&[(6, 9, "no"), (15, 17, "maybe")]));
    groups.insert("GPV1.2", hours_runs(&[(10, 11, "second")]));
    let mut names = BTreeMap::new();
    names.insert("GPV1.1", "Черга 1.1");
    let json = build_schedule(groups, "Тестова обл.", false, Some(names));

    let tpl = markup_tpl(
        r#"<table class="grid"><thead><tr><th>Група</th><th data-each="hour" colspan="2">{{hour.range}}</th></tr></thead>
<tbody><tr data-each="group"><th>{{group.name}}</th>
<td data-each="segment" data-split="yes unknown" colspan="{{segment.span}}" title="{{segment.title}}"
    class="cell schedule-state-{{segment.state}} {{segment.size}}"><span data-if="labelled">{{segment.label}}</span></td>
</tr></tbody></table>"#,
    );
    let html = CustomScheduleHtmlRenderer::render(&tpl, &json, None, DAY_MONDAY, "", None).unwrap();
    let doc = Html::parse_document(&html);
    assert_eq!(
        0,
        doc.select(&Selector::parse("[data-schedule-markup]").unwrap())
            .count()
    );
    assert_eq!(
        24,
        doc.select(&Selector::parse("thead th[colspan='2']").unwrap())
            .count()
    );
    let row_headers: Vec<String> = doc
        .select(&Selector::parse("tbody tr th").unwrap())
        .map(|el| el.text().collect())
        .collect();
    assert_eq!(vec!["Черга 1.1", "Група 1.2"], row_headers);

    // Supplier data escaping (cannot expand later {{date}})
    let mut esc_groups = BTreeMap::new();
    esc_groups.insert("GPV1.1", hours_runs(&[]));
    let mut esc_names = BTreeMap::new();
    esc_names.insert("GPV1.1", "<b>{{date}}</b>");
    let esc_json = build_schedule(esc_groups, "Обл.", false, Some(esc_names));
    let esc_out = CustomScheduleHtmlRenderer::render(
        &markup_tpl("<p data-each=\"group\" class=\"n\">{{group.name}} {{date}}</p>"),
        &esc_json,
        None,
        DAY_MONDAY,
        "",
        None,
    )
    .unwrap();
    let esc_doc = Html::parse_document(&esc_out);
    let p = esc_doc
        .select(&Selector::parse("p.n").unwrap())
        .next()
        .unwrap();
    assert_eq!(0, p.select(&Selector::parse("b").unwrap()).count());
    let p_text: String = p.text().collect();
    assert!(p_text.starts_with("<b>{{date}}</b> 9 листопада 2026"));

    // Valid spans with leading +
    let span_tpl = markup_tpl(
        r#"<table><thead><tr><th colspan=" +2 ">Година</th></tr></thead>
<tbody><tr data-each="group"><td data-each="run" colspan=" +{{run.span}} ">{{run.range}}</td></tr></tbody></table>"#,
    );
    let span_out =
        CustomScheduleHtmlRenderer::render(&span_tpl, &esc_json, None, DAY_MONDAY, "", None)
            .unwrap();
    let span_doc = Html::parse_document(&span_out);
    assert_eq!(
        Some("48"),
        span_doc
            .select(&Selector::parse("td").unwrap())
            .next()
            .unwrap()
            .value()
            .attr("colspan")
    );

    // 4 MiB expansion limit
    let line_break = format!("<br data-each=\"half\" title=\"{}\">", "x".repeat(500));
    let bomb_tpl = markup_tpl(&line_break.repeat(180));
    let err = CustomScheduleHtmlRenderer::render(&bomb_tpl, &esc_json, None, DAY_MONDAY, "", None)
        .unwrap_err();
    assert!(err.to_string().contains("надто великий HTML"));

    // Invalid markup patterns rejected
    for (bad_markup, expected_substring) in [
        ("<p>{{hour.range}}</p>", "data-each=\"hour\""),
        ("<p data-each=\"segment\">x</p>", "group"),
        (
            "<p data-each=\"group\"><i data-each=\"hour\"><b data-each=\"half\">x</b></i></p>",
            "не вкладаються",
        ),
        (
            "<p data-each=\"group\" style=\"width:{{group.name}}px\">x</p>",
            "числові",
        ),
        (
            "<p data-each=\"group\" class=\"{{group.name}}\">x</p>",
            "class",
        ),
        ("<p data-each=\"group\" id=\"{{group.index}}\">x</p>", "id"),
        (
            "<p data-each=\"hour\" data-if=\"sometimes\">x</p>",
            "data-if",
        ),
        (
            "<p data-each=\"group\"><i data-each=\"segment\" data-split=\"off\">x</i></p>",
            "data-split",
        ),
        ("<p data-each=\"week\">x</p>", "data-each"),
        ("<p data-each=\"hour\">{{hour.colour}}</p>", "Невідоме поле"),
    ] {
        let err = ScheduleHtmlTemplateValidator::validate_and_normalize(&markup_tpl(bad_markup))
            .unwrap_err();
        assert!(
            err.to_string().contains(expected_substring),
            "Expected '{expected_substring}' in '{}'",
            err
        );
    }
}

#[test]
fn change_ranges_across_presets_and_custom_markup() {
    let schedule = |previous: bool| {
        let mut states = vec!["yes"; 48];
        if previous {
            states[12..16].fill("no");
            states[21..24].fill("maybe");
        } else {
            states[21..24].fill("no");
            states[45..].fill("no");
        }
        build_schedule(
            BTreeMap::from([("GPV1.1", states), ("GPV2.1", vec!["yes"; 48])]),
            "Приклад області",
            true,
            None,
        )
    };
    let now = schedule(false);
    let changes =
        CustomScheduleHtmlRenderer::changes_from_schedules(&schedule(true), &now, DAY_MONDAY)
            .unwrap();
    for template in ScheduleImageTemplatePresets::all()
        .iter()
        .map(|p| p.html.as_str())
        .chain([BASE_TEMPLATE])
    {
        let render = |diff| {
            CustomScheduleHtmlRenderer::render(template, &now, None, DAY_MONDAY, "", diff).unwrap()
        };
        let marked = render(Some(&changes));
        assert!(marked.contains("class=\"schedule-change-legend\""));
        assert!(!marked.contains("class=\"delta-time"));
        assert!(!marked.contains("class=\"delta-row\""));
        let html = CustomScheduleHtmlRenderer::render_with_intervals(
            template,
            &now,
            None,
            DAY_MONDAY,
            "",
            Some(&changes),
            true,
        )
        .unwrap();
        for range in ["− 06:00–08:00", "↔ 10:30–12:00", "+ 22:30–24:00"] {
            assert_eq!(html.matches(range).count(), 1, "{range}");
        }
        let original = render(None);
        assert!(!original.contains("class=\"delta-time"));
        if template.contains("data-schedule-layout=\"clean\"") {
            assert!(marked.contains("22:30–24:00"));
            assert!(original.contains("Без відключень"));
            assert!(original.contains("22:30–24:00"));
            assert_eq!(original.matches("class=\"schedule-segment ").count(), 96);
        }
    }
}

#[test]
fn bolt_keeps_change_details_below_the_personal_and_regional_grid() {
    let tpl = ScheduleImageTemplatePresets::try_get_html(Some("bolt")).unwrap();
    let schedule = |state| {
        build_schedule(
            BTreeMap::from([("GPV1.1", vec![state; 48]), ("GPV2.1", vec!["yes"; 48])]),
            "Область",
            true,
            None,
        )
    };
    let now = schedule("no");
    let delta =
        CustomScheduleHtmlRenderer::changes_from_schedules(&schedule("yes"), &now, DAY_MONDAY)
            .unwrap();
    for (group, grid) in [
        (None, ".schedule-table"),
        (Some("GPV1.1"), ".schedule-grid"),
    ] {
        let html = CustomScheduleHtmlRenderer::render_with_intervals(
            tpl,
            &now,
            group,
            DAY_MONDAY,
            "",
            Some(&delta),
            true,
        )
        .unwrap();
        let doc = Html::parse_document(&html);
        let row = doc
            .select(&Selector::parse(".day-row").unwrap())
            .next()
            .unwrap();
        for selector in [grid, ".day-label", ".schedule-change-legend", ".delta-row"] {
            assert_eq!(row.select(&Selector::parse(selector).unwrap()).count(), 1);
        }
        // Saved copies of the original flex layout need the fix in the shared CSS.
        assert!(html.contains(".day-row:has(> .day-label){flex-wrap:wrap}"));
        assert!(html.contains(".day-row>.delta-row{flex:0 0 100%"));
        assert!(html.contains(".day-row>.schedule-grid~.day-label{display:flex"));
        assert!(html.contains("--schedule-change-top:83px"));
        assert!(html.contains("var(--schedule-change-frame,0)"));
    }
}

#[test]
fn concept_layouts_and_radial_svg_geometry() {
    let mut groups = BTreeMap::new();
    groups.insert("GPV1.1", vec!["yes"; 48]);
    groups.insert("GPV2.2", vec!["no"; 48]);
    let json = build_schedule(groups, "Тестова область", true, None);

    for id in ["timeline", "agenda", "radial", "mosaic"] {
        let tpl = ScheduleImageTemplatePresets::try_get_html(Some(id)).unwrap();
        let ind = CustomScheduleHtmlRenderer::render(
            tpl,
            &json,
            Some("GPV2.2"),
            DAY_MONDAY,
            "Дім <тест> {{group}}",
            None,
        )
        .unwrap();
        let doc = Html::parse_document(&ind);
        assert_eq!(
            1,
            doc.select(&Selector::parse(".schedule-group-card").unwrap())
                .count()
        );
        assert_eq!(
            "24 год",
            doc.select(&Selector::parse(".summary-no .summary-value").unwrap())
                .next()
                .unwrap()
                .text()
                .collect::<String>()
        );
        assert_eq!(
            "0 год",
            doc.select(&Selector::parse(".summary-yes .summary-value").unwrap())
                .next()
                .unwrap()
                .text()
                .collect::<String>()
        );

        if id == "radial" {
            assert_eq!(
                24,
                doc.select(&Selector::parse(".radial-ring-inner .radial-segment").unwrap())
                    .count()
            );
            assert_eq!(
                24,
                doc.select(&Selector::parse(".radial-ring-outer .radial-segment").unwrap())
                    .count()
            );
            let inner_0 = doc
                .select(&Selector::parse(".radial-ring-inner .radial-hour-label").unwrap())
                .next()
                .unwrap();
            assert_eq!(Some("350"), inner_0.value().attr("x"));
            assert_eq!(Some("194"), inner_0.value().attr("y"));
            let outer_12 = doc
                .select(&Selector::parse(".radial-ring-outer .radial-hour-label").unwrap())
                .next()
                .unwrap();
            assert_eq!(Some("350"), outer_12.value().attr("x"));
            assert_eq!(Some("24"), outer_12.value().attr("y"));
        }
    }
}

#[test]
fn intervals_extended_outage_label_room_and_changes_helpers() {
    let intervals_tpl = ScheduleImageTemplatePresets::try_get_html(Some("intervals")).unwrap();
    let render_bar = |before_runs: &[(usize, usize, &str)], now_runs: &[(usize, usize, &str)]| {
        let mut g_before = BTreeMap::new();
        g_before.insert("GPV1.1", hours_runs(before_runs));
        let mut g_now = BTreeMap::new();
        g_now.insert("GPV1.1", hours_runs(now_runs));
        let before_json = build_schedule(g_before, "Обл.", false, None);
        let now_json = build_schedule(g_now, "Обл.", false, None);
        let changes =
            CustomScheduleHtmlRenderer::changes_from_schedules(&before_json, &now_json, DAY_MONDAY)
                .unwrap();
        let html = CustomScheduleHtmlRenderer::render(
            intervals_tpl,
            &now_json,
            None,
            DAY_MONDAY,
            "",
            Some(&changes),
        )
        .unwrap();
        let doc = Html::parse_document(&html);
        let bar = doc
            .select(&Selector::parse("tbody tr td.schedule-interval").unwrap())
            .next()
            .unwrap();
        let part = bar
            .select(&Selector::parse(".schedule-interval-part").unwrap())
            .next()
            .unwrap();
        let label = bar
            .select(&Selector::parse(".schedule-interval-time").unwrap())
            .next()
            .unwrap();
        (
            label.text().collect::<String>(),
            label.value().attr("style").unwrap().to_owned(),
            format!(
                "{} {}",
                part.value().attr("class").unwrap(),
                part.value().attr("style").unwrap()
            ),
        )
    };

    assert_eq!(
        (
            "06:00–14:00".to_owned(),
            "grid-column:1 / span 16".to_owned(),
            "schedule-interval-part schedule-change-added grid-column:5 / span 12".to_owned()
        ),
        render_bar(&[(6, 8, "no")], &[(6, 14, "no")])
    );
    assert_eq!(
        (
            "06:00–12:00".to_owned(),
            "grid-column:1 / span 6".to_owned(),
            "schedule-interval-part schedule-change-added grid-column:7 / span 6".to_owned()
        ),
        render_bar(&[(6, 9, "no")], &[(6, 12, "no")])
    );
    assert_eq!(
        (
            "06–08".to_owned(),
            "grid-column:1 / span 2".to_owned(),
            "schedule-interval-part schedule-change-added grid-column:3 / span 2".to_owned()
        ),
        render_bar(&[(6, 7, "no")], &[(6, 8, "no")])
    );

    // Summary & cell change helpers
    let halves = halves_from_summary(Some(
        "відключення: 06:00-08:30, 23:30-24:00; можливі: 12:00-13:00",
    ))
    .unwrap();
    assert_eq!(vec!["no"; 5], halves[12..17]);
    assert_eq!("yes", halves[17]);
    assert_eq!(vec!["maybe"; 2], halves[24..26]);
    assert_eq!("no", halves[47]);
    assert!(halves_from_summary(Some("дані графіка недоступні")).is_none());
    assert!(halves_from_summary(Some("відключення: 06:00-06:60")).is_none());

    let diff = changes_from_summaries(
        Some("відключення: 06:00-09:00, 20:00-21:00"),
        Some("відключення: 06:00-08:00, 12:00-13:00; можливі: 20:00-21:00"),
        None,
    )
    .unwrap();
    assert_eq!(vec!["removed", "removed"], diff.changes[16..18]);
    assert_eq!(vec!["added", "added"], diff.changes[24..26]);
    assert_eq!(vec!["changed", "changed"], diff.changes[40..42]);

    let mut enc_map = BTreeMap::new();
    enc_map.insert("GPV1.1".to_owned(), halves.clone());
    let encoded_json = encode_halves(&enc_map).unwrap();
    let decoded_map: BTreeMap<String, String> = serde_json::from_str(&encoded_json).unwrap();
    assert_eq!(halves, decode_halves(&decoded_map["GPV1.1"]).unwrap());

    for (first, second, start, mins, expected) in [
        ("", "", 0, 60, ""),
        ("added", "added", 0, 60, "schedule-change-added"),
        (
            "added",
            "",
            0,
            60,
            "schedule-change-half schedule-change-first-added",
        ),
        (
            "",
            "removed",
            0,
            60,
            "schedule-change-half schedule-change-second-removed",
        ),
        (
            "removed",
            "added",
            0,
            60,
            "schedule-change-half schedule-change-first-removed schedule-change-second-added",
        ),
        ("added", "", 0, 30, "schedule-change-added"),
        ("", "added", 0, 30, ""),
        ("added", "removed", 0, 90, "schedule-change-changed"),
    ] {
        let mut ch = vec![String::new(); 48];
        ch[0] = first.to_owned();
        ch[1] = second.to_owned();
        let mut kinds = BTreeSet::new();
        assert_eq!(
            expected,
            cell_change_classes(Some(&ch), start, mins, Some(&mut kinds))
        );
    }
}

#[test]
fn preview_catalog_inlines_shipped_templates_and_handles_retirement_and_unsuitable() {
    let template_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../templates/html");
    let opts = PreviewCatalogOptions {
        template_directory: template_dir.to_string_lossy().into_owned(),
        template_file_name: "day-template.html".to_owned(),
        base_directory: None,
    };

    for (regional, id, expected_cells) in [
        (false, "standard", 24),
        (false, "numeric", 24),
        (true, "standard", 288),
        (true, "numeric", 288),
    ] {
        let info = PreviewSubscriptionInfo {
            is_all_groups_subscription: regional,
            address_label: "Адреса <приклад>".to_owned(),
            group_key: Some("GPV2.2".to_owned()),
            group_label: Some("Група 2.2".to_owned()),
            ..Default::default()
        };
        let catalog = ScheduleTemplatePreviewCatalog::build(&info, &opts);
        let entry = catalog.iter().find(|item| item.id == id).unwrap();
        assert_eq!(
            entry.html,
            ScheduleHtmlTemplateValidator::validate_and_normalize(&entry.html).unwrap()
        );
        assert_eq!(
            if regional && id == "standard" {
                "standard"
            } else {
                "numeric"
            },
            ScheduleHtmlTemplateValidator::get_layout(&entry.html)
        );
        let export_doc = Html::parse_document(&entry.html);
        assert_eq!(
            0,
            export_doc
                .select(&Selector::parse("script,link,img,iframe,svg").unwrap())
                .count()
        );

        let preview_html = entry.preview_html.as_deref().unwrap();
        let preview_doc = Html::parse_document(preview_html);
        assert_eq!(
            0,
            preview_doc
                .select(&Selector::parse("script,link,img").unwrap())
                .count()
        );
        let cell_sel = Selector::parse(if regional && id == "standard" {
            "#matrix td"
        } else {
            ".day-slot"
        })
        .unwrap();
        assert_eq!(expected_cells, preview_doc.select(&cell_sel).count());
        assert!(preview_html.contains("schedule-preview-change-legend"));
        assert!(preview_html.contains("schedule-change-legend"));
        if !regional {
            assert_eq!(
                "Адреса <приклад>",
                preview_doc
                    .select(&Selector::parse("#dayAddress").unwrap())
                    .next()
                    .unwrap()
                    .text()
                    .collect::<String>()
            );
            assert_eq!(
                7,
                preview_doc
                    .select(&Selector::parse("#dayTabs .day-tab").unwrap())
                    .count()
            );
        }
    }

    // Mykolaiv preview uses mykolaiv-day-template.html
    let mk_info = PreviewSubscriptionInfo {
        region_id: Some("mykolaiv_obl".to_owned()),
        group_key: Some("GPV1.1".to_owned()),
        ..Default::default()
    };
    let mk_catalog = ScheduleTemplatePreviewCatalog::build(&mk_info, &opts);
    let mk_std = mk_catalog.iter().find(|i| i.id == "standard").unwrap();
    assert!(mk_std
        .preview_html
        .as_deref()
        .unwrap()
        .contains("mykolaiv-template"));
    assert!(mk_std.html.contains("mykolaiv-template"));
    assert!(!mk_catalog.iter().any(|i| i.id == "intervals"));

    // Unsuitable column presets for >12 groups
    let big_region = PreviewSubscriptionInfo {
        is_all_groups_subscription: true,
        image_template_id: Some("dark".to_owned()),
        ..Default::default()
    };
    let reg_catalog = ScheduleTemplatePreviewCatalog::build(&big_region, &opts);
    let unsuitable =
        ScheduleTemplatePreviewCatalog::unsuitable_for(&reg_catalog, &big_region, Some(60));
    assert!(unsuitable.contains(&"minimal".to_owned()));
    assert!(!unsuitable.contains(&"dark".to_owned())); // current stays available
    assert!(!unsuitable.contains(&"standard".to_owned()));
    assert!(ScheduleTemplatePreviewCatalog::is_retired(
        "numeric",
        &big_region
    ));
}

#[test]
fn bolt_preset_preserves_plain_last_state_color_rules_for_editor() {
    let html = ScheduleImageTemplatePresets::try_get_html(Some("bolt")).unwrap();
    let no_re = Regex::new(r"\.schedule-state-no\{background:([^}]+)\}").unwrap();
    let last_no = no_re
        .captures_iter(html)
        .last()
        .unwrap()
        .get(1)
        .unwrap()
        .as_str();
    assert_eq!("#d3d4d5", last_no);
    let yes_re = Regex::new(r"\.schedule-state-yes\{background:([^}]+)\}").unwrap();
    let last_yes = yes_re
        .captures_iter(html)
        .last()
        .unwrap()
        .get(1)
        .unwrap()
        .as_str();
    assert_eq!("#ffffff", last_yes);
}

#[test]
fn group_labels_escape_html_once_without_double_encoding_across_all_layouts() {
    let mut groups = BTreeMap::new();
    groups.insert("GPV<script>x</script>", vec!["no"; 24]);
    groups.insert("Черга & <1>", vec!["yes"; 24]);
    let json = build_schedule(groups, "Обл.", false, None);

    // 1. Metadata {{group}} must encode once (no double encoding on non-GPV keys, no raw <script> on GPV-prefixed keys)
    let single_non_gpv = CustomScheduleHtmlRenderer::render(
        BASE_TEMPLATE,
        &json,
        Some("Черга & <1>"),
        DAY_MONDAY,
        "",
        None,
    )
    .unwrap();
    assert!(single_non_gpv.contains("Група Черга &amp; &lt;1&gt;"));
    assert!(!single_non_gpv.contains("&amp;amp;"));
    assert!(!single_non_gpv.contains("&amp;lt;"));

    let single_gpv_evil = CustomScheduleHtmlRenderer::render(
        BASE_TEMPLATE,
        &json,
        Some("GPV<script>x</script>"),
        DAY_MONDAY,
        "",
        None,
    )
    .unwrap();
    assert!(!single_gpv_evil.contains("<script>"));
    assert!(single_gpv_evil.contains("Група &lt;script&gt;x&lt;/script&gt;"));

    // 2. Intervals layout with sch_names containing HTML chars escapes once without double encoding
    let mut gpv_groups = BTreeMap::new();
    gpv_groups.insert("GPV1.1", vec!["no"; 24]);
    let mut sch_names = BTreeMap::new();
    sch_names.insert("GPV1.1", "Черга & <1>");
    let named_json = build_schedule(gpv_groups, "Обл.", false, Some(sch_names));
    let intervals_tpl = BASE_TEMPLATE.replace("layout=\"numeric\"", "layout=\"intervals\"");
    let intervals_out = CustomScheduleHtmlRenderer::render(
        &intervals_tpl,
        &named_json,
        Some("GPV1.1"),
        DAY_MONDAY,
        "",
        None,
    )
    .unwrap();
    assert!(intervals_out.contains("Черга &amp; &lt;1&gt;"));
    assert!(!intervals_out.contains("&amp;amp;"));
    assert!(!intervals_out.contains("&amp;lt;"));

    // 3. Direct public build_intervals must escape both GPV-prefixed and non-GPV keys once
    let mut halves = std::collections::HashMap::new();
    halves.insert("GPV<script>".to_owned(), vec!["no".to_owned(); 48]);
    halves.insert("Черга & <1>".to_owned(), vec!["yes".to_owned(); 48]);
    let intervals_html = dtek_render::custom_renderer::build_intervals(
        &["GPV<script>".to_owned(), "Черга & <1>".to_owned()],
        &halves,
        &Value::Null,
        None,
    );
    assert!(!intervals_html.contains("<script>"));
    assert!(intervals_html.contains("&lt;script&gt;"));
    assert!(intervals_html.contains("Черга &amp; &lt;1&gt;"));
    assert!(!intervals_html.contains("&amp;amp;"));

    // 4. Markup layout must escape custom group name once without double encoding
    let markup_tpl = "<!doctype html><html><head></head><body data-schedule-layout=\"markup\">\
<main data-schedule-container><div data-schedule-markup><span data-each=\"group\">{{group.name}}</span></div>\
{{schedule}}</main></body></html>";
    let markup_named = CustomScheduleHtmlRenderer::render(
        markup_tpl,
        &named_json,
        Some("GPV1.1"),
        DAY_MONDAY,
        "",
        None,
    )
    .unwrap();
    assert!(markup_named.contains("Черга &amp; &lt;1&gt;"));
    assert!(!markup_named.contains("&amp;amp;"));
    assert!(!markup_named.contains("&amp;lt;"));
}
