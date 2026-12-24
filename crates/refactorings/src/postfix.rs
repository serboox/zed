use std::ops::Range;
use std::sync::Arc;

use anyhow::Result;
use gpui::{App, Entity, Task};
use language::{Anchor, Buffer, BufferSnapshot, CodeLabel, PointUtf16, ToOffset as _};
use lsp::{CompletionContext, CompletionItemKind, InsertTextFormat, LanguageServerId};
use project::lsp_store::CompletionDocumentation;
use project::{
    Completion, CompletionSource, InProcessCompletions, InProcessProject,
    register_in_process_completions,
};

pub(crate) fn init(cx: &mut App) {
    register_in_process_completions(Arc::new(PostfixTemplates), cx);
}

/// How much text in front of a dot is looked at for the expression.
const LONGEST_EXPRESSION: usize = 8 * 1024;

/// How many lines further up a bracket or a call may begin.
const MOST_LINES: usize = 64;

const LONGEST_LABEL: usize = 48;

/// What a template can be put around.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Around {
    /// An expression that stands on a line of its own.
    Statement,
    /// The last operand, wherever it is.
    Value,
}
use Around::{Statement, Value};

/// A word behind a dot, and what it makes of the expression in front of it. `@` is the
/// expression, a tab is one step of indentation, and the rest is a snippet.
type Template = (&'static str, Around, &'static str);

const GO: &[Template] = &[
    ("if", Statement, "if @ {\n\t$0\n}"),
    ("nil", Statement, "if @ == nil {\n\t$0\n}"),
    ("nn", Statement, "if @ != nil {\n\t$0\n}"),
    (
        "err",
        Statement,
        "if err := @; err != nil {\n\treturn ${1:err}\n}$0",
    ),
    (
        "for",
        Statement,
        "for ${1:_}, ${2:value} := range @ {\n\t$0\n}",
    ),
    ("switch", Statement, "switch @ {\ncase $1:\n\t$0\n}"),
    ("var", Statement, "${1:name} := @$0"),
    ("return", Statement, "return @$0"),
    ("defer", Statement, "defer @$0"),
    ("go", Statement, "go @$0"),
    ("append", Statement, "@ = append(@, $1)$0"),
    ("print", Statement, "fmt.Println(@)$0"),
    ("len", Value, "len(@)$0"),
    ("not", Value, "!@$0"),
];

const PYTHON: &[Template] = &[
    ("if", Statement, "if @:\n\t$0"),
    ("ifn", Statement, "if @ is None:\n\t$0"),
    ("ifnn", Statement, "if @ is not None:\n\t$0"),
    ("for", Statement, "for ${1:item} in @:\n\t$0"),
    (
        "enum",
        Statement,
        "for ${1:index}, ${2:item} in enumerate(@):\n\t$0",
    ),
    ("while", Statement, "while @:\n\t$0"),
    ("with", Statement, "with @ as ${1:name}:\n\t$0"),
    ("var", Statement, "${1:name} = @$0"),
    ("return", Statement, "return @$0"),
    ("raise", Statement, "raise @$0"),
    ("assert", Statement, "assert @$0"),
    ("print", Statement, "print(@)$0"),
    ("len", Value, "len(@)$0"),
    ("not", Value, "not @$0"),
    ("str", Value, "str(@)$0"),
    ("list", Value, "list(@)$0"),
];

const JAVA: &[Template] = &[
    ("if", Statement, "if (@) {\n\t$0\n}"),
    ("null", Statement, "if (@ == null) {\n\t$0\n}"),
    ("nn", Statement, "if (@ != null) {\n\t$0\n}"),
    ("for", Statement, "for (${1:var} ${2:item} : @) {\n\t$0\n}"),
    ("while", Statement, "while (@) {\n\t$0\n}"),
    ("var", Statement, "var ${1:name} = @;$0"),
    ("return", Statement, "return @;$0"),
    ("throw", Statement, "throw @;$0"),
    ("print", Statement, "System.out.println(@);$0"),
    ("not", Value, "!@$0"),
    ("opt", Value, "Optional.ofNullable(@)$0"),
];

