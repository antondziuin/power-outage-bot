use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use cssparser::{Parser, ParserInput, Token};
use ego_tree::{NodeId, NodeRef};
use html5ever::tendril::TendrilSink;
use html5ever::tree_builder::TreeBuilderOpts;
use html5ever::{parse_document, ParseOpts};
use regex::Regex;
use scraper::{Html, HtmlTreeSink, Node};

use crate::error::{RenderError, Result};
use crate::icons::ScheduleStateIcons;

pub(crate) const HTML_NS: &str = "http://www.w3.org/1999/xhtml";

/// Strict allowlist HTML5 & presentation CSS validator and canonical normalizer.
/// Mirrors `Shared/ScheduleHtmlTemplateValidator.cs`.
pub struct ScheduleHtmlTemplateValidator;

impl ScheduleHtmlTemplateValidator {
    pub const MAXIMUM_HTML_BYTES: usize = 256 * 1024;
    pub const WEEKDAYS_ATTRIBUTE: &'static str = "data-schedule-weekdays";
    pub const MARKUP_ATTRIBUTE: &'static str = "data-schedule-markup";

    /// Validates an untrusted HTML template against the strict static HTML/CSS allowlist
    /// and returns its canonical normalized representation (`"<!doctype html>\n<html>..."`).
    pub fn validate_and_normalize(html: &str) -> Result<String> {
        if html.trim().is_empty() || html.len() > Self::MAXIMUM_HTML_BYTES {
            return Err(invalid(
                "HTML-шаблон має бути непорожнім файлом розміром до 256 КіБ.",
            ));
        }
        if html
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
            || html.bytes().filter(|&b| b == b'<').count() > 8000
        {
            return Err(invalid(
                "HTML містить недопустимі символи або надто багато елементів.",
            ));
        }

        let dom = parse_html_document(html.trim());
        // Strict HTML5 parse-error enforcement (mirrors AngleSharp IsStrictMode = true).
        if !dom.errors.is_empty() {
            return Err(invalid(
                "Не вдалося прочитати HTML. Перевірте структуру тегів і атрибутів.",
            ));
        }

        let (has_valid_doctype, html_root_id) = inspect_document_root(&dom);
        if !has_valid_doctype {
            return Err(invalid("Потрібен повний HTML-документ із <!doctype html>."));
        }
        let Some(root_id) = html_root_id else {
            return Err(invalid(
                "Не вдалося прочитати HTML. Перевірте структуру тегів і атрибутів.",
            ));
        };
        let Some(root_node) = dom.tree.get(root_id) else {
            return Err(invalid(
                "Не вдалося прочитати HTML. Перевірте структуру тегів і атрибутів.",
            ));
        };

        let mut ctx = VisitContext::default();
        visit(root_node, None, 0, None, false, &mut ctx)?;

        if ctx.schedule_fields != 1 {
            return Err(invalid(
                "HTML має містити рівно одне поле {{schedule}} в окремому блоці.",
            ));
        }
        if ctx.body_layout.as_deref() == Some("markup") && ctx.markup_definitions != 1 {
            return Err(invalid(
                "Макет markup потребує рівно одного блоку <div data-schedule-markup> з розміткою графіка.",
            ));
        }
        if ctx.body_layout.as_deref() != Some("markup") && ctx.markup_definitions > 0 {
            return Err(invalid(
                "Блок data-schedule-markup працює лише з data-schedule-layout=\"markup\" на body.",
            ));
        }
        if ctx.containers > 1 {
            return Err(invalid(
                "Дозволений лише один блок data-schedule-container.",
            ));
        }
        if ctx.containers == 1 && !ctx.schedule_inside_container {
            return Err(invalid(
                "Блок data-schedule-container має містити обов’язкове поле {{schedule}}.",
            ));
        }

        let mut normalized = String::with_capacity(html.len().saturating_add(32));
        normalized.push_str("<!doctype html>\n");
        serialize_html_node(root_node, None, &mut normalized);
        if normalized.len() > Self::MAXIMUM_HTML_BYTES {
            return Err(invalid(
                "HTML після нормалізації перевищує 256 КіБ. Зменште розмір шаблону.",
            ));
        }
        Ok(normalized)
    }

