use crate::schema::ColumnInfo;

/// A language the type of a table's row can be written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowLanguage {
    Go,
    Rust,
    Python,
    Java,
    TypeScript,
}

impl RowLanguage {
    pub const ALL: [RowLanguage; 5] = [
        RowLanguage::Go,
        RowLanguage::Rust,
        RowLanguage::Python,
        RowLanguage::Java,
        RowLanguage::TypeScript,
    ];

    pub fn label(self) -> &'static str {
        match self {
            RowLanguage::Go => "Go Struct",
            RowLanguage::Rust => "Rust Struct",
            RowLanguage::Python => "Python Dataclass",
            RowLanguage::Java => "Java Record",
            RowLanguage::TypeScript => "TypeScript Interface",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holds {
    Bool,
    Int16,
    Int32,
    Int64,
    UInt64,
    Float32,
    Float64,
    Decimal,
    Text,
    Bytes,
    Date,
    Time,
    Timestamp,
    TimestampWithZone,
    Json,
    Unknown,
}

/// What a column of this type holds, and whether the type itself says it may be empty,
/// as ClickHouse writes it.
fn holds(data_type: &str) -> (Holds, bool) {
    let lowered = data_type.trim().to_lowercase();
    let mut written = lowered.as_str();
    let mut may_be_empty = false;
    loop {
        let inner = |wrapper: &str| {
            written
                .strip_prefix(wrapper)
                .and_then(|rest| rest.strip_suffix(')'))
        };
        if let Some(inside) = inner("nullable(") {
            may_be_empty = true;
            written = inside;
        } else if let Some(inside) = inner("lowcardinality(") {
            written = inside;
        } else {
            break;
        }
    }
    if written.ends_with("[]") || written.starts_with("array") || written.starts_with('_') {
        return (Holds::Unknown, may_be_empty);
    }
    let is_unsigned = written.contains("unsigned");
    let (word, rest) = written
        .find(|character: char| !(character.is_alphanumeric() || character == '_'))
        .map_or((written, ""), |at| written.split_at(at));
    let held = match word {
        "bool" | "boolean" => Holds::Bool,
        "tinyint" if rest.starts_with("(1)") => Holds::Bool,
        "bit" if rest.is_empty() || rest.starts_with("(1)") => Holds::Bool,
        "tinyint" | "smallint" | "int2" | "smallserial" => match is_unsigned {
            true => Holds::Int32,
            false => Holds::Int16,
        },
        "int" | "integer" | "int4" | "serial" | "mediumint" | "int32" | "uint16" => {
            match is_unsigned {
                true => Holds::Int64,
                false => Holds::Int32,
            }
        }
        // Eight bytes in PostgreSQL and eight bits in ClickHouse: the wider one holds both.
        "bigint" | "int8" | "bigserial" | "int64" | "uint32" => match is_unsigned {
            true => Holds::UInt64,
            false => Holds::Int64,
        },
        "int16" | "uint8" => Holds::Int16,
        "uint64" => Holds::UInt64,
        "real" | "float4" | "float32" => Holds::Float32,
        "float" | "double" | "float8" | "float64" => Holds::Float64,
        "decimal" | "numeric" | "number" | "money" | "decimal32" | "decimal64" | "decimal128" => {
            Holds::Decimal
        }
        "char" | "varchar" | "varchar2" | "nvarchar" | "nvarchar2" | "nchar" | "bpchar"
        | "character" | "text" | "tinytext" | "mediumtext" | "longtext" | "clob" | "nclob"
        | "string" | "fixedstring" | "enum" | "enum8" | "enum16" | "set" | "uuid"
        | "uniqueidentifier" | "inet" | "citext" | "name" => Holds::Text,
        "blob" | "tinyblob" | "mediumblob" | "longblob" | "binary" | "varbinary" | "bytea"
        | "bytes" | "raw" => Holds::Bytes,
        "date" | "date32" => Holds::Date,
        "time" | "timetz" => Holds::Time,
        "timestamptz" | "datetimeoffset" => Holds::TimestampWithZone,
        "timestamp" if rest.contains("with time zone") => Holds::TimestampWithZone,
        "timestamp" | "datetime" | "datetime2" | "datetime64" | "smalldatetime" => Holds::Timestamp,
        "json" | "jsonb" | "variant" | "super" => Holds::Json,
        _ => Holds::Unknown,
    };
    (held, may_be_empty)
}

fn go_type(held: Holds) -> &'static str {
    match held {
        Holds::Bool => "bool",
        Holds::Int16 => "int16",
        Holds::Int32 => "int32",
        Holds::Int64 => "int64",
        Holds::UInt64 => "uint64",
        Holds::Float32 => "float32",
        Holds::Float64 => "float64",
        Holds::Decimal | Holds::Text | Holds::Time => "string",
        Holds::Bytes => "[]byte",
        Holds::Date | Holds::Timestamp | Holds::TimestampWithZone => "time.Time",
        Holds::Json => "json.RawMessage",
        Holds::Unknown => "any",
    }
}

fn rust_type(held: Holds) -> &'static str {
    match held {
        Holds::Bool => "bool",
        Holds::Int16 => "i16",
        Holds::Int32 => "i32",
        Holds::Int64 => "i64",
        Holds::UInt64 => "u64",
        Holds::Float32 => "f32",
        Holds::Float64 => "f64",
        Holds::Decimal | Holds::Text | Holds::Unknown => "String",
        Holds::Bytes => "Vec<u8>",
        Holds::Date => "chrono::NaiveDate",
        Holds::Time => "chrono::NaiveTime",
        Holds::Timestamp => "chrono::NaiveDateTime",
        Holds::TimestampWithZone => "chrono::DateTime<chrono::Utc>",
        Holds::Json => "serde_json::Value",
    }
}

