use std::ops::Range;

/// The databases whose scripts hold blocks of a procedural language, where a `;`
/// ends a line of the block and not the statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptDialect {
    /// SQL and PL/SQL of Oracle, with a `/` on a line of its own after a block.
    Oracle,
    /// SQL and SQLScript of SAP HANA.
    SapHana,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeKind {
    /// A keyword or a name without quotes.
    Word,
    /// A name in double quotes.
    QuotedName,
    /// A string, `q'[...]'` of Oracle included.
    Text,
    Symbol(char),
}

/// A piece of a script that is neither blank nor a comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Code<'a> {
    pub kind: CodeKind,
    pub text: &'a str,
    pub start: usize,
}

impl Code<'_> {
    pub fn is(&self, word: &str) -> bool {
        self.kind == CodeKind::Word && self.text.eq_ignore_ascii_case(word)
    }

    pub fn is_any(&self, words: &[&str]) -> bool {
        words.iter().any(|word| self.is(word))
    }

    pub fn is_symbol(&self, symbol: char) -> bool {
        self.kind == CodeKind::Symbol(symbol)
    }

    pub fn end(&self) -> usize {
        self.start + self.text.len()
    }
}

/// The code of a script and whether it ends inside a quote that never closed.
#[derive(Debug, Clone, Default)]
pub struct Reading<'a> {
    pub code: Vec<Code<'a>>,
    pub ends_inside_a_quote: bool,
}

fn is_in_a_word(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '_' | '$' | '#')
}

pub fn read(text: &str, dialect: ScriptDialect) -> Reading<'_> {
    let mut reading = Reading::default();
    let mut rest = text;
    while let Some(character) = rest.chars().next() {
        let start = text.len() - rest.len();
        if character.is_whitespace() {
            rest = &rest[character.len_utf8()..];
            continue;
        }
        if rest.starts_with("--") {
            rest = rest.find('\n').map_or("", |end| &rest[end..]);
            continue;
        }
        if let Some(comment) = rest.strip_prefix("/*") {
            rest = comment.find("*/").map_or("", |end| &comment[end + 2..]);
            continue;
        }
        let (kind, length) = if let Some((length, is_closed)) = string_length(rest, dialect) {
            reading.ends_inside_a_quote |= !is_closed;
            (CodeKind::Text, length)
        } else if character == '"' {
            let (length, is_closed) = quoted_length(rest, '"');
            reading.ends_inside_a_quote |= !is_closed;
            (CodeKind::QuotedName, length)
        } else if is_in_a_word(character) {
            let length = rest
                .find(|character: char| !is_in_a_word(character))
                .unwrap_or(rest.len());
            (CodeKind::Word, length)
        } else {
            (CodeKind::Symbol(character), character.len_utf8())
        };
        reading.code.push(Code {
            kind,
            text: &rest[..length],
            start,
        });
        rest = &rest[length..];
    }
    reading
}

/// The length of the string that `text` begins with, and whether it is closed.
fn string_length(text: &str, dialect: ScriptDialect) -> Option<(usize, bool)> {
    if text.starts_with('\'') {
        return Some(quoted_length(text, '\''));
    }
    let bytes = text.as_bytes();
    let is_at = |index: usize, letter: u8| {
        bytes
            .get(index)
            .is_some_and(|byte| byte.eq_ignore_ascii_case(&letter))
    };
    match dialect {
        ScriptDialect::Oracle => {
            let prefix = usize::from(is_at(0, b'n'));
            if is_at(prefix, b'q') && is_at(prefix + 1, b'\'') {
                return Some(alternative_quoted_length(text, prefix + 2));
            }
            (prefix == 1 && is_at(1, b'\'')).then(|| after_a_prefix(text))
        }
        ScriptDialect::SapHana => {
            ((is_at(0, b'n') || is_at(0, b'x')) && is_at(1, b'\'')).then(|| after_a_prefix(text))
        }
    }
}

fn after_a_prefix(text: &str) -> (usize, bool) {
    let (length, is_closed) = quoted_length(&text[1..], '\'');
    (length + 1, is_closed)
}

fn quoted_length(text: &str, quote: char) -> (usize, bool) {
    let mut characters = text.char_indices().skip(1).peekable();
    while let Some((index, character)) = characters.next() {
        if character == quote && characters.next_if(|(_, next)| *next == quote).is_none() {
            return (index + quote.len_utf8(), true);
        }
    }
    (text.len(), false)
}

