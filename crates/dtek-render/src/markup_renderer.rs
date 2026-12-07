use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use ego_tree::NodeRef;
use regex::Regex;
use scraper::Node;

use crate::changes::ScheduleDayChanges;
use crate::custom_renderer::{interval_label, merge_states};
use crate::error::{RenderError, Result};
use crate::icons::ScheduleStateIcons;
use crate::validator::{get_attr, has_attr, parse_dotnet_integer, ScheduleHtmlTemplateValidator};

/// Expands the `"markup"` layout: repeats the author's `<div data-schedule-markup>` over
/// day data (`data-each`), filters (`data-if`, `data-if-not`), and fills `{{loop.field}}`.
/// Mirrors `DTEK.TelegramChannelOutageBotWorker/Services/ScheduleMarkupRenderer.cs`.
pub struct ScheduleMarkupRenderer;

/// Input group slice for [`ScheduleMarkupRenderer::build`].
#[derive(Debug, Clone)]
pub struct MarkupGroup {
    pub key: String,
    pub name: String,
    pub halves: Vec<String>,
    pub changes: Option<ScheduleDayChanges>,
}

impl MarkupGroup {
    fn previous(&self) -> Option<&[String]> {
        self.changes.as_ref().map(|c| c.previous.as_slice())
    }

    fn changes_slice(&self) -> &[String] {
        self.changes
            .as_ref()
            .map_or(NO_CHANGES.as_slice(), |c| c.changes.as_slice())
    }
}

struct ScopeItem<'a> {
    loop_name: &'static str,
    index: usize,
    count: usize,
    fields: HashMap<&'static str, String>,
    state: String,
    outage: bool,
    split: bool,
    hour_end: bool,
    labelled: bool,
    change: String,
    group: Option<&'a MarkupGroup>,
}

impl ScheduleMarkupRenderer {
    pub const MAXIMUM_OUTPUT_CHARACTERS: usize = 4 * 1024 * 1024;

    pub fn build(
        definition: NodeRef<'_, Node>,
        groups: &[MarkupGroup],
        single: bool,
        weekdays: &str,
    ) -> Result<String> {
        let mut output = String::new();
        let mut char_count = 0usize;
        let scope: Vec<ScopeItem<'_>> = Vec::new();
        for child in definition.children() {
            emit(
                child,
                &scope,
                groups,
                single,
                weekdays,
                &mut output,
                &mut char_count,
            )?;
        }
        Ok(output)
    }
}

fn push_checked(output: &mut String, char_count: &mut usize, text: &str) -> Result<()> {
    *char_count = char_count.saturating_add(text.chars().count());
    if *char_count > ScheduleMarkupRenderer::MAXIMUM_OUTPUT_CHARACTERS {
        return Err(RenderError::Validation(
            "Розмітка графіка розгортається у надто великий HTML. Спростіть цикли шаблону."
                .to_owned(),
        ));
    }
    output.push_str(text);
    Ok(())
}