const RUST: &[Template] = &[
    ("if", Statement, "if @ {\n\t$0\n}"),
    ("iflet", Statement, "if let Some(${1:value}) = @ {\n\t$0\n}"),
    ("match", Statement, "match @ {\n\t${1:_} => $0,\n}"),
    ("for", Statement, "for ${1:item} in @ {\n\t$0\n}"),
    ("while", Statement, "while @ {\n\t$0\n}"),
    ("let", Statement, "let ${1:name} = @;$0"),
    ("letm", Statement, "let mut ${1:name} = @;$0"),
    ("return", Statement, "return @;$0"),
    ("print", Statement, "println!(\"{:?}\", @);$0"),
    ("not", Value, "!@$0"),
    ("ref", Value, "&@$0"),
    ("refm", Value, "&mut @$0"),
    ("some", Value, "Some(@)$0"),
    ("ok", Value, "Ok(@)$0"),
    ("err", Value, "Err(@)$0"),
];

const SCRIPT: &[Template] = &[
    ("if", Statement, "if (@) {\n\t$0\n}"),
    ("null", Statement, "if (@ == null) {\n\t$0\n}"),
    ("nn", Statement, "if (@ != null) {\n\t$0\n}"),
    ("for", Statement, "for (const ${1:item} of @) {\n\t$0\n}"),
    ("while", Statement, "while (@) {\n\t$0\n}"),
    ("const", Statement, "const ${1:name} = @;$0"),
    ("let", Statement, "let ${1:name} = @;$0"),
    ("return", Statement, "return @;$0"),
    ("throw", Statement, "throw @;$0"),
    ("log", Statement, "console.log(@);$0"),
    ("not", Value, "!@$0"),
    ("await", Value, "await @$0"),
];

const C: &[Template] = &[
    ("if", Statement, "if (@) {\n\t$0\n}"),
    ("while", Statement, "while (@) {\n\t$0\n}"),
    ("switch", Statement, "switch (@) {\ncase $1:\n\t$0\n}"),
    ("return", Statement, "return @;$0"),
    ("not", Value, "!@$0"),
    ("deref", Value, "*@$0"),
    ("ref", Value, "&@$0"),
];

const CPP: &[Template] = &[
    ("if", Statement, "if (@) {\n\t$0\n}"),
    ("for", Statement, "for (auto& ${1:item} : @) {\n\t$0\n}"),
    ("while", Statement, "while (@) {\n\t$0\n}"),
    ("auto", Statement, "auto ${1:name} = @;$0"),
    ("return", Statement, "return @;$0"),
    ("throw", Statement, "throw @;$0"),
    ("not", Value, "!@$0"),
    ("deref", Value, "*@$0"),
    ("ref", Value, "&@$0"),
    ("move", Value, "std::move(@)$0"),
];

fn templates_of(language: &str) -> &'static [Template] {
    match language {
        "Go" => GO,
        "Python" => PYTHON,
        "Java" => JAVA,
        "Rust" => RUST,
        "TypeScript" | "TSX" | "JavaScript" => SCRIPT,
        "C" => C,
        "C++" => CPP,
        _ => &[],
    }
}

/// Words that no expression ends with.
fn keywords_of(language: &str) -> &'static [&'static str] {
    match language {
        "Go" => &[
            "break",
            "case",
            "chan",
            "const",
            "continue",
            "default",
            "defer",
            "else",
            "fallthrough",
            "for",
            "func",
            "go",
            "goto",
            "if",
            "import",
            "interface",
            "map",
            "package",
            "range",
            "return",
            "select",
            "struct",
            "switch",
            "type",
            "var",
        ],
        "Python" => &[
            "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
            "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in",
            "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
            "with", "yield",
        ],
        "Rust" => &[
            "as", "await", "break", "const", "continue", "else", "enum", "extern", "fn", "for",
            "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref",
            "return", "static", "struct", "trait", "type", "unsafe", "use", "where", "while",
        ],
        _ => &[
            "abstract",
            "assert",
            "auto",
            "await",
            "break",
            "case",
            "catch",
            "class",
            "const",
            "continue",
            "default",
            "delete",
            "do",
            "else",
            "enum",
            "export",
            "extends",
            "extern",
            "final",
            "finally",
            "for",
            "function",
            "goto",
            "if",
            "implements",
            "import",
            "in",
            "instanceof",
            "interface",
            "let",
            "namespace",
            "new",
            "package",
            "private",
            "protected",
            "public",
            "return",
            "static",
            "struct",
            "switch",
            "template",
            "throw",
            "throws",
            "try",
            "typedef",
            "typename",
            "typeof",
            "using",
            "var",
            "void",
            "while",
            "yield",
        ],
    }
}

