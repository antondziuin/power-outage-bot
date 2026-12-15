use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use ego_tree::{NodeId, NodeRef};
use regex::Regex;
use scraper::Node;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::changes::change_legend_html;
use crate::custom_renderer::html_encode;
use crate::error::{RenderError, Result};
use crate::templates::{ScheduleImageTemplatePresets, ScheduleImageTemplates};
use crate::validator::{
    find_first_element, get_attr, inspect_document_root, parse_html_document,
    ScheduleHtmlTemplateValidator,
};

/// Preview catalog item returned to the WebApp Template Editor.
/// Mirrors `DTEK.TelegramAddressWebApp/Services/ScheduleTemplatePreview`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleTemplatePreview {
    pub id: String,
    pub label: String,
    pub description: String,
    pub html: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_html: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_width: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_height: Option<i32>,
}

/// Subscription context needed to build the WebApp template preview catalog.
#[derive(Debug, Clone, Default)]
pub struct PreviewSubscriptionInfo {
    pub region_id: Option<String>,
    pub group_key: Option<String>,
    pub group_label: Option<String>,
    pub address_label: String,
    pub is_all_groups_subscription: bool,
    pub image_template_id: Option<String>,
}

/// Template directory lookup options for [`ScheduleTemplatePreviewCatalog`].
#[derive(Debug, Clone)]
pub struct PreviewCatalogOptions {
    pub template_directory: String,
    pub template_file_name: String,
    pub base_directory: Option<PathBuf>,
}

impl Default for PreviewCatalogOptions {
    fn default() -> Self {
        Self {
            template_directory: "templates/html".to_owned(),
            template_file_name: "day-template.html".to_owned(),
            base_directory: None,
        }
    }
}

impl From<&dtek_core::config::TelegramAddressWebAppOptions> for PreviewCatalogOptions {
    fn from(opts: &dtek_core::config::TelegramAddressWebAppOptions) -> Self {
        Self {
            template_directory: opts.template_directory.clone(),
            template_file_name: opts.template_file_name.clone(),
            base_directory: if opts.data_directory.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(opts.data_directory.trim()))
            },
        }
    }
}

/// Builds the full WebApp Template Editor catalog (native templates with inlined CSS/SVG + demo data,
/// plus all static built-in presets).
/// Mirrors `DTEK.TelegramAddressWebApp/Services/ScheduleTemplatePreviewCatalog.cs`.
pub struct ScheduleTemplatePreviewCatalog;

impl ScheduleTemplatePreviewCatalog {
    /// Twelve groups still fit side by side; larger regions need a row-stacked design.
    pub const MAXIMUM_COLUMN_GROUPS: usize = 12;

    /// Async-safe catalog builder (runs disk I/O via `spawn_blocking`).
    pub async fn build_async(
        info: PreviewSubscriptionInfo,
        options: PreviewCatalogOptions,
    ) -> Vec<ScheduleTemplatePreview> {
        tokio::task::spawn_blocking(move || Self::build(&info, &options))
            .await
            .unwrap_or_default()
    }

    /// Synchronous catalog builder (for tests or blocking contexts).
    #[must_use]
    pub fn build(
        info: &PreviewSubscriptionInfo,
        options: &PreviewCatalogOptions,
    ) -> Vec<ScheduleTemplatePreview> {
        let mut catalog = Vec::with_capacity(12);
        for id in ["standard", "numeric"] {
            match build_native_preview(id, info, options) {
                Ok(preview) => catalog.push(preview),
                Err(err) => {
                    warn!(
                        template_id = id,
                        template_directory = %options.template_directory,
                        error = %err,
                        "Native schedule preview is unavailable."
                    );
                }
            }
        }
        let current = ScheduleImageTemplates::normalize_id(info.image_template_id.as_deref());
        for preset in ScheduleImageTemplatePresets::all() {
            if preset.id == "intervals"
                && !info.is_all_groups_subscription
                && current != "intervals"
            {
                continue;
            }
            catalog.push(ScheduleTemplatePreview {
                id: preset.id.clone(),
                label: preset.label.clone(),
                description: preset.description.clone(),
                html: preset.html.clone(),
                preview_html: None,
                preview_width: None,
                preview_height: None,
            });
        }
        catalog
    }