fn emit<'a>(
    node: NodeRef<'_, Node>,
    scope: &[ScopeItem<'a>],
    groups: &'a [MarkupGroup],
    single: bool,
    weekdays: &str,
    output: &mut String,
    char_count: &mut usize,
) -> Result<()> {
    match node.value() {
        Node::Text(txt) => {
            let filled = fill(txt.text.as_ref(), scope);
            push_checked(output, char_count, &filled)?;
            return Ok(());
        }
        Node::Element(el) => {
            if let Some(icon) = get_attr(node, ScheduleStateIcons::MARKER_ATTRIBUTE) {
                let svg = ScheduleStateIcons::legend(icon);
                push_checked(output, char_count, &svg)?;
                return Ok(());
            }
            if has_attr(node, ScheduleHtmlTemplateValidator::WEEKDAYS_ATTRIBUTE) {
                push_checked(output, char_count, weekdays)?;
                return Ok(());
            }

            let tag = el.name.local.as_ref();
            let each = get_attr(node, "data-each");
            let items: Vec<Option<ScopeItem<'a>>> = match each {
                None => vec![None],
                Some(loop_name) => build_items(loop_name, node, scope, groups)
                    .into_iter()
                    .map(Some)
                    .collect(),
            };

            let attr_snapshot: Vec<(&str, &str)> = el
                .attrs
                .iter()
                .filter(|(qname, _)| {
                    qname.ns.as_ref().is_empty() && !DIRECTIVES.contains(&qname.local.as_ref())
                })
                .map(|(qname, val)| (qname.local.as_ref(), val.as_ref()))
                .collect();

            for item in items {
                let mut inner_owned: Vec<ScopeItem<'a>>;
                let inner: &[ScopeItem<'a>] = match item {
                    None => scope,
                    Some(it) => {
                        inner_owned = Vec::with_capacity(scope.len() + 1);
                        for existing in scope {
                            inner_owned.push(clone_scope_item(existing));
                        }
                        inner_owned.push(it);
                        &inner_owned
                    }
                };
                if !passes(node, inner, single) {
                    continue;
                }
                let mut open_tag = String::with_capacity(32);
                open_tag.push('<');
                open_tag.push_str(tag);
                for (attr_name, attr_val) in &attr_snapshot {
                    let mut value = fill(attr_val, inner);
                    if matches!(*attr_name, "colspan" | "rowspan") {
                        let span = parse_dotnet_integer(&value).unwrap_or(1).clamp(1, 48);
                        value = span.to_string();
                    }
                    open_tag.push(' ');
                    open_tag.push_str(attr_name);
                    open_tag.push_str("=\"");
                    open_tag.push_str(&value);
                    open_tag.push('"');
                }
                open_tag.push('>');
                push_checked(output, char_count, &open_tag)?;

                if !VOID_ELEMENTS.contains(tag) {
                    for child in node.children() {
                        emit(child, inner, groups, single, weekdays, output, char_count)?;
                    }
                    let close_tag = format!("</{tag}>");
                    push_checked(output, char_count, &close_tag)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn clone_scope_item<'a>(item: &ScopeItem<'a>) -> ScopeItem<'a> {
    ScopeItem {
        loop_name: item.loop_name,
        index: item.index,
        count: item.count,
        fields: item.fields.clone(),
        state: item.state.clone(),
        outage: item.outage,
        split: item.split,
        hour_end: item.hour_end,
        labelled: item.labelled,
        change: item.change.clone(),
        group: item.group,
    }
}

fn build_items<'a>(
    loop_name: &str,
    node: NodeRef<'_, Node>,
    scope: &[ScopeItem<'a>],
    groups: &'a [MarkupGroup],
) -> Vec<ScopeItem<'a>> {
    let current_group = scope
        .iter()
        .rev()
        .find(|item| item.loop_name == "group")
        .and_then(|item| item.group);

    match loop_name {
        "group" => groups
            .iter()
            .enumerate()
            .map(|(index, group)| group_item(group, index, groups.len()))
            .collect(),
        "hour" => (0..24).map(|hour| hour_item(hour, current_group)).collect(),
        "half" => (0..48).map(|half| half_item(half, current_group)).collect(),
        "segment" => match current_group {
            Some(group) => {
                let split: HashSet<String> = get_attr(node, "data-split")
                    .unwrap_or("")
                    .split(' ')
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect();
                segment_items("segment", group, &split)
            }
            None => Vec::new(),
        },
        "run" => match current_group {
            Some(group) => segment_items("run", group, &HashSet::new()),
            None => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn group_item<'a>(group: &'a MarkupGroup, index: usize, count: usize) -> ScopeItem<'a> {
    let changes = group.changes_slice();
    let outage = group
        .halves
        .iter()
        .any(|s| matches!(s.as_str(), "no" | "maybe"));
    let off_count = group.halves.iter().filter(|s| s.as_str() == "no").count();
    let maybe_count = group
        .halves
        .iter()
        .filter(|s| s.as_str() == "maybe")
        .count();
    let outage_runs = runs(&group.halves)
        .into_iter()
        .filter(|(state, _, _)| matches!(*state, "no" | "maybe"))
        .count();
    let added_count = changes.iter().filter(|c| c.as_str() == "added").count();
    let removed_count = changes.iter().filter(|c| c.as_str() == "removed").count();
    let label = group
        .key
        .strip_prefix("GPV")
        .unwrap_or(group.key.as_str())
        .to_owned();

    let mut fields = HashMap::with_capacity(10);
    fields.insert("index", index.to_string());
    fields.insert("position", (index + 1).to_string());
    fields.insert("key", group.key.clone());
    fields.insert("label", label);
    fields.insert("name", group.name.clone());
    fields.insert("off", hours_uk(off_count));
    fields.insert("maybe", hours_uk(maybe_count));
    fields.insert("outages", outage_runs.to_string());
    fields.insert("added", hours_uk(added_count));
    fields.insert("removed", hours_uk(removed_count));

    ScopeItem {
        loop_name: "group",
        index,
        count,
        fields,
        state: String::new(),
        outage,
        split: false,
        hour_end: false,
        labelled: false,
        change: String::new(),
        group: Some(group),
    }
}

fn hour_item<'a>(hour: usize, group: Option<&'a MarkupGroup>) -> ScopeItem<'a> {
    let first = group
        .and_then(|g| g.halves.get(hour * 2))
        .map_or("", String::as_str);
    let second = group
        .and_then(|g| g.halves.get(hour * 2 + 1))
        .map_or("", String::as_str);
    let state = match group {
        None => String::new(),
        Some(_) => merge_states(first, second).to_owned(),
    };
    let change = match group {
        None => String::new(),
        Some(g) => {
            let cs = g.changes_slice();
            let c1 = cs.get(hour * 2).map_or("", String::as_str);
            let c2 = cs.get(hour * 2 + 1).map_or("", String::as_str);
            let mut distinct: Vec<&str> = Vec::with_capacity(2);
            for c in [c1, c2] {
                if !c.is_empty() && !distinct.contains(&c) {
                    distinct.push(c);
                }
            }
            match distinct.as_slice() {
                [] => String::new(),
                [one] => (*one).to_owned(),
                _ => "changed".to_owned(),
            }
        }
    };
    let name = match group {
        None => String::new(),
        Some(_) if first == second => state_name(first).to_owned(),
        Some(_) => format!("Зміна о {}", time_hhmm(hour * 2 + 1)),
    };

    let mut fields = HashMap::with_capacity(11);
    fields.insert("index", hour.to_string());
    fields.insert("position", (hour + 1).to_string());
    fields.insert("number", format!("{hour:02}"));
    fields.insert("start", time_hhmm(hour * 2));
    fields.insert("end", time_hhmm(hour * 2 + 2));
    fields.insert("range", format!("{hour:02}-{:02}", hour + 1));
    fields.insert("state", state.clone());
    fields.insert("first", first.to_owned());
    fields.insert("second", second.to_owned());
    fields.insert("name", name);
    fields.insert("change", change.clone());

    ScopeItem {
        loop_name: "hour",
        index: hour,
        count: 24,
        fields,
        state,
        outage: matches!(first, "no" | "maybe") || matches!(second, "no" | "maybe"),
        split: first != second,
        hour_end: true,
        labelled: false,
        change,
        group: None,
    }
}

