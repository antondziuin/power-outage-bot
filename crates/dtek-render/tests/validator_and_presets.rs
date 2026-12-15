use std::collections::HashSet;
use std::path::PathBuf;

use dtek_render::{
    ScheduleHtmlTemplateValidator, ScheduleImageTemplatePresets, ScheduleImageTemplates,
    ScheduleStateIcons, STANDARD_CORNER_HEADER,
};
use regex::Regex;
use scraper::{Html, Selector};
use sha2::{Digest, Sha256};

fn page(content: &str, css: &str) -> String {
    format!(
        "<!doctype html><html lang=\"uk\"><head><meta charset=\"utf-8\"><style>{css}</style></head>\
<body data-schedule-layout=\"numeric\"><main>{content}</main></body></html>"
    )
}

#[test]
fn only_explicit_static_layouts_can_select_trusted_markup() {
    for layout in [
        "standard",
        "numeric",
        "intervals",
        "timeline",
        "agenda",
        "splitday",
        "radial",
        "mosaic",
    ] {
        let html = format!(
            "<!doctype html><html><body data-schedule-layout=\"{layout}\"><main>{{{{schedule}}}}</main></body></html>"
        );
        let normalized = ScheduleHtmlTemplateValidator::validate_and_normalize(&html).unwrap();
        assert_eq!(
            layout,
            ScheduleHtmlTemplateValidator::get_layout(&normalized)
        );
        assert!(ScheduleHtmlTemplateValidator::validate_and_normalize(
            &html.replace("<main>", "<main onclick=\"alert(1)\">")
        )
        .is_err());
        assert!(
            ScheduleHtmlTemplateValidator::validate_and_normalize(&html.replace(
                "<body data",
                "<body style=\"background:url(file:///secret)\" data"
            ))
            .is_err()
        );
    }
}

#[test]
fn complete_static_template_is_canonical_and_idempotent() {
    let html = page(
        "<h1>{{region}}</h1><p>{{date}} {{weekday}} {{address}} {{group}}</p>{{schedule}}<footer>{{updatedAt}}</footer>",
        "body{background:#ffffff;color:#182a4a;font-family:Arial,sans-serif;opacity:.9999}.schedule-slot{border-radius:8px;background:linear-gradient(90deg,#fff 0 50%,#182a4a 50% 100%)}",
    );
    let normalized = ScheduleHtmlTemplateValidator::validate_and_normalize(&html).unwrap();
    assert!(normalized.contains("{{schedule}}"));
    assert_eq!(
        "numeric",
        ScheduleHtmlTemplateValidator::get_layout(&normalized)
    );
    assert_eq!(
        normalized,
        ScheduleHtmlTemplateValidator::validate_and_normalize(&normalized).unwrap()
    );
}

#[test]
fn active_content_and_invalid_data_contracts_are_rejected() {
    let bad_contents = [
        "<script>alert(1)</script>{{schedule}}",
        "<div onclick=\"alert(1)\">{{schedule}}</div>",
        "<div onLoad=\"alert(1)\">{{schedule}}</div>",
        "<img src=\"file:///etc/passwd\">{{schedule}}",
        "<iframe srcdoc=\"<script>alert(1)</script>\"></iframe>{{schedule}}",
        "<link rel=\"stylesheet\" href=\"https://example.invalid/a.css\">{{schedule}}",
        "<meta http-equiv=\"refresh\" content=\"0;url=https://example.invalid\">{{schedule}}",
        "<object data=\"file:///etc/passwd\"></object>{{schedule}}",
        "<svg><foreignObject><script>alert(1)</script></foreignObject></svg>{{schedule}}",
        "<math><mtext>unsafe</mtext></math>{{schedule}}",
        "<form action=\"https://example.invalid\"><input></form>{{schedule}}",
        "<template><script>alert(1)</script></template>{{schedule}}",
        "<div style=\"background:&#117;rl(https://example.invalid)\">{{schedule}}</div>",
        "<div title=\"{{address}}\">{{schedule}}</div>",
        "<p>{{unknown}}</p>{{schedule}}",
        "{{schedule}}{{schedule}}",
        "<p>{{schedule}}</p>",
        "<p>Missing schedule</p>",
        "<p>{{date}</p>{{schedule}}",
    ];
    for content in bad_contents {
        let res = ScheduleHtmlTemplateValidator::validate_and_normalize(&page(content, ""));
        assert!(res.is_err(), "Expected rejection for content: {content}");
    }
}