    /// The separate `"numeric"` Kyiv Digital design is retired unless already selected.
    #[must_use]
    pub fn is_retired(id: &str, info: &PreviewSubscriptionInfo) -> bool {
        id == "numeric"
            && ScheduleImageTemplates::normalize_id(info.image_template_id.as_deref()) != "numeric"
    }

    /// Ready-made designs that put every group in its own column and so cannot fit regions with >12 groups.
    #[must_use]
    pub fn unsuitable_for(
        catalog: &[ScheduleTemplatePreview],
        info: &PreviewSubscriptionInfo,
        group_count: Option<usize>,
    ) -> Vec<String> {
        if !info.is_all_groups_subscription
            || !group_count.is_some_and(|c| c > Self::MAXIMUM_COLUMN_GROUPS)
        {
            return Vec::new();
        }
        let current = ScheduleImageTemplates::normalize_id(info.image_template_id.as_deref());
        catalog
            .iter()
            .filter(|preset| {
                preset.id != current
                    && preset.id != "standard"
                    && ScheduleHtmlTemplateValidator::get_layout(&preset.html) == "numeric"
            })
            .map(|preset| preset.id.clone())
            .collect()
    }

    /// Deterministic demo schedule state per hour (`0..24`) for WebApp native previews.
    #[must_use]
    pub fn demo_state(hour: usize) -> &'static str {
        if hour % 10 < 4 {
            "no"
        } else if hour % 10 < 6 {
            "maybe"
        } else {
            "yes"
        }
    }

    /// Adapts production stylesheet rules for the generic custom-template CSS contract.
    #[must_use]
    pub fn adapt_css(raw_css: &str) -> String {
        static COMMENT_RE: LazyLock<Option<Regex>> =
            LazyLock::new(|| Regex::new(r"/\*[\s\S]*?\*/").ok());
        static RULE_RE: LazyLock<Option<Regex>> =
            LazyLock::new(|| Regex::new(r"([^{}]+)\{([^{}]*)\}").ok());
        static SELECTOR_RE: LazyLock<Option<Regex>> =
            LazyLock::new(|| Regex::new(r"\A[a-zA-Z0-9_.# ,>+*:-]+\z").ok());
        static BLOCKED_PROPS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
            "position top right bottom left z-index isolation writing-mode text-orientation text-overflow cursor filter background-image background-repeat content appearance"
                .split(' ')
                .collect()
        });

        let mut css = match COMMENT_RE.as_ref() {
            Some(re) => re.replace_all(raw_css, "").into_owned(),
            None => raw_css.to_owned(),
        };

        // Strip `@media { ... }` blocks with brace-depth tracking.
        while let Some(media) = css.find("@media") {
            let Some(rel_open) = css.get(media..).and_then(|s| s.find('{')) else {
                break;
            };
            let opening = media + rel_open;
            let bytes = css.as_bytes();
            let mut end = opening + 1;
            let mut depth = 1usize;
            while end < bytes.len() && depth > 0 {
                match bytes.get(end) {
                    Some(b'{') => depth += 1,
                    Some(b'}') => depth -= 1,
                    _ => {}
                }
                end += 1;
            }
            css.replace_range(media..end, "");
        }

        css = css
            .replace(".day-slot-state-", ".schedule-state-")
            .replace(".day-slot-time-half-", ".schedule-time-half-")
            .replace(".day-slot-time", ".schedule-time")
            .replace(".day-slot", ".schedule-slot")
            .replace(".day-grid", ".schedule-grid")
            .replace("#matrix", ".schedule-table");

        let mut result = String::with_capacity(css.len());
        if let Some(rule_re) = RULE_RE.as_ref() {
            for caps in rule_re.captures_iter(&css) {
                let selector = caps.get(1).map_or("", |m| m.as_str()).trim();
                if selector.chars().count() > 512
                    || !SELECTOR_RE.as_ref().is_some_and(|re| re.is_match(selector))
                {
                    continue;
                }
                let raw_decls = caps.get(2).map_or("", |m| m.as_str());
                let declarations: Vec<&str> = raw_decls
                    .split(';')
                    .map(str::trim)
                    .filter(|d| {
                        let Some((prop, _)) = d.split_once(':') else {
                            return false;
                        };
                        !BLOCKED_PROPS.contains(prop.trim())
                    })
                    .collect();
                if !declarations.is_empty() {
                    result.push_str(selector);
                    result.push('{');
                    result.push_str(&declarations.join(";"));
                    result.push('}');
                }
            }
        }
        result
    }
}