/// What a line begins with that names something of another file.
const BEGIN_AN_IMPORT: &[&str] = &["extern", "from", "import", "package", "use", "using"];

/// Words that belong to the operand behind them.
const PART_OF_AN_OPERAND: &[&str] = &["await", "new"];

/// Those of them that an expression can begin with.
const BEGIN_AN_EXPRESSION: &[&str] = &["await", "delete", "new", "not", "typeof"];

struct PostfixTemplates;

impl InProcessCompletions for PostfixTemplates {
    fn completions(
        &self,
        _project: &InProcessProject,
        buffer: &Entity<Buffer>,
        position: PointUtf16,
        _context: &CompletionContext,
        cx: &mut App,
    ) -> Task<Result<Vec<Completion>>> {
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        let indentation = crate::indentation_at(&snapshot, offset, cx);
        Task::ready(Ok(offered(&snapshot, offset, &indentation)))
    }

    fn is_trigger(&self, buffer: &Entity<Buffer>, position: Anchor, text: &str, cx: &App) -> bool {
        if text != "." {
            return false;
        }
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        !offered(&snapshot, offset, "\t").is_empty()
    }
}

fn offered(snapshot: &BufferSnapshot, offset: usize, indentation: &str) -> Vec<Completion> {
    let Some(language) = snapshot.language_at(offset) else {
        return Vec::new();
    };
    let templates = templates_of(language.name().as_ref());
    if templates.is_empty() {
        return Vec::new();
    }
    let word: usize = snapshot
        .reversed_chars_at(offset)
        .take_while(|letter| letter.is_alphanumeric() || *letter == '_')
        .map(char::len_utf8)
        .sum();
    let word_starts_at = offset - word;
    let Some(dot) = word_starts_at
        .checked_sub(1)
        .filter(|_| snapshot.reversed_chars_at(word_starts_at).next() == Some('.'))
    else {
        return Vec::new();
    };
    let is_prose = snapshot
        .language_scope_at(dot)
        .is_some_and(|scope| matches!(scope.override_name(), Some("string" | "comment")));
    if is_prose {
        return Vec::new();
    }
    let looked_at = snapshot.clip_offset(
        dot.saturating_sub(LONGEST_EXPRESSION),
        language::Bias::Right,
    );
    let before: String = snapshot.text_for_range(looked_at..dot).collect();
    let Some(found) = Expression::before(&before, language.name().as_ref()) else {
        return Vec::new();
    };
    let rest_is_blank = snapshot
        .chars_at(offset)
        .take_while(|letter| *letter != '\n')
        .all(char::is_whitespace);

    let match_start = snapshot.anchor_before(word_starts_at);
    templates
        .iter()
        .filter(|(_, around, _)| *around == Value || rest_is_blank)
        .filter_map(|template| {
            let made = Made::by(
                template,
                &before,
                &found,
                language.name().as_ref(),
                indentation,
            )?;
            let replaced =
                snapshot.anchor_before(looked_at + made.starts_at)..snapshot.anchor_after(offset);
            let (word, ..) = template;
            Some(made.completion(word, replaced, match_start, language.name().as_ref()))
        })
        .collect()
}

/// What a template comes to.
struct Made {
    /// Where the expression begins in the text in front of the dot.
    starts_at: usize,
    snippet: String,
    /// The same as it is shown, without the places to fill in.
    shown: String,
}

impl Made {
    fn by(
        (word, around, text): &Template,
        before: &str,
        found: &Expression,
        language: &str,
        indentation: &str,
    ) -> Option<Self> {
        let range = match around {
            Statement => found.statement.clone()?,
            Value => found.operand.clone(),
        };
        let expression = with_relative_lines(before, range.clone())?;
        let text = match (language, *word) {
            // An error is no condition in Go, and what is done with it is known.
            ("Go", "if") if is_an_error(&expression) => "if @ != nil {\n\treturn $0\n}",
            _ => *text,
        };
        let mut text = text.replace('\t', indentation);
        if range != found.operand {
            if text.contains("@ = ") {
                return None;
            }
            for compared in ["@ ==", "@ !=", "@ is"] {
                text = text.replace(compared, &compared.replace('@', "(@)"));
            }
        }
        Some(Self {
            starts_at: range.start,
            snippet: text.replace('@', &escaped(&expression)),
            shown: without_places(&text).replace('@', &expression),
        })
    }