    /// Reads `<body data-schedule-layout="...">`, defaulting to `"numeric"` if missing or unknown.
    #[must_use]
    pub fn get_layout(html: &str) -> &'static str {
        let dom = parse_html_document(html);
        if let Some(body) = find_first_element(dom.tree.root(), "body") {
            if let Some(layout) = get_attr(body, "data-schedule-layout") {
                if let Some(&known) = LAYOUTS.get(layout) {
                    return known;
                }
            }
        }
        "numeric"
    }

    /// Restores the `source` template's `data-schedule-layout` on `proposal`'s `<body>`
    /// unless `proposal` already matches `source` or declares `"markup"`.
    /// Mirrors `TemplateAssistantService.KeepLayout`.
    pub fn keep_layout(proposal: &str, source: &str) -> Result<String> {
        let layout = Self::get_layout(source);
        let proposed = Self::get_layout(proposal);
        if proposed == layout || proposed == "markup" {
            return Ok(proposal.to_owned());
        }
        let dom = parse_html_document(proposal);
        let (_, Some(html_id)) = inspect_document_root(&dom) else {
            return Ok(proposal.to_owned());
        };
        let Some(root_node) = dom.tree.get(html_id) else {
            return Ok(proposal.to_owned());
        };
        let Some(body_node) = find_first_element(root_node, "body") else {
            return Ok(proposal.to_owned());
        };
        let body_id = body_node.id();
        let mut rewritten = String::with_capacity(proposal.len().saturating_add(64));
        rewritten.push_str("<!doctype html>\n");
        serialize_html_node_with_attr_override(
            root_node,
            None,
            Some((body_id, "data-schedule-layout", layout)),
            &mut rewritten,
        );
        Self::validate_and_normalize(&rewritten)
    }

    /// Exposes the exact allowed CSS property set (useful for parity tests against `schedule-template-core.js`).
    #[must_use]
    pub fn allowed_css_properties() -> &'static HashSet<&'static str> {
        &CSS_PROPERTIES
    }

    /// Exposes the exact allowed CSS function set.
    #[must_use]
    pub fn allowed_css_functions() -> &'static HashSet<&'static str> {
        &CSS_FUNCTIONS
    }
}

pub(crate) fn parse_html_document(html: &str) -> Html {
    let opts = ParseOpts {
        tree_builder: TreeBuilderOpts {
            scripting_enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    parse_document(HtmlTreeSink::new(Html::new_document()), opts).one(html)
}

pub(crate) fn inspect_document_root(dom: &Html) -> (bool, Option<NodeId>) {
    let mut valid_doctype = false;
    let mut html_id = None;
    for child in dom.tree.root().children() {
        match child.value() {
            Node::Doctype(dt) => {
                if dt.name().eq_ignore_ascii_case("html")
                    && dt.public_id().is_empty()
                    && dt.system_id().is_empty()
                {
                    valid_doctype = true;
                }
            }
            Node::Element(el) if el.name.local.as_ref() == "html" => {
                html_id = Some(child.id());
            }
            _ => {}
        }
    }
    (valid_doctype, html_id)
}

pub(crate) fn find_first_element<'a>(
    node: NodeRef<'a, Node>,
    tag: &str,
) -> Option<NodeRef<'a, Node>> {
    if let Node::Element(el) = node.value() {
        if el.name.local.as_ref() == tag {
            return Some(node);
        }
    }
    for child in node.children() {
        if let Some(found) = find_first_element(child, tag) {
            return Some(found);
        }
    }
    None
}

pub(crate) fn get_attr<'a>(node: NodeRef<'a, Node>, attr_name: &str) -> Option<&'a str> {
    if let Node::Element(el) = node.value() {
        for (qname, val) in &el.attrs {
            if qname.ns.as_ref().is_empty() && qname.local.as_ref() == attr_name {
                return Some(val.as_ref());
            }
        }
    }
    None
}

pub(crate) fn has_attr(node: NodeRef<'_, Node>, attr_name: &str) -> bool {
    get_attr(node, attr_name).is_some()
}

/// Serializes an HTML node following exact WHATWG HTML5 rules (comments omitted, empty attrs as `=""`,
/// raw text inside `<style>`, no `/>` on void elements). Optionally skips one `skip_id` subtree.
pub(crate) fn serialize_html_node(
    node: NodeRef<'_, Node>,
    skip_id: Option<NodeId>,
    out: &mut String,
) {
    serialize_html_node_with_attr_override(node, skip_id, None, out);
}