fn build_native_preview(
    id: &str,
    info: &PreviewSubscriptionInfo,
    options: &PreviewCatalogOptions,
) -> Result<ScheduleTemplatePreview> {
    let regional = info.is_all_groups_subscription;
    let numeric = id == "numeric";
    let template_path = resolve_template_path(info, options, numeric)?;
    let directory = template_path.parent().ok_or_else(|| {
        RenderError::TemplateNotFound("Native template has no parent directory.".to_owned())
    })?;
    let source = std::fs::read_to_string(&template_path)?;
    let dom = parse_html_document(&source);
    let (_, html_root_id) = inspect_document_root(&dom);
    let Some(root_el) = html_root_id.and_then(|nid| dom.tree.get(nid)) else {
        return Err(RenderError::Validation(
            "Native schedule template is missing <html>.".to_owned(),
        ));
    };

    let mut overrides = PreviewDomOverrides::default();
    let mut css_parts: Vec<String> = Vec::new();
    collect_and_inline_assets(root_el, directory, &mut overrides, &mut css_parts)?;

    let schedule_id = if regional { "matrix" } else { "dayGrid" };
    let schedule_el = find_element_by_id(root_el, schedule_id).ok_or_else(|| {
        RenderError::Validation(
            "The native schedule template does not contain its schedule element.".to_owned(),
        )
    })?;

    let css = css_parts.join("\n");
    let body_class = find_first_element(root_el, "body")
        .and_then(|b| get_attr(b, "class"))
        .map_or_else(
            || {
                if regional {
                    "day-groups-template".to_owned()
                } else {
                    "day-template".to_owned()
                }
            },
            ToOwned::to_owned,
        );
    let info_label_class = if regional {
        "day-groups-info-label"
    } else {
        "day-info-label"
    };
    let info_label = find_element_by_class(root_el, info_label_class).map(text_content);

    let export = export_template(&css, regional, numeric, &body_class, info_label.as_deref())?;
    let preview_width = if regional && !numeric { 1120 } else { 860 };

    if regional {
        set_text_by_id(
            root_el,
            "dayGroupsTitle",
            "Усі групи · 9 листопада 2026",
            &mut overrides,
        );
        set_text_by_id(
            root_el,
            "dayGroupsRegion",
            "Приклад області",
            &mut overrides,
        );
        set_text_by_id(root_el, "dayGroupsWeekday", "Понеділок", &mut overrides);
        overrides
            .inner_html
            .insert(schedule_el.id(), build_matrix(numeric, directory)?);
    } else {
        set_text_by_id(root_el, "dayAddress", &info.address_label, &mut overrides);
        let group_text = match info.group_label.as_deref() {
            Some(lbl) if !lbl.trim().is_empty() => lbl.to_owned(),
            _ => format!(
                "Група {}",
                info.group_key
                    .as_deref()
                    .unwrap_or("1.1")
                    .replace("GPV", "")
            ),
        };
        set_text_by_id(root_el, "dayGroup", &group_text, &mut overrides);
        set_text_by_id(
            root_el,
            "dayWeekday",
            "Понеділок, 9 листопада 2026",
            &mut overrides,
        );
        set_text_by_id(
            root_el,
            "dayOutageMode",
            "Активний режим зараз: погодинні відключення",
            &mut overrides,
        );
        if let Some(tabs) = find_element_by_id(root_el, "dayTabs") {
            let tabs_html: String = ["Пн", "Вт", "Ср", "Чт", "Пт", "Сб", "Нд"]
                .iter()
                .enumerate()
                .map(|(index, label)| {
                    format!(
                        "<span class=\"day-tab{}\" style=\"text-align:center\">{label}</span>",
                        if index == 0 { " is-active" } else { "" }
                    )
                })
                .collect();
            overrides.inner_html.insert(tabs.id(), tabs_html);
        }
        let mut slots_html = String::new();
        for hour in 0..24 {
            slots_html.push_str(&build_demo_slot(hour, directory, true)?);
        }
        overrides.inner_html.insert(schedule_el.id(), slots_html);
        if let Some(now_item) = find_element_by_id(root_el, "dayLegendNowItem") {
            overrides.removed.insert(now_item.id());
        }
    }
    set_text_by_id(
        root_el,
        "lastUpdated",
        "Оновлено: 09.11.2026 13:21",
        &mut overrides,
    );

    let mut kinds = BTreeSet::new();
    for hour in 0..24 {
        let ch = demo_change(hour);
        if !ch.is_empty() {
            kinds.insert(ch.to_owned());
        }
    }
    let legend_template = format!(
        "<template id=\"schedule-preview-change-legend\">{}</template><template id=\"schedule-preview-change-intervals\"><div class=\"delta-row\">{}</div></template>",
        change_legend_html(&kinds),
        crate::changes::change_ranges(&(0..48).map(|i|demo_change(i/2).to_owned()).collect::<Vec<_>>())
    );
    let anchor = if regional {
        closest_with_class(schedule_el, "table-wrap").unwrap_or(schedule_el)
    } else {
        schedule_el
    };
    overrides.after_end.insert(anchor.id(), legend_template);

    let height = if regional {
        if numeric {
            1300
        } else {
            900
        }
    } else {
        1000
    };

    let mut preview = String::with_capacity(source.len().saturating_add(4096));
    preview.push_str("<!doctype html>\n");
    serialize_preview_node(root_el, &overrides, &mut preview);

    let label = if numeric {
        "Kyiv Digital: групи колонками"
    } else {
        "Kyiv Digital (стандартний)"
    };
    let description = if regional {
        if numeric {
            "Групи колонками, усі 24 години вниз. Справжній вигляд графіка для області."
        } else {
            "Усі 24 години по горизонталі, групи рядками. Справжній вигляд графіка для області."
        }
    } else {
        "Індивідуальний графік: 24 погодинні клітинки зі станами та легендою."
    };

    Ok(ScheduleTemplatePreview {
        id: id.to_owned(),
        label: label.to_owned(),
        description: description.to_owned(),
        html: export,
        preview_html: Some(preview),
        preview_width: Some(preview_width),
        preview_height: Some(height),
    })
}