#[test]
fn unsafe_or_unbounded_css_is_rejected() {
    let bad_css = [
        "body{background:url(https://example.invalid/a)}",
        "body{background:URL(file:///etc/passwd)}",
        "@import 'https://example.invalid/a.css';",
        "@font-face{font-family:x;src:url(file:///etc/passwd)}",
        "body{background:u\\72l(https://example.invalid)}",
        "body{width:expression(alert(1))}",
        "body{behavior:url(x.htc)}",
        "body{-moz-binding:url(x)}",
        "body{--remote:url(https://example.invalid);background:var(--remote)}",
        "body{background:image-set('https://example.invalid/a' 1x)}",
        "body{width:100000000px}",
        "body{width:1e99px}",
        "body{color:red}svg{fill:red}",
        "body{color:ex/*hidden*/pression(alert(1))}",
        "body{background:{{address}}}",
        "body{background-image:url(https://example.invalid/a)}",
        "body{background-image:image-set('a.png' 1x)}",
    ];
    for css in bad_css {
        let res = ScheduleHtmlTemplateValidator::validate_and_normalize(&page("{{schedule}}", css));
        assert!(res.is_err(), "Expected CSS rejection for: {css}");
    }
}

#[test]
fn bare_legend_icon_and_weekday_markers_are_accepted_and_canonical() {
    let normalized = ScheduleHtmlTemplateValidator::validate_and_normalize(&page(
        "<p><span class=\"box\"><I DATA-SCHEDULE-ICON=no></I></span> немає світла <i data-schedule-icon='maybe'></i> <i data-schedule-icon=\"yes\"></i></p>{{schedule}}",
        "",
    ))
    .unwrap();
    assert!(normalized.contains("<i data-schedule-icon=\"no\"></i>"));
    assert!(normalized.contains("<i data-schedule-icon=\"maybe\"></i>"));
    assert!(normalized.contains("<i data-schedule-icon=\"yes\"></i>"));
    assert_eq!(
        normalized,
        ScheduleHtmlTemplateValidator::validate_and_normalize(&normalized).unwrap()
    );

    let week_norm = ScheduleHtmlTemplateValidator::validate_and_normalize(&page(
        "<DIV DATA-SCHEDULE-WEEKDAYS></DIV>{{schedule}}",
        ".schedule-hour{writing-mode:vertical-rl;text-orientation:mixed}",
    ))
    .unwrap();
    assert!(week_norm.contains("<div data-schedule-weekdays=\"\"></div>"));
    assert_eq!(
        week_norm,
        ScheduleHtmlTemplateValidator::validate_and_normalize(&week_norm).unwrap()
    );
}

#[test]
fn invalid_markers_are_rejected() {
    for bad_week in [
        "<span data-schedule-weekdays></span>",
        "<div data-schedule-weekdays=\"7\"></div>",
        "<div data-schedule-weekdays class=\"x\"></div>",
        "<div data-schedule-weekdays onclick=\"alert(1)\"></div>",
        "<div data-schedule-weekdays> </div>",
        "<div data-schedule-weekdays><b>x</b></div>",
        "<div data-schedule-weekdays>{{date}}</div>",
    ] {
        assert!(
            ScheduleHtmlTemplateValidator::validate_and_normalize(&page(
                &format!("{bad_week}{{{{schedule}}}}"),
                ""
            ))
            .is_err(),
            "Expected rejection for weekday marker: {bad_week}"
        );
    }

    for bad_icon in [
        "<span data-schedule-icon=\"no\"></span>",
        "<i data-schedule-icon=\"no\" class=\"x\"></i>",
        "<i data-schedule-icon=\"no\" style=\"color:red\"></i>",
        "<i data-schedule-icon=\"no\" onclick=\"alert(1)\"></i>",
        "<i data-schedule-icon=\"no\"> </i>",
        "<i data-schedule-icon=\"no\">{{address}}</i>",
        "<i data-schedule-icon=\"no\"><b>x</b></i>",
        "<i data-schedule-icon=\"NO\"></i>",
        "<i data-schedule-icon=\"first\"></i>",
        "<i data-schedule-icon=\"\"></i>",
        "<i data-schedule-icon=\"{{group}}\"></i>",
        "<i data-schedule-icon=\"no\"/><p>after</p>",
    ] {
        assert!(
            ScheduleHtmlTemplateValidator::validate_and_normalize(&page(
                &format!("<p>{bad_icon}</p>{{{{schedule}}}}"),
                ""
            ))
            .is_err(),
            "Expected rejection for icon marker: {bad_icon}"
        );
    }
}