fn serialize_html_node_with_attr_override(
    node: NodeRef<'_, Node>,
    skip_id: Option<NodeId>,
    attr_override: Option<(NodeId, &str, &str)>,
    out: &mut String,
) {
    if skip_id.is_some_and(|id| id == node.id()) {
        return;
    }
    match node.value() {
        Node::Element(el) => {
            let tag = el.name.local.as_ref();
            out.push('<');
            out.push_str(tag);
            let target_override = attr_override
                .filter(|(id, _, _)| *id == node.id())
                .map(|(_, k, v)| (k, v));
            let mut override_written = false;
            for (qname, val) in &el.attrs {
                let local = qname.local.as_ref();
                out.push(' ');
                out.push_str(local);
                out.push_str("=\"");
                if let Some((ov_key, ov_val)) = target_override {
                    if qname.ns.as_ref().is_empty() && local == ov_key {
                        escape_attr_value(ov_val, out);
                        override_written = true;
                    } else {
                        escape_attr_value(val.as_ref(), out);
                    }
                } else {
                    escape_attr_value(val.as_ref(), out);
                }
                out.push('"');
            }
            if let Some((ov_key, ov_val)) = target_override {
                if !override_written {
                    out.push(' ');
                    out.push_str(ov_key);
                    out.push_str("=\"");
                    escape_attr_value(ov_val, out);
                    out.push('"');
                }
            }
            out.push('>');
            if VOID_ELEMENTS.contains(tag) {
                return;
            }
            if tag == "style" {
                for child in node.children() {
                    if let Node::Text(txt) = child.value() {
                        out.push_str(txt.text.as_ref());
                    }
                }
            } else {
                for child in node.children() {
                    serialize_html_node_with_attr_override(child, skip_id, attr_override, out);
                }
            }
            out.push_str("</");
            out.push_str(tag);
            out.push('>');
        }
        Node::Text(txt) => {
            escape_text_node(txt.text.as_ref(), out);
        }
        Node::Comment(_) | Node::Doctype(_) | Node::ProcessingInstruction(_) | Node::Fragment => {}
        Node::Document => {
            for child in node.children() {
                serialize_html_node_with_attr_override(child, skip_id, attr_override, out);
            }
        }
    }
}

