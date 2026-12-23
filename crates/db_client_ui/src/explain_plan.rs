use crate::store::DatabaseStore;
use db_client::{ConnectionId, DatabaseDriver, QueryResult};
use gpui::{
    App, ClipboardItem, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Window, div, px, relative,
};
use std::collections::HashSet;
use ui::prelude::*;
use ui::{
    Icon, IconButton, IconName, IconSize, Label, LabelSize, Tooltip, cyberpunk, h_flex, v_flex,
};
use workspace::{Item, item::ItemEvent};

/// One node of a query plan tree. `children` are the sub-operations nested under
/// this node in the engine's EXPLAIN output.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanNode {
    pub text: String,
    pub children: Vec<PlanNode>,
}

struct RawNode {
    text: String,
    indent: usize,
    children: Vec<usize>,
}

// Leading-whitespace width: spaces count as one, tabs as four. Tree-connector
// characters that some engines print (|, `, +) before the node text also count
// as indentation so sibling levels line up.
fn indent_width(line: &str) -> usize {
    let mut width = 0;
    for ch in line.chars() {
        match ch {
            ' ' => width += 1,
            '\t' => width += 4,
            '|' | '`' | '+' => width += 1,
            _ => break,
        }
    }
    width
}

// Strips leading indentation, tree connectors, and a leading "->" arrow so the
// displayed node text is the operation itself.
fn clean_node_text(line: &str) -> String {
    let trimmed = line
        .trim_start_matches([' ', '\t', '|', '`', '+'])
        .trim_start();
    // Strip the "->" arrow as a unit; otherwise strip any tree dashes ("|--").
    let without_arrow = trimmed
        .strip_prefix("->")
        .unwrap_or_else(|| trimmed.trim_start_matches('-'));
    without_arrow.trim().to_string()
}

/// Builds a plan forest from EXPLAIN text by leading-indentation depth. A line
/// indented more than the line above becomes its child; equal or less indent
/// closes back up to the matching ancestor. MariaDB's JSON, SQL Server's XML,
/// CockroachDB's bullets, Trino's branches and Snowflake's numbers are not indented
/// that way and are read by their own rules.
pub fn parse_plan_tree(text: &str) -> Vec<PlanNode> {
    if text.trim_start().starts_with('{')
        && let Ok(serde_json::Value::Object(plan)) = serde_json::from_str(text)
    {
        return json_plan_nodes(&plan);
    }
    let indented;
    let text = if text.trim_start().starts_with("<ShowPlanXML") {
        indented = indent_showplan(text);
        indented.as_str()
    } else if text.lines().any(|line| bullet_position(line).is_some()) {
        indented = join_bullet_details(text);
        indented.as_str()
    } else if text.lines().any(|line| branch_position(line).is_some()) {
        indented = join_branch_details(text);
        indented.as_str()
    } else if text.lines().any(|line| numbered_operation(line).is_some()) {
        indented = indent_numbered_operations(text);
        indented.as_str()
    } else {
        text
    };

    let mut arena: Vec<RawNode> = Vec::new();
    let mut roots: Vec<usize> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();

    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let indent = indent_width(line);
        let cleaned = clean_node_text(line);
        if cleaned.is_empty() {
            continue;
        }
        let index = arena.len();
        arena.push(RawNode {
            text: cleaned,
            indent,
            children: Vec::new(),
        });

        while let Some(&top) = stack.last() {
            if arena[top].indent >= indent {
                stack.pop();
            } else {
                break;
            }
        }
        match stack.last() {
            Some(&parent) => arena[parent].children.push(index),
            None => roots.push(index),
        }
        stack.push(index);
    }

    roots
        .iter()
        .map(|&index| build_node(&arena, index))
        .collect()
}

/// One node per object of a JSON plan, with the object's plain values written
/// after its name the way the text plans write them, `rows=10` included, so the
/// cost colours and the flame graph read them too.
fn json_plan_nodes(object: &serde_json::Map<String, serde_json::Value>) -> Vec<PlanNode> {
    let mut nodes = Vec::new();
    for (name, value) in object {
        match value {
            serde_json::Value::Object(inner) => nodes.push(json_plan_node(name, inner)),
            serde_json::Value::Array(items) => {
                for item in items {
                    match item {
                        serde_json::Value::Object(inner) => {
                            // A list wraps each table in an object that only
                            // names it, and that name says more than the list's.
                            if inner.values().all(serde_json::Value::is_object) {
                                nodes.extend(json_plan_nodes(inner));
                            } else {
                                nodes.push(json_plan_node(name, inner));
                            }
                        }
                        _ => nodes.push(PlanNode {
                            text: format!("{name}={}", json_plan_value(item)),
                            children: Vec::new(),
                        }),
                    }
                }
            }
            _ => nodes.push(PlanNode {
                text: format!("{name}={}", json_plan_value(value)),
                children: Vec::new(),
            }),
        }
    }
    nodes
}

fn json_plan_node(name: &str, object: &serde_json::Map<String, serde_json::Value>) -> PlanNode {
    let is_detail = |value: &serde_json::Value| match value {
        serde_json::Value::Object(_) => false,
        serde_json::Value::Array(items) => {
            !items.iter().any(|item| item.is_object() || item.is_array())
        }
        _ => true,
    };
    let mut text = name.to_string();
    let mut nested = serde_json::Map::new();
    for (key, value) in object {
        if is_detail(value) {
            text.push_str(&format!(" {key}={}", json_plan_value(value)));
        } else {
            nested.insert(key.clone(), value.clone());
        }
    }
    PlanNode {
        text,
        children: json_plan_nodes(&nested),
    }
}

fn json_plan_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(items) => {
            let items: Vec<String> = items.iter().map(json_plan_value).collect();
            format!("[{}]", items.join(", "))
        }
        _ => value.to_string(),
    }
}