#[derive(Default)]
struct PreviewDomOverrides {
    removed: HashSet<NodeId>,
    outer_html: HashMap<NodeId, String>,
    inner_html: HashMap<NodeId, String>,
    text_override: HashMap<NodeId, String>,
    after_end: HashMap<NodeId, String>,
}

fn collect_and_inline_assets(
    node: NodeRef<'_, Node>,
    directory: &Path,
    overrides: &mut PreviewDomOverrides,
    css_parts: &mut Vec<String>,
) -> Result<()> {
    if let Node::Element(el) = node.value() {
        let tag = el.name.local.as_ref();
        if tag == "script" {
            overrides.removed.insert(node.id());
            return Ok(());
        }
        if tag == "link"
            && get_attr(node, "rel").is_some_and(|r| r.eq_ignore_ascii_case("stylesheet"))
        {
            let href = get_attr(node, "href").unwrap_or("");
            let file_name = Path::new(href).file_name().ok_or_else(|| {
                RenderError::TemplateNotFound(format!("Invalid stylesheet href: {href}"))
            })?;
            let css_text = std::fs::read_to_string(directory.join(file_name))?;
            css_parts.push(css_text.clone());
            overrides
                .outer_html
                .insert(node.id(), format!("<style>{css_text}</style>"));
            return Ok(());
        }
        if tag == "style" {
            css_parts.push(text_content(node));
            return Ok(());
        }
        if tag == "img" {
            let src = get_attr(node, "src").unwrap_or("");
            let icon = Path::new(src)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let class_name = get_attr(node, "class").unwrap_or("");
            let inline_svg = inline_icon_svg(directory, icon, class_name)?;
            overrides.outer_html.insert(node.id(), inline_svg);
            return Ok(());
        }
    }
    for child in node.children() {
        collect_and_inline_assets(child, directory, overrides, css_parts)?;
    }
    Ok(())
}