fn escape_text_node(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '\u{00A0}' => out.push_str("&nbsp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn escape_attr_value(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '\u{00A0}' => out.push_str("&nbsp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

#[derive(Default)]
struct VisitContext {
    count: usize,
    schedule_fields: usize,
    schedule_inside_container: bool,
    markup_definitions: usize,
    containers: usize,
    body_layout: Option<String>,
}

fn visit(
    node: NodeRef<'_, Node>,
    parent_tag: Option<&str>,
    depth: usize,
    loops: Option<&[String]>,
    inside_container: bool,
    ctx: &mut VisitContext,
) -> Result<()> {
    ctx.count = ctx.count.saturating_add(1);
    if ctx.count > 4000 || depth > 32 {
        return Err(invalid(
            "HTML-шаблон надто складний: максимум 4000 вузлів і 32 рівні вкладеності.",
        ));
    }

    let mut owned_loops: Option<Vec<String>> = None;
    let mut next_inside_container = inside_container;
    let mut current_tag: Option<&str> = None;

    match node.value() {
        Node::Element(el) => {
            let tag = el.name.local.as_ref();
            current_tag = Some(tag);

            let has_markup = has_attr(node, ScheduleHtmlTemplateValidator::MARKUP_ATTRIBUTE);
            let has_directive = MARKUP_DIRECTIVES.iter().any(|&dir| has_attr(node, dir));

            if has_markup {
                if loops.is_some() {
                    return Err(invalid(
                        "Блок data-schedule-markup не може містити інший такий блок.",
                    ));
                }
                let markup_val =
                    get_attr(node, ScheduleHtmlTemplateValidator::MARKUP_ATTRIBUTE).unwrap_or("");
                if tag != "div" || !markup_val.is_empty() || has_directive {
                    return Err(invalid(
                        "Розмітка графіка задається як <div data-schedule-markup>…</div> без data-each і data-if на самому блоці.",
                    ));
                }
                ctx.markup_definitions = ctx.markup_definitions.saturating_add(1);
                owned_loops = Some(Vec::new());
            } else if let Some(active_loops) = loops {
                owned_loops = Some(validate_markup_loops(node, active_loops)?);
            } else if has_directive {
                return Err(invalid(
                    "data-each, data-if, data-if-not і data-split дозволені лише всередині <div data-schedule-markup>.",
                ));
            }

            if el.name.ns.as_ref() != HTML_NS || !TAGS.contains(tag) {
                return Err(invalid(&format!("Недозволений HTML-тег: {tag}.")));
            }

            // Legend icon marker: <i data-schedule-icon="yes|no|maybe"></i>
            if let Some(icon_val) = get_attr(node, ScheduleStateIcons::MARKER_ATTRIBUTE) {
                let has_children = node.children().next().is_some();
                if tag != "i"
                    || el.attrs.len() != 1
                    || has_children
                    || !ScheduleStateIcons::is_marker_state(Some(icon_val))
                {
                    return Err(invalid(
                        "Іконка легенди задається лише як <i data-schedule-icon=\"yes|no|maybe\"></i> без інших атрибутів і вмісту.",
                    ));
                }
                return Ok(());
            }

            // Weekday strip marker: <div data-schedule-weekdays></div>
            if let Some(week_val) =
                get_attr(node, ScheduleHtmlTemplateValidator::WEEKDAYS_ATTRIBUTE)
            {
                let has_children = node.children().next().is_some();
                if tag != "div" || el.attrs.len() != 1 || has_children || !week_val.is_empty() {
                    return Err(invalid(
                        "Смужка днів тижня задається лише як <div data-schedule-weekdays></div> без інших атрибутів і вмісту.",
                    ));
                }
                return Ok(());
            }

            if el.attrs.len() > 20 {
                return Err(invalid("Забагато атрибутів HTML-елемента."));
            }

            let effective_loops = owned_loops.as_deref().or(loops);
            let meta_name_is_viewport = tag == "meta" && get_attr(node, "name") == Some("viewport");

            for (qname, raw_val_tendril) in &el.attrs {
                if !qname.ns.as_ref().is_empty() {
                    return Err(invalid("Простори імен в атрибутах не дозволені."));
                }
                let attr_name = qname.local.as_ref();
                let raw_val = raw_val_tendril.as_ref();

                if tag == "meta" {
                    if attr_name == "charset" && raw_val.eq_ignore_ascii_case("utf-8") {
                        continue;
                    }
                    if attr_name == "name" && raw_val == "viewport" {
                        continue;
                    }
                    if attr_name == "content"
                        && meta_name_is_viewport
                        && matches_re(&VIEWPORT_CONTENT_RE, raw_val)
                    {
                        continue;
                    }
                    return Err(invalid("У meta дозволені лише UTF-8 і viewport."));
                }

                if attr_name == ScheduleHtmlTemplateValidator::MARKUP_ATTRIBUTE
                    || (effective_loops.is_some() && MARKUP_DIRECTIVES.contains(&attr_name))
                {
                    continue;
                }

                if !ATTRIBUTES.contains(attr_name) {
                    return Err(invalid(&format!(
                        "Недозволений атрибут або поле в атрибуті: {attr_name}."
                    )));
                }

                if attr_name == "data-schedule-container" {
                    ctx.containers = ctx.containers.saturating_add(1);
                    next_inside_container = true;
                }

                let value = if raw_val.contains("{{") {
                    let Some(active) = effective_loops else {
                        return Err(invalid(&format!(
                            "Недозволений атрибут або поле в атрибуті: {attr_name}."
                        )));
                    };
                    if !matches!(
                        attr_name,
                        "class" | "title" | "style" | "colspan" | "rowspan"
                    ) {
                        return Err(invalid(&format!(
                            "Недозволений атрибут або поле в атрибуті: {attr_name}."
                        )));
                    }
                    sample_attribute_fields(attr_name, raw_val, active)?
                } else {
                    raw_val.to_owned()
                };

                if attr_name == "style" {
                    validate_declarations(&value)?;
                    continue;
                }

                if value.chars().count() > 512 {
                    return Err(invalid("Значення атрибута надто довге."));
                }

                if matches!(attr_name, "class" | "id") && !matches_re(&CLASS_ID_RE, &value) {
                    return Err(invalid(
                        "class та id можуть містити лише літери, цифри, пробіли, дефіс і підкреслення.",
                    ));
                }

                if attr_name == "data-schedule-layout" {
                    if tag != "body" || !LAYOUTS.contains(value.as_str()) {
                        return Err(invalid(
                            "data-schedule-layout дозволений на body зі значенням standard, numeric, intervals, clean, timeline, agenda, radial, mosaic, splitday або markup.",
                        ));
                    }
                    ctx.body_layout = Some(value.clone());
                }

                if matches!(attr_name, "rowspan" | "colspan") {
                    let parsed = parse_dotnet_integer(&value);
                    if !parsed.is_some_and(|span| (1..=48).contains(&span)) {
                        return Err(invalid("rowspan і colspan мають бути від 1 до 48."));
                    }
                }
            }

            if tag == "style" {
                if parent_tag != Some("head") {
                    return Err(invalid("Тег style має бути в head."));
                }
                let mut css = String::new();
                for child in node.children() {
                    if let Node::Text(txt) = child.value() {
                        css.push_str(txt.text.as_ref());
                    }
                }
                validate_stylesheet(&css)?;
                return Ok(());
            }
        }
        Node::Text(txt) => {
            let data = txt.text.as_ref();
            let mut remainder = data.to_owned();
            if let Some(re) = FIELD_RE.as_ref() {
                for caps in re.captures_iter(data) {
                    let full = caps.get(0).map_or("", |m| m.as_str());
                    let name = caps.get(1).map_or("", |m| m.as_str());
                    if name.contains('.') {
                        validate_markup_field(name, loops)?;
                        remainder = remainder.replace(full, "");
                        continue;
                    }
                    if !FIELDS.contains(name) {
                        return Err(invalid(&format!("Невідоме поле шаблону: {{{{{name}}}}}.")));
                    }
                    if name == "schedule" {
                        if loops.is_some() {
                            return Err(invalid(
                                "Поле {{schedule}} не може стояти всередині <div data-schedule-markup>: туди бот підставляє вашу розмітку.",
                            ));
                        }
                        if data.trim() != "{{schedule}}"
                            || !matches!(parent_tag, Some("div" | "main" | "section" | "article"))
                        {
                            return Err(invalid(
                                "Поле {{schedule}} має бути окремим текстовим вузлом усередині div, main, section або article.",
                            ));
                        }
                        ctx.schedule_fields = ctx.schedule_fields.saturating_add(1);
                        if inside_container {
                            ctx.schedule_inside_container = true;
                        }
                    }
                    remainder = remainder.replace(full, "");
                }
            }
            if remainder.contains("{{") || remainder.contains("}}") {
                return Err(invalid("Незавершене поле шаблону."));
            }
        }
        Node::ProcessingInstruction(_) => {
            return Err(invalid("Недозволений HTML-тег."));
        }
        Node::Comment(_) | Node::Doctype(_) | Node::Document | Node::Fragment => {}
    }

    let effective_loops = owned_loops.as_deref().or(loops);
    let next_parent = current_tag.or(parent_tag);
    for child in node.children() {
        if matches!(child.value(), Node::Comment(_)) {
            continue;
        }
        visit(
            child,
            next_parent,
            depth + 1,
            effective_loops,
            next_inside_container,
            ctx,
        )?;
    }
    Ok(())
}

fn validate_markup_loops(node: NodeRef<'_, Node>, loops: &[String]) -> Result<Vec<String>> {
    let mut next_loops = loops.to_vec();
    let each = get_attr(node, "data-each");
    if let Some(loop_name) = each {
        if !MARKUP_FIELDS.contains_key(loop_name) {
            return Err(invalid(
                "data-each приймає group, hour, half, segment або run.",
            ));
        }
        if loop_name == "group" && !next_loops.is_empty() {
            return Err(invalid("Цикл data-each=\"group\" має бути зовнішнім."));
        }
        if loop_name != "group" && next_loops.iter().any(|l| l != "group") {
            return Err(invalid(
                "Цикли hour, half, segment і run не вкладаються один в одного.",
            ));
        }
        if matches!(loop_name, "segment" | "run") && !next_loops.iter().any(|l| l == "group") {
            return Err(invalid(
                "Цикли data-each=\"segment\" і \"run\" мають бути всередині data-each=\"group\".",
            ));
        }
        next_loops.push(loop_name.to_owned());
    }

    if let Some(split) = get_attr(node, "data-split") {
        let states: Vec<&str> = split.split(' ').filter(|s| !s.is_empty()).collect();
        if each != Some("segment")
            || states.is_empty()
            || states.iter().any(|s| !MARKUP_STATES.contains(*s))
        {
            return Err(invalid(
                "data-split ставиться поруч із data-each=\"segment\" і перелічує стани yes, no, maybe або unknown.",
            ));
        }
    }

    for directive in ["data-if", "data-if-not"] {
        if let Some(tests) = get_attr(node, directive) {
            let words: Vec<&str> = tests.split(' ').filter(|s| !s.is_empty()).collect();
            if words.is_empty() || words.iter().any(|t| !MARKUP_TESTS.contains(*t)) {
                let mut sorted: Vec<&str> = MARKUP_TESTS.iter().copied().collect();
                sorted.sort_unstable();
                return Err(invalid(&format!(
                    "{directive} приймає умови: {}.",
                    sorted.join(", ")
                )));
            }
        }
    }

    Ok(next_loops)
}

fn validate_markup_field(name: &str, loops: Option<&[String]>) -> Result<String> {
    let Some(active_loops) = loops else {
        return Err(invalid(&format!(
            "Поле {{{{{name}}}}} працює лише всередині <div data-schedule-markup>."
        )));
    };
    let parts: Vec<&str> = name.split('.').collect();
    if parts.len() != 2 {
        return Err(invalid(&format!("Невідоме поле шаблону: {{{{{name}}}}}.")));
    }
    let loop_name = parts.first().copied().unwrap_or("");
    let field_name = parts.get(1).copied().unwrap_or("");
    let Some(allowed_fields) = MARKUP_FIELDS.get(loop_name) else {
        return Err(invalid(&format!("Невідоме поле шаблону: {{{{{name}}}}}.")));
    };
    if !allowed_fields.contains(&field_name) {
        return Err(invalid(&format!("Невідоме поле шаблону: {{{{{name}}}}}.")));
    }
    if !active_loops.iter().any(|l| l == loop_name) {
        return Err(invalid(&format!(
            "Поле {{{{{name}}}}} має стояти всередині data-each=\"{loop_name}\"."
        )));
    }
    Ok(field_name.to_owned())
}

fn sample_attribute_fields(attribute: &str, value: &str, loops: &[String]) -> Result<String> {
    let mut sampled = String::with_capacity(value.len());
    let mut last = 0usize;
    if let Some(re) = FIELD_RE.as_ref() {
        for caps in re.captures_iter(value) {
            let Some(full) = caps.get(0) else {
                continue;
            };
            let inner = caps.get(1).map_or("", |m| m.as_str());
            if let Some(prefix) = value.get(last..full.start()) {
                sampled.push_str(prefix);
            }
            let field = validate_markup_field(inner, Some(loops))?;
            if attribute == "title" {
                sampled.push('x');
            } else if attribute == "class" {
                if MARKUP_TOKEN_FIELDS.contains(field.as_str()) {
                    sampled.push('x');
                } else {
                    let list: Vec<&str> = MARKUP_TOKEN_FIELDS.iter().copied().collect();
                    return Err(invalid(&format!(
                        "У class дозволені лише поля-позначки: {}.",
                        list.join(", ")
                    )));
                }
            } else if MARKUP_NUMBER_FIELDS.contains(field.as_str()) {
                sampled.push('1');
            } else {
                let list: Vec<&str> = MARKUP_NUMBER_FIELDS.iter().copied().collect();
                return Err(invalid(&format!(
                    "У {attribute} дозволені лише числові поля: {}.",
                    list.join(", ")
                )));
            }
            last = full.end();
        }
    }
    if let Some(tail) = value.get(last..) {
        sampled.push_str(tail);
    }
    if sampled.contains("{{") || sampled.contains("}}") {
        return Err(invalid(&format!(
            "Незавершене поле шаблону в атрибуті {attribute}."
        )));
    }
    Ok(sampled)
}

pub(crate) fn validate_stylesheet(css: &str) -> Result<()> {
    if css.chars().count() > 32768 || css.contains('@') || css.contains('\\') || css.contains("/*")
    {
        return Err(invalid(
            "CSS не може містити @-правила, escape-послідовності або коментарі; максимум 32 КіБ.",
        ));
    }
    let rules: Vec<&str> = css.split('}').collect();
    if rules.len() > 257 {
        return Err(invalid("CSS може містити максимум 256 правил."));
    }
    for (index, raw_rule) in rules.iter().enumerate() {
        let rule = raw_rule.trim();
        if rule.is_empty() {
            continue;
        }
        if index + 1 == rules.len() {
            return Err(invalid("Незакрите CSS-правило."));
        }
        let Some(opening) = rule.find('{') else {
            return Err(invalid("Некоректне CSS-правило."));
        };
        if opening < 1
            || rule
                .get(opening + 1..)
                .is_some_and(|rest| rest.contains('{'))
        {
            return Err(invalid("Некоректне CSS-правило."));
        }
        let selector = rule.get(..opening).unwrap_or("").trim();
        if selector.chars().count() > 512 || !matches_re(&CSS_SELECTOR_RE, selector) {
            return Err(invalid(
                "У CSS дозволені прості селектори тегів, класів та id.",
            ));
        }
        let body = rule.get(opening + 1..).unwrap_or("");
        validate_declarations(body)?;
    }
    Ok(())
}

pub(crate) fn validate_declarations(declarations: &str) -> Result<()> {
    if declarations.chars().count() > 32768
        || declarations
            .bytes()
            .any(|b| matches!(b, b'@' | b'\\' | b'{' | b'}' | b'<' | b'>'))
        || declarations.contains("/*")
    {
        return Err(invalid("Недозволена конструкція CSS."));
    }
    for declaration in declarations.split(';') {
        if declaration.trim().is_empty() {
            continue;
        }
        let Some(colon) = declaration.find(':') else {
            return Err(invalid("CSS-властивість має містити назву та значення."));
        };
        if colon == 0 {
            return Err(invalid("CSS-властивість має містити назву та значення."));
        }
        let name = declaration
            .get(..colon)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let value = declaration.get(colon + 1..).unwrap_or("").trim();
        if !CSS_PROPERTIES.contains(name.as_str()) && !matches_re(&CSS_CUSTOM_PROP_RE, &name) {
            return Err(invalid(&format!("Недозволена CSS-властивість: {name}.")));
        }
        if value.is_empty() || value.chars().count() > 512 || !matches_re(&CSS_VALUE_RE, value) {
            return Err(invalid(&format!(
                "Недозволене значення CSS-властивості: {name}."
            )));
        }
        if let Some(re) = CSS_FUNC_RE.as_ref() {
            for caps in re.captures_iter(value) {
                let func_raw = caps.get(1).map_or("", |m| m.as_str());
                let func = func_raw.to_ascii_lowercase();
                if !CSS_FUNCTIONS.contains(func.as_str()) {
                    return Err(invalid(&format!("Недозволена CSS-функція: {func_raw}.")));
                }
            }
        }
        validate_css_value_tokens(value, &name)?;
        validate_css_numeric_bounds(value)?;
    }
    Ok(())
}

fn validate_css_value_tokens(value: &str, prop_name: &str) -> Result<()> {
    let mut input = ParserInput::new(value);
    let mut parser = Parser::new(&mut input);
    scan_css_tokens(&mut parser, prop_name)
}

fn scan_css_tokens(parser: &mut Parser<'_, '_>, prop_name: &str) -> Result<()> {
    while !parser.is_exhausted() {
        let token = match parser.next_including_whitespace_and_comments() {
            Ok(tok) => tok.clone(),
            Err(_) => break,
        };
        match token {
            Token::UnquotedUrl(_)
            | Token::BadUrl(_)
            | Token::AtKeyword(_)
            | Token::BadString(_) => {
                return Err(invalid(&format!(
                    "Недозволене значення CSS-властивості: {prop_name}."
                )));
            }
            Token::Function(func_name) => {
                let lower = func_name.as_ref().to_ascii_lowercase();
                if !CSS_FUNCTIONS.contains(lower.as_str()) {
                    return Err(invalid(&format!(
                        "Недозволена CSS-функція: {}.",
                        func_name.as_ref()
                    )));
                }
                let nested_res: std::result::Result<(), cssparser::ParseError<'_, RenderError>> =
                    parser.parse_nested_block(|nested| {
                        scan_css_tokens(nested, prop_name)
                            .map_err(|err| nested.new_custom_error(err))
                    });
                if let Err(err) = nested_res {
                    match err.kind {
                        cssparser::ParseErrorKind::Custom(render_err) => return Err(render_err),
                        cssparser::ParseErrorKind::Basic(_) => {
                            return Err(invalid(&format!(
                                "Недозволене значення CSS-властивості: {prop_name}."
                            )));
                        }
                    }
                }
            }
            Token::ParenthesisBlock => {
                let nested_res: std::result::Result<(), cssparser::ParseError<'_, RenderError>> =
                    parser.parse_nested_block(|nested| {
                        scan_css_tokens(nested, prop_name)
                            .map_err(|err| nested.new_custom_error(err))
                    });
                if let Err(err) = nested_res {
                    match err.kind {
                        cssparser::ParseErrorKind::Custom(render_err) => return Err(render_err),
                        cssparser::ParseErrorKind::Basic(_) => {
                            return Err(invalid(&format!(
                                "Недозволене значення CSS-властивості: {prop_name}."
                            )));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_css_numeric_bounds(value: &str) -> Result<()> {
    let bytes = value.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let prev_blocked = i > 0
            && bytes
                .get(i - 1)
                .is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'#');
        if !prev_blocked {
            if let Some(end) = match_css_number(bytes, i) {
                if let Some(slice) = value.get(i..end) {
                    let parsed = slice.parse::<f64>();
                    if !parsed.is_ok_and(|n| n.is_finite() && n.abs() <= 4096.0) {
                        return Err(invalid("Числові значення CSS не можуть перевищувати 4096."));
                    }
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    Ok(())
}

fn match_css_number(bytes: &[u8], start: usize) -> Option<usize> {
    let mut pos = start;
    if matches!(bytes.get(pos), Some(b'+' | b'-')) {
        pos += 1;
    }
    let digit_start = pos;
    while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
        pos += 1;
    }
    let has_int = pos > digit_start;
    if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        let frac_start = pos;
        while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        if !has_int && pos == frac_start {
            return None;
        }
    } else if !has_int {
        return None;
    }

    if matches!(bytes.get(pos), Some(b'e' | b'E')) {
        let exp_start = pos;
        pos += 1;
        if matches!(bytes.get(pos), Some(b'+' | b'-')) {
            pos += 1;
        }
        let exp_digits = pos;
        while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        if pos == exp_digits {
            pos = exp_start;
        }
    }
    Some(pos)
}

pub(crate) fn parse_dotnet_integer(raw: &str) -> Option<i32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let unsigned_or_signed = trimmed.strip_prefix('+').unwrap_or(trimmed);
    unsigned_or_signed.parse::<i32>().ok()
}

fn matches_re(re: &LazyLock<Option<Regex>>, value: &str) -> bool {
    re.as_ref().is_some_and(|r| r.is_match(value))
}

fn invalid(message: &str) -> RenderError {
    RenderError::Validation(message.to_owned())
}

static VOID_ELEMENTS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| HashSet::from(["meta", "br", "hr", "col"]));

static TAGS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    "html head title meta style body main section article header footer div span table caption colgroup col thead tbody tfoot tr th td p h1 h2 h3 h4 h5 h6 small strong em b i u br hr ul ol li"
        .split(' ')
        .collect()
});

static ATTRIBUTES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    "class id style title lang dir role aria-label aria-hidden colspan rowspan scope data-schedule-layout data-schedule-container"
        .split(' ')
        .collect()
});

static FIELDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "schedule",
        "date",
        "weekday",
        "region",
        "group",
        "address",
        "updatedAt",
    ])
});