/// One indented line per operator of a SQL Server plan. Only the operators and
/// the tables they read are taken out of the XML, which is why it is scanned
/// for those two tags and not parsed.
fn indent_showplan(xml: &str) -> String {
    struct Operator {
        depth: usize,
        name: String,
        object: Option<String>,
        metrics: String,
    }
    let mut operators: Vec<Operator> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    let mut rest = xml;
    while let Some((_, after)) = rest.split_once('<') {
        let Some(end) = xml_tag_end(after) else {
            break;
        };
        let (tag, after) = after.split_at(end);
        rest = after;
        if tag == "/RelOp" {
            open.pop();
        } else if tag.starts_with("RelOp ") {
            let mut name = xml_attribute(tag, "PhysicalOp").unwrap_or_default();
            if let Some(logical) = xml_attribute(tag, "LogicalOp")
                && logical != name
            {
                name.push_str(&format!(" ({logical})"));
            }
            let mut metrics = String::new();
            for (label, attribute) in [
                ("rows", "EstimateRows"),
                ("cost", "EstimatedTotalSubtreeCost"),
            ] {
                // Large numbers come as `1.5e+006`, which is written out here.
                if let Some(value) = xml_attribute(tag, attribute)
                    && let Ok(value) = value.parse::<f64>()
                {
                    metrics.push_str(&format!(" {label}={value}"));
                }
            }
            operators.push(Operator {
                depth: open.len(),
                name,
                object: None,
                metrics,
            });
            if !tag.ends_with('/') {
                open.push(operators.len() - 1);
            }
        } else if tag.starts_with("Object ")
            && let Some(operator) = open.last().and_then(|&index| operators.get_mut(index))
            && operator.object.is_none()
        {
            let parts: Vec<String> = ["Schema", "Table", "Index"]
                .into_iter()
                .filter_map(|part| xml_attribute(tag, part))
                .collect();
            operator.object = Some(parts.join("."));
        }
    }
    operators
        .iter()
        .map(|operator| {
            let object = operator
                .object
                .as_ref()
                .map(|object| format!(" {object}"))
                .unwrap_or_default();
            format!(
                "{}{}{object}{}",
                " ".repeat(operator.depth),
                operator.name,
                operator.metrics
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Where the tag at the start of `text` closes. A `>` inside an attribute, such
/// as the text of a condition, does not close it.
fn xml_tag_end(text: &str) -> Option<usize> {
    let mut is_quoted = false;
    text.char_indices()
        .find(|&(_, character)| {
            is_quoted ^= character == '"';
            character == '>' && !is_quoted
        })
        .map(|(position, _)| position)
}

fn xml_attribute(tag: &str, name: &str) -> Option<String> {
    let (_, value) = tag.split_once(&format!(" {name}=\""))?;
    let (value, _) = value.split_once('"')?;
    Some(
        value
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
    )
}

/// How far to the right the operation of a CockroachDB plan line starts, or
/// `None` where the line describes the operation above it.
fn bullet_position(line: &str) -> Option<usize> {
    let drawn = line
        .chars()
        .take_while(|character| matches!(character, ' ' | '│' | '├' | '└' | '─'))
        .count();
    (line.chars().nth(drawn) == Some('•')).then_some(drawn)
}

/// Puts the details CockroachDB lists under an operation on the operation's own
/// line. They are indented deeper than the operation, so by indentation alone
/// the last detail would be taken for the parent of what follows.
fn join_bullet_details(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut seen_an_operation = false;
    for line in text.lines() {
        let content = line
            .trim_start_matches([' ', '│', '├', '└', '─', '•'])
            .trim_end();
        if content.is_empty() {
            continue;
        }
        if let Some(position) = bullet_position(line) {
            seen_an_operation = true;
            lines.push(format!("{}{content}", " ".repeat(position)));
        } else if let Some(operation) = lines.last_mut().filter(|_| seen_an_operation) {
            operation.push_str(" · ");
            operation.push_str(content);
        } else {
            lines.push(content.to_string());
        }
    }
    lines.join("\n")
}

/// Where the operation on a line of Trino's plan begins, after the `└─` or `├─`
/// drawn in front of it.
fn branch_position(line: &str) -> Option<usize> {
    let drawn = line
        .chars()
        .take_while(|character| matches!(character, ' ' | '│' | '├' | '└' | '─'))
        .count();
    line.chars()
        .take(drawn)
        .any(|character| character == '─')
        .then_some(drawn)
}

/// Puts the details that Trino writes under an operation on the operation's own
/// line. They stand to the right of it: behind a `│` where a branch goes on below,
/// or behind plain spaces under the last operation of a branch.
fn join_branch_details(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut last_operation = None;
    for line in text.lines() {
        let content = line
            .trim_start_matches([' ', '│', '├', '└', '─'])
            .trim_end();
        if content.is_empty() {
            continue;
        }
        let position = line.chars().count()
            - line
                .trim_start_matches([' ', '│', '├', '└', '─'])
                .chars()
                .count();
        let is_operation = branch_position(line).is_some()
            || !(line.contains('│') || last_operation.is_some_and(|last| position > last));
        match lines.last_mut() {
            Some(operation) if !is_operation => {
                operation.push_str(" · ");
                operation.push_str(content);
            }
            _ => {
                // A `Fragment` heads what follows it, and its lines are its own.
                last_operation = (position > 0).then_some(position);
                lines.push(format!("{}{content}", " ".repeat(position)));
            }
        }
    }
    lines.join("\n")
}

/// How deep an operation of Snowflake's plan is and what it is. The line begins
/// with the numbers of the step and of the operation, and the depth is only in how
/// far to the right the arrow stands, by fives: `1:4                    ->TableScan`.
fn numbered_operation(line: &str) -> Option<(usize, &str)> {
    const COLUMNS_PER_LEVEL: usize = 5;
    let (number, operation) = line.split_once("->")?;
    let (step, position) = number.trim_end().split_once(':')?;
    let is_number =
        |text: &str| !text.is_empty() && text.chars().all(|digit| digit.is_ascii_digit());
    // Rounded, since a longer number may push the arrow aside.
    (is_number(step) && is_number(position))
        .then_some(((number.len() + 2) / COLUMNS_PER_LEVEL, operation))
}

fn indent_numbered_operations(text: &str) -> String {
    let lines: Vec<String> = text
        .lines()
        .map(|line| match numbered_operation(line) {
            Some((depth, operation)) => format!("{}{operation}", " ".repeat(depth)),
            None => line.to_string(),
        })
        .collect();
    lines.join("\n")
}

fn build_node(arena: &[RawNode], index: usize) -> PlanNode {
    PlanNode {
        text: arena[index].text.clone(),
        children: arena[index]
            .children
            .iter()
            .map(|&child| build_node(arena, child))
            .collect(),
    }
}

/// Whether "Explain Query" can be offered for `driver`.
pub fn supports_explain_plan(driver: DatabaseDriver) -> bool {
    driver.explain_query("").is_some()
}

/// Whether `driver` can run a query and report how it really went.
pub fn supports_explain_analyze(driver: DatabaseDriver) -> bool {
    driver.explain_analyze_query("").is_some()
}

/// Whether `sql` is itself an `EXPLAIN ANALYZE` statement a user typed
/// directly into a console, so an inline-detected plan result can still show
/// the "Analyze" title even without a driver-level `ExplainQueryContext`.
pub fn sql_requests_analyze(sql: &str) -> bool {
    let upper = sql.trim_start().to_uppercase();
    let asks_to_analyze = ["ANALYZE", "ANALYSE"]
        .iter()
        .any(|word| upper.contains(word));
    upper.starts_with("EXPLAIN") && asks_to_analyze || is_mariadb_analyze(&upper)
}

/// Whether upper-cased `sql` is MariaDB's own form, `ANALYZE FORMAT=JSON <query>`.
pub fn is_mariadb_analyze(sql: &str) -> bool {
    sql.trim_start()
        .strip_prefix("ANALYZE")
        .is_some_and(|rest| rest.trim_start().starts_with("FORMAT"))
}

/// Flattens an EXPLAIN result into newline-joined text. Engines return the plan
/// as one row per line (often a single column), so every non-null cell of every
/// row becomes a line, preserving its leading indentation.
pub fn plan_text_from_result(result: &QueryResult) -> String {
    let mut lines = Vec::new();
    for row in &result.rows {
        for value in row.iter().flatten() {
            lines.push(value.clone());
        }
    }
    lines.join("\n")
}

/// A positioned span in the flame-graph layout. `start`/`width` are fractions
/// (0.0..=1.0) of the root's total width, so the caller can place them with
/// `gpui::relative(..)` regardless of the container's actual pixel size.
#[derive(Debug, Clone, PartialEq)]
pub struct FlameSpan {
    pub depth: usize,
    pub start: f64,
    pub width: f64,
    pub text: String,
}

/// A node's proportional weight for flame-graph sizing: the row estimate
/// (`rows=N`) when the engine reports one, else the cost upper bound
/// (`cost=X..Y`), else a uniform weight so engines that report neither (e.g.
/// SQLite's EXPLAIN QUERY PLAN) still lay out as equal-width spans.
fn plan_node_weight(node: &PlanNode) -> f64 {
    extract_number_after(&node.text, "rows=")
        .or_else(|| extract_cost_upper_bound(&node.text))
        .filter(|value| *value > 0.0)
        .unwrap_or(1.0)
}

fn extract_number_after(text: &str, key: &str) -> Option<f64> {
    let start = text.find(key)? + key.len();
    let rest = &text[start..];
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(rest.len());
    rest[..end].parse::<f64>().ok()
}

fn extract_cost_upper_bound(text: &str) -> Option<f64> {
    let start = text.find("cost=")? + "cost=".len();
    let rest = &text[start..];
    let end = rest.find([' ', ')']).unwrap_or(rest.len());
    let segment = &rest[..end];
    parse_finite_metric(segment.rsplit("..").next().unwrap_or(segment))
}

fn extract_actual_time_upper_bound(text: &str) -> Option<f64> {
    let start = text.find("actual time=")? + "actual time=".len();
    let rest = &text[start..];
    let end = rest.find([' ', ')']).unwrap_or(rest.len());
    let segment = &rest[..end];
    parse_finite_metric(segment.rsplit("..").next().unwrap_or(segment))
}

// `f64::parse` accepts "inf"/"nan", so a malformed plan line (e.g.
// `cost=0.00..inf`) would otherwise yield a non-finite metric that turns the
// heat ratio into `inf/inf == NaN` and poisons the color/opacity math. Reject
// non-finite values here so both the heat tint and the flame-width weight only
// ever see real numbers.
fn parse_finite_metric(segment: &str) -> Option<f64> {
    segment
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

/// A node's heat metric for cost coloring: the measured execution time
/// (`actual time=A..B`) when the plan was run with ANALYZE, else the estimated
/// cost upper bound (`cost=X..Y`). `None` when the engine reports neither.
fn plan_node_heat(text: &str) -> Option<f64> {
    extract_actual_time_upper_bound(text)
        .or_else(|| extract_cost_upper_bound(text))
        .filter(|value| *value > 0.0)
}

/// The largest heat metric across the whole plan forest, used to normalize each
/// node's tint. `None` when no node reports a cost/time metric.
fn max_plan_heat(roots: &[PlanNode]) -> Option<f64> {
    fn walk(node: &PlanNode, max: &mut Option<f64>) {
        if let Some(value) = plan_node_heat(&node.text) {
            *max = Some(max.map_or(value, |current: f64| current.max(value)));
        }
        for child in &node.children {
            walk(child, max);
        }
    }
    let mut max = None;
    for root in roots {
        walk(root, &mut max);
    }
    max
}

/// Normalized 0.0..=1.0 heat for one node given the forest maximum, so the
/// hottest node maps to 1.0 and a node without a metric maps to 0.0.
fn heat_fraction(text: &str, max: Option<f64>) -> f32 {
    match (plan_node_heat(text), max) {
        (Some(value), Some(max)) if max > 0.0 => (value / max).clamp(0.0, 1.0) as f32,
        _ => 0.0,
    }
}

/// Lays the plan tree out as nested flame spans: each level's siblings split
/// their parent's width proportionally to `plan_node_weight`, so a node's
/// span always fits within its parent's.
pub fn flame_layout(roots: &[PlanNode]) -> Vec<FlameSpan> {
    let mut spans = Vec::new();
    layout_flame_children(roots, 0, 0.0, 1.0, &mut spans);
    spans
}

fn layout_flame_children(
    nodes: &[PlanNode],
    depth: usize,
    start: f64,
    width: f64,
    spans: &mut Vec<FlameSpan>,
) {
    let total_weight: f64 = nodes.iter().map(plan_node_weight).sum();
    if total_weight <= 0.0 || width <= 0.0 {
        return;
    }
    let mut cursor = start;
    for node in nodes {
        let node_width = width * (plan_node_weight(node) / total_weight);
        spans.push(FlameSpan {
            depth,
            start: cursor,
            width: node_width,
            text: node.text.clone(),
        });
        layout_flame_children(&node.children, depth + 1, cursor, node_width, spans);
        cursor += node_width;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PlanViewMode {
    Tree,
    Flame,
}

/// The live connection a plan was fetched from, kept only so "Copy Native
/// Format" can ask for the plan again in the driver's machine-readable EXPLAIN
/// syntax. Absent when a plan is rendered from a result with no live
/// connection attached (e.g. an EXPLAIN-shaped query result embedded inline
/// in the results grid) — in that case Copy Native Format is unavailable but
/// the tree/flame views still work from the already-fetched `roots`.
pub struct ExplainQueryContext {
    pub store: Entity<DatabaseStore>,
    pub connection_id: ConnectionId,
    pub database: String,
    pub driver: DatabaseDriver,
    pub sql: String,
}

pub struct ExplainPlanView {
    focus_handle: FocusHandle,
    roots: Vec<PlanNode>,
    collapsed: HashSet<usize>,
    mode: PlanViewMode,
    query_context: Option<ExplainQueryContext>,
    analyzed_plan: Option<String>,
    selected_row: Option<usize>,
}

impl ExplainPlanView {
    /// `analyzed_plan` is the text the server answered with where it ran the
    /// statement to get the plan, and `None` where it only planned it.
    pub fn new(
        roots: Vec<PlanNode>,
        query_context: Option<ExplainQueryContext>,
        analyzed_plan: Option<String>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            roots,
            collapsed: HashSet::new(),
            mode: PlanViewMode::Tree,
            query_context,
            analyzed_plan,
            selected_row: None,
        }
    }

    fn toggle_mode(&mut self, cx: &mut Context<Self>) {
        self.mode = match self.mode {
            PlanViewMode::Tree => PlanViewMode::Flame,
            PlanViewMode::Flame => PlanViewMode::Tree,
        };
        cx.notify();
    }

    fn copy_native_format(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Asking for an analyzed plan in another format runs the statement again,
        // and no reading of its text can say that a function in it changes nothing.
        if let Some(plan) = &self.analyzed_plan {
            cx.write_to_clipboard(ClipboardItem::new_string(plan.clone()));
            return;
        }
        let Some(context) = self.query_context.as_ref() else {
            return;
        };
        let Some(native_sql) = context.driver.native_explain_query(&context.sql) else {
            return;
        };
        let store = context.store.clone();
        let connection_id = context.connection_id;
        let database = context.database.clone();
        cx.spawn_in(window, async move |_this, cx| {
            let task = store.update(cx, |store, cx| {
                store.execute_query(connection_id, database, native_sql, cx)
            });
            let result = task.await?;
            let text = plan_text_from_result(&result);
            cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(text)))?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn render_rows(&self) -> Vec<(usize, usize, String, bool)> {
        // (stable id, depth, text, has_children), skipping collapsed subtrees.
        let mut rows = Vec::new();
        let mut next_id = 0;
        for root in &self.roots {
            self.collect_rows(root, 0, &mut next_id, &mut rows);
        }
        rows
    }

    fn collect_rows(
        &self,
        node: &PlanNode,
        depth: usize,
        next_id: &mut usize,
        rows: &mut Vec<(usize, usize, String, bool)>,
    ) {
        let id = *next_id;
        *next_id += 1;
        let has_children = !node.children.is_empty();
        rows.push((id, depth, node.text.clone(), has_children));
        if has_children && !self.collapsed.contains(&id) {
            for child in &node.children {
                self.collect_rows(child, depth + 1, next_id, rows);
            }
        } else if has_children {
            // Keep id counter consistent by skipping the collapsed subtree's ids.
            for child in &node.children {
                Self::skip_ids(child, next_id);
            }
        }
    }

    fn skip_ids(node: &PlanNode, next_id: &mut usize) {
        *next_id += 1;
        for child in &node.children {
            Self::skip_ids(child, next_id);
        }
    }

    fn toggle(&mut self, id: usize, cx: &mut Context<Self>) {
        if !self.collapsed.insert(id) {
            self.collapsed.remove(&id);
        }
        cx.notify();
    }

    fn select_row(&mut self, id: usize, cx: &mut Context<Self>) {
        self.selected_row = Some(id);
        cx.notify();
    }
}

impl EventEmitter<DismissEvent> for ExplainPlanView {}

impl Item for ExplainPlanView {
    type Event = DismissEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        if self.analyzed_plan.is_some() {
            "Query Plan (Analyze)".into()
        } else {
            "Query Plan".into()
        }
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::ListTree))
    }

    fn to_item_events(_event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(ItemEvent::CloseItem);
    }
}

impl Focusable for ExplainPlanView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ExplainPlanView {
    fn render_tree_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.render_rows();
        let heat = cx.theme().status().error;
        let hover_bg = cx.theme().colors().element_hover;
        let selected_bg = cx.theme().colors().element_selected;
        let max_heat = max_plan_heat(&self.roots);
        let mut row_elements = Vec::with_capacity(rows.len());
        for (id, depth, text, has_children) in rows {
            let collapsed = self.collapsed.contains(&id);
            let caret = if has_children {
                let icon = if collapsed {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                };
                Some(
                    IconButton::new(("plan-node", id), icon)
                        .icon_size(IconSize::XSmall)
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle(id, cx))),
                )
            } else {
                None
            };
            let indent = if caret.is_some() {
                depth as f32 * 16.0
            } else {
                depth as f32 * 16.0 + 20.0
            };
            let is_selected = self.selected_row == Some(id);
            // Translucent red proportional to cost so it composites over the
            // panel background; a zero-cost row stays fully transparent.
            let heat_bg = heat.opacity(0.35 * heat_fraction(&text, max_heat));
            row_elements.push(
                h_flex()
                    .id(("plan-row", id))
                    .debug_selector(move || format!("plan-row-{id}"))
                    .w_full()
                    .pl(px(indent))
                    .gap_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .when(is_selected, |row| row.bg(selected_bg))
                    .when(!is_selected, |row| {
                        row.bg(heat_bg).hover(|row| row.bg(hover_bg))
                    })
                    .children(caret)
                    .child(Label::new(text).size(LabelSize::Small))
                    .on_click(cx.listener(move |this, _, _, cx| this.select_row(id, cx))),
            );
        }
        v_flex()
            .id("plan-tree-view")
            .debug_selector(|| "EXPLAIN_TREE_VIEW".to_string())
            .gap_0p5()
            .children(row_elements)
    }

    fn render_flame_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        const ROW_HEIGHT: f32 = 24.0;
        let spans = flame_layout(&self.roots);
        let depth_count = spans.iter().map(|span| span.depth + 1).max().unwrap_or(0);
        let base = cx.theme().colors().editor_background;
        let border = cx.theme().colors().border;
        let heat = cx.theme().status().error;
        let max_heat = max_plan_heat(&self.roots);

        let mut container = div()
            .id("plan-flame-view")
            .debug_selector(|| "EXPLAIN_FLAME_VIEW".to_string())
            .relative()
            .w_full()
            .h(px(depth_count as f32 * ROW_HEIGHT));
        for (index, span) in spans.iter().enumerate() {
            // Opaque box tinted red by cost; even the coldest node keeps a faint
            // tint so its outline stays legible.
            let alpha = 0.12 + 0.55 * heat_fraction(&span.text, max_heat);
            container = container.child(
                div()
                    .id(("flame-span", index))
                    .debug_selector(move || format!("FLAME-{}-{}", span.depth, index))
                    .absolute()
                    .top(px(span.depth as f32 * ROW_HEIGHT))
                    .left(relative(span.start as f32))
                    .w(relative(span.width as f32))
                    .h(px(ROW_HEIGHT - 2.0))
                    .overflow_hidden()
                    .border_1()
                    .border_color(border)
                    .bg(base.blend(heat.opacity(alpha)))
                    .px_1()
                    .tooltip(Tooltip::text(span.text.clone()))
                    .child(Label::new(span.text.clone()).size(LabelSize::XSmall)),
            );
        }
        div()
            .id("flame-scroll")
            .flex_1()
            .min_h_0()
            .overflow_scroll()
            .child(container)
    }
}