/// `q'[it's]'`: whatever stands between the delimiters is taken as it is.
fn alternative_quoted_length(text: &str, after_the_quote: usize) -> (usize, bool) {
    let Some(opening) = text[after_the_quote..].chars().next() else {
        return (text.len(), false);
    };
    let closing = match opening {
        '[' => ']',
        '{' => '}',
        '<' => '>',
        '(' => ')',
        other => other,
    };
    let inside = after_the_quote + opening.len_utf8();
    let end = format!("{closing}'");
    match text[inside..].find(&end) {
        Some(found) => (inside + found + end.len(), true),
        None => (text.len(), false),
    }
}

/// One statement of a script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptStatement {
    /// The text to run: with its last `;` where that belongs to the block, and
    /// without it where it only separates.
    pub range: Range<usize>,
    /// The byte between this statement and the next, which belongs to neither.
    pub separator: Option<usize>,
    /// Holds a block of the procedural language, which no grammar of SQL reads.
    pub is_a_block: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Frame {
    /// A routine, a package or an anonymous block before its `BEGIN`.
    Declarations,
    /// After its `BEGIN`.
    Body,
    /// `IF`, `LOOP`, `CASE`: whatever else an `END` closes.
    Other,
}

/// Follows the nesting of the blocks of one statement.
struct Nesting {
    dialect: ScriptDialect,
    /// Counts only where the statement can hold a block at all.
    is_a_block: bool,
    is_a_trigger: bool,
    frames: Vec<Frame>,
    parentheses: usize,
    /// How deep in parentheses a routine was named whose `IS` is still to come.
    routine_named_at: Option<usize>,
    previous: Previous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Previous {
    Nothing,
    Dot,
    End,
    /// The `IS` or `AS` that opened a routine.
    RoutineOpened,
    /// `STATEMENT` or `ROW`, which name a section of a compound trigger.
    TriggerSection,
    Compound,
}

impl Nesting {
    fn of(statement: &[Code<'_>], dialect: ScriptDialect) -> Self {
        let kind = block_kind(statement, dialect);
        Self {
            dialect,
            is_a_block: kind != BlockKind::None,
            is_a_trigger: kind == BlockKind::Trigger,
            frames: Vec::new(),
            parentheses: 0,
            routine_named_at: matches!(kind, BlockKind::Package).then_some(0),
            previous: Previous::Nothing,
        }
    }

    /// Whether a `;` met now ends the statement.
    fn is_outside(&self) -> bool {
        self.frames.is_empty()
    }

    fn take(&mut self, code: &Code<'_>) {
        if !self.is_a_block {
            return;
        }
        let previous = std::mem::replace(&mut self.previous, Previous::Nothing);
        match code.kind {
            CodeKind::Symbol('(') => self.parentheses += 1,
            CodeKind::Symbol(')') => self.parentheses = self.parentheses.saturating_sub(1),
            CodeKind::Symbol('.') => self.previous = Previous::Dot,
            CodeKind::Symbol(';') => self.routine_named_at = None,
            CodeKind::Word if previous != Previous::Dot => self.take_word(code, previous),
            _ => {}
        }
    }

    fn take_word(&mut self, word: &Code<'_>, previous: Previous) {
        if previous == Previous::End && word.is_any(&["IF", "LOOP", "CASE", "WHILE", "FOR"]) {
            return;
        }
        if word.is("END") {
            self.frames.pop();
            self.previous = Previous::End;
        } else if word.is("BEGIN") {
            match self.frames.last_mut() {
                Some(frame @ Frame::Declarations) => *frame = Frame::Body,
                Some(_) | None => self.frames.push(Frame::Body),
            }
        } else if word.is("CASE") && !self.frames.is_empty() {
            self.frames.push(Frame::Other);
        } else if word.is_any(&["IF", "LOOP"]) && !self.frames.is_empty() {
            self.frames.push(Frame::Other);
        } else {
            match self.dialect {
                ScriptDialect::Oracle => self.take_word_of_oracle(word, previous),
                ScriptDialect::SapHana => {
                    if word.is("DO") && !self.frames.is_empty() {
                        self.frames.push(Frame::Other);
                    }
                }
            }
        }
    }

    fn take_word_of_oracle(&mut self, word: &Code<'_>, previous: Previous) {
        let is_among_declarations = !matches!(self.frames.last(), Some(Frame::Body | Frame::Other));
        if word.is("DECLARE") {
            self.frames.push(Frame::Declarations);
        } else if word.is_any(&["PROCEDURE", "FUNCTION"]) && is_among_declarations {
            self.routine_named_at = Some(self.parentheses);
        } else if word.is_any(&["IS", "AS"]) {
            let opens_a_routine = self.routine_named_at == Some(self.parentheses);
            let opens_a_section = self.is_a_trigger && previous == Previous::TriggerSection;
            if opens_a_routine || opens_a_section {
                self.routine_named_at = None;
                self.frames.push(Frame::Declarations);
                self.previous = Previous::RoutineOpened;
            }
        } else if word.is_any(&["LANGUAGE", "EXTERNAL"]) && previous == Previous::RoutineOpened {
            // The body is in another language, and there is no `END` to wait for.
            self.frames.pop();
        } else if self.is_a_trigger && word.is_any(&["STATEMENT", "ROW"]) {
            self.previous = Previous::TriggerSection;
        } else if self.is_a_trigger && word.is("COMPOUND") {
            self.previous = Previous::Compound;
        } else if word.is("TRIGGER") && previous == Previous::Compound {
            self.frames.push(Frame::Declarations);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    None,
    /// An anonymous block or a stored routine.
    Routine,
    /// A package, or the body of a type: declarations up to an `END`.
    Package,
    Trigger,
    /// `WITH FUNCTION ...`, whose end only a `/` tells.
    InlineRoutine,
}

fn block_kind(statement: &[Code<'_>], dialect: ScriptDialect) -> BlockKind {
    let mut words = statement
        .iter()
        .skip_while(|code| is_part_of_a_label(code, statement));
    let Some(first) = words.next() else {
        return BlockKind::None;
    };
    match dialect {
        ScriptDialect::Oracle if first.is_any(&["BEGIN", "DECLARE"]) => return BlockKind::Routine,
        ScriptDialect::Oracle if first.is("WITH") => {
            return match words.next() {
                Some(second) if second.is_any(&["FUNCTION", "PROCEDURE"]) => {
                    BlockKind::InlineRoutine
                }
                _ => BlockKind::None,
            };
        }
        ScriptDialect::SapHana if first.is_any(&["DO", "BEGIN"]) => return BlockKind::Routine,
        _ => {}
    }
    // Oracle recompiles with `ALTER`, and only HANA gives a routine a new body so.
    if !(first.is("CREATE") || (dialect == ScriptDialect::SapHana && first.is("ALTER"))) {
        return BlockKind::None;
    }
    let Some(object) = words.find(|code| {
        !code.is_any(&[
            "OR",
            "REPLACE",
            "EDITIONABLE",
            "NONEDITIONABLE",
            "VIRTUAL",
            "ENCRYPTED",
        ])
    }) else {
        return BlockKind::None;
    };
    if object.is_any(&["PROCEDURE", "FUNCTION"]) {
        BlockKind::Routine
    } else if object.is("TRIGGER") {
        BlockKind::Trigger
    } else if first.is("CREATE")
        && (object.is("PACKAGE")
            || (object.is("TYPE") && words.next().is_some_and(|next| next.is("BODY"))))
    {
        BlockKind::Package
    } else {
        BlockKind::None
    }
}

/// `<<name>>` in front of an anonymous block.
fn is_part_of_a_label(code: &Code<'_>, statement: &[Code<'_>]) -> bool {
    let Some([first, second, _, third, fourth]) = statement.first_chunk::<5>() else {
        return false;
    };
    first.is_symbol('<')
        && second.is_symbol('<')
        && third.is_symbol('>')
        && fourth.is_symbol('>')
        && code.start <= fourth.start
}

/// A `/` with nothing else on its line, which is where a client of Oracle sends
/// what stands above it.
fn is_a_slash_line(text: &str, code: &Code<'_>) -> bool {
    if !code.is_symbol('/') {
        return false;
    }
    let before = text[..code.start].rsplit('\n').next().unwrap_or_default();
    let after = text[code.end()..].split('\n').next().unwrap_or_default();
    before.trim().is_empty() && after.trim().is_empty()
}

/// Cuts a script into its statements. A block keeps its last `;`, which the
/// server demands, and other statements lose theirs, which it refuses.
pub fn statements(text: &str, dialect: ScriptDialect) -> Vec<ScriptStatement> {
    let reading = read(text, dialect);
    statements_of(text, &reading.code, dialect)
}

pub fn statements_of(
    text: &str,
    code: &[Code<'_>],
    dialect: ScriptDialect,
) -> Vec<ScriptStatement> {
    let mut found = Vec::new();
    let mut begin = 0;
    let mut first = 0;
    let mut nesting: Option<Nesting> = None;
    let mut runs_to_a_slash = false;
    let mut index = 0;
    while let Some(piece) = code.get(index) {
        let end = if dialect == ScriptDialect::Oracle && is_a_slash_line(text, piece) {
            Some((piece.start, Some(piece.start), piece.end()))
        } else {
            let rest = code.get(first..).unwrap_or_default();
            let nesting = nesting.get_or_insert_with(|| {
                runs_to_a_slash = dialect == ScriptDialect::Oracle
                    && block_kind(rest, dialect) == BlockKind::InlineRoutine;
                Nesting::of(rest, dialect)
            });
            nesting.take(piece);
            (piece.is_symbol(';') && nesting.is_outside() && !runs_to_a_slash).then(|| {
                if nesting.is_a_block {
                    end_of_a_block(text, piece, code.get(index + 1), dialect)
                } else {
                    (piece.start, Some(piece.start), piece.end())
                }
            })
        };
        index += 1;
        let Some((end, separator, next)) = end else {
            continue;
        };
        let is_a_block = nesting.take().is_some_and(|nesting| nesting.is_a_block);
        found.push(ScriptStatement {
            range: begin..end,
            separator,
            is_a_block,
        });
        begin = next;
        while code.get(index).is_some_and(|piece| piece.start < next) {
            index += 1;
        }
        first = index;
        runs_to_a_slash = false;
    }
    if begin < text.len() {
        found.push(ScriptStatement {
            range: begin..text.len(),
            separator: None,
            is_a_block: nesting.is_some_and(|nesting| nesting.is_a_block),
        });
    }
    found
}

/// Where a block ends whose last `;` is `semicolon`: at the `/` under it, or right
/// behind it. Something has to stand between two statements, so with no blank
/// there the `;` itself is given up, and the provider puts it back.
fn end_of_a_block(
    text: &str,
    semicolon: &Code<'_>,
    next: Option<&Code<'_>>,
    dialect: ScriptDialect,
) -> (usize, Option<usize>, usize) {
    if dialect == ScriptDialect::Oracle
        && let Some(slash) = next.filter(|next| is_a_slash_line(text, next))
    {
        return (slash.start, Some(slash.start), slash.end());
    }
    let after = semicolon.end();
    match text.as_bytes().get(after) {
        None => (after, None, after),
        Some(byte) if byte.is_ascii_whitespace() => (after, Some(after), after + 1),
        Some(_) => (semicolon.start, Some(semicolon.start), after),
    }
}

/// `sql` as the server takes it: one statement, without the `;` or the `/` that
/// only end it for a client, and with the `;` that ends a block.
pub fn as_the_server_takes_it(sql: &str, dialect: ScriptDialect) -> String {
    let reading = read(sql, dialect);
    let mut code = reading.code.as_slice();
    while let Some((last, before)) = code.split_last()
        && dialect == ScriptDialect::Oracle
        && is_a_slash_line(sql, last)
    {
        code = before;
    }
    let kind = block_kind(code, dialect);
    if !matches!(kind, BlockKind::None | BlockKind::InlineRoutine) {
        let end = code.last().map_or(0, Code::end);
        // `END` or `END name`. A trigger that only calls a routine has neither, and
        // its server takes no `;` after the call.
        let ends_a_body = code.iter().rev().take(2).any(|code| code.is("END"));
        let missing = if ends_a_body && !code.last().is_some_and(|last| last.is_symbol(';')) {
            ";"
        } else {
            ""
        };
        return format!("{}{missing}", &sql[..end]);
    }
    while let Some((last, before)) = code.split_last()
        && last.is_symbol(';')
    {
        code = before;
    }
    sql[..code.last().map_or(0, Code::end)].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(text: &str, dialect: ScriptDialect) -> Vec<&str> {
        statements(text, dialect)
            .into_iter()
            .map(|statement| text[statement.range].trim())
            .filter(|statement| !statement.is_empty())
            .collect()
    }

    fn oracle(text: &str) -> Vec<&str> {
        cut(text, ScriptDialect::Oracle)
    }

    fn hana(text: &str) -> Vec<&str> {
        cut(text, ScriptDialect::SapHana)
    }

    #[test]
    fn plain_statements_end_at_a_semicolon_and_lose_it() {
        assert_eq!(
            oracle("SELECT 1 FROM dual;\nSELECT ';' FROM dual; -- a; b\nSELECT 2 FROM dual"),
            [
                "SELECT 1 FROM dual",
                "SELECT ';' FROM dual",
                "-- a; b\nSELECT 2 FROM dual"
            ]
        );
        assert_eq!(
            hana("SELECT 1 FROM DUMMY; SELECT N'a;b' FROM DUMMY;"),
            ["SELECT 1 FROM DUMMY", "SELECT N'a;b' FROM DUMMY"]
        );
    }

    #[test]
    fn oracles_other_quotes_hide_quotes_and_semicolons() {
        let statement = "SELECT q'[it's; here]', nq'{a}'';}', q'!x;'y!' FROM dual";
        assert_eq!(
            oracle(&format!("{statement}; SELECT 2 FROM dual")),
            [statement, "SELECT 2 FROM dual"]
        );
        assert!(read("SELECT q'[open", ScriptDialect::Oracle).ends_inside_a_quote);
        assert!(!read("SELECT 'c:\\'", ScriptDialect::Oracle).ends_inside_a_quote);
    }

    #[test]
    fn an_anonymous_block_is_one_statement_and_keeps_its_semicolon() {
        let block = "DECLARE\n  n NUMBER := 1;\n  PROCEDURE p IS BEGIN NULL; END;\nBEGIN\n  \
                     IF n = 1 THEN p; ELSIF n = 2 THEN NULL; END IF;\n  \
                     FOR i IN 1..3 LOOP n := CASE WHEN i = 1 THEN 2 ELSE 3 END; END LOOP;\n  \
                     BEGIN NULL; EXCEPTION WHEN OTHERS THEN NULL; END;\nEND;";
        for script in [
            format!("{block}\n/\nSELECT 1 FROM dual;"),
            format!("{block}\nSELECT 1 FROM dual;"),
            format!("{block}\n\n/\n\nSELECT 1 FROM dual\n/\n"),
        ] {
            assert_eq!(oracle(&script), [block, "SELECT 1 FROM dual"], "{script}");
        }
    }

    #[test]
    fn a_forward_declaration_does_not_open_a_routine() {
        let block = "DECLARE\n  PROCEDURE p;\n  CURSOR c IS SELECT 1 FROM dual;\n  \
                     PROCEDURE p IS BEGIN NULL; END p;\nBEGIN p; END;";
        assert_eq!(
            oracle(&format!("{block}\nSELECT 1 FROM dual")),
            [block, "SELECT 1 FROM dual"]
        );
    }

    #[test]
    fn stored_routines_and_packages_are_whole() {
        for block in [
            "CREATE OR REPLACE PROCEDURE p (a IN NUMBER DEFAULT 1) IS\n  b NUMBER;\nBEGIN\n  \
             b := a;\nEND p;",
            "CREATE EDITIONABLE FUNCTION f RETURN NUMBER AS BEGIN RETURN 1; END;",
            "CREATE OR REPLACE PACKAGE k AS\n  FUNCTION f RETURN NUMBER;\n  PROCEDURE p;\nEND k;",
            "CREATE OR REPLACE PACKAGE BODY k IS\n  x NUMBER;\n  FUNCTION f RETURN NUMBER IS \
             BEGIN RETURN 1; END;\n  PROCEDURE p IS BEGIN NULL; END;\nBEGIN\n  x := 1;\nEND k;",
            "CREATE TYPE BODY t AS MEMBER FUNCTION f RETURN NUMBER IS BEGIN RETURN 1; END; END;",
            "CREATE OR REPLACE TRIGGER r BEFORE INSERT ON t REFERENCING NEW AS n FOR EACH ROW\n\
             DECLARE x NUMBER;\nBEGIN\n  :n.id := 1;\nEND;",
            "CREATE TRIGGER r FOR INSERT ON t COMPOUND TRIGGER\n  x NUMBER;\n  \
             BEFORE STATEMENT IS BEGIN x := 1; END BEFORE STATEMENT;\n  \
             AFTER EACH ROW IS BEGIN NULL; END AFTER EACH ROW;\nEND r;",
            "CREATE FUNCTION j RETURN VARCHAR2 IS LANGUAGE JAVA NAME 'A.b() return String';",
        ] {
            assert_eq!(
                oracle(&format!("{block}\n/\nDROP TABLE t;")),
                [block, "DROP TABLE t"]
            );
            assert_eq!(
                oracle(&format!("{block}\nDROP TABLE t;")),
                [block, "DROP TABLE t"]
            );
        }
    }

    #[test]
    fn a_function_inside_a_query_runs_to_the_slash() {
        let query = "WITH FUNCTION f RETURN NUMBER IS BEGIN RETURN 1; END;\nSELECT f FROM dual";
        assert_eq!(
            oracle(&format!("{query}\n/\nSELECT 2 FROM dual")),
            [query, "SELECT 2 FROM dual"]
        );
    }

    #[test]
    fn a_division_is_no_end_of_a_statement() {
        assert_eq!(
            oracle("SELECT 4 / 2 FROM dual; SELECT 1 FROM dual"),
            ["SELECT 4 / 2 FROM dual", "SELECT 1 FROM dual"]
        );
    }

    #[test]
    fn blocks_of_sqlscript_are_whole() {
        for block in [
            "DO BEGIN\n  DECLARE i INT = 0;\n  WHILE i < 3 DO i = i + 1; END WHILE;\n  \
             IF i = 3 THEN SELECT 1 FROM DUMMY; END IF;\nEND;",
            "CREATE OR REPLACE PROCEDURE p (IN a INT, OUT b INT) LANGUAGE SQLSCRIPT AS\nBEGIN\n  \
             DECLARE EXIT HANDLER FOR SQLEXCEPTION BEGIN b = 0; END;\n  \
             FOR i IN 1..3 DO b = :a + CASE WHEN i = 1 THEN 1 ELSE 2 END; END FOR;\nEND;",
            "CREATE TRIGGER r AFTER INSERT ON t REFERENCING NEW ROW n FOR EACH ROW \
             BEGIN INSERT INTO log VALUES (:n.id); END;",
        ] {
            assert_eq!(
                hana(&format!("{block}\nSELECT 1 FROM DUMMY;")),
                [block, "SELECT 1 FROM DUMMY"]
            );
        }
    }

    #[test]
    fn two_blocks_without_a_blank_between_them_are_still_two() {
        assert_eq!(
            oracle("BEGIN NULL; END;SELECT 1 FROM dual"),
            ["BEGIN NULL; END", "SELECT 1 FROM dual"]
        );
    }

    #[test]
    fn a_long_unfinished_block_swallows_only_itself_up_to_the_slash() {
        assert_eq!(
            oracle("BEGIN\n  IF 1 = 1 THEN NULL;\n/\nSELECT 1 FROM dual;"),
            ["BEGIN\n  IF 1 = 1 THEN NULL;", "SELECT 1 FROM dual"]
        );
    }

    #[test]
    fn a_statement_is_sent_the_way_the_server_takes_it() {
        let sent = |sql: &str| as_the_server_takes_it(sql, ScriptDialect::Oracle);
        assert_eq!(sent("SELECT 1 FROM dual; -- done"), "SELECT 1 FROM dual");
        assert_eq!(sent("SELECT 1 FROM dual\n/\n"), "SELECT 1 FROM dual");
        assert_eq!(sent("BEGIN NULL; END"), "BEGIN NULL; END;");
        assert_eq!(sent("BEGIN NULL; END;\n/"), "BEGIN NULL; END;");
        assert_eq!(
            sent("CREATE TRIGGER r AFTER INSERT ON t CALL p\n/"),
            "CREATE TRIGGER r AFTER INSERT ON t CALL p"
        );
        assert_eq!(
            sent("CREATE PROCEDURE p IS BEGIN NULL; END p"),
            "CREATE PROCEDURE p IS BEGIN NULL; END p;"
        );
        assert_eq!(sent("DROP TABLE t;"), "DROP TABLE t");
        assert_eq!(
            sent("ALTER PROCEDURE p COMPILE;"),
            "ALTER PROCEDURE p COMPILE"
        );
        assert_eq!(sent("  ;  "), "");
        assert_eq!(
            as_the_server_takes_it("DO BEGIN END", ScriptDialect::SapHana),
            "DO BEGIN END;"
        );
    }
}