#[test]
fn table_arrangement_styles_of_the_editor_are_accepted() {
    for css in [
        ".schedule-table .schedule-corner{background-image:linear-gradient(27.5deg,rgba(0,0,0,0) 49.5%,rgba(100,116,139,0.55) 50%,rgba(0,0,0,0) 50.5%)!important}",
        ".schedule-table .schedule-corner{background-image:none!important}.schedule-table thead{display:table-footer-group!important}",
        ".schedule-table .schedule-time,.schedule-grid .schedule-time{display:flex!important;width:auto!important}.schedule-grid{grid-template-columns:repeat(6,minmax(0,1fr))!important}",
    ] {
        let normalized =
            ScheduleHtmlTemplateValidator::validate_and_normalize(&page("{{schedule}}", css))
                .unwrap();
        assert!(normalized.contains(css));
    }
}

#[test]
fn invalid_documents_size_depth_and_container_rules() {
    for bad_doc in [
        "<!doctype html PUBLIC \"x\" \"file:///etc/passwd\"><html><body><main>{{schedule}}</main></body></html>",
        "<html><body><main>{{schedule}}</main></body></html>",
        "<!doctype html><html><body data-schedule-layout=\"other\"><main>{{schedule}}</main></body></html>",
    ] {
        assert!(ScheduleHtmlTemplateValidator::validate_and_normalize(bad_doc).is_err());
    }

    // Size > 256 KiB
    assert!(ScheduleHtmlTemplateValidator::validate_and_normalize(&page(
        &format!("{}{{{{schedule}}}}", "x".repeat(256 * 1024)),
        ""
    ))
    .is_err());

    // Depth > 32
    let deep = format!(
        "{}{{{{schedule}}}}{}",
        "<div>".repeat(40),
        "</div>".repeat(40)
    );
    assert!(ScheduleHtmlTemplateValidator::validate_and_normalize(&page(&deep, "")).is_err());

    // Control characters rejected
    assert!(ScheduleHtmlTemplateValidator::validate_and_normalize(&page(
        "\u{0007}{{schedule}}",
        ""
    ))
    .is_err());

    // Container must contain {{schedule}}
    for bad_body in [
        "<header data-schedule-container>Header only</header><main>{{schedule}}</main>",
        "<main>{{schedule}}<footer data-schedule-container>Footer only</footer></main>",
        "<div data-schedule-container></div><main>{{schedule}}</main>",
        "<div data-schedule-container><main data-schedule-container>{{schedule}}</main></div>",
    ] {
        assert!(
            ScheduleHtmlTemplateValidator::validate_and_normalize(&format!(
                "<!doctype html><html><head></head><body>{bad_body}</body></html>"
            ))
            .is_err()
        );
    }

    for good_body in [
        "<main data-schedule-container>{{schedule}}</main>",
        "<section data-schedule-container><header>Header</header><main>{{schedule}}</main></section>",
        "<main>{{schedule}}</main>",
    ] {
        let normalized = ScheduleHtmlTemplateValidator::validate_and_normalize(&format!(
            "<!doctype html><html><head></head><body>{good_body}</body></html>"
        ))
        .unwrap();
        assert!(normalized.contains("{{schedule}}"));
    }
}

