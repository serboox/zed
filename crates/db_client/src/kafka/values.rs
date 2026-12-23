use std::cell::OnceCell;
use std::fmt::Write as _;

use serde_json::Value;

use super::query::{Condition, NumberField, Operand, Part, TextField, TextTest};
use super::records::Message;
use crate::epoch_time::timestamp_text;

const HEXADECIMAL_MARK: &str = "0x";
/// What the serializers of a schema registry put in front of a message: a zero
/// and the number of the schema.
const SCHEMA_MARK: u8 = 0;
const SCHEMA_HEADER_LENGTH: usize = 5;

/// The bytes of a key or a value, told apart by how they can be shown.
#[derive(Debug, PartialEq, Eq)]
enum Content<'a> {
    Text(&'a str),
    /// Written by a serializer that keeps its schemas in a registry: Avro and
    /// Protobuf in their binary form, or JSON.
    WithSchema {
        schema: u32,
        payload: &'a [u8],
    },
    Binary(&'a [u8]),
}

impl<'a> Content<'a> {
    fn of(bytes: &'a [u8]) -> Self {
        if let Some(text) = readable_text(bytes) {
            return Content::Text(text);
        }
        if let Some((header, payload)) = bytes.split_at_checked(SCHEMA_HEADER_LENGTH)
            && let [SCHEMA_MARK, number @ ..] = header
            && let Ok(number) = <[u8; 4]>::try_from(number)
        {
            let schema = u32::from_be_bytes(number);
            // Registries number their schemas from 1, and a small number stored
            // in eight bytes would look like a schema 0.
            if schema > 0 {
                return Content::WithSchema { schema, payload };
            }
        }
        Content::Binary(bytes)
    }

    fn text(&self) -> Option<&'a str> {
        match self {
            Content::Text(text) => Some(*text),
            Content::WithSchema { payload, .. } => readable_text(payload),
            Content::Binary(_) => None,
        }
    }
}

impl std::fmt::Display for Content<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Content::Text(text) => formatter.write_str(text),
            Content::WithSchema { schema, payload } => {
                write!(formatter, "schema {schema}: ")?;
                match readable_text(payload) {
                    Some(text) => formatter.write_str(text),
                    None => formatter.write_str(&hexadecimal(payload)),
                }
            }
            Content::Binary(bytes) => formatter.write_str(&hexadecimal(bytes)),
        }
    }
}

/// Numbers in binary are often valid UTF-8 made of characters nobody writes.
fn readable_text(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?;
    let is_written = |character: char| {
        !character.is_control() || matches!(character, '\n' | '\r' | '\t' | '\u{1b}')
    };
    text.chars().all(is_written).then_some(text)
}

fn hexadecimal(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(HEXADECIMAL_MARK.len() + bytes.len() * 2);
    text.push_str(HEXADECIMAL_MARK);
    for byte in bytes {
        if write!(text, "{byte:02x}").is_err() {
            break;
        }
    }
    text
}

/// Whether a text may stand for bytes that are shown as numbers.
pub(crate) fn may_stand_for_bytes(text: &str) -> bool {
    text.starts_with(HEXADECIMAL_MARK) || text.starts_with("schema ")
}

pub(crate) fn time_text(milliseconds: i64) -> String {
    let seconds = milliseconds.div_euclid(1_000);
    let nanoseconds = (milliseconds.rem_euclid(1_000) * 1_000_000) as u32;
    format!(
        "{}Z",
        timestamp_text(seconds, nanoseconds, 3).replace(' ', "T")
    )
}

/// The headers as one JSON object. A name that was sent twice is there twice,
/// which a map would lose.
fn headers_text(message: &Message) -> Option<String> {
    if message.headers.is_empty() {
        return None;
    }
    let fields: Vec<String> = message
        .headers
        .iter()
        .map(|(name, value)| {
            let value = match value {
                Some(value) => Value::String(Content::of(value).to_string()),
                None => Value::Null,
            };
            format!("{}: {value}", Value::String(name.clone()))
        })
        .collect();
    Some(format!("{{{}}}", fields.join(", ")))
}