fn python_type(held: Holds) -> &'static str {
    match held {
        Holds::Bool => "bool",
        Holds::Int16 | Holds::Int32 | Holds::Int64 | Holds::UInt64 => "int",
        Holds::Float32 | Holds::Float64 => "float",
        Holds::Decimal => "Decimal",
        Holds::Text => "str",
        Holds::Bytes => "bytes",
        Holds::Date => "date",
        Holds::Time => "time",
        Holds::Timestamp | Holds::TimestampWithZone => "datetime",
        Holds::Json | Holds::Unknown => "Any",
    }
}

fn java_type(held: Holds, may_be_empty: bool) -> &'static str {
    match (held, may_be_empty) {
        (Holds::Bool, false) => "boolean",
        (Holds::Bool, true) => "Boolean",
        (Holds::Int16, false) => "short",
        (Holds::Int16, true) => "Short",
        (Holds::Int32, false) => "int",
        (Holds::Int32, true) => "Integer",
        (Holds::Int64, false) => "long",
        (Holds::Int64, true) => "Long",
        (Holds::UInt64, _) => "BigInteger",
        (Holds::Float32, false) => "float",
        (Holds::Float32, true) => "Float",
        (Holds::Float64, false) => "double",
        (Holds::Float64, true) => "Double",
        (Holds::Decimal, _) => "BigDecimal",
        (Holds::Text | Holds::Json, _) => "String",
        (Holds::Bytes, _) => "byte[]",
        (Holds::Date, _) => "LocalDate",
        (Holds::Time, _) => "LocalTime",
        (Holds::Timestamp, _) => "LocalDateTime",
        (Holds::TimestampWithZone, _) => "OffsetDateTime",
        (Holds::Unknown, _) => "Object",
    }
}

fn typescript_type(held: Holds) -> &'static str {
    match held {
        Holds::Bool => "boolean",
        Holds::Int16 | Holds::Int32 | Holds::Float32 | Holds::Float64 => "number",
        // More digits than a number of JavaScript keeps, so drivers give text.
        Holds::Int64 | Holds::UInt64 | Holds::Decimal => "string",
        Holds::Text | Holds::Time => "string",
        Holds::Bytes => "Uint8Array",
        Holds::Date | Holds::Timestamp | Holds::TimestampWithZone => "Date",
        Holds::Json | Holds::Unknown => "unknown",
    }
}