impl Render for ExplainPlanView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mode = self.mode;
        let toolbar_actions: Vec<AnyElement> = vec![
            div()
                .id("plan-mode-tree-hitbox")
                .debug_selector(|| "plan-mode-tree".to_string())
                .child(
                    IconButton::new("plan-mode-tree", IconName::ListTree)
                        .icon_size(IconSize::XSmall)
                        .toggle_state(mode == PlanViewMode::Tree)
                        .tooltip(Tooltip::text("Tree View"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.mode != PlanViewMode::Tree {
                                this.toggle_mode(cx);
                            }
                        })),
                )
                .into_any_element(),
            div()
                .id("plan-mode-flame-hitbox")
                .debug_selector(|| "plan-mode-flame".to_string())
                .child(
                    IconButton::new("plan-mode-flame", IconName::Flame)
                        .icon_size(IconSize::XSmall)
                        .toggle_state(mode == PlanViewMode::Flame)
                        .tooltip(Tooltip::text("Flame View"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.mode != PlanViewMode::Flame {
                                this.toggle_mode(cx);
                            }
                        })),
                )
                .into_any_element(),
            div()
                .id("plan-copy-native-hitbox")
                .debug_selector(|| "plan-copy-native".to_string())
                .child(
                    IconButton::new("plan-copy-native", IconName::Copy)
                        .icon_size(IconSize::XSmall)
                        .disabled(self.query_context.is_none() && self.analyzed_plan.is_none())
                        .tooltip(Tooltip::text(if self.analyzed_plan.is_some() {
                            "Copy Plan"
                        } else {
                            "Copy Native Format"
                        }))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.copy_native_format(window, cx);
                        })),
                )
                .into_any_element(),
        ];
        let toolbar = h_flex()
            .id("explain-plan-toolbar")
            .debug_selector(|| "EXPLAIN_PLAN_TOOLBAR".to_string())
            .w_full()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(cyberpunk::segmented(toolbar_actions));

        let body: AnyElement = match mode {
            PlanViewMode::Tree => div()
                .id("plan-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(self.render_tree_body(cx))
                .into_any_element(),
            PlanViewMode::Flame => self.render_flame_body(cx).into_any_element(),
        };

        v_flex()
            .key_context("ExplainPlan")
            .track_focus(&self.focus_handle)
            .debug_selector(|| "EXPLAIN_PLAN_ROOT".to_string())
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(toolbar)
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_builds_hierarchy_from_indentation() {
        let text = "Limit\n  ->  Sort\n        ->  Seq Scan on t";
        let roots = parse_plan_tree(text);
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].text, "Limit");
        assert_eq!(roots[0].children.len(), 1);
        assert_eq!(roots[0].children[0].text, "Sort");
        assert_eq!(roots[0].children[0].children[0].text, "Seq Scan on t");
    }

    #[test]
    fn parse_handles_siblings_at_same_depth() {
        let text = "Nested Loop\n  ->  Scan a\n  ->  Scan b";
        let roots = parse_plan_tree(text);
        assert_eq!(roots[0].children.len(), 2);
        assert_eq!(roots[0].children[0].text, "Scan a");
        assert_eq!(roots[0].children[1].text, "Scan b");
    }

    #[test]
    fn parse_single_node() {
        let roots = parse_plan_tree("Seq Scan on users");
        assert_eq!(roots.len(), 1);
        assert!(roots[0].children.is_empty());
        assert_eq!(roots[0].text, "Seq Scan on users");
    }

    #[test]
    fn parse_empty_input_is_empty() {
        assert!(parse_plan_tree("").is_empty());
        assert!(parse_plan_tree("   \n\n").is_empty());
    }

    #[test]
    fn a_mariadb_plan_becomes_a_tree_of_its_objects() {
        let text = r#"{
          "query_block": {
            "select_id": 1,
            "cost": 0.0128,
            "nested_loop": [
              {
                "table": {
                  "table_name": "orders",
                  "access_type": "ALL",
                  "possible_keys": ["PRIMARY", "by_user"],
                  "rows": 10,
                  "attached_condition": "orders.paid = 1"
                }
              },
              { "table": { "table_name": "users", "rows": 1 } }
            ]
          }
        }"#;
        let roots = parse_plan_tree(text);
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].text, "query_block select_id=1 cost=0.0128");
        assert_eq!(roots[0].children.len(), 2);
        let orders = &roots[0].children[0];
        assert_eq!(
            orders.text,
            "table table_name=orders access_type=ALL possible_keys=[PRIMARY, by_user] rows=10 attached_condition=orders.paid = 1"
        );
        assert_eq!(plan_node_weight(orders), 10.0);
        assert_eq!(plan_node_heat(&roots[0].text), Some(0.0128));
    }

    #[test]
    fn a_sql_server_plan_becomes_a_tree_of_its_operators() {
        let text = r#"<ShowPlanXML xmlns="http://schemas.microsoft.com/sqlserver/2004/07/showplan" Version="1.5"><BatchSequence><Batch><Statements><StmtSimple StatementText="SELECT * FROM a WHERE id > 1"><QueryPlan>
            <RelOp NodeId="0" PhysicalOp="Nested Loops" LogicalOp="Inner Join" EstimateRows="1.5e+006" EstimatedTotalSubtreeCost="0.25">
              <NestedLoops>
                <RelOp NodeId="1" PhysicalOp="Clustered Index Scan" LogicalOp="Clustered Index Scan" EstimateRows="10" EstimatedTotalSubtreeCost="0.0032">
                  <IndexScan><Object Database="[shop]" Schema="[dbo]" Table="[a&amp;b]" Index="[PK_a]"/></IndexScan>
                </RelOp>
                <RelOp NodeId="2" PhysicalOp="Table Scan" LogicalOp="Table Scan" EstimateRows="2" EstimatedTotalSubtreeCost="0.0031">
                  <TableScan><Object Database="[shop]" Schema="[dbo]" Table="[users]"/></TableScan>
                </RelOp>
              </NestedLoops>
            </RelOp></QueryPlan></StmtSimple></Statements></Batch></BatchSequence></ShowPlanXML>"#;
        let roots = parse_plan_tree(text);
        assert_eq!(roots.len(), 1);
        assert_eq!(
            roots[0].text,
            "Nested Loops (Inner Join) rows=1500000 cost=0.25"
        );
        let children: Vec<&str> = roots[0]
            .children
            .iter()
            .map(|child| child.text.as_str())
            .collect();
        assert_eq!(
            children,
            [
                "Clustered Index Scan [dbo].[a&b].[PK_a] rows=10 cost=0.0032",
                "Table Scan [dbo].[users] rows=2 cost=0.0031"
            ]
        );
        assert_eq!(plan_node_weight(&roots[0]), 1_500_000.0);
    }

    #[test]
    fn a_cockroach_plan_nests_operations_and_not_their_details() {
        let text = "distribution: full\nvectorized: true\n\n\
             • hash join\n\
             │ estimated row count: 12,385\n\
             │ equality: (id) = (user_id)\n\
             │\n\
             ├── • filter\n\
             │   │ filter: revenue > 90\n\
             │   │\n\
             │   └── • scan\n\
             │         table: rides@rides_pkey\n\
             │\n\
             └── • scan\n      table: users@users_pkey";
        let roots = parse_plan_tree(text);
        assert_eq!(roots.len(), 3, "two notes about the plan, then the plan");
        assert_eq!(roots[0].text, "distribution: full");
        let join = &roots[2];
        assert_eq!(
            join.text,
            "hash join · estimated row count: 12,385 · equality: (id) = (user_id)"
        );
        let children: Vec<&str> = join
            .children
            .iter()
            .map(|child| child.text.as_str())
            .collect();
        assert_eq!(
            children,
            [
                "filter · filter: revenue > 90",
                "scan · table: users@users_pkey"
            ]
        );
        assert_eq!(
            join.children[0].children[0].text,
            "scan · table: rides@rides_pkey"
        );
    }

    #[test]
    fn a_trino_plan_nests_operations_and_not_their_details() {
        let text = "Trino version: 480
Fragment 0 [SINGLE]
    Output[columnNames = [x]]
    │   Layout: [x:bigint]
    │   Estimates: {rows: 5 (25B), cpu: 0}
    └─ Aggregate[type = FINAL]
       │   Layout: [x:bigint]
       └─ TableScan[table = tpch:nation]
              Layout: [nationkey:bigint]
              Estimates: {rows: 25 (225B), cpu: 225}";
        let roots = parse_plan_tree(text);
        assert_eq!(roots.len(), 2);
        let fragment = &roots[1];
        assert_eq!(fragment.text, "Fragment 0 [SINGLE]");
        let output = &fragment.children[0];
        assert_eq!(
            output.text,
            "Output[columnNames = [x]] · Layout: [x:bigint] · Estimates: {rows: 5 (25B), cpu: 0}"
        );
        let scan = &output.children[0].children[0];
        assert!(
            scan.text
                .starts_with("TableScan[table = tpch:nation] · Layout")
        );
        assert!(scan.children.is_empty());
    }

    #[test]
    fn a_neo4j_plan_nests_by_its_indentation() {
        let roots = parse_plan_tree(
            "ProduceResults · n · rows=0.5\n  Filter · n.a > 1 · rows=0.5\n    NodeByLabelScan · n:Person · rows=10.0",
        );
        assert_eq!(roots.len(), 1);
        assert_eq!(
            roots[0].children[0].children[0].text,
            "NodeByLabelScan · n:Person · rows=10.0"
        );
    }

    #[test]
    fn a_snowflake_plan_nests_by_where_its_arrows_stand() {
        let text = "GlobalStats:
    partitionsTotal=2
    bytesAssigned=1024
Operations:
1:0     ->Result  Z1.ID, Z2.ID
1:1          ->InnerJoin  joinKey: (Z2.ID = Z1.ID)
1:2               ->TableScan  DB.S.Z2  ID  {partitionsTotal=1}
1:3               ->JoinFilter  joinKey: (Z2.ID = Z1.ID)
1:10                    ->TableScan  DB.S.Z1  ID";
        let roots = parse_plan_tree(text);
        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0].children.len(), 2);
        let result = &roots[1].children[0];
        assert_eq!(result.text, "Result  Z1.ID, Z2.ID");
        let join = &result.children[0];
        assert_eq!(join.children.len(), 2);
        assert_eq!(join.children[1].children[0].text, "TableScan  DB.S.Z1  ID");
    }

    #[test]
    fn a_dry_run_of_bigquery_is_one_operation_with_its_cost_under_it() {
        let roots = parse_plan_tree(
            "SELECT (dry run, nothing was executed)\n  would process 1.00 MiB (1048576 bytes)\n  reads p.d.t",
        );
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].children.len(), 2);
    }

    // Cassandra/MongoDB/Redis have no EXPLAIN/query-plan concept expressible
    // as a runnable statement -- before this fix, invoking "Explain Query"
    // against one of them fell through to the generic `EXPLAIN <text>`
    // fallback and sent a statement that could only error.
    #[test]
    fn only_drivers_with_a_real_query_plan_concept_support_explain() {
        for driver in [
            DatabaseDriver::MySQL,
            DatabaseDriver::PostgreSQL,
            DatabaseDriver::SQLite,
            DatabaseDriver::ClickHouse,
            DatabaseDriver::MariaDb,
            DatabaseDriver::CockroachDb,
            DatabaseDriver::SqlServer,
            DatabaseDriver::Neo4j,
            DatabaseDriver::Trino,
            DatabaseDriver::InfluxDb,
            DatabaseDriver::Snowflake,
            DatabaseDriver::BigQuery,
        ] {
            assert!(
                supports_explain_plan(driver),
                "{driver:?} should support Explain Query"
            );
        }
        for driver in [
            DatabaseDriver::Cassandra,
            DatabaseDriver::MongoDB,
            DatabaseDriver::Redis,
            DatabaseDriver::Aerospike,
            DatabaseDriver::Elasticsearch,
            DatabaseDriver::OpenSearch,
            DatabaseDriver::DynamoDb,
        ] {
            assert!(
                !supports_explain_plan(driver),
                "{driver:?} should not support Explain Query"
            );
        }
    }

    #[test]
    fn analyze_is_only_offered_for_engines_that_actually_run_the_query() {
        assert!(supports_explain_analyze(DatabaseDriver::MySQL));
        assert!(supports_explain_analyze(DatabaseDriver::MariaDb));
        assert!(supports_explain_analyze(DatabaseDriver::PostgreSQL));
        assert!(supports_explain_analyze(DatabaseDriver::CockroachDb));
        assert!(!supports_explain_analyze(DatabaseDriver::ClickHouse));
        assert!(!supports_explain_analyze(DatabaseDriver::SQLite));
        assert!(!supports_explain_analyze(DatabaseDriver::Snowflake));
        assert!(!supports_explain_analyze(DatabaseDriver::BigQuery));
        assert!(!supports_explain_analyze(DatabaseDriver::SqlServer));
    }

    #[test]
    fn sql_requests_analyze_detects_the_keyword_after_explain() {
        assert!(sql_requests_analyze("EXPLAIN ANALYZE SELECT 1"));
        assert!(sql_requests_analyze("  explain analyze select 1"));
        assert!(sql_requests_analyze("EXPLAIN ANALYSE SELECT 1"));
        assert!(sql_requests_analyze("EXPLAIN FORMAT=TREE ANALYZE SELECT 1"));
        assert!(sql_requests_analyze("ANALYZE FORMAT=JSON SELECT 1"));
        assert!(!sql_requests_analyze("ANALYZE TABLE t"));
        assert!(!sql_requests_analyze("EXPLAIN SELECT 1"));
        assert!(!sql_requests_analyze("SELECT 1"));
    }

    #[test]
    fn plan_node_weight_prefers_rows_over_cost() {
        let node = PlanNode {
            text: "Seq Scan on t  (cost=0.00..12.50 rows=5 width=8)".to_string(),
            children: Vec::new(),
        };
        assert_eq!(plan_node_weight(&node), 5.0);
    }

    #[test]
    fn plan_node_weight_falls_back_to_cost_upper_bound() {
        let node = PlanNode {
            text: "Seq Scan on t  (cost=0.00..12.50 width=8)".to_string(),
            children: Vec::new(),
        };
        assert_eq!(plan_node_weight(&node), 12.50);
    }

    #[test]
    fn plan_node_weight_falls_back_to_uniform_when_no_metric_present() {
        let node = PlanNode {
            text: "SCAN t".to_string(),
            children: Vec::new(),
        };
        assert_eq!(plan_node_weight(&node), 1.0);
    }

    #[test]
    fn flame_layout_sizes_spans_proportionally_to_row_estimates() {
        let roots = vec![PlanNode {
            text: "Root (rows=100)".to_string(),
            children: vec![
                PlanNode {
                    text: "Child A (rows=40)".to_string(),
                    children: Vec::new(),
                },
                PlanNode {
                    text: "Child B (rows=60)".to_string(),
                    children: Vec::new(),
                },
            ],
        }];
        let spans = flame_layout(&roots);
        assert_eq!(spans.len(), 3);

        assert_eq!(spans[0].depth, 0);
        assert!((spans[0].start - 0.0).abs() < 1e-9);
        assert!((spans[0].width - 1.0).abs() < 1e-9);

        assert_eq!(spans[1].depth, 1);
        assert!((spans[1].start - 0.0).abs() < 1e-9);
        assert!((spans[1].width - 0.4).abs() < 1e-9);

        assert_eq!(spans[2].depth, 1);
        assert!((spans[2].start - 0.4).abs() < 1e-9);
        assert!((spans[2].width - 0.6).abs() < 1e-9);
    }

    fn sample_roots() -> Vec<PlanNode> {
        vec![PlanNode {
            text: "Root (rows=100)".to_string(),
            children: vec![
                PlanNode {
                    text: "Child A (rows=40)".to_string(),
                    children: Vec::new(),
                },
                PlanNode {
                    text: "Child B (rows=60)".to_string(),
                    children: Vec::new(),
                },
            ],
        }]
    }

    fn init_test(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
    }

    struct ExplainMockProvider {
        queries: std::sync::Mutex<Vec<String>>,
    }

    impl ExplainMockProvider {
        fn new() -> Self {
            Self {
                queries: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl db_client::provider::DbProvider for ExplainMockProvider {
        async fn ping(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn list_databases(&self) -> anyhow::Result<Vec<db_client::schema::DatabaseInfo>> {
            Ok(Vec::new())
        }
        async fn list_tables(
            &self,
            _database: &str,
        ) -> anyhow::Result<Vec<db_client::schema::TableInfo>> {
            Ok(Vec::new())
        }
        async fn describe_table(
            &self,
            _database: &str,
            _table: &str,
        ) -> anyhow::Result<Vec<db_client::schema::ColumnInfo>> {
            Ok(Vec::new())
        }
        async fn execute_query(&self, _database: &str, sql: &str) -> anyhow::Result<QueryResult> {
            self.queries.lock().unwrap().push(sql.to_string());
            Ok(QueryResult {
                columns: vec!["QUERY PLAN".to_string()],
                rows: vec![vec![Some(
                    r#"[{"Plan": {"Node Type": "Seq Scan"}}]"#.to_string(),
                )]],
                rows_affected: 0,
                execution_time_ms: 1,
                timing: None,
                raw_documents: None,
            })
        }
        async fn get_table_ddl(&self, _database: &str, _table: &str) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    #[gpui::test]
    fn toggling_to_flame_view_renders_proportional_spans(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let store = cx.new(DatabaseStore::new);
        let window = cx
            .add_window(|window, cx| ExplainPlanView::new(sample_roots(), None, None, window, cx));
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        let _ = store;

        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("EXPLAIN_TREE_VIEW").is_some(),
            "the view opens in tree mode by default"
        );
        assert!(cx.debug_bounds("EXPLAIN_FLAME_VIEW").is_none());

        let target = cx
            .debug_bounds("plan-mode-flame")
            .map(|bounds| bounds.center())
            .expect("flame toggle button should render");
        cx.simulate_click(target, gpui::Modifiers::none());
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        assert!(
            cx.debug_bounds("EXPLAIN_FLAME_VIEW").is_some(),
            "clicking the flame toggle must switch to the flame view"
        );
        assert!(cx.debug_bounds("EXPLAIN_TREE_VIEW").is_none());

        let root_bounds = cx
            .debug_bounds("FLAME-0-0")
            .expect("the root span should render");
        let child_a_bounds = cx
            .debug_bounds("FLAME-1-1")
            .expect("child A's span should render");
        let child_b_bounds = cx
            .debug_bounds("FLAME-1-2")
            .expect("child B's span should render");
        // Root (rows=100) spans the full width; Child A (rows=40) and Child B
        // (rows=60) split it 40/60, so B must be the wider of the two.
        assert!(child_b_bounds.size.width > child_a_bounds.size.width);
        assert!(child_a_bounds.size.width < root_bounds.size.width);
        assert!(child_b_bounds.size.width < root_bounds.size.width);
    }

    #[gpui::test]
    fn toggling_back_to_tree_view_still_works(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let window = cx
            .add_window(|window, cx| ExplainPlanView::new(sample_roots(), None, None, window, cx));
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);

        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let target = cx
            .debug_bounds("plan-mode-flame")
            .map(|bounds| bounds.center())
            .expect("flame toggle button should render");
        cx.simulate_click(target, gpui::Modifiers::none());
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("EXPLAIN_FLAME_VIEW").is_some());

        let target = cx
            .debug_bounds("plan-mode-tree")
            .map(|bounds| bounds.center())
            .expect("tree toggle button should render");
        cx.simulate_click(target, gpui::Modifiers::none());
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        assert!(
            cx.debug_bounds("EXPLAIN_TREE_VIEW").is_some(),
            "toggling back to tree mode must render the tree view again"
        );
        assert!(cx.debug_bounds("EXPLAIN_FLAME_VIEW").is_none());
    }

    #[gpui::test]
    async fn copy_native_format_issues_the_native_query_and_writes_the_clipboard(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);
        let config = db_client::ConnectionConfig {
            label: "explain".to_string(),
            database: Some("scratch".to_string()),
            driver: DatabaseDriver::PostgreSQL,
            auto_connect: false,
            ..Default::default()
        };
        let connection_id = config.id;
        let provider = std::sync::Arc::new(ExplainMockProvider::new());

        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, provider.clone(), cx);
        });

        let window = cx.add_window(|window, cx| {
            ExplainPlanView::new(
                sample_roots(),
                Some(ExplainQueryContext {
                    store: store.clone(),
                    connection_id,
                    database: "scratch".to_string(),
                    driver: DatabaseDriver::PostgreSQL,
                    sql: "SELECT 1;".to_string(),
                }),
                None,
                window,
                cx,
            )
        });
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let target = cx
            .debug_bounds("plan-copy-native")
            .map(|bounds| bounds.center())
            .expect("copy-native button should render");
        cx.simulate_click(target, gpui::Modifiers::none());
        cx.run_until_parked();

        assert_eq!(
            provider.queries.lock().unwrap().as_slice(),
            ["EXPLAIN (FORMAT JSON) SELECT 1".to_string()],
            "Copy Native Format must re-run the query with the driver's native format"
        );
        let clipboard = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .expect("the native plan text should be on the clipboard");
        assert!(clipboard.contains(r#""Node Type": "Seq Scan""#));
    }

    #[gpui::test]
    async fn analyze_view_labels_its_tab_and_copies_the_plan_it_received(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);
        let config = db_client::ConnectionConfig {
            label: "explain".to_string(),
            database: Some("scratch".to_string()),
            driver: DatabaseDriver::MySQL,
            auto_connect: false,
            ..Default::default()
        };
        let connection_id = config.id;
        let provider = std::sync::Arc::new(ExplainMockProvider::new());

        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, provider.clone(), cx);
        });

        let window = cx.add_window(|window, cx| {
            ExplainPlanView::new(
                sample_roots(),
                Some(ExplainQueryContext {
                    store: store.clone(),
                    connection_id,
                    database: "scratch".to_string(),
                    driver: DatabaseDriver::MySQL,
                    sql: "SELECT nextval('orders_id');".to_string(),
                }),
                Some("-> Rows fetched before execution (actual rows=1)".to_string()),
                window,
                cx,
            )
        });
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let tab_title = window
            .read_with(&cx, |view, cx| view.tab_content_text(0, cx))
            .expect("view should still be alive");
        assert_eq!(tab_title.as_ref(), "Query Plan (Analyze)");

        let target = cx
            .debug_bounds("plan-copy-native")
            .map(|bounds| bounds.center())
            .expect("copy-native button should render");
        cx.simulate_click(target, gpui::Modifiers::none());
        cx.run_until_parked();

        let queries = provider.queries.lock().unwrap().clone();
        assert!(
            queries.is_empty(),
            "copying must not run the statement: {queries:?}"
        );
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("-> Rows fetched before execution (actual rows=1)")
        );
    }

    #[gpui::test]
    async fn copying_the_plan_of_an_analyzed_write_does_not_run_it_again(
        cx: &mut gpui::TestAppContext,
    ) {
        init_test(cx);
        let config = db_client::ConnectionConfig {
            label: "explain".to_string(),
            database: Some("scratch".to_string()),
            driver: DatabaseDriver::MySQL,
            auto_connect: false,
            ..Default::default()
        };
        let connection_id = config.id;
        let provider = std::sync::Arc::new(ExplainMockProvider::new());

        let store = cx.new(DatabaseStore::new);
        store.update(cx, |store, cx| {
            store.add_connected_for_test(config, provider.clone(), cx);
        });

        let window = cx.add_window(|window, cx| {
            ExplainPlanView::new(
                sample_roots(),
                Some(ExplainQueryContext {
                    store: store.clone(),
                    connection_id,
                    database: "scratch".to_string(),
                    driver: DatabaseDriver::MySQL,
                    sql: "DELETE FROM t WHERE id = 1;".to_string(),
                }),
                Some("-> Delete from t (actual rows=1)".to_string()),
                window,
                cx,
            )
        });
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let target = cx
            .debug_bounds("plan-copy-native")
            .map(|bounds| bounds.center())
            .expect("copy-native button should render");
        cx.simulate_click(target, gpui::Modifiers::none());
        cx.run_until_parked();

        let queries = provider.queries.lock().unwrap().clone();
        assert!(queries.is_empty(), "{queries:?}");
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("-> Delete from t (actual rows=1)")
        );
    }

    #[test]
    fn plan_node_heat_prefers_actual_time_over_estimated_cost() {
        let text =
            "-> Seq Scan on t  (cost=0.00..12.50 rows=5) (actual time=0.100..3.250 rows=5 loops=1)";
        assert_eq!(plan_node_heat(text), Some(3.25));
    }

    #[test]
    fn plan_node_heat_falls_back_to_cost_upper_bound() {
        let text = "Seq Scan on t  (cost=0.00..42.00 rows=5 width=8)";
        assert_eq!(plan_node_heat(text), Some(42.0));
    }

    #[test]
    fn plan_node_heat_is_none_without_metrics() {
        assert_eq!(plan_node_heat("SCAN t"), None);
    }

    #[test]
    fn heat_metrics_reject_non_finite_values() {
        // `f64::parse` accepts "inf", so without a guard these lines would
        // yield Some(inf); inf/inf then turns the normalized fraction into NaN
        // and corrupts the opacity/blend color math.
        let inf_cost = "Seq Scan (cost=0.00..inf rows=1)";
        let inf_time = "Seq Scan (actual time=0.001..inf rows=1 loops=1)";
        assert_eq!(plan_node_heat(inf_cost), None);
        assert_eq!(plan_node_heat(inf_time), None);

        let roots = vec![PlanNode {
            text: inf_cost.to_string(),
            children: Vec::new(),
        }];
        let max = max_plan_heat(&roots);
        assert_eq!(max, None);
        let fraction = heat_fraction(inf_cost, max);
        assert!(
            fraction.is_finite(),
            "a non-finite metric must not leak a NaN heat fraction into the color math"
        );
        assert_eq!(fraction, 0.0);
    }

    #[test]
    fn heat_fraction_normalizes_against_the_forest_maximum() {
        let roots = vec![PlanNode {
            text: "Root (cost=0.00..100.00)".to_string(),
            children: vec![PlanNode {
                text: "Child (cost=0.00..25.00)".to_string(),
                children: Vec::new(),
            }],
        }];
        let max = max_plan_heat(&roots);
        assert_eq!(max, Some(100.0));
        assert!((heat_fraction("Root (cost=0.00..100.00)", max) - 1.0).abs() < 1e-6);
        assert!((heat_fraction("Child (cost=0.00..25.00)", max) - 0.25).abs() < 1e-6);
        assert!(heat_fraction("no metric", max).abs() < 1e-6);
    }

    #[gpui::test]
    fn plan_renders_as_a_flat_panel_without_a_dialog_header(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let window = cx
            .add_window(|window, cx| ExplainPlanView::new(sample_roots(), None, None, window, cx));
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        let root = cx
            .debug_bounds("EXPLAIN_PLAN_ROOT")
            .expect("the plan panel root should render");
        let toolbar = cx
            .debug_bounds("EXPLAIN_PLAN_TOOLBAR")
            .expect("the toolbar should render");
        // The toolbar is the panel's first child: with the dialog header gone,
        // no large title/close row sits above it, so it starts flush with the
        // panel top (only a hairline border may separate them).
        let offset = f32::from(toolbar.origin.y) - f32::from(root.origin.y);
        assert!(
            offset < 8.0,
            "toolbar should sit flush at the panel top, got offset {offset}"
        );
    }

    #[gpui::test]
    fn clicking_a_tree_row_selects_it(cx: &mut gpui::TestAppContext) {
        init_test(cx);
        let window = cx
            .add_window(|window, cx| ExplainPlanView::new(sample_roots(), None, None, window, cx));
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        assert_eq!(
            window
                .read_with(&cx, |view, _| view.selected_row)
                .expect("view should be alive"),
            None,
            "no row is selected before any interaction"
        );

        // Child A is the second row (id 1) and is a leaf, so its center lands on
        // the row body rather than on a disclosure caret.
        let target = cx
            .debug_bounds("plan-row-1")
            .map(|bounds| bounds.center())
            .expect("the second plan row should render");
        cx.simulate_click(target, gpui::Modifiers::none());
        cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        cx.run_until_parked();

        assert_eq!(
            window
                .read_with(&cx, |view, _| view.selected_row)
                .expect("view should be alive"),
            Some(1),
            "clicking a plan row must select it"
        );
    }
}
