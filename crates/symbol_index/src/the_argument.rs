use std::ops::Range;

/// The argument of a call that the cursor is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Argument {
    /// How many stand in front of it.
    index: usize,
    /// What it is given to by name, as `at` in `put(book, at=1)`.
    name: Option<String>,
    /// Whether nothing of it is written, a name least of all.
    is_blank: bool,
    /// Whether the call is made on an instance, which the declaration may count as its first
    /// parameter.
    is_on_an_instance: bool,
}

impl Argument {
    /// `before` is the text in front of the name that is called, and `written` what stands
    /// between that and the cursor, the bracket among it.
    pub(crate) fn at_the_end_of(before: &str, written: &str, language: &str) -> Option<Self> {
        let given = written.split_once('(')?.1;
        let arguments = parts_of(given, language);
        let last = arguments.last().and_then(|range| given.get(range.clone()));
        Some(Self {
            index: arguments.len().saturating_sub(1),
            name: last.and_then(name_given_in),
            is_blank: last.is_none_or(|last| last.trim().is_empty()),
            is_on_an_instance: before.ends_with('.') || before.ends_with("->"),
        })
    }

    /// Which of the parameters of a declaration it is for. For none of them, one behind the
    /// last.
    pub(crate) fn among(&self, label: &str, parameters: &Parameters) -> usize {
        let by_name_from = parameters.by_name_from;
        let parameters = &parameters.ranges;
        let text_of = |range: &Range<usize>| label.get(range.clone()).unwrap_or_default();
        if let Some(name) = &self.name {
            let is_called_so = |range: &Range<usize>| {
                let declared = text_of(range).split([':', '=']).next();
                declared.is_some_and(|declared| declared.trim_matches(['*', ' ']) == name)
            };
            let takes_any_name = |range: &Range<usize>| text_of(range).starts_with("**");
            let at = parameters.iter().position(is_called_so);
            if let Some(at) = at.or_else(|| parameters.iter().position(takes_any_name)) {
                return at;
            }
        }
        let is_the_instance = |text: &str| {
            let name = text.split([':', '=']).next().unwrap_or(text).trim();
            matches!(
                name.trim_start_matches('&').rsplit(' ').next(),
                Some("self" | "cls")
            )
        };
        let skipped = self.is_on_an_instance
            && parameters
                .first()
                .is_some_and(|first| is_the_instance(text_of(first)));
        let at = self.index + usize::from(skipped);
        let takes_any_number = |range: &Range<usize>| {
            let text = text_of(range);
            text.contains("...") || text.starts_with('*') && !text.starts_with("**")
        };
        let any_number = parameters.iter().position(takes_any_number);
        match (any_number, by_name_from) {
            (Some(any_number), _) if at >= any_number => any_number,
            (_, Some(from)) if at >= from && self.is_blank => from,
            (_, Some(from)) if at >= from => parameters.len(),
            _ => at.min(parameters.len()),
        }
    }
}

/// The parameters of a signature.
#[derive(Debug, Default)]
pub(crate) struct Parameters {
    /// Where each is written, without the blanks around it.
    pub(crate) ranges: Vec<Range<usize>>,
    /// How many of them can be given by their place, where not all can.
    by_name_from: Option<usize>,
}

/// `at` of `at=1`, which is no comparison.
fn name_given_in(argument: &str) -> Option<String> {
    let (name, value) = argument.split_once('=')?;
    let name = name.trim();
    let is_a_name = !name.is_empty()
        && name
            .chars()
            .all(|letter| letter.is_alphanumeric() || letter == '_');
    (is_a_name && !value.starts_with(['=', '>'])).then(|| name.to_string())
}