fn words_of(name: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut before_is_lower = false;
    for character in name.chars() {
        if !character.is_alphanumeric() {
            before_is_lower = false;
            words.push(String::new());
            continue;
        }
        if words.is_empty() || (character.is_uppercase() && before_is_lower) {
            words.push(String::new());
        }
        before_is_lower = character.is_lowercase() || character.is_numeric();
        if let Some(word) = words.last_mut() {
            word.extend(character.to_lowercase());
        }
    }
    words.retain(|word| !word.is_empty());
    if words.is_empty() {
        words.push("column".to_string());
    }
    words
}

fn one_of(mut words: Vec<String>) -> Vec<String> {
    if let Some(last) = words.last_mut() {
        if let Some(stem) = last.strip_suffix("ies").filter(|stem| stem.len() > 1) {
            *last = format!("{stem}y");
        } else if ["sses", "xes", "ches", "shes"]
            .iter()
            .any(|ending| last.ends_with(ending))
        {
            last.truncate(last.len() - 2);
        } else if last.len() > 2
            && last.ends_with('s')
            && !["ss", "us", "is", "news"]
                .iter()
                .any(|ending| last.ends_with(ending))
        {
            last.pop();
        }
    }
    words
}

/// Go writes these whole in capitals.
const GO_INITIALISMS: [&str; 16] = [
    "api", "db", "dns", "html", "http", "https", "id", "ip", "json", "sql", "ui", "uri", "url",
    "utc", "uuid", "xml",
];

fn capitalized(word: &str) -> String {
    let mut characters = word.chars();
    characters
        .next()
        .map(|first| first.to_uppercase().chain(characters).collect())
        .unwrap_or_default()
}

fn pascal(words: &[String], language: RowLanguage) -> String {
    let joined: String = words
        .iter()
        .map(|word| match language {
            RowLanguage::Go if GO_INITIALISMS.contains(&word.as_str()) => word.to_uppercase(),
            _ => capitalized(word),
        })
        .collect();
    not_from_a_digit(joined, language)
}

fn not_from_a_digit(name: String, language: RowLanguage) -> String {
    if !name.starts_with(|first: char| first.is_ascii_digit()) {
        return name;
    }
    match language {
        RowLanguage::Go => format!("N{name}"),
        _ => format!("_{name}"),
    }
}

const RUST_KEYWORDS: [&str; 14] = [
    "type", "match", "ref", "use", "where", "move", "in", "for", "loop", "impl", "fn", "mod",
    "enum", "struct",
];
const PYTHON_KEYWORDS: [&str; 14] = [
    "from", "not", "class", "def", "import", "in", "is", "global", "lambda", "pass", "return",
    "with", "as", "for",
];
const JAVA_KEYWORDS: [&str; 14] = [
    "class",
    "default",
    "package",
    "public",
    "private",
    "int",
    "long",
    "new",
    "switch",
    "case",
    "abstract",
    "final",
    "import",
    "interface",
];

fn field_name(column: &str, language: RowLanguage) -> String {
    let words = words_of(column);
    let snake = || not_from_a_digit(words.join("_"), language);
    match language {
        RowLanguage::Go => pascal(&words, language),
        RowLanguage::Rust => match snake() {
            name if RUST_KEYWORDS.contains(&name.as_str()) => format!("r#{name}"),
            name => name,
        },
        RowLanguage::Python => match snake() {
            name if PYTHON_KEYWORDS.contains(&name.as_str()) => format!("{name}_"),
            name => name,
        },
        RowLanguage::Java => {
            let mut name = words.first().cloned().unwrap_or_default();
            name.extend(words.iter().skip(1).map(|word| capitalized(word)));
            match not_from_a_digit(name, language) {
                name if JAVA_KEYWORDS.contains(&name.as_str()) => format!("{name}_"),
                name => name,
            }
        }
        // An interface describes the row as the driver gives it, under its own names.
        RowLanguage::TypeScript => {
            let is_a_name = column
                .chars()
                .all(|character| character.is_alphanumeric() || character == '_')
                && !column.starts_with(|first: char| first.is_ascii_digit());
            match is_a_name {
                true => column.to_string(),
                false => format!("{column:?}"),
            }
        }
    }
}