fn serialize_preview_node(
    node: NodeRef<'_, Node>,
    overrides: &PreviewDomOverrides,
    out: &mut String,
) {
    let key = node.id();
    if overrides.removed.contains(&key) {
        return;
    }
    if let Some(raw_outer) = overrides.outer_html.get(&key) {
        out.push_str(raw_outer);
        if let Some(after) = overrides.after_end.get(&key) {
            out.push_str(after);
        }
        return;
    }
    match node.value() {
        Node::Element(el) => {
            let tag = el.name.local.as_ref();
            out.push('<');
            out.push_str(tag);
            for (qname, val) in &el.attrs {
                out.push(' ');
                out.push_str(qname.local.as_ref());
                out.push_str("=\"");
                for ch in val.chars() {
                    match ch {
                        '&' => out.push_str("&amp;"),
                        '\u{00A0}' => out.push_str("&nbsp;"),
                        '"' => out.push_str("&quot;"),
                        _ => out.push(ch),
                    }
                }
                out.push('"');
            }
            out.push('>');
            if matches!(tag, "meta" | "br" | "hr" | "col" | "img" | "link" | "input") {
                if let Some(after) = overrides.after_end.get(&key) {
                    out.push_str(after);
                }
                return;
            }
            if let Some(raw_inner) = overrides.inner_html.get(&key) {
                out.push_str(raw_inner);
            } else if let Some(text_val) = overrides.text_override.get(&key) {
                out.push_str(&html_encode(text_val));
            } else if tag == "style" {
                for child in node.children() {
                    if let Node::Text(txt) = child.value() {
                        out.push_str(txt.text.as_ref());
                    }
                }
            } else {
                for child in node.children() {
                    serialize_preview_node(child, overrides, out);
                }
            }
            out.push_str("</");
            out.push_str(tag);
            out.push('>');
            if let Some(after) = overrides.after_end.get(&key) {
                out.push_str(after);
            }
        }
        Node::Text(txt) => {
            for ch in txt.text.chars() {
                match ch {
                    '&' => out.push_str("&amp;"),
                    '\u{00A0}' => out.push_str("&nbsp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    _ => out.push(ch),
                }
            }
        }
        _ => {}
    }
}

fn set_text_by_id(
    root: NodeRef<'_, Node>,
    id: &str,
    text: &str,
    overrides: &mut PreviewDomOverrides,
) {
    if let Some(el) = find_element_by_id(root, id) {
        overrides.text_override.insert(el.id(), text.to_owned());
    }
}

fn find_element_by_id<'a>(node: NodeRef<'a, Node>, target_id: &str) -> Option<NodeRef<'a, Node>> {
    if get_attr(node, "id") == Some(target_id) {
        return Some(node);
    }
    for child in node.children() {
        if let Some(found) = find_element_by_id(child, target_id) {
            return Some(found);
        }
    }
    None
}

fn has_class(node: NodeRef<'_, Node>, class_name: &str) -> bool {
    get_attr(node, "class").is_some_and(|cls| cls.split_whitespace().any(|c| c == class_name))
}

fn find_element_by_class<'a>(
    node: NodeRef<'a, Node>,
    class_name: &str,
) -> Option<NodeRef<'a, Node>> {
    if has_class(node, class_name) {
        return Some(node);
    }
    for child in node.children() {
        if let Some(found) = find_element_by_class(child, class_name) {
            return Some(found);
        }
    }
    None
}

fn closest_with_class<'a>(node: NodeRef<'a, Node>, class_name: &str) -> Option<NodeRef<'a, Node>> {
    let mut current = Some(node);
    while let Some(n) = current {
        if has_class(n, class_name) {
            return Some(n);
        }
        current = n.parent();
    }
    None
}

fn text_content(node: NodeRef<'_, Node>) -> String {
    let mut out = String::new();
    collect_text(node, &mut out);
    out
}

fn collect_text(node: NodeRef<'_, Node>, out: &mut String) {
    match node.value() {
        Node::Text(txt) => out.push_str(txt.text.as_ref()),
        Node::Element(_) | Node::Document => {
            for child in node.children() {
                collect_text(child, out);
            }
        }
        _ => {}
    }
}

fn demo_change(hour: usize) -> &'static str {
    let now = ScheduleTemplatePreviewCatalog::demo_state(hour);
    let before = ScheduleTemplatePreviewCatalog::demo_state((hour + 23) % 24);
    if now == before {
        ""
    } else if now == "yes" {
        "removed"
    } else if before == "yes" {
        "added"
    } else {
        "changed"
    }
}

fn demo_change_class(hour: usize) -> String {
    let kind = demo_change(hour);
    if kind.is_empty() {
        String::new()
    } else {
        format!(" schedule-preview-change-{kind}")
    }
}