fn half_item<'a>(half: usize, group: Option<&'a MarkupGroup>) -> ScopeItem<'a> {
    let state = group
        .and_then(|g| g.halves.get(half))
        .map_or("", String::as_str);
    let change = group
        .and_then(|g| g.changes_slice().get(half))
        .map_or("", String::as_str);
    let was = group
        .and_then(|g| g.previous())
        .and_then(|p| p.get(half))
        .map_or("", String::as_str);

    let mut fields = HashMap::with_capacity(9);
    fields.insert("index", half.to_string());
    fields.insert("position", (half + 1).to_string());
    fields.insert("start", time_hhmm(half));
    fields.insert("end", time_hhmm(half + 1));
    fields.insert(
        "range",
        format!("{}–{}", time_hhmm(half), time_hhmm(half + 1)),
    );
    fields.insert("state", state.to_owned());
    fields.insert(
        "name",
        if group.is_none() {
            String::new()
        } else {
            state_name(state).to_owned()
        },
    );
    fields.insert("change", change.to_owned());
    fields.insert("was", was.to_owned());

    ScopeItem {
        loop_name: "half",
        index: half,
        count: 48,
        fields,
        state: state.to_owned(),
        outage: matches!(state, "no" | "maybe"),
        split: false,
        hour_end: half % 2 == 1,
        labelled: false,
        change: change.to_owned(),
        group: None,
    }
}