static LAYOUTS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "standard",
        "numeric",
        "intervals",
        "clean",
        "timeline",
        "agenda",
        "splitday",
        "radial",
        "mosaic",
        "markup",
    ])
});

static MARKUP_FIELDS: LazyLock<HashMap<&'static str, &'static [&'static str]>> =
    LazyLock::new(|| {
        HashMap::from([
            (
                "group",
                &[
                    "index", "position", "key", "label", "name", "off", "maybe", "outages",
                    "added", "removed",
                ][..],
            ),
            (
                "hour",
                &[
                    "index", "position", "number", "start", "end", "range", "state", "first",
                    "second", "name", "change",
                ][..],
            ),
            (
                "half",
                &[
                    "index", "position", "start", "end", "range", "state", "name", "change", "was",
                ][..],
            ),
            (
                "segment",
                &[
                    "index", "position", "from", "span", "minutes", "start", "end", "range",
                    "state", "name", "label", "size", "title", "hours", "duration", "change",
                    "was",
                ][..],
            ),
            (
                "run",
                &[
                    "index", "position", "from", "span", "minutes", "start", "end", "range",
                    "state", "name", "label", "size", "title", "hours", "duration", "change",
                    "was",
                ][..],
            ),
        ])
    });

static MARKUP_NUMBER_FIELDS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| HashSet::from(["index", "position", "from", "span", "minutes"]));