fn build_matrix(numeric: bool, directory: &Path) -> Result<String> {
    let labels: Vec<String> = (0..12)
        .map(|i| format!("{}.{}", i / 2 + 1, i % 2 + 1))
        .collect();
    let mut html = String::from("<thead><tr>");
    if numeric {
        for label in &labels {
            html.push_str("<th scope=\"col\">");
            html.push_str(label);
            html.push_str("</th>");
        }
    } else {
        html.push_str("<th class=\"corner-split\"><span class=\"corner-top\">Час</span><span class=\"corner-bottom\">Група</span></th>");
        for hour in 0..24 {
            html.push_str(&format!(
                "<th><div class=\"vlabel\">{hour:02}:00</div></th>"
            ));
        }
    }
    html.push_str("</tr></thead><tbody>");
    let rows = if numeric { 24 } else { labels.len() };
    let cols = if numeric { labels.len() } else { 24 };
    for row in 0..rows {
        html.push_str("<tr>");
        if !numeric {
            if let Some(label) = labels.get(row) {
                html.push_str("<th scope=\"row\">Група ");
                html.push_str(label);
                html.push_str("</th>");
            }
        }
        for col in 0..cols {
            let hour = if numeric { row } else { col };
            let state = ScheduleTemplatePreviewCatalog::demo_state(hour);
            html.push_str("<td class=\"state-");
            html.push_str(state);
            if !numeric {
                html.push_str(&demo_change_class(hour));
            }
            html.push_str("\">");
            if numeric {
                html.push_str(&build_demo_slot(hour, directory, false)?);
            } else if state != "yes" {
                html.push_str(&inline_icon_svg(directory, state, "cell-icon")?);
            }
            html.push_str("</td>");
        }
        html.push_str("</tr>");
    }
    html.push_str("</tbody>");
    Ok(html)
}

fn build_demo_slot(hour: usize, directory: &Path, with_icons: bool) -> Result<String> {
    let state = ScheduleTemplatePreviewCatalog::demo_state(hour);
    let icon = if with_icons {
        inline_icon_svg(
            directory,
            state,
            &format!("day-slot-icon day-slot-icon-{state}"),
        )?
    } else {
        String::new()
    };
    Ok(format!(
        "<div class=\"day-slot day-slot-state-{state}{}\"><div class=\"day-slot-content\">{icon}<span class=\"day-slot-time\">{hour:02}:00</span></div></div>",
        demo_change_class(hour)
    ))
}

fn inline_icon_svg(directory: &Path, state: &str, class_name: &str) -> Result<String> {
    static SVG_CLEAN_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"<defs>[\s\S]*?</defs>|</?g\b[^>]*>").ok());
    if !matches!(state, "yes" | "no" | "maybe") {
        return Ok(String::new());
    }
    let mut svg = std::fs::read_to_string(directory.join("icons").join(format!("{state}.svg")))?;
    if let Some(re) = SVG_CLEAN_RE.as_ref() {
        svg = re.replace_all(&svg, "").into_owned();
    }
    let replacement = format!(
        "<svg class=\"{}\" aria-hidden=\"true\" ",
        html_encode(class_name)
    );
    Ok(svg.replacen("<svg ", &replacement, 1))
}