fn segment_items<'a>(
    loop_name: &'static str,
    group: &'a MarkupGroup,
    split: &HashSet<String>,
) -> Vec<ScopeItem<'a>> {
    let changes = group.changes_slice();
    let by_change = loop_name == "segment";
    let mut segments: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    while start < 48 {
        let start_state = group.halves.get(start).map_or("unknown", String::as_str);
        let start_change = changes.get(start).map_or("", String::as_str);
        let mut end = start + 1;
        if !split.contains(start_state) {
            while end < 48 {
                let next_state = group.halves.get(end).map_or("unknown", String::as_str);
                let next_change = changes.get(end).map_or("", String::as_str);
                if next_state == start_state && (!by_change || next_change == start_change) {
                    end += 1;
                } else {
                    break;
                }
            }
        }
        segments.push((start, end));
        start = end;
    }

    let count = segments.len();
    segments
        .into_iter()
        .enumerate()
        .map(|(index, (seg_start, seg_end))| {
            let state = group
                .halves
                .get(seg_start)
                .map_or("unknown", String::as_str);
            let (label, size) = interval_label(seg_start, seg_end, None);
            let span = seg_end - seg_start;
            let mut distinct_changes: Vec<&str> = Vec::new();
            for h in seg_start..seg_end {
                let c = changes.get(h).map_or("", String::as_str);
                if !distinct_changes.contains(&c) {
                    distinct_changes.push(c);
                }
            }
            let change = match distinct_changes.as_slice() {
                [only] => (*only).to_owned(),
                _ => "changed".to_owned(),
            };
            let range = format!("{}–{}", time_hhmm(seg_start), time_hhmm(seg_end));
            let sname = state_name(state);
            let title = format!("{sname} {range}");
            let was = group
                .previous()
                .and_then(|p| p.get(seg_start))
                .map_or("", String::as_str);

            let mut fields = HashMap::with_capacity(17);
            fields.insert("index", index.to_string());
            fields.insert("position", (index + 1).to_string());
            fields.insert("from", (seg_start + 1).to_string());
            fields.insert("span", span.to_string());
            fields.insert("minutes", (span * 30).to_string());
            fields.insert("start", time_hhmm(seg_start));
            fields.insert("end", time_hhmm(seg_end));
            fields.insert("range", range);
            fields.insert("state", state.to_owned());
            fields.insert("name", sname.to_owned());
            fields.insert("label", label.clone());
            fields.insert("size", size.to_owned());
            fields.insert("title", title);
            fields.insert("hours", hours_uk(span));
            fields.insert("duration", duration_markup(span * 30));
            fields.insert("change", change.clone());
            fields.insert("was", was.to_owned());

            ScopeItem {
                loop_name,
                index,
                count,
                fields,
                state: state.to_owned(),
                outage: matches!(state, "no" | "maybe"),
                split: false,
                hour_end: seg_end % 2 == 0,
                labelled: !label.is_empty(),
                change,
                group: None,
            }
        })
        .collect()
}

fn passes(node: NodeRef<'_, Node>, scope: &[ScopeItem<'_>], single: bool) -> bool {
    if let Some(all) = get_attr(node, "data-if") {
        let matched = all
            .split(' ')
            .filter(|s| !s.is_empty())
            .any(|test| eval_test(test, scope, single));
        if !matched {
            return false;
        }
    }
    if let Some(none) = get_attr(node, "data-if-not") {
        let matched = none
            .split(' ')
            .filter(|s| !s.is_empty())
            .any(|test| eval_test(test, scope, single));
        if matched {
            return false;
        }
    }
    true
}

