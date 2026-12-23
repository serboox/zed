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
/// CockroachDB's bullets, Trino's branches, Snowflake's numbers and Oracle's table are not
/// indented that way and are read by their own rules.
pub fn parse_plan_tree(text: &str) -> Vec<PlanNode> {
    if text.trim_start().starts_with('{')
        && let Ok(serde_json::Value::Object(plan)) = serde_json::from_str(text)
    {
        // SingleStore's JSON has the plan as text in it too, with every metric in place.
        let as_text = plan.get("query_info").and_then(|info| {
            info.get("text_profile")
                .or(info.get("text_explain"))?
                .as_str()
        });
        if let Some(as_text) = as_text {
            return parse_plan_tree(as_text);
        }
        return json_plan_nodes(&plan);
    }
    if text.trim_start().starts_with('[')
        && let Ok(serde_json::Value::Array(operators)) = serde_json::from_str(text)
        && operators
            .iter()
            .all(|operator| operator.get("estRows").is_some())
    {
        return operators.iter().map(tidb_json_node).collect();
    }
    let indented;
    let text = if text.trim_start().starts_with("<ShowPlanXML") {
        indented = indent_showplan(text);
        indented.as_str()
    } else if let Some(operations) = operations_of_a_plan_table(text) {
        indented = operations;
        indented.as_str()
    } else if let Some(operations) = indent_chained_operations(text) {
        indented = operations;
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

/// The operations of the table that Oracle draws of a plan, indented by their depth, each
/// with its object, its estimates, and what it filters by, which the table has under it.
fn operations_of_a_plan_table(text: &str) -> Option<String> {
    let cells = |line: &str| -> Option<Vec<String>> {
        let inside = line.trim_end().strip_prefix('|')?.strip_suffix('|')?;
        Some(inside.split('|').map(str::to_string).collect())
    };
    let mut lines = text.lines();
    let header = lines
        .by_ref()
        .find_map(|line| cells(line).filter(|cells| cells.len() > 1))?;
    let column = |name: &str| header.iter().position(|cell| cell.trim() == name);
    let (id, operation) = (column("Id")?, column("Operation")?);
    let (object, rows) = (column("Name"), column("Rows"));
    let cost = header
        .iter()
        .position(|cell| cell.trim().starts_with("Cost"));

    let mut operations: Vec<(String, String)> = Vec::new();
    let mut described: Option<usize> = None;
    let mut is_among_predicates = false;
    for line in lines {
        if let Some(row) = cells(line) {
            let value = |index: Option<usize>| {
                index
                    .and_then(|index| row.get(index))
                    .map(|cell| cell.trim())
                    .filter(|cell| !cell.is_empty())
            };
            let (Some(number), Some(name)) = (value(Some(id)), row.get(operation)) else {
                continue;
            };
            let mut shown = name.trim_end().to_string();
            if let Some(object) = value(object) {
                shown.push_str(&format!(" on {object}"));
            }
            let estimates: Vec<String> = [
                value(rows).map(|rows| format!("rows={}", whole_number(rows))),
                value(cost)
                    .and_then(|cost| cost.split_whitespace().next())
                    .map(|cost| format!("cost={}", whole_number(cost))),
            ]
            .into_iter()
            .flatten()
            .collect();
            if !estimates.is_empty() {
                shown.push_str(&format!(" ({})", estimates.join(" ")));
            }
            let number = number.trim_start_matches(['*', '-', ' ']).to_string();
            operations.push((number, shown));
            continue;
        }
        if line.starts_with("Predicate Information") {
            is_among_predicates = true;
        } else if is_among_predicates && !line.starts_with('-') {
            let content = line.trim();
            if content.is_empty() {
                continue;
            }
            if !line.starts_with(' ') {
                break;
            }
            let (number, predicate) = match content.split_once(" - ") {
                Some((number, rest)) if number.bytes().all(|byte| byte.is_ascii_digit()) => {
                    (Some(number), rest)
                }
                _ => (None, content),
            };
            if let Some(number) = number {
                described = operations.iter().position(|(id, _)| id == number);
            }
            if let Some((_, shown)) = described.and_then(|index| operations.get_mut(index)) {
                shown.push_str(if number.is_some() { " · " } else { " " });
                shown.push_str(predicate);
            }
        }
    }
    let operations: Vec<String> = operations.into_iter().map(|(_, shown)| shown).collect();
    (!operations.is_empty()).then(|| operations.join("\n"))
}

/// `12M` of a plan of Oracle written out, so that estimates can be compared.
fn whole_number(text: &str) -> String {
    let zeros = match text.chars().next_back() {
        Some('K') => "000",
        Some('M') => "000000",
        Some('G') => "000000000",
        Some('T') => "000000000000",
        _ => return text.to_string(),
    };
    format!("{}{zeros}", &text[..text.len() - 1])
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

/// Whether the columns are those of TiDB's plan, a tree with the metrics of each operator
/// next to it, and not the table that MySQL's plain `EXPLAIN` answers with.
pub fn is_a_tree_in_columns(columns: &[String]) -> bool {
    let has = |name: &str| columns.iter().any(|column| column == name);
    has("id") && has("estRows") && has("task")
}

/// One operator of a plan of TiDB. The metrics are written the way the other plans have
/// them, so that the colours and the flame graph read them.
fn tidb_operator(value: impl Fn(&str) -> Option<String>) -> String {
    let value = |name: &str| value(name).filter(|value| !value.is_empty() && value != "N/A");
    let mut metrics = Vec::new();
    let time = value("execution info").and_then(|info| {
        let time = info.strip_prefix("time:")?;
        go_duration_in_milliseconds(time.split(',').next()?)
    });
    if let Some(time) = time {
        metrics.push(format!("actual time={time}"));
    }
    if let Some(cost) = value("estCost") {
        metrics.push(format!("cost={cost}"));
    }
    match (value("actRows"), value("estRows")) {
        (Some(actual), Some(estimated)) => {
            metrics.push(format!("rows={actual} estimated={estimated}"));
        }
        (None, Some(estimated)) => metrics.push(format!("rows={estimated}")),
        _ => {}
    }
    let mut text = value("id")
        .unwrap_or_default()
        .trim_start_matches([' ', '│', '├', '└', '─'])
        .to_string();
    if !metrics.is_empty() {
        text.push_str(&format!(" ({})", metrics.join(" ")));
    }
    for name in [
        "task",
        "access object",
        "operator info",
        "execution info",
        "memory",
        "disk",
    ] {
        if let Some(detail) = value(name) {
            text.push_str(" · ");
            text.push_str(&detail.replace('\n', " "));
        }
    }
    text
}

fn tidb_json_node(operator: &serde_json::Value) -> PlanNode {
    let value = |name: &str| {
        let key = match name {
            "task" => "taskType",
            "access object" => "accessObject",
            "operator info" => "operatorInfo",
            "execution info" => "executeInfo",
            "memory" => "memoryInfo",
            "disk" => "diskInfo",
            name => name,
        };
        Some(operator.get(key)?.as_str()?.to_string())
    };
    PlanNode {
        text: tidb_operator(value),
        children: operator
            .get("subOperators")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .map(tidb_json_node)
            .collect(),
    }
}

/// `1m2.5s` or `757.2µs`, the way Go writes a length of time.
fn go_duration_in_milliseconds(text: &str) -> Option<f64> {
    let mut rest = text.trim();
    let mut total = 0.0;
    while !rest.is_empty() {
        let digits = rest
            .find(|character: char| !(character.is_ascii_digit() || character == '.'))
            .filter(|digits| *digits > 0)?;
        let (number, after) = rest.split_at(digits);
        let unit = after
            .find(|character: char| character.is_ascii_digit())
            .unwrap_or(after.len());
        let (unit, after) = after.split_at(unit);
        let milliseconds = match unit {
            "ns" => 1e-6,
            "µs" | "μs" | "us" => 1e-3,
            "ms" => 1.0,
            "s" => 1e3,
            "m" => 6e4,
            "h" => 3.6e6,
            _ => return None,
        };
        total += number.parse::<f64>().ok()? * milliseconds;
        rest = after;
    }
    // Rounded, since the sum of such fractions has a tail of digits.
    Some((total * 1e6).round() / 1e6)
}

/// Indents the plans whose lines stand one under another although each operation reads
/// from the next: those of StarRocks and Doris, by fragments, and those of SingleStore.
/// Only the other input of a join is drawn aside, behind `|----`.
fn indent_chained_operations(text: &str) -> Option<String> {
    let is_in_fragments = text
        .lines()
        .any(|line| line.trim_start().starts_with("PLAN FRAGMENT "));
    let is_a_flat_list = text.lines().any(|line| {
        line.starts_with("Gather partitions:")
            || line
                .trim_start_matches(['|', ' '])
                .strip_prefix("---")
                .is_some_and(|rest| {
                    line.contains("|---")
                        && rest.starts_with(|first: char| first.is_ascii_alphabetic())
                })
    });
    if !is_in_fragments && !is_a_flat_list {
        return None;
    }
    let mut lines: Vec<String> = Vec::new();
    // Where in its line each operation still open begins, and how deep it is.
    let mut open: Vec<(usize, usize)> = Vec::new();
    let root_depth = usize::from(is_in_fragments);
    for line in text.lines() {
        let position = line
            .chars()
            .take_while(|character| matches!(character, ' ' | '|' | '-'))
            .count();
        let drawn: String = line.chars().take(position).collect();
        let content = line.get(drawn.len()..).unwrap_or_default().trim_end();
        if content.is_empty() {
            continue;
        }
        let operation = if !is_in_fragments {
            (!content.starts_with("WARNING")).then(|| singlestore_operation(content))
        } else if is_a_numbered_operation(content) {
            Some(content.to_string())
        } else {
            None
        };
        let Some(operation) = operation else {
            let heads_a_fragment = content.starts_with("PLAN FRAGMENT ");
            if heads_a_fragment {
                open.clear();
            }
            match lines.last_mut() {
                Some(described) if is_in_fragments && !heads_a_fragment => {
                    let detail = content.replacen("cardinality=", "rows=", 1).replacen(
                        "cardinality: ",
                        "rows=",
                        1,
                    );
                    described.push_str(" · ");
                    described.push_str(&detail);
                }
                _ => lines.push(content.to_string()),
            }
            continue;
        };
        let stands_aside = drawn.contains("---");
        while open
            .last()
            .is_some_and(|(last, _)| *last > position || (stands_aside && *last == position))
        {
            open.pop();
        }
        let depth = open.last().map_or(root_depth, |(_, depth)| depth + 1);
        match open.last_mut() {
            Some(last) if last.0 == position => *last = (position, depth),
            _ => open.push((position, depth)),
        }
        lines.push(format!("{}{operation}", " ".repeat(depth)));
    }
    Some(lines.join("\n"))
}

/// `4:HASH JOIN`, and not `4: total`, which is a column.
fn is_a_numbered_operation(content: &str) -> bool {
    content.split_once(':').is_some_and(|(number, name)| {
        !number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
            && name.starts_with(|first: char| first.is_ascii_alphabetic())
    })
}

fn singlestore_operation(content: &str) -> String {
    let number_after = |name: &str| {
        let (_, after) = content.split_once(name)?;
        let number: String = after
            .trim_start()
            .chars()
            .take_while(|character| character.is_ascii_digit() || matches!(character, ',' | '.'))
            .filter(|character| *character != ',')
            .collect();
        (!number.is_empty()).then_some(number)
    };
    let time = number_after(" exec_time:").map(|time| format!("actual time={time}"));
    let rows = number_after(" actual_rows:")
        .or_else(|| number_after(" est_rows:"))
        .or_else(|| number_after(" est_table_rows:"))
        .map(|rows| format!("rows={rows}"));
    let metrics: Vec<String> = [time, rows].into_iter().flatten().collect();
    if metrics.is_empty() {
        content.to_string()
    } else {
        format!("{content} ({})", metrics.join(" "))
    }
}

/// The text without the marks that colour it in a terminal, which StarRocks puts into the
/// report of a query it ran.
fn without_terminal_colours(text: &str) -> String {
    let mut parts = text.split("\u{1b}[");
    let mut plain = parts.next().unwrap_or_default().to_string();
    for part in parts {
        plain.push_str(part.split_once('m').map_or(part, |(_, after)| after));
    }
    plain
}

/// DuckDB's JSON plan with a line for each operator. The logical plans that it can be
/// told to add stand before the physical one, which is what runs.
fn indent_duckdb_plan(result: &QueryResult) -> Option<String> {
    let plan = result.rows.last()?.get(1)?.as_deref()?;
    let plan: serde_json::Value = serde_json::from_str(plan).ok()?;
    // What `ANALYZE` measured of the whole query stands around its operators.
    let operators = match &plan {
        serde_json::Value::Array(operators) => operators,
        serde_json::Value::Object(profile) => profile.get("operator")?.as_array()?,
        _ => return None,
    };
    let mut lines = Vec::new();
    for operator in operators {
        push_duckdb_operator(operator, 0, &mut lines);
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn push_duckdb_operator(operator: &serde_json::Value, depth: usize, lines: &mut Vec<String>) {
    const ESTIMATED_ROWS: &str = "Estimated Cardinality";

    let name = operator
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("?")
        .trim();
    let details = operator
        .get("extra_info")
        .and_then(serde_json::Value::as_object);
    let estimated = details
        .and_then(|details| details.get(ESTIMATED_ROWS))
        .map(|rows| {
            let digits = json_plan_value(rows);
            digits.chars().filter(char::is_ascii_digit).collect()
        })
        .filter(|digits: &String| !digits.is_empty());
    let mut metrics = Vec::new();
    if let Some(seconds) = operator.get("timing").and_then(serde_json::Value::as_f64) {
        metrics.push(format!("actual time={:.3}", seconds * 1000.0));
    }
    let returned = operator
        .get("intermediate_rows")
        .and_then(serde_json::Value::as_u64);
    match (returned, estimated) {
        (Some(returned), Some(estimated)) => {
            metrics.push(format!("rows={returned} estimated={estimated}"));
        }
        (Some(returned), None) => metrics.push(format!("rows={returned}")),
        (None, Some(estimated)) => metrics.push(format!("rows={estimated}")),
        (None, None) => {}
    }
    let mut line = format!("{}{name}", "  ".repeat(depth));
    if !metrics.is_empty() {
        line.push_str(&format!(" ({})", metrics.join(" ")));
    }
    for (key, value) in details.into_iter().flatten() {
        let value = json_plan_value(value).replace(['\n', '\r'], " ");
        if key != ESTIMATED_ROWS && !value.trim().is_empty() {
            line.push_str(&format!(" · {key}: {}", value.trim()));
        }
    }
    lines.push(line);
    for child in operator
        .get("children")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
    {
        push_duckdb_operator(child, depth + 1, lines);
    }
}

/// Flattens an EXPLAIN result into newline-joined text. Engines return the plan
/// as one row per line (often a single column), so every non-null cell of every
/// row becomes a line, preserving its leading indentation. TiDB has the tree in one
/// column and what belongs to it in the others.
pub fn plan_text_from_result(result: &QueryResult) -> String {
    if is_a_tree_in_columns(&result.columns) {
        let position = |name: &str| result.columns.iter().position(|column| column == name);
        return result
            .rows
            .iter()
            .map(|row| {
                let value = |name: &str| row.get(position(name)?)?.clone();
                let depth = value("id")
                    .unwrap_or_default()
                    .chars()
                    .take_while(|character| matches!(character, ' ' | '│' | '├' | '└' | '─'))
                    .count();
                format!("{}{}", " ".repeat(depth), tidb_operator(value))
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    if result.columns == ["explain_key", "explain_value"]
        && let Some(plan) = indent_duckdb_plan(result)
    {
        return plan;
    }
    let mut lines = Vec::new();
    for row in &result.rows {
        for value in row.iter().flatten() {
            lines.push(without_terminal_colours(value));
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

    fn chain<'a>(mut node: &'a PlanNode, path: &[usize]) -> &'a PlanNode {
        for index in path {
            node = &node.children[*index];
        }
        node
    }

    fn result_of(columns: &[&str], rows: &[&[&str]]) -> QueryResult {
        QueryResult {
            columns: columns.iter().map(|column| column.to_string()).collect(),
            rows: rows
                .iter()
                .map(|row| row.iter().map(|cell| Some(cell.to_string())).collect())
                .collect(),
            rows_affected: 0,
            execution_time_ms: 0,
            timing: None,
            raw_documents: None,
        }
    }

    #[test]
    fn a_tidb_plan_is_a_tree_with_its_metrics_beside_it() {
        let result = result_of(
            &["id", "estRows", "task", "access object", "operator info"],
            &[
                &[
                    "HashJoin_8",
                    "12.50",
                    "root",
                    "",
                    "inner join, equal:[eq(a, b)]",
                ],
                &[
                    "├─TableReader_11(Build)",
                    "10.00",
                    "root",
                    "",
                    "data:Selection_10",
                ],
                &[
                    "│ └─Selection_10",
                    "10.00",
                    "cop[tikv]",
                    "",
                    "not(isnull(b))",
                ],
                &[
                    "└─TableReader_14(Probe)",
                    "10000.00",
                    "root",
                    "",
                    "data:Scan_13",
                ],
            ],
        );
        assert!(is_a_tree_in_columns(&result.columns));
        let roots = parse_plan_tree(&plan_text_from_result(&result));
        assert_eq!(roots.len(), 1);
        assert_eq!(
            roots[0].text,
            "HashJoin_8 (rows=12.50) · root · inner join, equal:[eq(a, b)]"
        );
        assert_eq!(roots[0].children.len(), 2);
        assert!(
            chain(&roots[0], &[0, 0])
                .text
                .starts_with("Selection_10 (rows=10.00)")
        );
        assert_eq!(plan_node_weight(&roots[0].children[1]), 10000.0);

        let analyzed = result_of(
            &[
                "id",
                "estRows",
                "actRows",
                "task",
                "access object",
                "execution info",
            ],
            &[&[
                "Point_Get_1",
                "1.00",
                "1",
                "root",
                "table:t1",
                "time:757.205µs, loops:2",
            ]],
        );
        let roots = parse_plan_tree(&plan_text_from_result(&analyzed));
        assert!(
            roots[0]
                .text
                .starts_with("Point_Get_1 (actual time=0.757205 rows=1 estimated=1.00)"),
            "{}",
            roots[0].text
        );
        assert_eq!(plan_node_heat(&roots[0].text), Some(0.757205));

        assert!(!is_a_tree_in_columns(&[
            "id".to_string(),
            "select_type".to_string(),
            "table".to_string()
        ]));
    }

    #[test]
    fn a_tidb_plan_in_json_is_the_same_tree() {
        let roots = parse_plan_tree(
            r#"[{"id": "Projection_4", "estRows": "10.00", "taskType": "root",
                 "operatorInfo": "test.t.id",
                 "subOperators": [{"id": "IndexReader_6", "estRows": "10.00", "taskType": "root"}]}]"#,
        );
        assert_eq!(
            roots[0].text,
            "Projection_4 (rows=10.00) · root · test.t.id"
        );
        assert_eq!(
            roots[0].children[0].text,
            "IndexReader_6 (rows=10.00) · root"
        );
    }

    #[test]
    fn a_length_of_time_of_go_is_read_in_milliseconds() {
        for (text, expected) in [
            ("757.205µs", Some(0.757205)),
            ("1.5ms", Some(1.5)),
            ("0s", Some(0.0)),
            ("1m2.5s", Some(62500.0)),
            ("", Some(0.0)),
            ("soon", None),
        ] {
            assert_eq!(go_duration_in_milliseconds(text), expected, "{text}");
        }
    }

    #[test]
    fn a_plan_in_fragments_nests_what_each_operation_reads() {
        let roots = parse_plan_tree(
            "PLAN FRAGMENT 0\n OUTPUT EXPRS:5: total\n  PARTITION: UNPARTITIONED\n\n\
             \x20 RESULT SINK\n\n  7:EXCHANGE\n\nPLAN FRAGMENT 1\n OUTPUT EXPRS:\n\n\
             \x20 6:AGGREGATE (update serialize)\n  |  output: sum(12: amount)\n  |  \n\
             \x20 4:HASH JOIN\n  |  join op: INNER JOIN (BROADCAST)\n  |  \n\
             \x20 |----3:EXCHANGE\n  |    |  \n  |    2:Project\n  |    \n\
             \x20 0:OlapScanNode\n     TABLE: orders\n     cardinality=277502\n     avgRowSize=20.0\n",
        );
        assert_eq!(roots.len(), 2);
        assert!(
            roots[0]
                .text
                .starts_with("PLAN FRAGMENT 0 · OUTPUT EXPRS:5: total")
        );
        assert_eq!(roots[0].children[0].text, "7:EXCHANGE");
        let join = chain(&roots[1], &[0, 0]);
        assert_eq!(join.text, "4:HASH JOIN · join op: INNER JOIN (BROADCAST)");
        assert_eq!(join.children.len(), 2);
        assert_eq!(join.children[0].text, "3:EXCHANGE");
        assert_eq!(join.children[0].children[0].text, "2:Project");
        assert_eq!(
            join.children[1].text,
            "0:OlapScanNode · TABLE: orders · rows=277502 · avgRowSize=20.0"
        );
        assert_eq!(plan_node_weight(&join.children[1]), 277502.0);
    }

    #[test]
    fn a_singlestore_plan_nests_what_each_line_reads_from_the_next() {
        let text = "Gather partitions:all est_rows:1 alias:remote_0\n\
                    Project [`count(*)`] est_rows:1\n\
                    HashJoin\n\
                    |---HashTableProbe [o.id = c.id]\n\
                    |   HashTableBuild alias:c\n\
                    TableScan db.orders AS o est_table_rows:150,000,000";
        let roots = parse_plan_tree(text);
        assert_eq!(roots.len(), 1);
        assert_eq!(
            roots[0].text,
            "Gather partitions:all est_rows:1 alias:remote_0 (rows=1)"
        );
        let join = chain(&roots[0], &[0, 0]);
        assert_eq!(join.text, "HashJoin");
        assert_eq!(join.children.len(), 2);
        assert_eq!(join.children[0].children[0].text, "HashTableBuild alias:c");
        assert_eq!(plan_node_weight(&join.children[1]), 150_000_000.0);

        let profile = serde_json::json!({
            "query_info": {
                "query_text": "profile select 1",
                "text_profile": "Gather partitions:all actual_rows: 9 exec_time: 3ms\nTableScan db.t",
            }
        });
        let roots = parse_plan_tree(&profile.to_string());
        assert_eq!(plan_node_heat(&roots[0].text), Some(3.0));
        assert_eq!(roots[0].children[0].text, "TableScan db.t");
    }

    #[test]
    fn a_report_of_starrocks_is_read_without_its_colours() {
        let result = result_of(
            &["Explain String"],
            &[
                &["\u{1b}[1mSummary\u{1b}[0m"],
                &["\u{1b}[1mFragment 0\u{1b}[0m"],
                &["└──\u{1b}[38;2;250;128;114mEXCHANGE (id=1)\u{1b}[0m"],
            ],
        );
        assert_eq!(
            plan_text_from_result(&result),
            "Summary\nFragment 0\n└──EXCHANGE (id=1)"
        );
    }

    fn duckdb_plan(key: &str, plan: serde_json::Value) -> Vec<PlanNode> {
        let result = QueryResult {
            columns: vec!["explain_key".to_string(), "explain_value".to_string()],
            rows: vec![vec![Some(key.to_string()), Some(format!("{plan:#}"))]],
            rows_affected: 1,
            execution_time_ms: 1,
            timing: None,
            raw_documents: None,
        };
        parse_plan_tree(&plan_text_from_result(&result))
    }

    #[test]
    fn a_plan_of_duckdb_is_a_tree_of_its_operators() {
        let roots = duckdb_plan(
            "physical_plan",
            serde_json::json!([{
                "name": "PROJECTION",
                "children": [{
                    "name": "SEQ_SCAN ",
                    "children": [],
                    "extra_info": {
                        "Table": "shop.main.orders",
                        "Filters": ["total>10", "city='Riga'"],
                        "Estimated Cardinality": "~1,200"
                    }
                }],
                "extra_info": { "Projections": "id", "Estimated Cardinality": "~240" }
            }]),
        );
        assert_eq!(roots.len(), 1, "{roots:?}");
        assert_eq!(roots[0].text, "PROJECTION (rows=240) · Projections: id");
        assert_eq!(roots[0].children.len(), 1);
        let scan = &roots[0].children[0];
        assert!(scan.text.starts_with("SEQ_SCAN (rows=1200)"), "{scan:?}");
        assert!(scan.text.contains("Table: shop.main.orders"), "{scan:?}");
        assert!(
            scan.text.contains("Filters: [total>10, city='Riga']"),
            "{scan:?}"
        );
        assert_eq!(plan_node_weight(scan), 1200.0);
    }

    #[test]
    fn a_measured_plan_of_duckdb_shows_the_time_and_the_rows_of_each_operator() {
        let roots = duckdb_plan(
            "analyzed_plan",
            serde_json::json!({
                "query": { "latency": 0.01 },
                "operator": [{
                    "name": "HASH_GROUP_BY",
                    "timing": 0.0025,
                    "intermediate_rows": 3,
                    "extra_info": { "Estimated Cardinality": "5" },
                    "children": [{
                        "name": "SEQ_SCAN",
                        "timing": 0.001,
                        "intermediate_rows": 100,
                        "extra_info": {}
                    }]
                }]
            }),
        );
        assert_eq!(
            roots[0].text,
            "HASH_GROUP_BY (actual time=2.500 rows=3 estimated=5)"
        );
        assert_eq!(
            roots[0].children[0].text,
            "SEQ_SCAN (actual time=1.000 rows=100)"
        );
        assert_eq!(plan_node_heat(&roots[0].text), Some(2.5));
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
    fn the_table_of_a_plan_of_oracle_is_read_as_a_tree() {
        let roots = parse_plan_tree(
            "Plan hash value: 42\n \n\
             ----------------------------------------------------------------------\n\
             | Id  | Operation           | Name | Rows  | Bytes | Cost (%CPU)| Time     |\n\
             ----------------------------------------------------------------------\n\
             |   0 | SELECT STATEMENT    |      |    14 |  1638 |     6  (17)| 00:00:01 |\n\
             |*  1 |  HASH JOIN          |      |    14 |  1638 |     6  (17)| 00:00:01 |\n\
             |   2 |   TABLE ACCESS FULL | DEPT |     4 |   120 |     3   (0)| 00:00:01 |\n\
             |*  3 |   TABLE ACCESS FULL | EMP  |   12K |  1218 |     3   (0)| 00:00:01 |\n\
             ----------------------------------------------------------------------\n \n\
             Predicate Information (identified by operation id):\n\
             ---------------------------------------------------\n \n   \
             1 - access(\"D\"=\"E\")\n   \
             3 - filter(\"A\">1 AND\n              \"B\"<2)\n \n\
             Note\n-----\n   - dynamic statistics used",
        );
        assert_eq!(roots.len(), 1, "{roots:?}");
        assert_eq!(roots[0].text, "SELECT STATEMENT (rows=14 cost=6)");
        let join = &roots[0].children[0];
        assert_eq!(
            join.text,
            "HASH JOIN (rows=14 cost=6) · access(\"D\"=\"E\")"
        );
        let tables: Vec<&str> = join
            .children
            .iter()
            .map(|child| child.text.as_str())
            .collect();
        assert_eq!(
            tables,
            [
                "TABLE ACCESS FULL on DEPT (rows=4 cost=3)",
                "TABLE ACCESS FULL on EMP (rows=12000 cost=3) · filter(\"A\">1 AND \"B\"<2)",
            ]
        );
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
            DatabaseDriver::TiDb,
            DatabaseDriver::StarRocks,
            DatabaseDriver::Doris,
            DatabaseDriver::SingleStore,
            DatabaseDriver::TimescaleDb,
            DatabaseDriver::YugabyteDb,
            DatabaseDriver::Greenplum,
            DatabaseDriver::QuestDb,
            DatabaseDriver::Redshift,
            DatabaseDriver::Databricks,
            DatabaseDriver::SapHana,
            DatabaseDriver::Oracle,
            DatabaseDriver::DuckDb,
            DatabaseDriver::Couchbase,
            DatabaseDriver::SurrealDb,
            DatabaseDriver::Kafka,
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
            DatabaseDriver::Valkey,
            DatabaseDriver::Etcd,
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
        assert!(supports_explain_analyze(DatabaseDriver::TiDb));
        assert!(supports_explain_analyze(DatabaseDriver::StarRocks));
        assert!(supports_explain_analyze(DatabaseDriver::SingleStore));
        assert!(!supports_explain_analyze(DatabaseDriver::Doris));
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