    fn completion(
        self,
        word: &str,
        replace_range: Range<Anchor>,
        match_start: Anchor,
        language: &str,
    ) -> Completion {
        let first_line = self.shown.lines().next().unwrap_or_default();
        let mut short: String = first_line.chars().take(LONGEST_LABEL).collect();
        if short.len() < self.shown.trim_end().len() {
            short.push('…');
        }
        let label = CodeLabel::filtered(format!("{word}  {short}"), word.len(), None, Vec::new());
        let documentation = format!("```{}\n{}\n```", language.to_lowercase(), self.shown);
        Completion {
            replace_range,
            new_text: self.snippet,
            label,
            documentation: Some(CompletionDocumentation::MultiLineMarkdown(
                documentation.into(),
            )),
            source: CompletionSource::Lsp {
                insert_range: None,
                server_id: LanguageServerId(usize::MAX),
                lsp_completion: Box::new(lsp::CompletionItem {
                    label: word.to_string(),
                    kind: Some(CompletionItemKind::SNIPPET),
                    insert_text_format: Some(InsertTextFormat::SNIPPET),
                    sort_text: Some(char::MAX.to_string()),
                    ..Default::default()
                }),
                lsp_defaults: None,
                resolved: true,
            },
            icon_path: None,
            icon_color: None,
            match_start: Some(match_start),
            snippet_deduplication_key: None,
            insert_text_mode: None,
            confirm: None,
            group: None,
        }
    }
}

/// An expression whose lines are indented from the one it begins on: a snippet is put in
/// that way.
fn with_relative_lines(text: &str, range: Range<usize>) -> Option<String> {
    let expression = text.get(range.clone())?;
    let line = text
        .get(..range.start)?
        .rfind('\n')
        .map_or(0, |end| end + 1);
    let indentation: String = text
        .get(line..)?
        .chars()
        .take_while(|letter| matches!(letter, ' ' | '\t'))
        .collect();
    let lines: Vec<&str> = expression
        .split('\n')
        .map(|line| line.strip_prefix(&indentation).unwrap_or(line))
        .collect();
    Some(lines.join("\n"))
}

fn is_an_error(expression: &str) -> bool {
    let name = expression.rsplit('.').next().unwrap_or(expression);
    name == "err" || name.ends_with("Err")
}

/// The text of an expression inside a snippet, where some signs mean something else.
fn escaped(expression: &str) -> String {
    let mut escaped = String::with_capacity(expression.len());
    for letter in expression.chars() {
        if matches!(letter, '\\' | '$' | '}') {
            escaped.push('\\');
        }
        escaped.push(letter);
    }
    escaped
}

/// `for item in items` of `for ${1:item} in items`.
fn without_places(snippet: &str) -> String {
    let mut plain = String::with_capacity(snippet.len());
    let mut letters = snippet.chars().peekable();
    while let Some(letter) = letters.next() {
        if letter != '$' {
            plain.push(letter);
            continue;
        }
        match letters.peek() {
            Some('{') => {
                letters.next();
                while letters
                    .next_if(|letter| *letter != ':' && *letter != '}')
                    .is_some()
                {}
                if letters.next() == Some(':') {
                    plain.extend(std::iter::from_fn(|| letters.next_if(|one| *one != '}')));
                    letters.next();
                }
            }
            Some(digit) if digit.is_ascii_digit() => {
                letters.next();
            }
            _ => plain.push(letter),
        }
    }
    plain
}