/// The parameters that the signature of `name` lists.
pub(crate) fn parameters_in(label: &str, name: &str, language: &str) -> Parameters {
    let is_of_a_word = |letter: Option<char>| {
        letter.is_some_and(|letter| letter.is_alphanumeric() || letter == '_')
    };
    let named = label.match_indices(name).find(|(at, _)| {
        let before = label.get(..*at).unwrap_or_default();
        let behind = label.get(at + name.len()..).unwrap_or_default();
        !is_of_a_word(before.chars().next_back()) && !is_of_a_word(behind.chars().next())
    });
    let Some((at, _)) = named else {
        return Parameters::default();
    };
    // `class Till(Base)` lists what it is built on.
    let is_a_type = label
        .get(..at)
        .unwrap_or_default()
        .split_whitespace()
        .next_back()
        .is_some_and(|word| {
            matches!(
                word,
                "class" | "enum" | "interface" | "struct" | "trait" | "type"
            )
        });
    if is_a_type {
        return Parameters::default();
    }

    let behind = at + name.len();
    let mut depth = 0usize;
    let mut opens_at = None;
    for (offset, letter) in label.get(behind..).unwrap_or_default().char_indices() {
        match letter {
            '<' | '[' => depth += 1,
            '>' | ']' => depth = depth.saturating_sub(1),
            '(' if depth == 0 => {
                opens_at = Some(behind + offset + 1);
                break;
            }
            _ if depth > 0 || letter.is_whitespace() => {}
            _ => break,
        }
    }
    let Some(opens_at) = opens_at else {
        return Parameters::default();
    };
    let listed = label.get(opens_at..).unwrap_or_default();
    let mut parameters = Parameters::default();
    for range in parts_of(listed, language) {
        let text = listed.get(range.clone()).unwrap_or_default();
        let trimmed = text.trim();
        let blank = text.len() - text.trim_start().len();
        let start = opens_at + range.start + blank;
        match trimmed {
            // Python writes these between its parameters.
            "*" => parameters.by_name_from = Some(parameters.ranges.len()),
            "" | "/" => {}
            _ => parameters.ranges.push(start..start + trimmed.len()),
        }
    }
    parameters
}

/// What stands between the commas of a text, up to the bracket that ends it or to its end.
fn parts_of(text: &str, language: &str) -> Vec<Range<usize>> {
    let mut parts = Vec::new();
    let mut starts_at = 0;
    let mut depth = 0usize;
    let mut at = 0;
    while let Some(letter) = text.get(at..).and_then(|rest| rest.chars().next()) {
        let next = at + letter.len_utf8();
        match letter {
            '"' | '\'' | '`' => {
                let rest = text.get(next..).unwrap_or_default();
                if letter == '\'' && language == "rust" && !is_a_letter_in_quotes(rest) {
                    // A lifetime.
                    at = next;
                    continue;
                }
                match end_of_a_string(rest, letter) {
                    Some(length) => {
                        at = next + length;
                        continue;
                    }
                    // It is being written.
                    None => {
                        at = text.len();
                        break;
                    }
                }
            }
            '<' => {
                let stands_behind_a_name = text
                    .get(..at)
                    .and_then(|before| before.chars().next_back())
                    .is_some_and(|before| before.is_alphanumeric() || matches!(before, '_' | ':'));
                let types = text.get(at..).and_then(length_of_types);
                if let Some(length) = types.filter(|_| stands_behind_a_name) {
                    at += length;
                    continue;
                }
            }
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' if depth == 0 => break,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(starts_at..at);
                starts_at = next;
            }
            _ => {}
        }
        at = next;
    }
    parts.push(starts_at..at);
    parts
}

fn is_a_letter_in_quotes(rest: &str) -> bool {
    let mut letters = rest.chars();
    letters
        .next()
        .is_some_and(|first| first == '\\' || letters.next() == Some('\''))
}

/// The length of `<K, List<V>>`, or nothing where a `<` compares.
fn length_of_types(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut before = ' ';
    for (at, letter) in text.char_indices() {
        match letter {
            '<' => depth += 1,
            '>' if matches!(before, '-' | '=') => {}
            '>' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            '"' | ';' | '{' | '}' | '|' | '+' => return None,
            _ => {}
        }
        before = letter;
    }
    None
}

/// The brackets that a line opens and does not close, less those it only closes, and the
/// line without a comment behind it.
pub(crate) fn left_open_by<'a>(line: &'a str, language: &str) -> (isize, &'a str) {
    let comment = match language {
        "python" | "bash" | "ruby" => "#",
        _ => "//",
    };
    let mut open = 0;
    let mut at = 0;
    while let Some(rest) = line.get(at..).filter(|rest| !rest.is_empty()) {
        if rest.starts_with(comment) {
            return (open, line.get(..at).unwrap_or_default().trim_end());
        }
        let letter = rest.chars().next().unwrap_or(' ');
        at += letter.len_utf8();
        match letter {
            '(' => open += 1,
            ')' => open -= 1,
            '\'' if language == "rust"
                && !is_a_letter_in_quotes(line.get(at..).unwrap_or_default()) => {}
            '"' | '\'' | '`' => {
                let rest = line.get(at..).unwrap_or_default();
                at += end_of_a_string(rest, letter).unwrap_or(rest.len());
            }
            _ => {}
        }
    }
    (open, line)
}