/// The declaration of a type for one row of `table`.
pub fn row_type(table: &str, columns: &[ColumnInfo], language: RowLanguage) -> String {
    let name = pascal(&one_of(words_of(table)), language);
    let fields: Vec<(&ColumnInfo, String, Holds, bool)> = columns
        .iter()
        .map(|column| {
            let (held, says_so_itself) = holds(&column.data_type);
            (
                column,
                field_name(&column.name, language),
                held,
                column.is_nullable || says_so_itself,
            )
        })
        .collect();
    let mut lines = Vec::new();
    match language {
        RowLanguage::Go => {
            let typed: Vec<(String, String, &str)> = fields
                .iter()
                .map(|(column, field, held, may_be_empty)| {
                    let written = go_type(*held);
                    let is_nil_itself = matches!(held, Holds::Bytes | Holds::Json | Holds::Unknown);
                    let pointer = if *may_be_empty && !is_nil_itself {
                        "*"
                    } else {
                        ""
                    };
                    (
                        field.clone(),
                        format!("{pointer}{written}"),
                        column.name.as_str(),
                    )
                })
                .collect();
            let widest = |lengths: Vec<usize>| lengths.into_iter().max().unwrap_or(0);
            let names = widest(typed.iter().map(|one| one.0.chars().count()).collect());
            let types = widest(typed.iter().map(|one| one.1.chars().count()).collect());
            lines.push(format!("type {name} struct {{"));
            lines.extend(typed.iter().map(|(field, written, column)| {
                format!("\t{field:names$} {written:types$} `db:\"{column}\" json:\"{column}\"`")
            }));
            lines.push("}".to_string());
        }
        RowLanguage::Rust => {
            lines.push("#[derive(Debug, Clone)]".to_string());
            lines.push(format!("pub struct {name} {{"));
            lines.extend(fields.iter().map(|(_, field, held, may_be_empty)| {
                let written = rust_type(*held);
                match may_be_empty {
                    true => format!("    pub {field}: Option<{written}>,"),
                    false => format!("    pub {field}: {written},"),
                }
            }));
            lines.push("}".to_string());
        }
        RowLanguage::Python => {
            lines.push("@dataclass".to_string());
            lines.push(format!("class {name}:"));
            lines.extend(fields.iter().map(|(_, field, held, may_be_empty)| {
                let written = python_type(*held);
                match may_be_empty {
                    true => format!("    {field}: {written} | None"),
                    false => format!("    {field}: {written}"),
                }
            }));
            if fields.is_empty() {
                lines.push("    pass".to_string());
            }
        }
        RowLanguage::Java => {
            let parts: Vec<String> = fields
                .iter()
                .map(|(_, field, held, may_be_empty)| {
                    format!("    {} {field}", java_type(*held, *may_be_empty))
                })
                .collect();
            lines.push(format!("public record {name}("));
            lines.push(parts.join(",\n"));
            lines.push(") {}".to_string());
        }
        RowLanguage::TypeScript => {
            lines.push(format!("export interface {name} {{"));
            lines.extend(fields.iter().map(|(_, field, held, may_be_empty)| {
                let written = typescript_type(*held);
                match may_be_empty {
                    true => format!("  {field}: {written} | null;"),
                    false => format!("  {field}: {written};"),
                }
            }));
            lines.push("}".to_string());
        }
    }
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, data_type: &str, is_nullable: bool) -> ColumnInfo {
        ColumnInfo {
            name: name.to_string(),
            data_type: data_type.to_string(),
            is_nullable,
            column_key: None,
            default_value: None,
            extra: String::new(),
        }
    }

    fn orders() -> Vec<ColumnInfo> {
        vec![
            column("id", "bigint unsigned", false),
            column("customer_id", "int(11)", true),
            column("is_paid", "tinyint(1)", false),
            column("total", "decimal(10,2)", false),
            column("type", "varchar(20)", false),
            column("created_at", "timestamp", true),
            column("notes", "json", true),
        ]
    }

    #[test]
    fn a_row_of_a_table_is_written_in_every_language() {
        assert_eq!(
            row_type("orders", &orders(), RowLanguage::Go),
            "type Order struct {\n\
             \tID         uint64          `db:\"id\" json:\"id\"`\n\
             \tCustomerID *int32          `db:\"customer_id\" json:\"customer_id\"`\n\
             \tIsPaid     bool            `db:\"is_paid\" json:\"is_paid\"`\n\
             \tTotal      string          `db:\"total\" json:\"total\"`\n\
             \tType       string          `db:\"type\" json:\"type\"`\n\
             \tCreatedAt  *time.Time      `db:\"created_at\" json:\"created_at\"`\n\
             \tNotes      json.RawMessage `db:\"notes\" json:\"notes\"`\n}\n"
        );
        assert_eq!(
            row_type("orders", &orders(), RowLanguage::Rust),
            "#[derive(Debug, Clone)]\npub struct Order {\n    pub id: u64,\n    \
             pub customer_id: Option<i32>,\n    pub is_paid: bool,\n    pub total: String,\n    \
             pub r#type: String,\n    pub created_at: Option<chrono::NaiveDateTime>,\n    \
             pub notes: Option<serde_json::Value>,\n}\n"
        );
        assert_eq!(
            row_type("orders", &orders(), RowLanguage::Python),
            "@dataclass\nclass Order:\n    id: int\n    customer_id: int | None\n    \
             is_paid: bool\n    total: Decimal\n    type: str\n    created_at: datetime | None\n    \
             notes: Any | None\n"
        );
        assert_eq!(
            row_type("orders", &orders(), RowLanguage::Java),
            "public record Order(\n    BigInteger id,\n    Integer customerId,\n    \
             boolean isPaid,\n    BigDecimal total,\n    String type,\n    \
             LocalDateTime createdAt,\n    String notes\n) {}\n"
        );
        assert_eq!(
            row_type("orders", &orders(), RowLanguage::TypeScript),
            "export interface Order {\n  id: string;\n  customer_id: number | null;\n  \
             is_paid: boolean;\n  total: string;\n  type: string;\n  created_at: Date | null;\n  \
             notes: unknown | null;\n}\n"
        );
    }

    #[test]
    fn a_type_is_told_through_what_is_written_around_it() {
        for (data_type, expected) in [
            ("Nullable(Int64)", (Holds::Int64, true)),
            ("LowCardinality(Nullable(String))", (Holds::Text, true)),
            ("DateTime64(3, 'UTC')", (Holds::Timestamp, false)),
            (
                "timestamp with time zone",
                (Holds::TimestampWithZone, false),
            ),
            ("timestamp(6) without time zone", (Holds::Timestamp, false)),
            ("character varying(20)", (Holds::Text, false)),
            ("double precision", (Holds::Float64, false)),
            ("smallint unsigned", (Holds::Int32, false)),
            ("smallint", (Holds::Int16, false)),
            ("tinyint(4)", (Holds::Int16, false)),
            ("integer[]", (Holds::Unknown, false)),
            ("Array(String)", (Holds::Unknown, false)),
            ("geometry", (Holds::Unknown, false)),
        ] {
            assert_eq!(holds(data_type), expected, "{data_type}");
        }
    }

    #[test]
    fn names_that_the_language_would_refuse_are_changed() {
        for (table, expected) in [
            ("order_items", "OrderItem"),
            ("categories", "Category"),
            ("addresses", "Address"),
            ("order_status", "OrderStatus"),
            ("UserProfiles", "UserProfile"),
            ("news", "News"),
            ("api_urls", "APIURL"),
            ("2024_sales", "N2024Sale"),
            ("!!", "Column"),
        ] {
            let written = row_type(table, &[], RowLanguage::Go);
            assert_eq!(
                written,
                format!("type {expected} struct {{\n}}\n"),
                "{table}"
            );
        }
        assert_eq!(field_name("1st", RowLanguage::Rust), "_1st");
        assert_eq!(field_name("from", RowLanguage::Python), "from_");
        assert_eq!(field_name("default", RowLanguage::Java), "default_");
        assert_eq!(
            field_name("total sum", RowLanguage::TypeScript),
            "\"total sum\""
        );
        assert_eq!(field_name("userId", RowLanguage::Rust), "user_id");
    }
}