/// Follows a path into JSON. `a.b` is the field `a.b` where there is one, and
/// otherwise the field `b` of `a`; a number is a place in a list.
fn under_path<'a>(value: &'a Value, path: &[String]) -> Option<&'a Value> {
    let mut value = value;
    for step in path {
        value = match step_into(value, step) {
            Some(found) => found,
            None => step
                .split(['.', '[', ']'])
                .filter(|part| !part.is_empty())
                .try_fold(value, step_into)?,
        };
    }
    Some(value)
}

fn step_into<'a>(value: &'a Value, step: &str) -> Option<&'a Value> {
    match value {
        Value::Object(fields) => fields.get(step),
        Value::Array(items) => items.get(step.parse::<usize>().ok()?),
        _ => None,
    }
}

/// A message being tested and shown. The JSON in it is read once, however many
/// conditions and columns look into it.
pub(crate) struct Opened<'a> {
    message: &'a Message,
    key: OnceCell<Option<Value>>,
    value: OnceCell<Option<Value>>,
}

impl<'a> Opened<'a> {
    pub(crate) fn new(message: &'a Message) -> Self {
        Self {
            message,
            key: OnceCell::new(),
            value: OnceCell::new(),
        }
    }

    fn bytes(&self, part: Part) -> Option<&'a [u8]> {
        match part {
            Part::Key => self.message.key.as_deref(),
            Part::Value => self.message.value.as_deref(),
        }
    }

    fn json(&self, part: Part) -> Option<&Value> {
        let cell = match part {
            Part::Key => &self.key,
            Part::Value => &self.value,
        };
        cell.get_or_init(|| serde_json::from_str(Content::of(self.bytes(part)?).text()?).ok())
            .as_ref()
    }

    fn text(&self, field: &TextField) -> Option<String> {
        match field {
            TextField::Whole(part) => Some(Content::of(self.bytes(*part)?).to_string()),
            TextField::Json(part, path) => match under_path(self.json(*part)?, path)? {
                Value::Null => None,
                Value::String(text) => Some(text.clone()),
                other => Some(other.to_string()),
            },
            TextField::Headers => headers_text(self.message),
            // The last one is what the clients' own `lastHeader` returns.
            TextField::Header(name) => self
                .message
                .headers
                .iter()
                .rev()
                .find(|(found, _)| found == name)
                .and_then(|(_, value)| Some(Content::of(value.as_deref()?).to_string())),
        }
    }

    fn number(&self, field: NumberField) -> i64 {
        match field {
            NumberField::Partition => i64::from(self.message.partition),
            NumberField::Offset => self.message.offset,
            NumberField::Timestamp => self.message.timestamp,
        }
    }

    pub(crate) fn cell(&self, operand: &Operand) -> Option<String> {
        match operand {
            Operand::Number(NumberField::Timestamp) => {
                (self.message.timestamp >= 0).then(|| time_text(self.message.timestamp))
            }
            Operand::Number(field) => Some(self.number(*field).to_string()),
            Operand::Text(field) => self.text(field),
        }
    }

    pub(crate) fn passes(&self, conditions: &[Condition]) -> bool {
        conditions.iter().all(|condition| match condition {
            Condition::Number(field, test) => {
                let number = self.number(*field);
                // A message without a time has -1 there, and shows NULL.
                let is_known = *field != NumberField::Timestamp || number >= 0;
                is_known && test.accepts(number)
            }
            Condition::Text(field, test) => passes_text(self.text(field).as_deref(), test),
        })
    }
}