static MARKUP_TOKEN_FIELDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "index", "position", "from", "span", "minutes", "number", "state", "first", "second",
        "size", "change", "was",
    ])
});

static MARKUP_TESTS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "yes",
        "no",
        "maybe",
        "unknown",
        "outage",
        "split",
        "hour-end",
        "labelled",
        "first",
        "last",
        "single",
        "has-outage",
        "added",
        "removed",
        "changed",
        "change",
    ])
});

static MARKUP_STATES: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| HashSet::from(["yes", "no", "maybe", "unknown"]));

const MARKUP_DIRECTIVES: &[&str] = &["data-each", "data-if", "data-if-not", "data-split"];

static CSS_PROPERTIES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    concat!(
        "background background-color color font-family font-size font-weight font-style line-height letter-spacing ",
        "width min-width max-width height min-height max-height margin margin-top margin-right margin-bottom margin-left ",
        "padding padding-top padding-right padding-bottom padding-left border border-color border-width border-style ",
        "border-top border-right border-bottom border-left border-top-color border-right-color border-bottom-color border-left-color ",
        "border-radius border-top-left-radius border-top-right-radius border-bottom-left-radius border-bottom-right-radius ",
        "border-spacing border-collapse display grid-template-columns grid-template-rows grid-auto-flow ",
        "gap row-gap column-gap text-align vertical-align text-transform text-decoration white-space ",
        "box-sizing box-shadow opacity overflow overflow-x overflow-y flex flex-direction flex-wrap ",
        "align-items align-content justify-content justify-items align-self justify-self order ",
        "table-layout word-break overflow-wrap font-variant-numeric writing-mode text-orientation background-image ",
        "grid-column grid-row outline outline-color outline-style outline-width outline-offset list-style list-style-type"
    )
    .split(' ')
    .collect()
});

static CSS_FUNCTIONS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "repeat",
        "minmax",
        "calc",
        "min",
        "max",
        "clamp",
        "rgb",
        "rgba",
        "hsl",
        "hsla",
        "linear-gradient",
        "repeating-linear-gradient",
        "var",
    ])
});

static VIEWPORT_CONTENT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\A[a-zA-Z0-9=., -]{1,100}\z").ok());
static CLASS_ID_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\A[a-zA-Z0-9_ -]*\z").ok());
static FIELD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\{\{([^{}]*)\}\}").ok());
static CSS_SELECTOR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\A[a-zA-Z0-9_.# ,>+*:-]+\z").ok());
static CSS_CUSTOM_PROP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\A--[a-z][a-z0-9-]{0,60}\z").ok());
static CSS_VALUE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"\A[a-zA-Z0-9#.,%() _+*/'"!-]+\z"#).ok());
static CSS_FUNC_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"([a-zA-Z-]+)\s*\(").ok());