#[derive(Debug, PartialEq, Eq)]
struct Expression {
    /// The last operand with all that is called or selected on it.
    operand: Range<usize>,
    /// All of the line, where it is one expression that stands alone.
    statement: Option<Range<usize>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token {
    Word,
    Text,
    Open,
    Close,
    Sign,
    Space,
    Break,
}

impl Expression {
    /// The expression that some text ends with.
    fn before(text: &str, language: &str) -> Option<Self> {
        let starts_at = where_the_brackets_close(text, language)?;
        let part = text.get(starts_at..)?;
        let (tokens, left_open) = tokens_of(part, language)?;
        let first = part.split_whitespace().next().unwrap_or_default();
        if BEGIN_AN_IMPORT.contains(&first) {
            return None;
        }
        let operand = starts_at + operand_at_the_end(part, &tokens, language)?;
        let statement = (left_open == 0
            && is_a_statement(text, starts_at, part, &tokens, language))
        .then(|| {
            let blank = part.len() - part.trim_start().len();
            starts_at + blank..text.len()
        });
        Some(Self {
            operand: operand..text.len(),
            statement,
        })
    }
}

/// The start of the last line, or of one further up where a bracket that is closed there
/// is opened, or where the calls begin that are written one below another.
fn where_the_brackets_close(text: &str, language: &str) -> Option<usize> {
    let mut starts_at = text.rfind('\n').map_or(0, |end| end + 1);
    for _ in 0..MOST_LINES {
        let part = text.get(starts_at..)?;
        let goes_on = part.trim_start().starts_with('.');
        if !goes_on && tokens_of(part, language).is_some() {
            return Some(starts_at);
        }
        let above = text.get(..starts_at)?.strip_suffix('\n')?;
        starts_at = above.rfind('\n').map_or(0, |end| end + 1);
    }
    None
}

/// The text in pieces, and how many brackets are left open. Nothing where one is closed that
/// was not opened, where a string is not closed, or where some of it is a comment.
fn tokens_of(text: &str, language: &str) -> Option<(Vec<(Token, Range<usize>)>, usize)> {
    let mut tokens = Vec::new();
    let mut open = Vec::new();
    let mut at = 0;
    while let Some(letter) = text.get(at..)?.chars().next() {
        let rest = text.get(at..)?;
        let (token, length) = match letter {
            '\n' => (Token::Break, 1),
            _ if letter.is_whitespace() => (Token::Space, letter.len_utf8()),
            _ if letter.is_alphanumeric() || letter == '_' => {
                let length = rest
                    .find(|letter: char| !letter.is_alphanumeric() && letter != '_')
                    .unwrap_or(rest.len());
                (Token::Word, length)
            }
            '\'' if language == "Rust" && !is_a_letter_in_quotes(rest) => (Token::Sign, 1),
            '"' | '\'' | '`' => (Token::Text, length_of_a_string(rest, letter)?),
            '#' if language == "Python" => return None,
            '/' if rest.starts_with("//") || rest.starts_with("/*") => {
                // Python divides so, and keeps what is below the point.
                if language != "Python" {
                    return None;
                }
                (Token::Sign, 2)
            }
            '(' | '[' | '{' => {
                open.push(letter);
                (Token::Open, 1)
            }
            ')' | ']' | '}' => {
                let opens = match letter {
                    ')' => '(',
                    ']' => '[',
                    _ => '{',
                };
                if open.pop() != Some(opens) {
                    return None;
                }
                (Token::Close, 1)
            }
            _ => (Token::Sign, letter.len_utf8()),
        };
        tokens.push((token, at..at + length));
        at += length;
    }
    Some((tokens, open.len()))
}

fn is_a_letter_in_quotes(rest: &str) -> bool {
    let mut letters = rest.chars().skip(1);
    match letters.next() {
        Some('\\') => true,
        Some(_) => letters.next() == Some('\''),
        None => false,
    }
}

fn length_of_a_string(rest: &str, quote: char) -> Option<usize> {
    let three = quote.to_string().repeat(3);
    if rest.starts_with(&three) {
        let end = rest.get(3..)?.find(&three)?;
        return Some(end + 6);
    }
    let mut is_escaped = false;
    for (at, letter) in rest.char_indices().skip(1) {
        match letter {
            _ if is_escaped => is_escaped = false,
            '\\' if quote != '`' => is_escaped = true,
            '\n' if quote != '`' => return None,
            _ if letter == quote => return Some(at + 1),
            _ => {}
        }
    }
    None
}

/// Where the last operand of a text begins: a name, a literal or a bracket, with all it is
/// selected from.
fn operand_at_the_end(
    text: &str,
    tokens: &[(Token, Range<usize>)],
    language: &str,
) -> Option<usize> {
    let keywords = keywords_of(language);
    let written = |at: usize| {
        tokens
            .get(at)
            .and_then(|(_, range)| text.get(range.clone()))
    };
    let mut at = tokens.len().checked_sub(1)?;
    loop {
        match tokens.get(at)?.0 {
            Token::Close => {
                at = opened_at(tokens, at)?;
                let is_a_block = written(at) == Some("{");
                if is_a_block {
                    return None;
                }
                // What is called or indexed stands right in front, `vec!` among it.
                let mut before = at.checked_sub(1);
                if before.and_then(&written) == Some(">") {
                    before = Some(what_takes_types(tokens, &written, before?)?);
                }
                if let Some(sign) = before
                    && written(sign) == Some("!")
                    && sign > 0
                    && matches!(tokens.get(sign - 1), Some((Token::Word, _)))
                {
                    before = Some(sign - 1);
                }
                let is_called = before.is_some_and(|before| {
                    matches!(
                        tokens.get(before),
                        Some((Token::Word | Token::Close | Token::Text, _))
                    ) && !written(before).is_some_and(|word| keywords.contains(&word))
                });
                if let Some(before) = before.filter(|_| is_called) {
                    at = before;
                    continue;
                }
            }
            Token::Word if keywords.contains(&written(at)?) => return None,
            Token::Word | Token::Text => {}
            _ => return None,
        }

        // `a.b`, `a?.b`, `a::b`, `a->b`, with the dot perhaps on a line of its own.
        let mut before = at;
        let mut signs = String::new();
        while let Some(sign) = before.checked_sub(1)
            && matches!(tokens.get(sign), Some((Token::Sign, _)))
            && matches!(written(sign), Some("." | "?" | ":" | ">" | "-" | "!"))
            && signs.len() < 2
        {
            signs.insert_str(0, written(sign)?);
            before = sign;
        }
        let selects = matches!(signs.as_str(), "." | "?." | "::" | "->" | "!.");
        if !selects {
            // The dot behind a number is a part of it.
            if written(at)?.starts_with(|first: char| first.is_numeric()) {
                return None;
            }
            let word_before = at
                .checked_sub(2)
                .filter(|_| matches!(tokens.get(at - 1), Some((Token::Space, _))))
                .filter(|word| {
                    written(*word).is_some_and(|word| PART_OF_AN_OPERAND.contains(&word))
                });
            let first = word_before.unwrap_or(at);
            return tokens.get(first).map(|(_, range)| range.start);
        }
        while let Some(blank) = before.checked_sub(1)
            && matches!(tokens.get(blank), Some((Token::Space | Token::Break, _)))
        {
            before = blank;
        }
        at = before.checked_sub(1)?;
    }
}

/// The name in front of the types that a call is given, as `make` in `make::<u8>()`, where
/// `closed_at` is the sign behind them.
fn what_takes_types<'a>(
    tokens: &[(Token, Range<usize>)],
    written: &impl Fn(usize) -> Option<&'a str>,
    closed_at: usize,
) -> Option<usize> {
    let mut depth = 0;
    let mut at = closed_at;
    loop {
        match written(at)? {
            ">" => depth += 1,
            "<" => depth -= 1,
            ";" | "=" | "|" | "+" | "(" | ")" | "{" | "}" => return None,
            _ => {}
        }
        at = at.checked_sub(1)?;
        if depth == 0 {
            break;
        }
    }
    while written(at)? == ":" {
        at = at.checked_sub(1)?;
    }
    matches!(tokens.get(at), Some((Token::Word, _))).then_some(at)
}