fn export_template(
    css: &str,
    regional: bool,
    numeric: bool,
    body_class: &str,
    info_label: Option<&str>,
) -> Result<String> {
    let layout = if regional && !numeric {
        "standard"
    } else {
        "numeric"
    };
    let label = html_encode(match info_label {
        Some(s) if !s.trim().is_empty() => s.trim(),
        _ => "Графік відключень",
    });
    let mut adapted = ScheduleTemplatePreviewCatalog::adapt_css(css);
    adapted.push_str(
        ".schedule-grid{display:grid;grid-template-columns:repeat(4,minmax(0,1fr));gap:12px}\
.schedule-time-half-left,.schedule-time-half-right{width:50%}.schedule-time-half-left{text-align:right}.schedule-time-half-right{text-align:left}\
.schedule-table{width:100%;table-layout:fixed}.schedule-table th{text-align:center}\
.weekday-name{text-transform:capitalize}",
    );
    if regional {
        adapted.push_str(&regional_css(layout == "standard"));
    } else {
        adapted.push_str(ADDRESS_CSS);
    }

    let body = if regional {
        let legend: String = [
            ("yes", "є світло"),
            ("no", "немає світла"),
            ("maybe", "можливе відключення"),
        ]
        .iter()
        .map(|(state, text)| {
            let marker = if *state == "yes" {
                String::new()
            } else {
                format!("<i data-schedule-icon=\"{state}\"></i>")
            };
            format!(
                "<div class=\"day-groups-legend-item\"><span class=\"legend-box legend-box-{state}\">{marker}</span>{text}</div>"
            )
        })
        .collect();
        format!(
            "<main class=\"container day-groups-container\" data-schedule-container><section class=\"panel day-groups-info\">\
<p class=\"day-groups-info-label\">{label}</p><h1 class=\"day-groups-info-title\">{{{{group}}}} · {{{{date}}}}</h1>\
<p class=\"day-groups-info-region\">{{{{region}}}}</p><p class=\"day-groups-info-weekday weekday-name\">{{{{weekday}}}}</p></section>\
<section class=\"panel day-groups-panel\"><div class=\"table-wrap\">{{{{schedule}}}}</div><div class=\"day-groups-legend\">{legend}\
<div class=\"day-groups-updated\">Оновлено: {{{{updatedAt}}}}</div></div></section></main>"
        )
    } else {
        let legend: String = [
            ("yes", "є світло"),
            ("no", "немає світла"),
            ("maybe", "можливе відключення"),
        ]
        .iter()
        .map(|(state, text)| {
            format!(
                "<div class=\"day-legend-item\"><span class=\"day-legend-dot is-{state}\"></span>{text}</div>"
            )
        })
        .collect();
        format!(
            "<main class=\"container day-container\" data-schedule-container><section class=\"panel day-info\">\
<p class=\"day-info-label\">{label}</p><h1 class=\"day-info-address\">{{{{address}}}}</h1>\
<p class=\"day-info-group\">{{{{group}}}}</p><p class=\"day-info-weekday\"><span class=\"weekday-name\">{{{{weekday}}}}</span>, {{{{date}}}}</p></section>\
<section class=\"panel day-panel\"><div data-schedule-weekdays></div>{{{{schedule}}}}<div class=\"day-legend\">{legend}\
<div class=\"day-updated\">Оновлено: {{{{updatedAt}}}}</div></div></section></main>"
        )
    };

    let html = format!(
        "<!doctype html><html lang=\"uk\"><head><meta charset=\"utf-8\"><title>Графік відключень</title><style>{adapted}</style></head>\
<body class=\"{body_class}\" data-schedule-layout=\"{layout}\">{body}</body></html>"
    );
    ScheduleHtmlTemplateValidator::validate_and_normalize(&html)
}

const ADDRESS_CSS: &str = concat!(
    ".schedule-weekdays{background:#d2d3d7;border-radius:999px;padding:6px;margin-bottom:18px}",
    ".schedule-weekday{border-radius:999px;color:#10131a;font-size:16px;line-height:1;font-weight:500;padding:11px 0}",
    ".schedule-weekday.is-active{background:#f1f2f4;font-weight:700}",
    ".schedule-grid .schedule-slot{gap:8px}.schedule-grid .schedule-time{width:auto}",
    ".schedule-grid .schedule-time-half-left,.schedule-grid .schedule-time-half-right{width:auto}",
    ".schedule-grid .schedule-icon{display:block;width:18px;height:18px}.schedule-grid .schedule-icon-split{display:none}",
    ".schedule-grid .schedule-icon-yes{color:#ffe500}.schedule-grid .schedule-icon-maybe{opacity:0.6}"
);

