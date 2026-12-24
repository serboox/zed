use super::*;

mod extracting_functions;
mod extracting_variables;
mod in_an_editor;
mod inlining_variables;

/// A text without its marks, and what they mark: `«…»` a selection, `ˇ` a cursor.
fn unmarked(marked: &str) -> (String, Vec<Range<usize>>) {
    let (mut text, mut selections, mut start) = (String::new(), Vec::new(), None);
    for character in marked.chars() {
        match character {
            '«' => start = Some(text.len()),
            '»' => selections.extend(start.take().map(|start| start..text.len())),
            'ˇ' => selections.push(text.len()..text.len()),
            _ => text.push(character),
        }
    }
    (text, selections)
}

fn marked(text: &str, selections: &[Range<usize>]) -> String {
    let mut marks = selections
        .iter()
        .flat_map(|selection| match selection.is_empty() {
            true => vec![(selection.start, 1, 'ˇ')],
            false => vec![(selection.start, 1, '«'), (selection.end, 0, '»')],
        })
        .collect::<Vec<_>>();
    marks.sort();
    let mut marked = text.to_string();
    for (at, _, mark) in marks.into_iter().rev() {
        marked.insert(at, mark);
    }
    marked
}

/// The text after the refactoring with its selections, or `!` and why it was refused.
fn made_of(refactoring: Refactoring, grammar: &str, before: &str, wider: usize) -> String {
    let (text, selections) = unmarked(before);
    let selection = selections.first().cloned().expect("a mark in the text");
    let indentation = match grammar {
        "go" => "\t",
        "typescript" | "tsx" | "javascript" => "  ",
        _ => "    ",
    };
    match worked_out(
        refactoring,
        grammar,
        text.clone(),
        indentation.to_string(),
        selection,
        wider,
    ) {
        Err(why) => format!("!{why}"),
        Ok(rewrite) => {
            let selections = rewrite.selections();
            let way_back = rewrite.way_back(&text);
            let mut made = text.clone();
            for edit in rewrite.edits.iter().rev() {
                made.replace_range(edit.range.clone(), &edit.text);
            }
            let shown = marked(&made, &selections);
            for (range, old) in way_back.into_iter().rev() {
                made.replace_range(range, &old);
            }
            assert_eq!(made, text, "the way back");
            shown
        }
    }
}

/// Every pair is a text and what becomes of it. An expected text that starts with `!` is a part
/// of the refusal.
#[track_caller]
fn check(refactoring: Refactoring, grammar: &str, cases: &[(&str, &str)]) {
    let wrong = cases
        .iter()
        .enumerate()
        .filter_map(|(at, (before, after))| {
            let made = made_of(refactoring, grammar, before, 0);
            let is_right = match after.strip_prefix('!') {
                Some(why) => made.starts_with('!') && made.contains(why),
                None => made == *after,
            };
            (!is_right).then(|| format!("#{at} {made:?}"))
        })
        .collect::<Vec<_>>();
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}