fn opened_at(tokens: &[(Token, Range<usize>)], closed_at: usize) -> Option<usize> {
    let mut depth = 0;
    for at in (0..=closed_at).rev() {
        match tokens.get(at)?.0 {
            Token::Close => depth += 1,
            Token::Open => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether a part of the text is one expression that is a statement of its own.
fn is_a_statement(
    text: &str,
    starts_at: usize,
    part: &str,
    tokens: &[(Token, Range<usize>)],
    language: &str,
) -> bool {
    let first = tokens
        .iter()
        .find(|(token, _)| !matches!(token, Token::Space | Token::Break));
    let begins_with_a_keyword = first.is_some_and(|(token, range)| {
        *token == Token::Word
            && part.get(range.clone()).is_some_and(|word| {
                keywords_of(language).contains(&word) && !BEGIN_AN_EXPRESSION.contains(&word)
            })
    });
    if begins_with_a_keyword {
        return false;
    }

    let mut depth = 0;
    let mut signs = String::new();
    for (token, range) in tokens {
        match token {
            Token::Open => depth += 1,
            Token::Close => depth -= 1,
            _ => {}
        }
        if depth > 0 {
            continue;
        }
        match token {
            Token::Sign => signs.push_str(part.get(range.clone()).unwrap_or_default()),
            _ => signs.push(' '),
        }
    }
    let is_assigned = signs.split(' ').any(|sign| {
        let compares = matches!(sign, "==" | "!=" | "<=" | ">=" | "===" | "!==");
        sign.contains(',')
            || sign.contains(';')
            || sign.contains('=') && !compares
            || sign == ":"
            || sign == "=>"
            || sign == "<-"
    });
    if is_assigned || has_words_side_by_side(part, tokens) {
        return false;
    }

    // The line above says whether this one goes on with something.
    let above = text.get(..starts_at).unwrap_or_default().trim_end();
    match above.chars().next_back() {
        None => true,
        Some(':') => language == "Python" || above.ends_with("default:") || is_a_label(above),
        Some(letter) => !matches!(
            letter,
            ',' | '('
                | '['
                | '='
                | '+'
                | '-'
                | '*'
                | '/'
                | '%'
                | '&'
                | '|'
                | '<'
                | '>'
                | '?'
                | '.'
                | '\\'
                | '!'
        ),
    }
}

fn is_a_label(above: &str) -> bool {
    let line = above.rsplit('\n').next().unwrap_or(above).trim_start();
    line.starts_with("case ")
}

/// `int count` is a declaration, and `a and b` an expression.
fn has_words_side_by_side(part: &str, tokens: &[(Token, Range<usize>)]) -> bool {
    const JOIN: &[&str] = &[
        "and",
        "or",
        "not",
        "in",
        "is",
        "instanceof",
        "as",
        "await",
        "new",
    ];
    let joins = |range: &Range<usize>| {
        part.get(range.clone())
            .is_some_and(|word| JOIN.contains(&word))
    };
    let mut before: Option<&Range<usize>> = None;
    let mut has_a_gap = false;
    for (token, range) in tokens {
        match token {
            Token::Word => {
                if has_a_gap && before.is_some_and(|before| !joins(before)) && !joins(range) {
                    return true;
                }
                before = Some(range);
                has_a_gap = false;
            }
            Token::Space | Token::Break => has_a_gap = true,
            _ => {
                before = None;
                has_a_gap = false;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text after a template is chosen, for a text that ends with a dot and its word.
    fn made(language: &str, text: &str) -> Option<String> {
        let (before, word) = text.rsplit_once('.').expect("a dot");
        let found = Expression::before(before, language)?;
        let template = templates_of(language)
            .iter()
            .find(|(listed, ..)| *listed == word)?;
        let made = Made::by(template, before, &found, language, "\t")?;
        Some(format!("{}{}", &before[..made.starts_at], made.snippet))
    }

    #[test]
    fn a_word_behind_a_dot_goes_around_the_expression() {
        for (language, text, after) in [
            ("Go", "\terr.if", Some("\tif err != nil {\n\treturn $0\n}")),
            (
                "Go",
                "\tis.readErr.if",
                Some("\tif is.readErr != nil {\n\treturn $0\n}"),
            ),
            ("Go", "\ta > b.if", Some("\tif a > b {\n\t$0\n}")),
            (
                "Go",
                "\tsave(ctx, \"a.b)\").err",
                Some("\tif err := save(ctx, \"a.b)\"); err != nil {\n\treturn ${1:err}\n}$0"),
            ),
            (
                "Go",
                "\tshop.Items().for",
                Some("\tfor ${1:_}, ${2:value} := range shop.Items() {\n\t$0\n}"),
            ),
            (
                "Go",
                "\ttotal := items[0].len",
                Some("\ttotal := len(items[0])$0"),
            ),
            (
                "Go",
                "\tfoo(a, b.names.len",
                Some("\tfoo(a, len(b.names)$0"),
            ),
            ("Go", "\tfoo(a, err.if", None),
            ("Go", "\tx := 1.len", None),
            (
                "Go",
                "\ta || b.nil",
                Some("\tif (a || b) == nil {\n\t$0\n}"),
            ),
            ("Go", "\ta + b.append", None),
            ("Go", "import names.len", None),
            (
                "Python",
                "    a or b.ifn",
                Some("    if (a or b) is None:\n\t$0"),
            ),
            (
                "Python",
                "    x = await load().len",
                Some("    x = len(await load())$0"),
            ),
            ("Python", "from a.b.len", None),
            (
                "Java",
                "        f(new Foo().opt",
                Some("        f(Optional.ofNullable(new Foo())$0"),
            ),
            (
                "Rust",
                "    let x = make::<Vec<u8>>().some",
                Some("    let x = Some(make::<Vec<u8>>())$0"),
            ),
            ("Rust", "    pair.0.len", None),
            ("Go", "\tif ok && done.not", Some("\tif ok && !done$0")),
            ("Go", "\ttotal := items.if", None),
            ("Go", "\treturn err.if", None),
            ("Go", "\tfoo(\n\t\ta,\n\t\terr.if", None),
            (
                "Go",
                "\tcase 1:\n\t\terr.nn",
                Some("\tcase 1:\n\t\tif err != nil {\n\t$0\n}"),
            ),
            (
                "Python",
                "    items.for",
                Some("    for ${1:item} in items:\n\t$0"),
            ),
            ("Python", "    not done.if", Some("    if not done:\n\t$0")),
            (
                "Python",
                "    match.group(1).ifn",
                Some("    if match.group(1) is None:\n\t$0"),
            ),
            (
                "Python",
                "def f():\n    x.return",
                Some("def f():\n    return x$0"),
            ),
            (
                "Python",
                "    names = sorted(items).len",
                Some("    names = len(sorted(items))$0"),
            ),
            ("Python", "    x: int.if", None),
            (
                "Python",
                "    f\"{a}\".print",
                Some("    print(f\"{a\\}\")$0"),
            ),
            (
                "Python",
                "    row[\"it's\"].print",
                Some("    print(row[\"it's\"])$0"),
            ),
            (
                "Python",
                "    query(\n        a,\n    ).for",
                Some("    for ${1:item} in query(\n    a,\n):\n\t$0"),
            ),
            (
                "Rust",
                "    shelf\n        .books()\n        .iter().for",
                Some("    for ${1:item} in shelf\n    .books()\n    .iter() {\n\t$0\n}"),
            ),
            (
                "Rust",
                "    self.open.let",
                Some("    let ${1:name} = self.open;$0"),
            ),
            (
                "Rust",
                "    vec![1, 2].iter().ok",
                Some("    Ok(vec![1, 2].iter())$0"),
            ),
            (
                "Rust",
                "    f::<'a, u8>(x).ref",
                Some("    &f::<'a, u8>(x)$0"),
            ),
            ("Rust", "    f(x)?.ref", None),
            (
                "Rust",
                "    x == 'a'.if",
                Some("    if x == 'a' {\n\t$0\n}"),
            ),
            (
                "Java",
                "        list.get(0).nn",
                Some("        if (list.get(0) != null) {\n\t$0\n}"),
            ),
            (
                "Java",
                "        new Till().var",
                Some("        var ${1:name} = new Till();$0"),
            ),
            ("Java", "        String name.if", None),
            (
                "TypeScript",
                "  await load().const",
                Some("  const ${1:name} = await load();$0"),
            ),
            (
                "TypeScript",
                "  `${a}`.log",
                Some("  console.log(`\\${a\\}`);$0"),
            ),
            (
                "TypeScript",
                "  const x = a?.b.not",
                Some("  const x = !a?.b$0"),
            ),
            (
                "C++",
                "  this->items_.for",
                Some("  for (auto& ${1:item} : this->items_) {\n\t$0\n}"),
            ),
            ("C", "  // node.if", None),
        ] {
            assert_eq!(made(language, text).as_deref(), after, "{language}: {text}");
        }
    }

    #[test]
    fn a_template_is_shown_without_its_places() {
        for (snippet, shown) in [
            ("for ${1:item} in x:\n\t$0", "for item in x:\n\t"),
            ("switch x {\ncase $1:\n\t$0\n}", "switch x {\ncase :\n\t\n}"),
            ("a $b", "a $b"),
        ] {
            assert_eq!(without_places(snippet), shown);
        }
    }
}