fn eval_test(test: &str, scope: &[ScopeItem<'_>], single: bool) -> bool {
    let item = scope.iter().rev().find(|v| v.loop_name != "group");
    let innermost = scope.last();
    match test {
        "yes" | "no" | "maybe" | "unknown" => item.is_some_and(|i| i.state == test),
        "outage" => item.is_some_and(|i| i.outage),
        "split" => item.is_some_and(|i| i.split),
        "hour-end" => item.is_some_and(|i| i.hour_end),
        "labelled" => item.is_some_and(|i| i.labelled),
        "first" => innermost.is_some_and(|i| i.index == 0),
        "last" => innermost.is_some_and(|i| i.count > 0 && i.index + 1 == i.count),
        "single" => single,
        "has-outage" => scope
            .iter()
            .rev()
            .find(|v| v.loop_name == "group")
            .is_some_and(|g| g.outage),
        "added" | "removed" | "changed" => item.is_some_and(|i| i.change == test),
        "change" => item.is_some_and(|i| !i.change.is_empty()),
        _ => false,
    }
}

fn fill(text: &str, scope: &[ScopeItem<'_>]) -> String {
    static FIELD_PATTERN: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"\{\{([a-z]+)\.([a-z]+)\}\}").ok());

    let Some(re) = FIELD_PATTERN.as_ref() else {
        return encode(text, false);
    };
    let mut result = String::with_capacity(text.len());
    let mut last = 0usize;
    for caps in re.captures_iter(text) {
        let Some(full) = caps.get(0) else {
            continue;
        };
        let loop_name = caps.get(1).map_or("", |m| m.as_str());
        let field_name = caps.get(2).map_or("", |m| m.as_str());
        if let Some(prefix) = text.get(last..full.start()) {
            result.push_str(&encode(prefix, false));
        }
        let val = scope
            .iter()
            .rev()
            .find(|v| v.loop_name == loop_name)
            .and_then(|item| item.fields.get(field_name))
            .map_or("", String::as_str);
        result.push_str(&encode(val, true));
        last = full.end();
    }
    if let Some(tail) = text.get(last..) {
        result.push_str(&encode(tail, false));
    }
    result
}

fn encode(text: &str, data: bool) -> String {
    let mut result = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => result.push_str("&amp;"),
            '<' => result.push_str("&lt;"),
            '>' => result.push_str("&gt;"),
            '"' => result.push_str("&quot;"),
            '\'' => result.push_str("&#39;"),
            '{' if data => result.push_str("&#123;"),
            '}' if data => result.push_str("&#125;"),
            other => result.push(other),
        }
    }
    result
}

fn runs(halves: &[String]) -> Vec<(&str, usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < halves.len() {
        let s = halves.get(start).map_or("unknown", String::as_str);
        let mut end = start + 1;
        while end < halves.len() && halves.get(end).map_or("", String::as_str) == s {
            end += 1;
        }
        out.push((s, start, end));
        start = end;
    }
    out
}

fn state_name(state: &str) -> &'static str {
    match state {
        "yes" => "Є світло",
        "no" => "Немає світла",
        "maybe" => "Можливе відключення",
        _ => "Немає даних",
    }
}

fn time_hhmm(half: usize) -> String {
    format!(
        "{:02}:{}",
        half / 2,
        if half % 2 == 0 { "00" } else { "30" }
    )
}

fn hours_uk(halves: usize) -> String {
    if halves % 2 == 0 {
        (halves / 2).to_string()
    } else {
        format!("{},5", halves / 2)
    }
}

fn duration_markup(minutes: usize) -> String {
    if minutes < 60 {
        format!("{minutes} хв")
    } else if minutes % 60 == 0 {
        format!("{} год", minutes / 60)
    } else {
        format!("{} год {} хв", minutes / 60, minutes % 60)
    }
}

const DIRECTIVES: &[&str] = &["data-each", "data-if", "data-if-not", "data-split"];

static VOID_ELEMENTS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| HashSet::from(["br", "hr", "col", "meta"]));

static NO_CHANGES: LazyLock<Vec<String>> = LazyLock::new(|| vec![String::new(); 48]);