fn regional_css(standard: bool) -> String {
    let mut css = String::from(concat!(
        ".day-groups-legend .legend-box{display:inline-flex;align-items:center;justify-content:center;width:30px;height:38px;border:1px solid #e2e8f0;box-sizing:border-box}",
        ".day-groups-legend .schedule-icon-no{color:#000000}.day-groups-legend .schedule-icon-maybe{color:#9ea3a9}",
        ".day-groups-legend .legend-box-yes{background:#ffffff}.day-groups-legend .legend-box-no,.day-groups-legend .legend-box-maybe{background:#dadbdf}",
        ".day-groups-container{display:block}"
    ));
    if !standard {
        return css;
    }
    css.push_str(concat!(
        ".schedule-table .schedule-slot{height:38px;border:0;border-radius:0;color:#111111}.schedule-table .schedule-time{display:none}",
        ".schedule-table thead th{height:55px;font-size:12px}",
        ".schedule-table .schedule-hour{writing-mode:vertical-rl;text-orientation:mixed;letter-spacing:0.3px}",
        ".schedule-table .schedule-corner{width:84px;padding:6px 10px;background:linear-gradient(27.5deg,rgba(203,213,225,0) 49.5%,#cbd5e1 50%,rgba(203,213,225,0) 50.5%),#f1f5f9}",
        ".schedule-table .schedule-corner-labels{display:flex;flex-direction:column-reverse;justify-content:space-between;height:42px}",
        ".schedule-table .schedule-corner-separator{display:none}.schedule-table .schedule-corner-group{text-align:left}",
        ".schedule-table .schedule-corner-time{text-align:right;text-transform:capitalize}",
        ".schedule-table tbody th{text-align:left;font-size:12px}.schedule-table .schedule-group-prefix{display:inline}",
        ".schedule-table .schedule-icon{display:block;width:20px;height:20px}.schedule-table .schedule-icon-yes{display:none}",
        ".schedule-table .schedule-icon-no,.schedule-table .schedule-icon-tone-no{color:#000000}",
        ".schedule-table .schedule-icon-maybe,.schedule-table .schedule-icon-tone-maybe{color:#9ea3a9}.schedule-table .schedule-icon-tone-yes{color:#f2b200}",
        ".schedule-table .schedule-state-yes{background:#ffffff}.schedule-table .schedule-state-no,.schedule-table .schedule-state-maybe{background:#dadbdf}"
    ));
    for (state, left, right) in [
        ("first", "no", "yes"),
        ("second", "yes", "no"),
        ("mfirst", "maybe", "yes"),
        ("msecond", "yes", "maybe"),
        ("nmfirst", "no", "maybe"),
        ("nmsecond", "maybe", "no"),
    ] {
        let bg = |v: &str| if v == "yes" { "#ffffff" } else { "#dadbdf" };
        css.push_str(&format!(
            ".schedule-table .schedule-state-{state}{{background:linear-gradient(90deg,{} 0 50%,{} 50% 100%)}}",
            bg(left),
            bg(right)
        ));
    }
    css
}

fn resolve_template_path(
    info: &PreviewSubscriptionInfo,
    options: &PreviewCatalogOptions,
    numeric: bool,
) -> Result<PathBuf> {
    let configured = if options.template_directory.trim().is_empty() {
        "templates/html"
    } else {
        options.template_directory.trim()
    };
    let mut directories: Vec<PathBuf> = Vec::new();
    let configured_path = PathBuf::from(configured);
    let base_dir = options
        .base_directory
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));

    if configured_path.is_absolute() {
        directories.push(configured_path);
    } else {
        directories.push(base_dir.join(configured));
        if let Ok(cwd) = std::env::current_dir() {
            directories.push(cwd.join(configured));
        }
    }
    for fallback in [
        base_dir.join("templates/html"),
        base_dir.join("../templates/html"),
        base_dir.join("../../templates/html"),
        base_dir.join("../../../templates/html"),
    ] {
        directories.push(fallback);
    }

    let mut file_names: Vec<String> = Vec::new();
    if info.is_all_groups_subscription {
        file_names.push(if numeric {
            "day-groups-numeric-template.html".to_owned()
        } else {
            "day-groups-template.html".to_owned()
        });
    } else {
        if info
            .region_id
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case("mykolaiv_obl"))
        {
            file_names.push("mykolaiv-day-template.html".to_owned());
        }
        let default_file = if options.template_file_name.trim().is_empty() {
            "day-template.html"
        } else {
            options.template_file_name.trim()
        };
        file_names.push(default_file.to_owned());
    }

    let mut seen_dirs = HashSet::new();
    for dir in directories {
        let norm_key = dir.to_string_lossy().to_ascii_lowercase();
        if !seen_dirs.insert(norm_key) {
            continue;
        }
        for file_name in &file_names {
            let candidate = dir.join(file_name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(RenderError::TemplateNotFound(
        "Native schedule templates were not found in the configured template directories."
            .to_owned(),
    ))
}