/// NULL passes no test but the one for NULL, as in SQL.
fn passes_text(text: Option<&str>, test: &TextTest) -> bool {
    let Some(text) = text else {
        return *test == TextTest::IsNull;
    };
    match test {
        TextTest::IsNull => false,
        TextTest::IsNotNull => true,
        TextTest::OneOf(texts) => texts.iter().any(|wanted| wanted == text),
        TextTest::NoneOf(texts) => !texts.iter().any(|unwanted| unwanted == text),
        TextTest::Compared(comparison, number) => text
            .trim()
            .parse::<f64>()
            .is_ok_and(|found| comparison.holds(found, *number)),
        TextTest::Like {
            pattern,
            ignores_case,
            negated,
        } => {
            let matches = if *ignores_case {
                is_like(&text.to_lowercase(), &pattern.to_lowercase())
            } else {
                is_like(text, pattern)
            };
            matches != *negated
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum PatternPart {
    AnyText,
    AnyCharacter,
    Character(char),
}

/// `%` is any text, `_` any character, and a backslash takes either as it is.
fn is_like(text: &str, pattern: &str) -> bool {
    let mut parts = Vec::new();
    let mut characters = pattern.chars();
    while let Some(character) = characters.next() {
        parts.push(match character {
            '%' => PatternPart::AnyText,
            '_' => PatternPart::AnyCharacter,
            '\\' => PatternPart::Character(characters.next().unwrap_or('\\')),
            other => PatternPart::Character(other),
        });
    }
    let text: Vec<char> = text.chars().collect();
    let mut in_text = 0;
    let mut in_pattern = 0;
    // Where to go on from when the text after the last `%` turns out not to match:
    // only the last one matters, so the work is bounded by the product of the two
    // lengths.
    let mut retry: Option<(usize, usize)> = None;
    while let Some(character) = text.get(in_text) {
        match parts.get(in_pattern) {
            Some(PatternPart::AnyText) => {
                in_pattern += 1;
                retry = Some((in_pattern, in_text));
            }
            Some(PatternPart::AnyCharacter) => {
                in_text += 1;
                in_pattern += 1;
            }
            Some(PatternPart::Character(wanted)) if wanted == character => {
                in_text += 1;
                in_pattern += 1;
            }
            _ => {
                let Some((after_any_text, begun_at)) = retry else {
                    return false;
                };
                in_pattern = after_any_text;
                in_text = begun_at + 1;
                retry = Some((after_any_text, in_text));
            }
        }
    }
    parts
        .get(in_pattern..)
        .unwrap_or_default()
        .iter()
        .all(|part| *part == PatternPart::AnyText)
}

/// Where the default partitioner of the Java client puts a key: murmur2 of its
/// bytes, without the sign.
pub(crate) fn default_partition(key: &[u8], partitions: i32) -> Option<i32> {
    ((murmur2(key) & 0x7fff_ffff) as i32).checked_rem(partitions)
}

fn murmur2(bytes: &[u8]) -> u32 {
    const SEED: u32 = 0x9747_b28c;
    const FACTOR: u32 = 0x5bd1_e995;
    const SHIFT: u32 = 24;
    let mut hash = SEED ^ bytes.len() as u32;
    let mut words = bytes.chunks_exact(4);
    for word in &mut words {
        let mut mixed = word
            .iter()
            .rev()
            .fold(0, |number: u32, byte| (number << 8) | u32::from(*byte))
            .wrapping_mul(FACTOR);
        mixed ^= mixed >> SHIFT;
        hash = hash.wrapping_mul(FACTOR) ^ mixed.wrapping_mul(FACTOR);
    }
    let rest = words.remainder();
    if !rest.is_empty() {
        for (position, byte) in rest.iter().enumerate() {
            hash ^= u32::from(*byte) << (8 * position);
        }
        hash = hash.wrapping_mul(FACTOR);
    }
    hash ^= hash >> 13;
    hash = hash.wrapping_mul(FACTOR);
    hash ^ (hash >> 15)
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::super::query::{Now, Select, Statement, parse};
    use super::super::records::tests::message;
    use super::*;

    fn with_value(value: &[u8]) -> Message {
        Message {
            value: Some(Bytes::copy_from_slice(value)),
            ..message(1, None, None)
        }
    }

    fn select(text: &str) -> Select {
        match parse(text, Now(0)) {
            Ok(Statement::Select(select)) => select,
            other => panic!("{text} was read as {other:?}"),
        }
    }

    fn passes(message: &Message, condition: &str) -> bool {
        let select = select(&format!("SELECT * FROM t WHERE {condition}"));
        Opened::new(message).passes(&select.conditions)
    }

    fn cells(message: &Message, columns: &str) -> Vec<Option<String>> {
        let opened = Opened::new(message);
        select(&format!("SELECT {columns} FROM t"))
            .columns
            .iter()
            .map(|column| opened.cell(&column.operand))
            .collect()
    }

    fn cell(message: &Message, column: &str) -> Option<String> {
        cells(message, column).remove(0)
    }

    /// The numbers of `UtilsTest.testMurmur2` in Kafka itself.
    #[test]
    fn a_key_is_hashed_as_the_java_client_does_it() {
        for (key, hash) in [
            ("21", -973_932_308),
            ("foobar", -790_332_482),
            ("a-little-bit-long-string", -985_981_536),
            ("a-little-bit-longer-string", -1_486_304_829),
            (
                "lkjh234lh9fiuh90y23oiuhsafujhadof229phr9h19h89h8",
                -58_897_971,
            ),
            ("abc", 479_470_107),
        ] {
            assert_eq!(murmur2(key.as_bytes()) as i32, hash, "{key}");
        }
    }

    #[test]
    fn a_key_goes_to_one_of_the_partitions() {
        assert_eq!(default_partition(b"abc", 10), Some(479_470_107 % 10));
        assert_eq!(
            default_partition(b"21", 7),
            Some((-973_932_308_i32 & 0x7fff_ffff) % 7)
        );
        assert_eq!(default_partition(b"abc", 0), None);
    }

    #[test]
    fn a_value_is_shown_by_what_it_is() {
        let cases: [(&[u8], &str); 8] = [
            (b"plain text", "plain text"),
            (b"", ""),
            ("{\"имя\": \"ü\"}\n".as_bytes(), "{\"имя\": \"ü\"}\n"),
            (&[0xff, 0x00, 0x1a], "0xff001a"),
            (&[0, 0, 0, 0, 0, 0, 0, 42], "0x000000000000002a"),
            (&[0, 0, 0, 1, 2, 0x06, 0x66], "schema 258: 0x0666"),
            (b"\0\0\0\0\x07{\"a\":1}", "schema 7: {\"a\":1}"),
            (&[0, 0, 0], "0x000000"),
        ];
        for (value, shown) in cases {
            assert_eq!(cell(&with_value(value), "value").as_deref(), Some(shown));
        }
        assert_eq!(cell(&message(1, Some("k"), None), "value"), None);
    }

    #[test]
    fn a_time_is_shown_in_utc_the_way_it_can_be_typed_back() {
        assert_eq!(time_text(1_611_871_777_123), "2021-01-28T22:09:37.123Z");
        let mut message = message(1, None, None);
        message.timestamp = 1_611_871_777_123;
        assert!(passes(&message, "timestamp = '2021-01-28T22:09:37.123Z'"));
        message.timestamp = -1;
        assert_eq!(cell(&message, "timestamp"), None);
        assert!(!passes(&message, "timestamp < 100"));
    }

    #[test]
    fn headers_keep_their_order_and_their_repetitions() {
        let mut message = message(1, None, None);
        assert_eq!(cell(&message, "headers"), None);
        assert!(passes(&message, "headers IS NULL"));
        message.headers = vec![
            ("a".to_string(), Some(Bytes::from_static(b"1"))),
            ("b\"".to_string(), None),
            ("a".to_string(), Some(Bytes::from_static(b"\xff"))),
        ];
        assert_eq!(
            cell(&message, "headers").as_deref(),
            Some(r#"{"a": "1", "b\"": null, "a": "0xff"}"#)
        );
        assert_eq!(cell(&message, "headers->>'a'").as_deref(), Some("0xff"));
        assert!(passes(&message, "headers->>'missing' IS NULL"));
        assert!(!passes(&message, "headers->>'a' = '1'"));
    }

    #[test]
    fn a_path_leads_into_json() {
        let value = r#"{"a": {"b": [10, {"c": "x"}], "n": null}, "a.b": "literal", "ok": true, "price": 12.50}"#;
        let message = with_value(value.as_bytes());
        for (path, found) in [
            ("value->>'a.b'", Some("literal")),
            ("value->'a'->>'b'", Some(r#"[10,{"c":"x"}]"#)),
            ("value->>'a.b[1].c'", Some("x")),
            ("value->>'a.b.0'", Some("10")),
            ("value->'a'->'b'->1->>'c'", Some("x")),
            ("value->>'ok'", Some("true")),
            ("value->>'a.n'", None),
            ("value->>'a.b.9'", None),
            ("value->>'missing'", None),
            ("key->>'a'", None),
        ] {
            assert_eq!(cell(&message, path).as_deref(), found, "{path}");
        }
        assert!(passes(&message, "value->>'price' > 12"));
        assert!(passes(&message, "value->>'price' = 12.5"));
        assert!(!passes(&message, "value->>'price' < 12.5"));
        assert!(passes(&message, "value->>'ok' = true"));
        assert!(!passes(&message, "value->>'a.b' > 1"));
        let with_schema = with_value(b"\0\0\0\0\x07{\"a\":1}");
        assert_eq!(cell(&with_schema, "value->>'a'").as_deref(), Some("1"));
        assert_eq!(cell(&with_value(b"not json"), "value->>'a'"), None);
    }

    #[test]
    fn null_passes_only_the_test_for_null() {
        let tombstone = message(1, Some("k"), None);
        assert!(passes(&tombstone, "value IS NULL"));
        for condition in [
            "value IS NOT NULL",
            "value = 'a'",
            "value <> 'a'",
            "value NOT IN ('a')",
            "value NOT LIKE 'a'",
            "value > 1",
        ] {
            assert!(!passes(&tombstone, condition), "{condition}");
        }
    }

    #[test]
    fn what_a_cell_shows_finds_its_message() {
        let mut message = with_value(b"x");
        message.key = Some(Bytes::from_static(&[0xff, 0x01]));
        assert!(passes(&message, "key = '0xff01'"));
        assert!(may_stand_for_bytes("0xff01"));
        assert!(!may_stand_for_bytes("user-1"));
    }

    #[test]
    fn like_matches_as_in_sql() {
        for (text, pattern, matches) in [
            ("", "", true),
            ("", "%", true),
            ("a", "", false),
            ("user-17", "user-%", true),
            ("user-17", "%17", true),
            ("user-17", "%r-1%", true),
            ("user-17", "user-__", true),
            ("user-17", "user-_", false),
            ("aXbXc", "a%b%c", true),
            ("aXbX", "a%b%c", false),
            ("100%", "100\\%", true),
            ("1000", "100\\%", false),
            ("a_b", "a\\_b", true),
            ("при вет", "при_вет", true),
            ("abababc", "%ababc", true),
            ("a\\", "a\\", true),
        ] {
            assert_eq!(is_like(text, pattern), matches, "{text} LIKE {pattern}");
        }
        assert!(passes(&with_value(b"Hello"), "value ILIKE 'hELL%'"));
        assert!(!passes(&with_value(b"Hello"), "value LIKE 'hELL%'"));
    }

    #[test]
    fn a_pattern_made_to_be_slow_is_not() {
        let text = "a".repeat(5_000);
        let pattern = "%a".repeat(40) + "b";
        assert!(!is_like(&text, &pattern));
    }
}
