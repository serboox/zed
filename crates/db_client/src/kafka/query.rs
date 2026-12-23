use std::ops::Range;

use anyhow::Result;

const COLUMN_NAMES: &str = "partition, offset, timestamp, key, value, headers";

/// Where the clock is read from, so that `now()` can be tested.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Now(pub(crate) i64);

impl Now {
    pub(crate) fn from_the_clock() -> Self {
        let since_1970 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Self(i64::try_from(since_1970.as_millis()).unwrap_or(i64::MAX))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Statement {
    Select(Select),
    Explain(Select),
    ShowTopics { with_internal: bool },
    ShowConsumerGroups,
    ShowConsumerGroup(String),
    ShowConfiguration(String),
    Describe(String),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Select {
    pub(crate) columns: Vec<OutputColumn>,
    pub(crate) topic: String,
    pub(crate) conditions: Vec<Condition>,
    pub(crate) order: Order,
    pub(crate) limit: Option<u64>,
    pub(crate) skip: u64,
    pub(crate) scan: ScanBound,
    /// Look for a key only where the default partitioner puts it.
    pub(crate) key_partition_only: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OutputColumn {
    pub(crate) name: String,
    pub(crate) operand: Operand,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanBound {
    Default,
    Messages(u64),
    Everything,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OrderField {
    /// What a query without `ORDER BY` gets, which takes no sorting: each partition
    /// as it was written, and the partitions merged by the times of their messages.
    Arrival,
    Timestamp,
    Offset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Order {
    pub(crate) field: OrderField,
    pub(crate) descending: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NumberField {
    Partition,
    Offset,
    /// Milliseconds since 1970.
    Timestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Key,
    Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TextField {
    Whole(Part),
    /// What is under a path in the JSON of a key or a value.
    Json(Part, Vec<String>),
    /// All headers as one JSON object.
    Headers,
    Header(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Operand {
    Number(NumberField),
    Text(TextField),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Condition {
    Number(NumberField, NumberTest),
    Text(TextField, TextTest),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NumberTest {
    /// Both ends included.
    Between(i64, i64),
    OneOf(Vec<i64>),
    NoneOf(Vec<i64>),
}

impl NumberTest {
    pub(crate) fn accepts(&self, number: i64) -> bool {
        match self {
            NumberTest::Between(low, high) => (*low..=*high).contains(&number),
            NumberTest::OneOf(numbers) => numbers.contains(&number),
            NumberTest::NoneOf(numbers) => !numbers.contains(&number),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TextTest {
    OneOf(Vec<String>),
    NoneOf(Vec<String>),
    Like {
        pattern: String,
        ignores_case: bool,
        negated: bool,
    },
    Compared(Comparison, f64),
    IsNull,
    IsNotNull,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Comparison {
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
}

impl Comparison {
    pub(crate) fn holds(self, left: f64, right: f64) -> bool {
        match self {
            Comparison::Equal => left == right,
            Comparison::NotEqual => left != right,
            Comparison::Less => left < right,
            Comparison::LessOrEqual => left <= right,
            Comparison::Greater => left > right,
            Comparison::GreaterOrEqual => left >= right,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(String),
    QuotedName(String),
    Text(String),
    Number(String),
    Symbol(&'static str),
}

#[derive(Debug, Clone)]
struct Placed {
    token: Token,
    place: Range<usize>,
}

/// Longer ones first, so that `<=` is not read as `<`.
const SYMBOLS: [&str; 16] = [
    "->>", "->", "<=", ">=", "<>", "!=", "<", ">", "=", "(", ")", ",", "*", "+", "-", ";",
];

fn tokens(text: &str) -> Result<Vec<Placed>> {
    let mut tokens = Vec::new();
    let mut position = 0;
    while let Some(rest) = text.get(position..).filter(|rest| !rest.is_empty()) {
        let Some(first) = rest.chars().next() else {
            break;
        };
        if first.is_whitespace() {
            position += first.len_utf8();
            continue;
        }
        if rest.starts_with("--") {
            position += rest.find('\n').unwrap_or(rest.len());
            continue;
        }
        if rest.starts_with("/*") {
            let Some(length) = rest.find("*/") else {
                anyhow::bail!(
                    "The comment that begins at {} has no end",
                    at(text, position)
                );
            };
            position += length + 2;
            continue;
        }
        let (token, length) = match first {
            '\'' => {
                let (content, length) = quoted(text, position, '\'')?;
                (Token::Text(content), length)
            }
            '"' | '`' => {
                let (content, length) = quoted(text, position, first)?;
                (Token::QuotedName(content), length)
            }
            _ if first.is_ascii_digit() => {
                let length = rest
                    .find(|character: char| !(character.is_ascii_digit() || character == '.'))
                    .unwrap_or(rest.len());
                let digits = rest.get(..length).unwrap_or_default();
                (Token::Number(digits.to_string()), length)
            }
            _ if first.is_alphabetic() || first == '_' => {
                // A topic may have dots and dashes in its name, but a dash is a
                // minus as well, so only the dots are read without quotes.
                let length = rest
                    .find(|character: char| {
                        !(character.is_alphanumeric() || matches!(character, '_' | '.'))
                    })
                    .unwrap_or(rest.len());
                let word = rest.get(..length).unwrap_or_default();
                (Token::Word(word.to_string()), length)
            }
            _ => {
                let Some(symbol) = SYMBOLS.into_iter().find(|symbol| rest.starts_with(symbol))
                else {
                    anyhow::bail!("Unexpected `{first}` at {}", at(text, position));
                };
                (Token::Symbol(symbol), symbol.len())
            }
        };
        tokens.push(Placed {
            token,
            place: position..position + length,
        });
        position += length;
    }
    Ok(tokens)
}

/// The content of what is quoted from `start` on, where a doubled quote is one of
/// its own, and how much text it takes.
fn quoted(text: &str, start: usize, quote: char) -> Result<(String, usize)> {
    let mut content = String::new();
    let mut characters = text
        .get(start..)
        .unwrap_or_default()
        .char_indices()
        .skip(1)
        .peekable();
    while let Some((position, character)) = characters.next() {
        if character != quote {
            content.push(character);
            continue;
        }
        if characters.peek().is_some_and(|(_, next)| *next == quote) {
            characters.next();
            content.push(quote);
            continue;
        }
        return Ok((content, position + quote.len_utf8()));
    }
    anyhow::bail!("The {quote} at {} is never closed", at(text, start))
}

fn at(text: &str, position: usize) -> String {
    let before = text.get(..position).unwrap_or(text);
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .unwrap_or_default()
        .chars()
        .count()
        + 1;
    format!("line {line}, column {column}")
}

pub(crate) fn parse(text: &str, now: Now) -> Result<Statement> {
    let mut parser = Parser::new(text, now)?;
    let statement = parser.statement()?;
    parser.skip_symbol(";");
    parser.end()?;
    Ok(statement)
}

/// The words a statement may begin with.
const FIRST_WORDS: [&str; 5] = ["SELECT", "SHOW", "DESCRIBE", "DESC", "EXPLAIN"];

pub(crate) fn check_first_word(text: &str) -> Result<()> {
    let mut rest = text.trim_start();
    loop {
        rest = if rest.starts_with("--") {
            rest.split_once('\n').map_or("", |(_, after)| after)
        } else if rest.starts_with("/*") {
            rest.split_once("*/").map_or("", |(_, after)| after)
        } else {
            break;
        }
        .trim_start();
    }
    let word = rest
        .split(|character: char| !character.is_alphanumeric())
        .next()
        .unwrap_or_default();
    if FIRST_WORDS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(word))
    {
        return Ok(());
    }
    anyhow::bail!(
        "this connection to Apache Kafka only reads, with {}",
        FIRST_WORDS.join(", ")
    )
}

/// The query that [`page`] made `text` from, or `None` where it did not.
pub(crate) fn without_page(text: &str) -> Option<&str> {
    let (query, page) = text.rsplit_once(PAGE_MARK)?;
    let is_a_page = page.split_once(" OFFSET ").is_some_and(|(limit, offset)| {
        [limit, offset]
            .iter()
            .all(|number| number.bytes().all(|byte| byte.is_ascii_digit()))
    });
    is_a_page.then_some(query)
}

const PAGE_MARK: &str = "\nLIMIT ";

/// One page of what `query` returns: the same text with a `LIMIT` and an `OFFSET`
/// of its own at the end. `None` for what is not a `SELECT` that can be read.
pub(crate) fn page(query: &str, limit: usize, offset: usize) -> Option<String> {
    let mut parser = Parser::new(query, Now(0)).ok()?;
    let Statement::Select(select) = parser.statement().ok()? else {
        return None;
    };
    parser.skip_symbol(";");
    parser.end().ok()?;
    let offset = offset as u64;
    let limit = match select.limit {
        Some(asked) => (limit as u64).min(asked.saturating_sub(offset)),
        None => limit as u64,
    };
    let skip = select.skip.saturating_add(offset);
    let mut text = String::new();
    // A comment at the very end would swallow what is added, so the text is cut
    // after the last word that means something.
    let end = parser
        .tokens
        .iter()
        .rev()
        .find(|placed| placed.token != Token::Symbol(";"))?
        .place
        .end;
    let mut position = 0;
    for clause in &parser.page_clauses {
        text.push_str(query.get(position..clause.start)?);
        position = clause.end;
    }
    text.push_str(query.get(position..end.max(position))?);
    let text = text.trim_end();
    Some(format!("{text}{PAGE_MARK}{limit} OFFSET {skip}"))
}

struct Parser<'a> {
    text: &'a str,
    tokens: Vec<Placed>,
    next: usize,
    now: Now,
    /// Where the `LIMIT` and `OFFSET` clauses are, for [`page`].
    page_clauses: Vec<Range<usize>>,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str, now: Now) -> Result<Self> {
        Ok(Self {
            text,
            tokens: tokens(text)?,
            next: 0,
            now,
            page_clauses: Vec::new(),
        })
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.next).map(|placed| &placed.token)
    }

    fn start_of_next(&self) -> usize {
        self.tokens
            .get(self.next)
            .map_or(self.text.len(), |placed| placed.place.start)
    }

    fn end_of_last(&self) -> usize {
        self.next
            .checked_sub(1)
            .and_then(|last| self.tokens.get(last))
            .map_or(0, |placed| placed.place.end)
    }

    fn is_word(&self, word: &str) -> bool {
        self.is_word_at(self.next, word)
    }

    fn is_word_at(&self, position: usize, word: &str) -> bool {
        matches!(
            self.tokens.get(position).map(|placed| &placed.token),
            Some(Token::Word(found)) if found.eq_ignore_ascii_case(word)
        )
    }

    fn skip_word(&mut self, word: &str) -> bool {
        let found = self.is_word(word);
        if found {
            self.next += 1;
        }
        found
    }

    fn skip_symbol(&mut self, symbol: &str) -> bool {
        let found = matches!(self.peek(), Some(Token::Symbol(found)) if *found == symbol);
        if found {
            self.next += 1;
        }
        found
    }

    fn expect_word(&mut self, word: &str) -> Result<()> {
        if self.skip_word(word) {
            return Ok(());
        }
        Err(self.unexpected(&format!("`{word}`")))
    }

    fn expect_symbol(&mut self, symbol: &str) -> Result<()> {
        if self.skip_symbol(symbol) {
            return Ok(());
        }
        Err(self.unexpected(&format!("`{symbol}`")))
    }

    fn unexpected(&self, wanted: &str) -> anyhow::Error {
        match self.tokens.get(self.next) {
            Some(placed) => {
                let found = self.text.get(placed.place.clone()).unwrap_or_default();
                anyhow::anyhow!(
                    "Expected {wanted}, but found `{found}` at {}",
                    at(self.text, placed.place.start)
                )
            }
            None => anyhow::anyhow!("Expected {wanted}, but the statement ends"),
        }
    }

    fn end(&self) -> Result<()> {
        match self.peek() {
            None => Ok(()),
            Some(Token::Word(word)) if word.eq_ignore_ascii_case("OR") => anyhow::bail!(
                "`OR` is not supported here: conditions are joined with `AND`, and `IN (...)` takes several values"
            ),
            Some(Token::Word(word))
                if ["JOIN", "GROUP", "HAVING", "UNION"]
                    .iter()
                    .any(|unsupported| word.eq_ignore_ascii_case(unsupported)) =>
            {
                anyhow::bail!(
                    "`{}` is not supported: a query reads the messages of one topic as they are",
                    word.to_uppercase()
                )
            }
            Some(_) => Err(self.unexpected("the end of the statement")),
        }
    }

    fn statement(&mut self) -> Result<Statement> {
        if self.skip_word("EXPLAIN") {
            self.expect_word("SELECT")?;
            return Ok(Statement::Explain(self.select()?));
        }
        if self.skip_word("SELECT") {
            return Ok(Statement::Select(self.select()?));
        }
        if self.skip_word("DESCRIBE") || self.skip_word("DESC") {
            let names_a_topic = self
                .tokens
                .get(self.next + 1)
                .is_some_and(|placed| placed.token != Token::Symbol(";"));
            if names_a_topic {
                self.skip_word("TOPIC");
            }
            return Ok(Statement::Describe(self.name("the name of a topic")?));
        }
        if self.skip_word("SHOW") {
            return self.show();
        }
        match self.peek() {
            None => anyhow::bail!("There is no statement to run"),
            Some(Token::Word(word)) => anyhow::bail!(
                "`{}` is not supported: this connection only reads. It takes SELECT, SHOW TOPICS, SHOW CONSUMER GROUPS, SHOW CONFIG FROM, DESCRIBE and EXPLAIN",
                word.to_uppercase()
            ),
            Some(_) => Err(self.unexpected("SELECT, SHOW, DESCRIBE or EXPLAIN")),
        }
    }

    fn show(&mut self) -> Result<Statement> {
        if self.skip_word("ALL") {
            self.expect_word("TOPICS")?;
            return Ok(Statement::ShowTopics {
                with_internal: true,
            });
        }
        if self.skip_word("TOPICS") || self.skip_word("TABLES") {
            return Ok(Statement::ShowTopics {
                with_internal: false,
            });
        }
        if self.skip_word("CONSUMER") {
            if self.skip_word("GROUPS") {
                return Ok(Statement::ShowConsumerGroups);
            }
            self.expect_word("GROUP")?;
            return Ok(Statement::ShowConsumerGroup(
                self.name("the name of a consumer group")?,
            ));
        }
        if self.skip_word("CONFIG") {
            self.expect_word("FROM")?;
            return Ok(Statement::ShowConfiguration(
                self.name("the name of a topic")?,
            ));
        }
        Err(self.unexpected("TOPICS, ALL TOPICS, CONSUMER GROUPS, CONSUMER GROUP or CONFIG FROM"))
    }

    /// A name, which has to be quoted when it is more than one word. A dot or a dash
    /// would be read as something else by whatever looks for the topic of a query.
    fn name(&mut self, what: &str) -> Result<String> {
        let mut name = match self.peek().cloned() {
            Some(Token::QuotedName(name)) => {
                self.next += 1;
                return Ok(name);
            }
            Some(Token::Word(name) | Token::Number(name)) => {
                self.next += 1;
                name
            }
            _ => return Err(self.unexpected(what)),
        };
        // `orders-v2` is three tokens that touch each other.
        while let Some(placed) = self.tokens.get(self.next) {
            let touches = placed.place.start == self.end_of_last();
            let part = match &placed.token {
                Token::Symbol("-") => "-",
                Token::Word(part) | Token::Number(part) => part.as_str(),
                _ => break,
            };
            if !touches {
                break;
            }
            name.push_str(part);
            self.next += 1;
        }
        let is_one_word =
            !name.starts_with(|first: char| first.is_ascii_digit()) && !name.contains(['.', '-']);
        if !is_one_word {
            anyhow::bail!("Put the name in double quotes: \"{name}\"");
        }
        Ok(name)
    }

    fn select(&mut self) -> Result<Select> {
        let columns = self.columns()?;
        self.expect_word("FROM")?;
        let topic = self.name("the name of a topic")?;
        let mut select = Select {
            columns,
            topic,
            conditions: Vec::new(),
            order: Order {
                field: OrderField::Arrival,
                descending: true,
            },
            limit: None,
            skip: 0,
            scan: ScanBound::Default,
            key_partition_only: false,
        };
        if self.skip_word("WHERE") {
            loop {
                select.conditions.push(self.condition()?);
                if !self.skip_word("AND") {
                    break;
                }
            }
        }
        let mut seen: Vec<&'static str> = Vec::new();
        loop {
            let start = self.start_of_next();
            let clause = if self.skip_word("ORDER") {
                self.expect_word("BY")?;
                select.order = self.order()?;
                "ORDER BY"
            } else if self.skip_word("LIMIT") {
                select.limit = Some(self.count("LIMIT")?);
                self.page_clauses.push(start..self.end_of_last());
                "LIMIT"
            } else if self.skip_word("OFFSET") {
                select.skip = self.count("OFFSET")?;
                self.page_clauses.push(start..self.end_of_last());
                "OFFSET"
            } else if self.skip_word("SCAN") {
                select.scan = if self.skip_word("ALL") {
                    ScanBound::Everything
                } else {
                    ScanBound::Messages(self.count("SCAN")?)
                };
                "SCAN"
            } else if self.skip_word("DEFAULT") {
                self.expect_word("PARTITIONER")?;
                select.key_partition_only = true;
                "DEFAULT PARTITIONER"
            } else {
                return Ok(select);
            };
            if seen.contains(&clause) {
                anyhow::bail!("`{clause}` is written twice, at {}", at(self.text, start));
            }
            seen.push(clause);
        }
    }

    fn count(&mut self, clause: &str) -> Result<u64> {
        if let Some(Token::Number(digits)) = self.peek()
            && let Ok(count) = digits.parse::<u64>()
        {
            self.next += 1;
            return Ok(count);
        }
        Err(self.unexpected(&format!("a whole number after {clause}")))
    }

    fn order(&mut self) -> Result<Order> {
        let start = self.start_of_next();
        let field = match self.operand()? {
            Operand::Number(NumberField::Timestamp) => OrderField::Timestamp,
            Operand::Number(NumberField::Offset) => OrderField::Offset,
            _ => anyhow::bail!(
                "Messages can be ordered by `timestamp` or by `offset` only, at {}",
                at(self.text, start)
            ),
        };
        let descending = self.skip_word("DESC");
        if !descending {
            self.skip_word("ASC");
        }
        if self.skip_symbol(",") {
            anyhow::bail!("Messages can be ordered by one column only: `timestamp` or `offset`");
        }
        Ok(Order { field, descending })
    }

    fn columns(&mut self) -> Result<Vec<OutputColumn>> {
        let mut columns = Vec::new();
        loop {
            if self.skip_symbol("*") {
                columns.extend(all_columns());
            } else {
                let start = self.start_of_next();
                let written = match self.peek() {
                    Some(Token::QuotedName(name)) => Some(name.clone()),
                    _ => None,
                };
                let first = self.next;
                let operand = self.operand()?;
                let written = written
                    .filter(|_| self.next == first + 1)
                    .unwrap_or_else(|| {
                        self.text
                            .get(start..self.end_of_last())
                            .unwrap_or_default()
                            .to_string()
                    });
                let name = if self.skip_word("AS") {
                    self.name("a name for the column")?
                } else {
                    written
                };
                columns.push(OutputColumn { name, operand });
            }
            if !self.skip_symbol(",") {
                return Ok(columns);
            }
        }
    }

    fn operand(&mut self) -> Result<Operand> {
        let start = self.start_of_next();
        let name = match self.peek() {
            Some(Token::Word(name) | Token::QuotedName(name)) => name.to_ascii_lowercase(),
            _ => return Err(self.unexpected(&format!("a column ({COLUMN_NAMES})"))),
        };
        if self
            .tokens
            .get(self.next + 1)
            .is_some_and(|placed| placed.token == Token::Symbol("("))
        {
            anyhow::bail!(
                "`{name}(...)` at {} is not supported: a query returns the messages as they are",
                at(self.text, start)
            );
        }
        let operand = match name.as_str() {
            "partition" => Operand::Number(NumberField::Partition),
            "offset" => Operand::Number(NumberField::Offset),
            "timestamp" => Operand::Number(NumberField::Timestamp),
            "key" => Operand::Text(TextField::Whole(Part::Key)),
            "value" => Operand::Text(TextField::Whole(Part::Value)),
            "headers" => Operand::Text(TextField::Headers),
            _ => anyhow::bail!(
                "There is no column `{name}` (at {}). A message has {COLUMN_NAMES}; a field of a JSON value is written value->>'field'",
                at(self.text, start)
            ),
        };
        self.next += 1;
        self.path_after(operand)
    }

    /// `value->'a'->>'b.c'` and `headers->>'name'`.
    fn path_after(&mut self, operand: Operand) -> Result<Operand> {
        let mut path = Vec::new();
        loop {
            let is_last = self.skip_symbol("->>");
            if !is_last && !self.skip_symbol("->") {
                break;
            }
            match self.peek().cloned() {
                Some(Token::Text(step) | Token::Number(step)) => path.push(step),
                _ => {
                    return Err(self.unexpected("a field in single quotes, such as value->>'id'"));
                }
            }
            self.next += 1;
            if is_last {
                break;
            }
        }
        if path.is_empty() {
            return Ok(operand);
        }
        match operand {
            Operand::Text(TextField::Whole(part)) => Ok(Operand::Text(TextField::Json(part, path))),
            Operand::Text(TextField::Headers) => match <[String; 1]>::try_from(path) {
                Ok([name]) => Ok(Operand::Text(TextField::Header(name))),
                Err(_) => anyhow::bail!("A header is written headers->>'name'"),
            },
            _ => anyhow::bail!("`->>` works on `key`, `value` and `headers` only"),
        }
    }

    fn condition(&mut self) -> Result<Condition> {
        if self.is_word("NOT") || matches!(self.peek(), Some(Token::Symbol("("))) {
            return Err(self.unexpected(
                "a condition that begins with a column (they are joined with AND, without brackets)",
            ));
        }
        match self.operand()? {
            Operand::Number(field) => Ok(Condition::Number(field, self.number_test(field)?)),
            Operand::Text(field) => Ok(Condition::Text(field, self.text_test()?)),
        }
    }

    fn comparison(&mut self) -> Option<Comparison> {
        let comparison = match self.peek()? {
            Token::Symbol("=") => Comparison::Equal,
            Token::Symbol("<>" | "!=") => Comparison::NotEqual,
            Token::Symbol("<") => Comparison::Less,
            Token::Symbol("<=") => Comparison::LessOrEqual,
            Token::Symbol(">") => Comparison::Greater,
            Token::Symbol(">=") => Comparison::GreaterOrEqual,
            _ => return None,
        };
        self.next += 1;
        Some(comparison)
    }

    fn number_test(&mut self, field: NumberField) -> Result<NumberTest> {
        if let Some(comparison) = self.comparison() {
            let number = self.number(field)?;
            return Ok(match comparison {
                Comparison::Equal => NumberTest::OneOf(vec![number]),
                Comparison::NotEqual => NumberTest::NoneOf(vec![number]),
                Comparison::Less => match number.checked_sub(1) {
                    Some(last) => NumberTest::Between(i64::MIN, last),
                    None => NumberTest::OneOf(Vec::new()),
                },
                Comparison::LessOrEqual => NumberTest::Between(i64::MIN, number),
                Comparison::Greater => match number.checked_add(1) {
                    Some(first) => NumberTest::Between(first, i64::MAX),
                    None => NumberTest::OneOf(Vec::new()),
                },
                Comparison::GreaterOrEqual => NumberTest::Between(number, i64::MAX),
            });
        }
        if self.skip_word("BETWEEN") {
            let low = self.number(field)?;
            self.expect_word("AND")?;
            return Ok(NumberTest::Between(low, self.number(field)?));
        }
        let negated = self.skip_word("NOT");
        if self.skip_word("IN") {
            self.expect_symbol("(")?;
            let mut numbers = vec![self.number(field)?];
            while self.skip_symbol(",") {
                numbers.push(self.number(field)?);
            }
            self.expect_symbol(")")?;
            return Ok(if negated {
                NumberTest::NoneOf(numbers)
            } else {
                NumberTest::OneOf(numbers)
            });
        }
        Err(self.unexpected("=, <>, <, <=, >, >=, BETWEEN or IN"))
    }

    /// A whole number, which a grid may have put in quotes, or a moment.
    fn number(&mut self, field: NumberField) -> Result<i64> {
        if field == NumberField::Timestamp {
            return self.moment();
        }
        let is_negative = self.skip_symbol("-");
        if let Some(Token::Number(digits) | Token::Text(digits)) = self.peek()
            && let Ok(number) = digits.trim().parse::<i64>()
        {
            self.next += 1;
            return Ok(if is_negative {
                number.saturating_neg()
            } else {
                number
            });
        }
        Err(self.unexpected("a whole number"))
    }

    fn moment(&mut self) -> Result<i64> {
        let start = self.start_of_next();
        let mut moment = match self.peek().cloned() {
            Some(Token::Number(digits)) => {
                self.next += 1;
                digits.parse::<i64>().map_err(|_| {
                    anyhow::anyhow!("`{digits}` is not a number of milliseconds since 1970")
                })?
            }
            Some(Token::Text(text)) => {
                self.next += 1;
                match text.trim().parse::<i64>() {
                    Ok(milliseconds) => milliseconds,
                    Err(_) => parse_moment(&text).ok_or_else(|| {
                        anyhow::anyhow!(
                            "`{text}` at {} is not a time. Write '2026-01-31T10:00:00Z', '2026-01-31 10:00:00+02:00', '2026-01-31' (UTC where no zone is given), milliseconds since 1970, or now() - '15m'",
                            at(self.text, start)
                        )
                    })?,
                }
            }
            Some(Token::Word(word)) if word.eq_ignore_ascii_case("now") => {
                self.next += 1;
                if self.skip_symbol("(") {
                    self.expect_symbol(")")?;
                }
                self.now.0
            }
            _ => {
                return Err(self.unexpected("a time: '2026-01-31T10:00:00Z' or now() - '15m'"));
            }
        };
        loop {
            let goes_back = self.skip_symbol("-");
            if !goes_back && !self.skip_symbol("+") {
                return Ok(moment);
            }
            self.skip_word("INTERVAL");
            let length = self.interval()?;
            moment = if goes_back {
                moment.saturating_sub(length)
            } else {
                moment.saturating_add(length)
            };
        }
    }

    /// `'1 hour 30 minutes'`, `'15m'`, `15m`, `15 minutes`.
    fn interval(&mut self) -> Result<i64> {
        let start = self.start_of_next();
        let text = match self.peek().cloned() {
            Some(Token::Text(text)) => {
                self.next += 1;
                text
            }
            Some(Token::Number(count)) => {
                self.next += 1;
                match self.peek().cloned() {
                    Some(Token::Word(unit)) => {
                        self.next += 1;
                        format!("{count} {unit}")
                    }
                    _ => return Err(self.unexpected("a unit of time: s, m, h or d")),
                }
            }
            _ => return Err(self.unexpected("a length of time, such as '15m' or '2 hours'")),
        };
        parse_interval(&text).ok_or_else(|| {
            anyhow::anyhow!(
                "`{text}` at {} is not a length of time. Write '30s', '15m', '2 hours' or '1 day 6 hours'",
                at(self.text, start)
            )
        })
    }

    fn text_test(&mut self) -> Result<TextTest> {
        if let Some(comparison) = self.comparison() {
            let is_negative = self.skip_symbol("-");
            return match (self.peek().cloned(), comparison) {
                (Some(Token::Number(digits)), _) => {
                    let Ok(number) = digits.parse::<f64>() else {
                        return Err(self.unexpected("a number"));
                    };
                    self.next += 1;
                    let number = if is_negative { -number } else { number };
                    Ok(TextTest::Compared(comparison, number))
                }
                (Some(Token::Text(text)), Comparison::Equal) if !is_negative => {
                    self.next += 1;
                    Ok(TextTest::OneOf(vec![text]))
                }
                (Some(Token::Text(text)), Comparison::NotEqual) if !is_negative => {
                    self.next += 1;
                    Ok(TextTest::NoneOf(vec![text]))
                }
                (Some(Token::Word(word)), Comparison::Equal | Comparison::NotEqual)
                    if ["true", "false"]
                        .iter()
                        .any(|flag| word.eq_ignore_ascii_case(flag)) =>
                {
                    self.next += 1;
                    let flag = vec![word.to_ascii_lowercase()];
                    Ok(if comparison == Comparison::Equal {
                        TextTest::OneOf(flag)
                    } else {
                        TextTest::NoneOf(flag)
                    })
                }
                (Some(Token::Text(_)), _) => {
                    Err(self.unexpected("a number (text is compared with =, <>, LIKE and IN only)"))
                }
                _ => Err(self.unexpected("a text in single quotes or a number")),
            };
        }
        if self.skip_word("IS") {
            let negated = self.skip_word("NOT");
            self.expect_word("NULL")?;
            return Ok(if negated {
                TextTest::IsNotNull
            } else {
                TextTest::IsNull
            });
        }
        let negated = self.skip_word("NOT");
        if self.skip_word("IN") {
            self.expect_symbol("(")?;
            let mut texts = vec![self.text()?];
            while self.skip_symbol(",") {
                texts.push(self.text()?);
            }
            self.expect_symbol(")")?;
            return Ok(if negated {
                TextTest::NoneOf(texts)
            } else {
                TextTest::OneOf(texts)
            });
        }
        let ignores_case = self.is_word("ILIKE");
        if ignores_case || self.is_word("LIKE") {
            self.next += 1;
            return Ok(TextTest::Like {
                pattern: self.text()?,
                ignores_case,
                negated,
            });
        }
        Err(self.unexpected("=, <>, LIKE, ILIKE, IN or IS NULL"))
    }

    fn text(&mut self) -> Result<String> {
        match self.peek().cloned() {
            Some(Token::Text(text) | Token::Number(text)) => {
                self.next += 1;
                Ok(text)
            }
            _ => Err(self.unexpected("a text in single quotes")),
        }
    }
}

fn all_columns() -> Vec<OutputColumn> {
    [
        ("partition", Operand::Number(NumberField::Partition)),
        ("offset", Operand::Number(NumberField::Offset)),
        ("timestamp", Operand::Number(NumberField::Timestamp)),
        ("key", Operand::Text(TextField::Whole(Part::Key))),
        ("value", Operand::Text(TextField::Whole(Part::Value))),
        ("headers", Operand::Text(TextField::Headers)),
    ]
    .into_iter()
    .map(|(name, operand)| OutputColumn {
        name: name.to_string(),
        operand,
    })
    .collect()
}

const MILLISECONDS_IN_A_DAY: i64 = 86_400_000;

/// Milliseconds since 1970 of `2026-01-31`, `2026-01-31 10:00`,
/// `2026-01-31T10:00:00.123Z` and `2026-01-31 10:00:00+02:00`. A time without a
/// zone is in UTC, as the times in the grid are.
fn parse_moment(text: &str) -> Option<i64> {
    let text = text.trim();
    let date = text.get(..10)?;
    let rest = text.get(10..)?;
    let mut parts = date.split('-');
    let year = digits(parts.next()?, 4)?;
    let month = digits(parts.next()?, 2)?;
    let day = digits(parts.next()?, 2)?;
    if parts.next().is_some() || !(1..=12).contains(&month) {
        return None;
    }
    let is_leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let longest = match month {
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => 31,
    };
    if !(1..=longest).contains(&day) {
        return None;
    }
    let midnight = days_since_1970(year, month, day) * MILLISECONDS_IN_A_DAY;
    if rest.is_empty() {
        return Some(midnight);
    }
    let rest = rest.strip_prefix(['T', 't', ' '])?;
    let zone_start = rest
        .find(|character: char| !(character.is_ascii_digit() || matches!(character, ':' | '.')))
        .unwrap_or(rest.len());
    let (time, zone) = rest.split_at_checked(zone_start)?;
    Some(midnight + milliseconds_of_day(time)? - zone_offset(zone.trim())?)
}

/// The number that exactly `length` digits write.
fn digits(text: &str, length: usize) -> Option<i64> {
    if text.len() != length || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn days_since_1970(year: i64, month: i64, day: i64) -> i64 {
    // Counted in years that begin on a 1 March, so that a leap day is the last
    // day of its year.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_from_march = (month + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn milliseconds_of_day(time: &str) -> Option<i64> {
    let (time, fraction) = match time.split_once('.') {
        Some((time, fraction)) => (time, fraction),
        None => (time, ""),
    };
    let mut parts = time.split(':');
    let hours = digits(parts.next()?, 2).filter(|hours| *hours < 24)?;
    let minutes = digits(parts.next()?, 2).filter(|minutes| *minutes < 60)?;
    let seconds = match parts.next() {
        Some(seconds) => digits(seconds, 2).filter(|seconds| *seconds < 60)?,
        None => 0,
    };
    if parts.next().is_some() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let mut milliseconds = 0;
    for position in 0..3 {
        let digit = fraction.as_bytes().get(position).copied().unwrap_or(b'0');
        milliseconds = milliseconds * 10 + i64::from(digit - b'0');
    }
    Some(((hours * 60 + minutes) * 60 + seconds) * 1_000 + milliseconds)
}

fn zone_offset(zone: &str) -> Option<i64> {
    if zone.is_empty() || zone.eq_ignore_ascii_case("z") || zone.eq_ignore_ascii_case("utc") {
        return Some(0);
    }
    let (sign, zone) = match (zone.strip_prefix('+'), zone.strip_prefix('-')) {
        (Some(zone), _) => (1, zone),
        (_, Some(zone)) => (-1, zone),
        _ => return None,
    };
    let zone = zone.replace(':', "");
    let hours = digits(zone.get(..2)?, 2).filter(|hours| *hours <= 18)?;
    let minutes = match zone.get(2..)? {
        "" => 0,
        minutes => digits(minutes, 2).filter(|minutes| *minutes < 60)?,
    };
    Some(sign * (hours * 60 + minutes) * 60_000)
}

fn parse_interval(text: &str) -> Option<i64> {
    let mut rest = text.trim();
    if rest.is_empty() {
        return None;
    }
    let mut total: i64 = 0;
    while !rest.is_empty() {
        let digits_end = rest
            .find(|character: char| !character.is_ascii_digit())
            .unwrap_or(rest.len());
        let (count, after) = rest.split_at_checked(digits_end)?;
        let count: i64 = count.parse().ok()?;
        let after = after.trim_start();
        let unit_end = after
            .find(|character: char| !character.is_alphabetic())
            .unwrap_or(after.len());
        let (unit, after) = after.split_at_checked(unit_end)?;
        let unit = match unit.to_ascii_lowercase().as_str() {
            "ms" | "millisecond" | "milliseconds" => 1,
            "s" | "sec" | "second" | "seconds" => 1_000,
            "m" | "min" | "minute" | "minutes" => 60_000,
            "h" | "hour" | "hours" => 3_600_000,
            "d" | "day" | "days" => MILLISECONDS_IN_A_DAY,
            "w" | "week" | "weeks" => 7 * MILLISECONDS_IN_A_DAY,
            _ => return None,
        };
        total = total.checked_add(count.checked_mul(unit)?)?;
        rest = after.trim_start();
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Now = Now(1_800_000_000_000);

    fn select(text: &str) -> Select {
        match parse(text, NOW) {
            Ok(Statement::Select(select)) => select,
            other => panic!("{text} was read as {other:?}"),
        }
    }

    fn problem(text: &str) -> String {
        match parse(text, NOW) {
            Ok(statement) => panic!("{text} was read as {statement:?}"),
            Err(error) => error.to_string(),
        }
    }

    fn only_condition(text: &str) -> Condition {
        let mut conditions = select(&format!("SELECT * FROM t WHERE {text}")).conditions;
        assert_eq!(conditions.len(), 1, "{text}");
        conditions.remove(0)
    }

    #[test]
    fn a_plain_select_asks_for_the_newest_messages() {
        let select = select("SELECT * FROM \"orders\"");
        assert_eq!(select.topic, "orders");
        let names: Vec<&str> = select
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect();
        assert_eq!(names.join(", "), COLUMN_NAMES);
        assert_eq!(
            select.order,
            Order {
                field: OrderField::Arrival,
                descending: true
            }
        );
        assert_eq!((select.limit, select.skip), (None, 0));
        assert_eq!(select.scan, ScanBound::Default);
        assert!(!select.key_partition_only);
    }

    #[test]
    fn a_topic_is_named_with_and_without_quotes() {
        for (text, topic) in [
            ("select * from orders", "orders"),
            ("select * from \"orders-v2.dlq\" limit 1", "orders-v2.dlq"),
            ("select * from \"a \"\"b\"\"\"", "a \"b\""),
            ("select * from `orders`", "orders"),
        ] {
            assert_eq!(select(text).topic, topic, "{text}");
        }
    }

    #[test]
    fn columns_are_chosen_and_renamed() {
        let select = select(
            "SELECT \"offset\", value->>'user.id' AS user_id, headers->>'trace', key->'a'->>'b' FROM t",
        );
        let columns: Vec<(&str, &Operand)> = select
            .columns
            .iter()
            .map(|column| (column.name.as_str(), &column.operand))
            .collect();
        let json = |part, path: &[&str]| {
            Operand::Text(TextField::Json(
                part,
                path.iter().map(|step| step.to_string()).collect(),
            ))
        };
        assert_eq!(
            columns,
            [
                ("offset", &Operand::Number(NumberField::Offset)),
                ("user_id", &json(Part::Value, &["user.id"])),
                (
                    "headers->>'trace'",
                    &Operand::Text(TextField::Header("trace".to_string()))
                ),
                ("key->'a'->>'b'", &json(Part::Key, &["a", "b"])),
            ]
        );
    }

    #[test]
    fn numbers_become_ranges_and_lists() {
        let offset = NumberField::Offset;
        for (text, test) in [
            ("offset = 5", NumberTest::OneOf(vec![5])),
            ("\"offset\" = '5'", NumberTest::OneOf(vec![5])),
            ("offset <> 5", NumberTest::NoneOf(vec![5])),
            ("offset != 5", NumberTest::NoneOf(vec![5])),
            ("offset < 5", NumberTest::Between(i64::MIN, 4)),
            ("offset <= 5", NumberTest::Between(i64::MIN, 5)),
            ("offset > 5", NumberTest::Between(6, i64::MAX)),
            ("offset >= 5", NumberTest::Between(5, i64::MAX)),
            ("offset > 9223372036854775807", NumberTest::OneOf(vec![])),
            ("offset between 5 and 9", NumberTest::Between(5, 9)),
            ("offset in (1, 2, 3)", NumberTest::OneOf(vec![1, 2, 3])),
            ("offset not in (1)", NumberTest::NoneOf(vec![1])),
        ] {
            assert_eq!(only_condition(text), Condition::Number(offset, test));
        }
        assert_eq!(
            only_condition("partition IN (0,7)"),
            Condition::Number(NumberField::Partition, NumberTest::OneOf(vec![0, 7]))
        );
    }

    #[test]
    fn a_moment_is_text_with_or_without_a_zone_or_milliseconds() {
        for (text, milliseconds) in [
            ("'1970-01-01'", 0),
            ("'1970-01-01T00:00:01Z'", 1_000),
            ("'2021-01-28 22:09:37.123'", 1_611_871_777_123),
            ("'2021-01-28T22:09:37.123456Z'", 1_611_871_777_123),
            ("'2021-01-29 00:09:37+02:00'", 1_611_871_777_000),
            ("'2021-01-28 16:39:37-0530'", 1_611_871_777_000),
            ("'2021-01-29 00:09:37 +02'", 1_611_871_777_000),
            ("'2020-02-29 10:30'", 1_582_972_200_000),
            ("1611871777123", 1_611_871_777_123),
            ("'1611871777123'", 1_611_871_777_123),
            ("now()", NOW.0),
            ("now", NOW.0),
            ("now() - interval '1 hour 30 minutes'", NOW.0 - 5_400_000),
            ("now() - '15m'", NOW.0 - 900_000),
            ("now() - 2h", NOW.0 - 7_200_000),
            ("now() - 2 days", NOW.0 - 172_800_000),
            ("now() - '1d' + 30s", NOW.0 - 86_400_000 + 30_000),
        ] {
            assert_eq!(
                only_condition(&format!("timestamp = {text}")),
                Condition::Number(
                    NumberField::Timestamp,
                    NumberTest::OneOf(vec![milliseconds])
                ),
                "{text}"
            );
        }
    }

    #[test]
    fn what_is_not_a_moment_is_refused() {
        for text in [
            "'2026-02-29'",
            "'2026-13-01'",
            "'2026-1-1'",
            "'2026-01-01 25:00'",
            "'2026-01-01 10'",
            "'2026-01-01 10:00:00 Europe/Berlin'",
            "'yesterday'",
            "'день'",
            "''",
        ] {
            let problem = problem(&format!("SELECT * FROM t WHERE timestamp > {text}"));
            assert!(problem.contains("is not a time"), "{text}: {problem}");
        }
        for text in ["'soon'", "'5'", "'5 parsecs'", "'99999999999999999 days'"] {
            let problem = problem(&format!("SELECT * FROM t WHERE timestamp > now() - {text}"));
            assert!(problem.contains("not a length of time"), "{problem}");
        }
    }

    #[test]
    fn texts_are_compared_matched_and_tested_for_null() {
        let key = TextField::Whole(Part::Key);
        let texts = |texts: &[&str]| texts.iter().map(|text| text.to_string()).collect();
        for (text, test) in [
            ("key = 'it''s'", TextTest::OneOf(texts(&["it's"]))),
            ("key <> 'a'", TextTest::NoneOf(texts(&["a"]))),
            ("key IN ('a', 'b')", TextTest::OneOf(texts(&["a", "b"]))),
            ("key NOT IN ('a')", TextTest::NoneOf(texts(&["a"]))),
            ("key IS NULL", TextTest::IsNull),
            ("key IS NOT NULL", TextTest::IsNotNull),
            (
                "key LIKE 'user-%'",
                TextTest::Like {
                    pattern: "user-%".to_string(),
                    ignores_case: false,
                    negated: false,
                },
            ),
            (
                "key NOT ILIKE 'user-%'",
                TextTest::Like {
                    pattern: "user-%".to_string(),
                    ignores_case: true,
                    negated: true,
                },
            ),
            ("key = -4.5", TextTest::Compared(Comparison::Equal, -4.5)),
        ] {
            assert_eq!(only_condition(text), Condition::Text(key.clone(), test));
        }
        assert_eq!(
            only_condition("value->>'price' >= 100"),
            Condition::Text(
                TextField::Json(Part::Value, vec!["price".to_string()]),
                TextTest::Compared(Comparison::GreaterOrEqual, 100.0)
            )
        );
        assert_eq!(
            only_condition("value->>'paid' = TRUE"),
            Condition::Text(
                TextField::Json(Part::Value, vec!["paid".to_string()]),
                TextTest::OneOf(vec!["true".to_string()])
            )
        );
    }

    #[test]
    fn the_clauses_at_the_end_come_in_any_order() {
        // The interface puts a LIMIT after whatever was typed.
        let select = select(
            "SELECT * FROM t WHERE key = 'a' AND partition = 1 ORDER BY offset SCAN 1000 DEFAULT PARTITIONER LIMIT 500 OFFSET 20;",
        );
        assert_eq!(select.conditions.len(), 2);
        assert_eq!(
            select.order,
            Order {
                field: OrderField::Offset,
                descending: false
            }
        );
        assert_eq!((select.limit, select.skip), (Some(500), 20));
        assert_eq!(select.scan, ScanBound::Messages(1000));
        assert!(select.key_partition_only);
        assert_eq!(
            super::tests::select("SELECT * FROM t SCAN ALL").scan,
            ScanBound::Everything
        );
    }

    #[test]
    fn the_other_statements_are_read() {
        for (text, statement) in [
            (
                "show topics;",
                Statement::ShowTopics {
                    with_internal: false,
                },
            ),
            (
                "SHOW ALL TOPICS",
                Statement::ShowTopics {
                    with_internal: true,
                },
            ),
            ("SHOW CONSUMER GROUPS", Statement::ShowConsumerGroups),
            (
                "SHOW CONSUMER GROUP \"billing\"",
                Statement::ShowConsumerGroup("billing".to_string()),
            ),
            (
                "SHOW CONFIG FROM \"orders-v2\"",
                Statement::ShowConfiguration("orders-v2".to_string()),
            ),
            (
                "DESCRIBE \"orders\"",
                Statement::Describe("orders".to_string()),
            ),
            (
                "DESC TOPIC orders",
                Statement::Describe("orders".to_string()),
            ),
            ("DESCRIBE topic", Statement::Describe("topic".to_string())),
        ] {
            assert_eq!(parse(text, NOW).expect(text), statement, "{text}");
        }
        assert!(matches!(
            parse("EXPLAIN SELECT * FROM t", NOW),
            Ok(Statement::Explain(_))
        ));
    }

    #[test]
    fn comments_are_skipped() {
        let select = select("/* newest */ SELECT * -- all\nFROM t -- done");
        assert_eq!(select.topic, "t");
    }

    #[test]
    fn a_mistake_is_named_with_its_place() {
        for (text, part) in [
            ("", "no statement"),
            ("SELECT", "Expected a column"),
            ("SELECT * FROM", "the statement ends"),
            ("SELECT * FROM t WHERE", "Expected a column"),
            ("SELECT *\nFROM t WHERE size = 1", "line 2, column 14"),
            ("SELECT count(*) FROM t", "`count(...)`"),
            ("SELECT * FROM t WHERE key = 'a", "never closed"),
            ("SELECT * FROM t WHERE key = 'a' OR key = 'b'", "`OR`"),
            ("SELECT * FROM t GROUP BY key", "`GROUP`"),
            ("SELECT * FROM t ORDER BY key", "`timestamp` or by `offset`"),
            ("SELECT * FROM t LIMIT 1 LIMIT 2", "twice"),
            (
                "SELECT * FROM shop.orders",
                "double quotes: \"shop.orders\"",
            ),
            ("SELECT * FROM orders-v2", "double quotes: \"orders-v2\""),
            ("SELECT * FROM t LIMIT 'x'", "a whole number after LIMIT"),
            ("SELECT * FROM t WHERE key > 'a'", "Expected a number"),
            ("SELECT * FROM t WHERE partition IS NULL", "Expected ="),
            ("SELECT * FROM t WHERE offset->>'a' = 1", "`->>` works on"),
            (
                "SELECT * FROM t WHERE value->> = 1",
                "a field in single quotes",
            ),
            ("SELECT * FROM t /* never", "has no end"),
            ("SELECT * FROM t WHERE key = 'a' ?", "Unexpected `?`"),
            ("DELETE FROM t", "`DELETE` is not supported"),
            ("INSERT INTO t VALUES (1)", "only reads"),
            ("SHOW TOPICS SHOW TOPICS", "the end of the statement"),
        ] {
            let problem = problem(text);
            assert!(problem.contains(part), "{text}: {problem}");
        }
    }

    #[test]
    fn no_text_makes_the_parser_panic() {
        let whole = "EXPLAIN SELECT *, \"key\"->'a'->>'б' AS x FROM \"t\"\"é\" WHERE timestamp BETWEEN '2026-01-01T00:00:00+02:00' AND now() - interval '1 hour' AND offset IN (1,2) AND value LIKE '%я_' AND headers->>'h' IS NOT NULL ORDER BY offset DESC LIMIT 5 OFFSET 6 SCAN 7 DEFAULT PARTITIONER; -- é";
        let boundaries: Vec<usize> = whole
            .char_indices()
            .map(|(position, _)| position)
            .chain([whole.len()])
            .collect();
        for start in &boundaries {
            for end in boundaries.iter().filter(|end| *end >= start) {
                let piece = &whole[*start..*end];
                parse(piece, NOW).ok();
                page(piece, 10, 10);
            }
        }
        for moment in [
            "2026-01-01é",
            "é026-01-01",
            "2026-01-01 1é:00",
            "+é",
            "2026é01-01",
        ] {
            parse_moment(moment);
            zone_offset(moment);
            parse_interval(moment);
        }
    }

    #[test]
    fn a_page_replaces_the_limit_of_the_query() {
        for (query, limit, offset, paged) in [
            (
                "SELECT * FROM t;",
                500,
                0,
                "SELECT * FROM t\nLIMIT 500 OFFSET 0",
            ),
            (
                "SELECT * FROM t LIMIT 700",
                500,
                500,
                "SELECT * FROM t\nLIMIT 200 OFFSET 500",
            ),
            (
                "SELECT * FROM t LIMIT 700 OFFSET 30 SCAN ALL -- mine",
                500,
                500,
                "SELECT * FROM t   SCAN ALL\nLIMIT 200 OFFSET 530",
            ),
            (
                "SELECT * FROM t LIMIT 5",
                500,
                500,
                "SELECT * FROM t\nLIMIT 0 OFFSET 500",
            ),
        ] {
            let text = page(query, limit, offset).expect(query);
            assert_eq!(text, paged);
            let first_page = page(query, limit, 0).expect(query);
            assert_eq!(without_page(&text), without_page(&first_page));
            assert!(without_page(&text).is_some());
            assert!(parse(&text, NOW).is_ok(), "{text}");
        }
        for query in ["SHOW TOPICS", "SELECT", "EXPLAIN SELECT * FROM t", ""] {
            assert_eq!(page(query, 10, 0), None, "{query}");
        }
        for text in ["SELECT * FROM t", "SELECT * FROM t\nLIMIT 5 -- a", ""] {
            assert_eq!(without_page(text), None, "{text}");
        }
    }
}