#[test]
fn comments_are_stripped_and_normalize_identically() {
    let base = "<!doctype html><html><head><style>h1{color:#123456;}</style></head><body><main><h1>My template</h1>{{schedule}}</main></body></html>";
    let with_comment = base.replace("<head>", "<head><!-- ignored comment -->");
    let a = ScheduleHtmlTemplateValidator::validate_and_normalize(base).unwrap();
    let b = ScheduleHtmlTemplateValidator::validate_and_normalize(&with_comment).unwrap();
    assert_eq!(a, b);
    assert!(!b.contains("ignored comment"));
}

#[test]
fn editor_js_allowlists_and_glyphs_match_rust_exactly() {
    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../web/wwwroot/schedule-template-core.js");
    let script = std::fs::read_to_string(&script_path).unwrap();

    let props_block =
        Regex::new(r"const CSS_PROPERTIES = new Set\(\(([\s\S]*?)\)\.split\(' '\)\);")
            .unwrap()
            .captures(&script)
            .unwrap()
            .get(1)
            .unwrap()
            .as_str();
    let quoted_re = Regex::new(r"'([^']*)'").unwrap();
    let joined_props: String = quoted_re
        .captures_iter(props_block)
        .map(|c| c.get(1).unwrap().as_str())
        .collect();
    let mut js_props: Vec<&str> = joined_props.split_whitespace().collect();
    js_props.sort_unstable();
    let mut rust_props: Vec<&str> = ScheduleHtmlTemplateValidator::allowed_css_properties()
        .iter()
        .copied()
        .collect();
    rust_props.sort_unstable();
    assert_eq!(rust_props, js_props);

    let funcs_block = Regex::new(r"const CSS_FUNCTIONS = new Set\(\[([^\]]*)\]\);")
        .unwrap()
        .captures(&script)
        .unwrap()
        .get(1)
        .unwrap()
        .as_str();
    let mut js_funcs: Vec<&str> = quoted_re
        .captures_iter(funcs_block)
        .map(|c| c.get(1).unwrap().as_str())
        .collect();
    js_funcs.sort_unstable();
    let mut rust_funcs: Vec<&str> = ScheduleHtmlTemplateValidator::allowed_css_functions()
        .iter()
        .copied()
        .collect();
    rust_funcs.sort_unstable();
    assert_eq!(rust_funcs, js_funcs);

    assert!(script.contains(&format!(
        "const CROSSED_BOLT_PATH = '{}';",
        ScheduleStateIcons::CROSSED_BOLT_PATH
    )));
    assert!(script.contains(&format!(
        "const BOLT_PATH = '{}';",
        ScheduleStateIcons::BOLT_PATH
    )));
    let flattened = script
        .replace("'\r\n        + '", "")
        .replace("'\n        + '", "");
    assert!(flattened.contains(STANDARD_CORNER_HEADER));
}