fn end_of_a_string(rest: &str, quote: char) -> Option<usize> {
    let mut is_escaped = false;
    for (at, letter) in rest.char_indices() {
        match letter {
            _ if is_escaped => is_escaped = false,
            '\\' => is_escaped = true,
            '\n' if quote != '`' => return None,
            _ if letter == quote => return Some(at + letter.len_utf8()),
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_parameter_of_the_argument_is_found() {
        for (label, name, before, written, parameter) in [
            (
                "func (t *Till) Put(one Shelf, at int) error",
                "Put",
                "till.",
                "(",
                "one Shelf",
            ),
            (
                "func (t *Till) Put(one Shelf, at int) error",
                "Put",
                "till.",
                "(make(1, 2), ",
                "at int",
            ),
            (
                "func Sum(first int, rest ...int) int",
                "Sum",
                "",
                "(1, 2, 3, ",
                "rest ...int",
            ),
            (
                "func Map[K comparable, V any](from map[K]V, by func(K, V) V)",
                "Map",
                "",
                "(a, ",
                "by func(K, V) V",
            ),
            (
                "def put(self, one, *, at=0):",
                "put",
                "till.",
                "(book, ",
                "at=0",
            ),
            ("def put(self, one, at=0):", "put", "till.", "(at=1", "at=0"),
            ("def put(self, one, at=0):", "put", "Till.", "(", "one"),
            ("def put(self, one, at=0):", "put", "", "(till, ", "one"),
            (
                "def put(one: dict[str, int], at=0)",
                "put",
                "",
                "(a == b, ",
                "at=0",
            ),
            (
                "fn put<'a>(&'a mut self, one: &'a Shelf)",
                "put",
                "till.",
                "(",
                "one: &'a Shelf",
            ),
            (
                "fn put<'a>(&'a mut self, one: &'a Shelf)",
                "put",
                "Till::",
                "(",
                "&'a mut self",
            ),
            (
                "fn put(mut self, name: char, at: u8)",
                "put",
                "till.",
                "(',', ",
                "at: u8",
            ),
            (
                "T put(T one, List<Book> more)",
                "put",
                "till.",
                "(\"a, b\", ",
                "List<Book> more",
            ),
            (
                "function put(one, \u{0438}\u{043c}\u{044f})",
                "put",
                "",
                "(`a, ${b}`, ",
                "\u{0438}\u{043c}\u{044f}",
            ),
            ("def put(one):", "put", "", "(1, 2, ", ""),
            (
                "void f(std::pair<int, int> p, int n)",
                "f",
                "",
                "(p, ",
                "int n",
            ),
            (
                "void f(Map<K, List<V>> m, int n)",
                "f",
                "",
                "(new HashMap<K, V>(), ",
                "int n",
            ),
            ("void f(int one, int n)", "f", "", "(a < b, ", "int n"),
            (
                "fn f(a: &'a str, b: &'a str)",
                "f",
                "",
                "(\"a\", ",
                "b: &'a str",
            ),
            ("def f(a: int, int=0)", "f", "", "(int=1", "int=0"),
            ("def f(*args, flag=False)", "f", "", "(1, 2", "*args"),
            ("def f(one, *, flag=False)", "f", "", "(1, 2", ""),
            ("def f(one, **rest)", "f", "", "(1, other=2", "**rest"),
            ("class Till(Base):", "Till", "", "(", ""),
            ("def put():", "put", "", "(", ""),
        ] {
            let language = match label.split(' ').next() {
                Some("fn") => "rust",
                Some("def") => "python",
                _ => "java",
            };
            let argument = Argument::at_the_end_of(before, written, language).expect("a call");
            let parameters = parameters_in(label, name, language);
            let at = argument.among(label, &parameters);
            let found = parameters
                .ranges
                .get(at)
                .and_then(|range| label.get(range.clone()))
                .unwrap_or_default();
            assert_eq!(found, parameter, "{label} with {before}{name}{written}");
        }
    }
}