#[test]
fn all_eleven_builtin_presets_validate_roundtrip_and_have_unique_identities() {
    let presets = ScheduleImageTemplatePresets::all();
    assert_eq!(11, presets.len());

    let expected_layouts = [
        ("minimal", "Світлий мінімалізм", "numeric"),
        ("dark", "Темний", "numeric"),
        ("contrast", "Високий контраст", "numeric"),
        ("compact", "Компактна таблиця", "standard"),
        ("bolt", "Стиль ДТЕК", "standard"),
        (
            "intervals",
            "Kyiv Digital: інтервали відключень",
            "intervals",
        ),
        ("clean", "Шкала доби з інтервалами", "clean"),
        ("timeline", "Часові смуги", "timeline"),
        ("agenda", "Список інтервалів", "agenda"),
        ("radial", "Радіальний графік", "radial"),
        ("mosaic", "Мозаїка годин", "mosaic"),
    ];

    let mut identities = HashSet::new();
    identities.insert(ScheduleImageTemplates::get_identity(Some("standard"), None).unwrap());
    identities.insert(ScheduleImageTemplates::get_identity(Some("numeric"), None).unwrap());

    for (id, label, layout) in expected_layouts {
        let preset = presets.iter().find(|p| p.id == id).unwrap();
        assert_eq!(label, preset.label);
        assert_eq!(label, ScheduleImageTemplatePresets::get_label(Some(id)));
        assert!(!preset.description.trim().is_empty());

        let upper_lookup = format!(" {} ", id.to_ascii_uppercase());
        let html = ScheduleImageTemplatePresets::try_get_html(Some(&upper_lookup)).unwrap();
        assert_eq!(preset.html, html);
        assert_eq!(
            html,
            ScheduleImageTemplates::validate_and_normalize_custom_html(html).unwrap()
        );
        assert_eq!(
            layout,
            ScheduleImageTemplates::resolve_layout(Some(id), None).unwrap()
        );

        let expected_hash = hex::encode(Sha256::digest(format!("{id}:{html}").as_bytes()));
        let actual_hash = ScheduleImageTemplates::get_identity(Some(id), None).unwrap();
        assert_eq!(expected_hash, actual_hash);
        assert_eq!(
            actual_hash,
            ScheduleImageTemplates::get_identity(Some(id), Some("unused stale upload")).unwrap()
        );
        assert!(identities.insert(actual_hash));

        let doc = Html::parse_document(html);
        let body_sel = Selector::parse("body").unwrap();
        assert_eq!(
            Some(layout),
            doc.select(&body_sel)
                .next()
                .unwrap()
                .value()
                .attr("data-schedule-layout")
        );
        let forbidden = Selector::parse("script,iframe,img,link,object,embed,form").unwrap();
        assert_eq!(0, doc.select(&forbidden).count());
        for field in ["date", "weekday", "region", "group", "address", "updatedAt"] {
            assert!(html.contains(&format!("{{{{{field}}}}}")));
        }
    }

    // Legacy splitday normalizes to radial preset
    assert_eq!(
        "radial",
        ScheduleImageTemplates::normalize_id(Some(" splitDAY "))
    );
    assert_eq!(
        ScheduleImageTemplatePresets::try_get_html(Some("radial")),
        ScheduleImageTemplatePresets::try_get_html(Some("splitday"))
    );
    assert_eq!(
        ScheduleImageTemplates::get_identity(Some("radial"), None).unwrap(),
        ScheduleImageTemplates::get_identity(Some("splitday"), None).unwrap()
    );

    assert!(ScheduleImageTemplatePresets::try_get_html(Some("standard")).is_none());
    assert!(ScheduleImageTemplatePresets::try_get_html(Some("unknown")).is_none());
    assert!(ScheduleImageTemplatePresets::try_get_html(None).is_none());

    // Invalid persisted custom template falls back cleanly to standard
    let (id, html) = ScheduleImageTemplates::normalize_subscription_template(
        Some("custom"),
        Some("<script>bad</script>"),
    );
    assert_eq!("standard", id);
    assert!(html.is_none());
}

#[test]
fn keep_layout_preserves_source_layout_except_for_markup() {
    let source = ScheduleImageTemplatePresets::try_get_html(Some("timeline")).unwrap();
    let proposal_changed = ScheduleHtmlTemplateValidator::validate_and_normalize(
        "<!doctype html><html><head><style>.x{color:#111;}</style></head>\
<body data-schedule-layout=\"numeric\"><main data-schedule-container>{{schedule}}</main></body></html>",
    )
    .unwrap();

    let kept = ScheduleHtmlTemplateValidator::keep_layout(&proposal_changed, source).unwrap();
    assert_eq!("timeline", ScheduleHtmlTemplateValidator::get_layout(&kept));

    // Same layout returns proposal unchanged
    let same = ScheduleHtmlTemplateValidator::keep_layout(&kept, source).unwrap();
    assert_eq!(kept, same);

    // Markup layout is preserved as the intentional exception
    let markup_proposal = ScheduleHtmlTemplateValidator::validate_and_normalize(
        "<!doctype html><html><head><style>.m{color:#111;}</style></head>\
<body data-schedule-layout=\"markup\"><main data-schedule-container>\
<div data-schedule-markup><section data-each=\"group\">{{group.name}}</section></div>\
{{schedule}}</main></body></html>",
    )
    .unwrap();
    let kept_markup = ScheduleHtmlTemplateValidator::keep_layout(&markup_proposal, source).unwrap();
    assert_eq!(markup_proposal, kept_markup);
    assert_eq!(
        "markup",
        ScheduleHtmlTemplateValidator::get_layout(&kept_markup)
    );
}
