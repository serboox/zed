use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::{LazyLock, OnceLock};

use anyhow::Context as _;
use util::ResultExt as _;

/// One language the index can read: the grammar that parses it, the query that
/// finds its definitions, and the file names it claims.
pub struct Readable {
    pub name: String,
    pub grammar: tree_sitter::Language,
    pub outline: tree_sitter::Query,
    pub suffixes: Vec<String>,
    /// What the language claims by a file's first line rather than by its name.
    /// A shell script is usually called `bootstrap`, not `bootstrap.sh`, and
    /// says what it is on the line the kernel reads.
    pub first_line: Option<regex::Regex>,
}

/// Which language claims each file suffix the editor ships a grammar for.
///
/// Every embedded language, not only those with an outline query: the inventory
/// records what a file *is* before anything looks inside it, and a language
/// without a query today may have one tomorrow.
pub fn by_suffix() -> HashMap<String, String> {
    let mut claimed = HashMap::new();
    for name in grammars::embedded_languages() {
        for suffix in grammars::load_config(&name)
            .matcher
            .path_suffixes
            .iter()
            .map(ToString::to_string)
        {
            // First claim wins, and the languages come back in a stable order,
            // so which one that is does not change between runs.
            claimed.entry(suffix).or_insert_with(|| name.clone());
        }
    }
    claimed
}

/// What claims a file name by its suffix.
///
/// The dot is part of the test, not decoration: matching a bare suffix makes
/// every `.txt` a Perl file, because Perl claims `t` for its test scripts and
/// `notes.txt` ends with a `t`. A whole file name may also be the suffix --
/// `go.mod` is claimed that way.
///
/// Looked up rather than compared with every suffix there is, since it is asked
/// of every file of a project: the longest part of the name first.
fn claimed_by<'a, Claimant>(
    name: &str,
    claimant_of: impl Fn(&str) -> Option<&'a Claimant>,
) -> Option<&'a Claimant> {
    std::iter::once(name)
        .chain(
            name.match_indices('.')
                .filter_map(|(at, dot)| name.get(at + dot.len()..)),
        )
        .find_map(claimant_of)
}

/// The language a file name belongs to, by the longest suffix that fits -- so
/// `.d.ts` wins over `.ts` where two languages claim both.
pub fn of_file<'a>(name: &str, by_suffix: &'a HashMap<String, String>) -> Option<&'a str> {
    claimed_by(name, |suffix| by_suffix.get(suffix)).map(String::as_str)
}

/// The language that claims the file at `path` by its name, out of every
/// language the editor ships.
pub fn claiming(path: &str) -> Option<&'static str> {
    static CLAIMED: OnceLock<HashMap<String, String>> = OnceLock::new();
    let name = path.rsplit('/').next().unwrap_or(path);
    of_file(name, CLAIMED.get_or_init(by_suffix))
}

/// Which of these languages claims each file suffix.
///
/// Over a chosen set rather than over everything the editor ships, because a
/// pass that only has grammars for some languages must not claim a file it
/// cannot then read.
pub fn suffixes_of(languages: &[Readable]) -> HashMap<&str, usize> {
    let mut claimed = HashMap::new();
    for (at, language) in languages.iter().enumerate() {
        for suffix in &language.suffixes {
            claimed.insert(suffix.as_str(), at);
        }
    }
    claimed
}

/// Which of them claims a file by what its first line says, for a file whose
/// name claims nothing.
///
/// This repository holds seventy-two shell scripts with no suffix at all --
/// five times as many as the ones ending in `.sh` -- and every one of them
/// opens with the line the kernel reads. The editor already decides what such
/// a file is this way; the index asking the same question of the same pattern
/// is what keeps the two from disagreeing about what a file is.
///
/// The name is asked first everywhere this is used, so a first line can only
/// ever settle a file nothing else claimed.
/// The longest match wins, and the earlier language wins a tie. These patterns
/// do overlap: `#!/usr/bin/env node` is claimed by both JavaScript and
/// TypeScript, at the same length, and the languages come back in a stable
/// order, so which one that is does not change between runs.
///
/// The editor scores every first-line match the same and takes whichever
/// language it reaches first. Matching on length as well costs nothing and
/// cannot pick a worse answer than that, and here a wrong answer is worth more
/// than the wrong colours it costs the editor: it parses the file with the
/// wrong grammar and records whatever that produces as the project's symbols.
pub fn claimant_by_first_line(first_line: &str, languages: &[Readable]) -> Option<usize> {
    longest_first_line(
        first_line,
        languages
            .iter()
            .map(|language| language.first_line.as_ref()),
    )
}

fn longest_first_line<'a>(
    first_line: &str,
    patterns: impl Iterator<Item = Option<&'a regex::Regex>>,
) -> Option<usize> {
    patterns
        .enumerate()
        .filter_map(|(at, pattern)| Some((at, pattern?.find(first_line)?.len())))
        // `max_by_key` keeps the last of equal keys, so the position is part of
        // the key, reversed, to keep the first instead.
        .max_by_key(|(at, length)| (*length, std::cmp::Reverse(*at)))
        .map(|(at, _)| at)
}

/// The first line of a file, for the first-line rule -- and nothing more of it.
///
/// Bounded on purpose: this runs for every file in the tree that no suffix
/// claimed, and a file with no newline in it may be a gigabyte of one line.
/// A file that is not text simply does not match, which is the right answer.
pub fn first_line_of(path: &std::path::Path) -> Option<String> {
    use std::io::Read as _;
    const ENOUGH_FOR_A_SHEBANG: usize = 256;
    let mut opened = std::fs::File::open(path).ok()?;
    let mut head = [0u8; ENOUGH_FOR_A_SHEBANG];
    let read = opened.read(&mut head).ok()?;
    let text = std::str::from_utf8(&head[..read]).ok()?;
    Some(text.lines().next()?.to_string())
}

/// Which of them claims a file name, by the longest suffix that fits -- so
/// `.d.ts` wins over `.ts` where two languages claim both.
pub fn claimant(name: &str, claimed: &HashMap<&str, usize>) -> Option<usize> {
    claimed_by(name, |suffix| claimed.get(suffix)).copied()
}

/// Every language the editor ships that already has an outline query, which is
/// the set the index plan starts from.
///
/// Worked out from the languages rather than from the grammars: a language may
/// borrow another's grammar -- JavaScript is parsed by the TSX one -- so walking
/// the grammars would silently leave such a language out of every number.
///
/// A query that does not compile is left out and named, rather than bringing the
/// whole thing down: what is wanted is a measurement of what there is.
/// One grammar by name, without compiling any query.
///
/// [`readable`] builds every outline query the editor ships, which costs more
/// than a question asked while a reader holds a modifier key down. A caller
/// that only needs to parse a file wants this one.
pub fn grammar_named(name: &str) -> Option<tree_sitter::Language> {
    grammars::native_grammars()
        .into_iter()
        .find(|(named, _)| *named == name)
        .map(|(_, grammar)| grammar)
}

/// The grammar the files of a language are parsed by, which is not always one
/// of its own name.
pub fn grammar_parsing(language: &str) -> Option<tree_sitter::Language> {
    grammar_named(match language {
        "javascript" => "tsx",
        _ => language,
    })
}

/// Parses the text of a file. Every place of the tree is a place of `contents`.
pub fn parsed(
    parser: &mut tree_sitter::Parser,
    language: &str,
    contents: &[u8],
) -> Option<tree_sitter::Tree> {
    let left_out = match language {
        "rust" => constness_left_out(contents),
        _ => macros_left_out(language, contents),
    };
    let mut text = Cow::Borrowed(contents);
    for range in left_out {
        if let Some(letters) = text.to_mut().get_mut(range) {
            for letter in letters.iter_mut().filter(|letter| **letter != b'\n') {
                *letter = b' ';
            }
        }
    }
    parser.parse(text, None)
}

/// What a Rust text says of traits that hold in constants, as `const trait`, `const impl`
/// and `[const] Clone` do, and of who may implement one, in order.
///
/// The grammar knows none of that and takes such a trait for a constant called `trait`,
/// and half of what the Rust library declares is written that way.
fn constness_left_out(contents: &[u8]) -> Vec<Range<usize>> {
    static WRITTEN: LazyLock<Option<regex::bytes::Regex>> = LazyLock::new(|| {
        let before_an_item = r"\b(const)\s+(?:(?:unsafe|auto)\s+)*(?:trait|impl)\b";
        let in_a_bound = r"(\[const\]|~const)\s+[A-Za-z_:]";
        let who_may_implement = r"\bpub\s+(impl\([^()\n]*\))\s";
        regex::bytes::Regex::new(&format!(
            "(?-u){before_an_item}|{in_a_bound}|{who_may_implement}"
        ))
        .log_err()
    });
    let Some(pattern) = WRITTEN.as_ref() else {
        return Vec::new();
    };
    pattern
        .captures_iter(contents)
        .filter_map(|captures| captures.iter().skip(1).flatten().next())
        .map(|left_out| left_out.range())
        .collect()
}

/// The macros of a C or C++ text that decorate a declaration, as in
/// `class EXPORTED Shelf {`, in order.
///
/// The grammar knows of no preprocessor and reads that line as a function
/// called `Shelf`, so it is given the text without them.
pub(crate) fn macros_left_out(language: &str, contents: &[u8]) -> Vec<Range<usize>> {
    const A_MACRO: &str = r"[A-Z_][A-Z0-9_]+(?:\([^()\n]*\))?";
    static BEFORE_WHAT_THEY_DECORATE: LazyLock<Vec<regex::bytes::Regex>> = LazyLock::new(|| {
        [
            // `struct FOO bar;` declares a variable, so for a struct a body has
            // to follow.
            format!(
                r"(?-u)\b(?:class|struct|union|enum(?:\s+(?:class|struct))?)\s+((?:{A_MACRO}\s+)+)[A-Za-z_]\w*(?:\s*<[^;{{}}]*>)?\s*(?:final\s*)?(?::[^;{{}}]*)?\{{"
            ),
            format!(r"(?-u)\bclass\s+((?:{A_MACRO}\s+)+)[A-Za-z_]\w*\s*;"),
            format!(r"(?-u)\bnamespace\s+[\w:]+\s+({A_MACRO})\s*\{{"),
            // `EXPORTED void sweep(`, where one word more than a type and a name
            // stands before the bracket.
            format!(
                r"(?m-u)^[ \t]*((?:{A_MACRO}[ \t]+)+)(?:(?:inline|static|constexpr|const|virtual|explicit|extern|unsigned|signed|struct|enum|class)\s+)*[A-Za-z_][\w:]*(?:<[^;{{}}()\n]*>)?(?:[ \t]+|[ \t]*[*&]+[ \t]*)(?:\(\s*\*\s*)?[A-Za-z_~][\w:]*\s*\)?\s*\("
            ),
        ]
        .iter()
        .filter_map(|pattern| regex::bytes::Regex::new(pattern).log_err())
        .collect()
    });
    static ON_A_LINE_OF_THEIR_OWN: LazyLock<Option<regex::bytes::Regex>> = LazyLock::new(|| {
        regex::bytes::Regex::new(r"(?m-u)^([A-Z_][A-Z0-9_]{2,})[ \t]*(?://.*)?\r?$").log_err()
    });

    if !matches!(language, "c" | "cpp") {
        return Vec::new();
    }
    let mut found: Vec<Range<usize>> = BEFORE_WHAT_THEY_DECORATE
        .iter()
        .flat_map(|pattern| pattern.captures_iter(contents))
        .filter_map(|captures| captures.get(1).map(|macros| macros.range()))
        .collect();
    if let Some(pattern) = ON_A_LINE_OF_THEIR_OWN.as_ref() {
        found.extend(
            pattern
                .captures_iter(contents)
                .filter_map(|captures| captures.get(1).map(|macros| macros.range()))
                .filter(|range| stands_between_declarations(contents, range)),
        );
    }
    found.sort_by_key(|range| (range.start, range.end));
    found.dedup_by(|later, earlier| {
        let is_a_part = later.start < earlier.end;
        if is_a_part {
            earlier.end = earlier.end.max(later.end);
        }
        is_a_part
    });
    found
}

/// Whether a name on a line of its own is a statement to the preprocessor and
/// not, say, the last constant of an enum.
fn stands_between_declarations(contents: &[u8], name: &Range<usize>) -> bool {
    let before = contents
        .get(..name.start)
        .unwrap_or_default()
        .trim_ascii_end();
    let after = contents
        .get(name.end..)
        .unwrap_or_default()
        .trim_ascii_start();
    let line_starts_at = before
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    let line = before
        .get(line_starts_at..)
        .unwrap_or_default()
        .trim_ascii();
    if before.is_empty() || matches!(before.last(), Some(b';' | b'}')) {
        return true;
    }
    let follows_a_line_that_ends = line.starts_with(b"#") && !line.ends_with(b"\\")
        || line.starts_with(b"//")
        || line.ends_with(b"*/")
        || line.ends_with(b"{");
    follows_a_line_that_ends && !after.starts_with(b"}")
}

pub fn readable() -> (Vec<Readable>, Vec<String>) {
    let grammars: HashMap<String, tree_sitter::Language> = grammars::native_grammars()
        .into_iter()
        .map(|(name, grammar)| (name.to_string(), grammar))
        .collect();

    let mut readable = Vec::new();
    let mut refused = Vec::new();
    for name in grammars::embedded_languages() {
        match read_as(&name, &grammars) {
            Some(Ok(language)) => readable.push(language),
            Some(Err(trouble)) => refused.push(format!("{name}: {trouble}")),
            None => {}
        }
    }
    (readable, refused)
}

/// One of the languages [`readable`] gives, compiled once for as long as the
/// process lives.
pub(crate) fn readable_named(name: &str) -> anyhow::Result<&'static Readable> {
    let languages = Shipped::languages();
    let at = languages
        .named(name)
        .with_context(|| format!("{name} has no outline query"))?;
    languages
        .compiled(at)
        .with_context(|| format!("the outline query of {name} does not compile"))
}

/// Every language [`readable`] gives, known by what its configuration says and
/// compiled only when a file of it is really read: most passes read no file at
/// all, and most projects are of a few languages.
pub(crate) struct Shipped {
    languages: Vec<ShippedLanguage>,
    by_suffix: HashMap<String, usize>,
    written: String,
}

struct ShippedLanguage {
    name: String,
    first_line: Option<regex::Regex>,
    compiled: OnceLock<Option<Readable>>,
}

impl Shipped {
    pub(crate) fn languages() -> &'static Self {
        static SHIPPED: LazyLock<Shipped> = LazyLock::new(Shipped::load);
        &SHIPPED
    }

    fn load() -> Self {
        let mut languages = Vec::new();
        let mut by_suffix = HashMap::new();
        let mut written = String::new();
        for name in grammars::embedded_languages() {
            let Some(outline) = grammars::load_queries(&name).outline else {
                continue;
            };
            let matcher = grammars::load_config(&name).matcher;
            written.push_str(&format!(
                "{name}\n{:?}\n{:?}\n{outline}\n{}\n",
                matcher.path_suffixes,
                matcher
                    .first_line_pattern
                    .as_ref()
                    .map(regex::Regex::as_str),
                crate::per_language::references_query(&name).unwrap_or_default(),
            ));
            for suffix in &matcher.path_suffixes {
                by_suffix.insert(suffix.to_string(), languages.len());
            }
            languages.push(ShippedLanguage {
                name,
                first_line: matcher.first_line_pattern.clone(),
                compiled: OnceLock::new(),
            });
        }
        Self {
            languages,
            by_suffix,
            written,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.languages.is_empty()
    }

    /// Everything about these languages that is written rather than compiled
    /// into the program. A development build reads it from the checkout.
    pub(crate) fn written(&self) -> &str {
        &self.written
    }

    fn named(&self, name: &str) -> Option<usize> {
        self.languages
            .iter()
            .position(|language| language.name == name)
    }

    /// Which of them a file is of, by its name and else by its first line.
    pub(crate) fn language_of(&self, path: &std::path::Path) -> Option<usize> {
        let name = path.file_name()?.to_str()?;
        if let Some(at) = claimed_by(name, |suffix| self.by_suffix.get(suffix)) {
            return Some(*at);
        }
        longest_first_line(
            &first_line_of(path)?,
            self.languages
                .iter()
                .map(|language| language.first_line.as_ref()),
        )
    }

    pub(crate) fn compiled(&self, at: usize) -> Option<&Readable> {
        let language = self.languages.get(at)?;
        language
            .compiled
            .get_or_init(|| {
                let grammars: HashMap<String, tree_sitter::Language> = grammars::native_grammars()
                    .into_iter()
                    .map(|(name, grammar)| (name.to_string(), grammar))
                    .collect();
                match read_as(&language.name, &grammars)? {
                    Ok(readable) => Some(readable),
                    Err(trouble) => {
                        log::warn!(
                            "files of {} are left out of the index -- {trouble}",
                            language.name
                        );
                        None
                    }
                }
            })
            .as_ref()
    }
}

/// `None` for a language with no outline query.
fn read_as(
    name: &str,
    grammars: &HashMap<String, tree_sitter::Language>,
) -> Option<Result<Readable, String>> {
    let outline = grammars::load_queries(name).outline?;
    let config = grammars::load_config(name);
    // A config that names no grammar is parsed by the one named after it.
    let parsed_by = config
        .grammar
        .as_ref()
        .map(|grammar| grammar.to_string())
        .unwrap_or_else(|| name.to_string());
    let Some(grammar) = grammars.get(&parsed_by) else {
        return Some(Err(format!(
            "its grammar {parsed_by:?} is not one of the built-in ones"
        )));
    };
    Some(
        tree_sitter::Query::new(grammar, outline.as_ref())
            .map(|outline| Readable {
                name: name.to_string(),
                grammar: grammar.clone(),
                outline,
                suffixes: config
                    .matcher
                    .path_suffixes
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                first_line: config.matcher.first_line_pattern.clone(),
            })
            .map_err(|trouble| trouble.to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn left_out(language: &str, text: &str) -> Vec<String> {
        macros_left_out(language, text.as_bytes())
            .into_iter()
            .map(|range| {
                let written = text.get(range).expect("a part of the text");
                written.trim().to_string()
            })
            .collect()
    }

    #[test]
    fn a_trait_that_holds_in_constants_is_read_as_any_other() {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&grammar_parsing("rust").expect("the grammar of Rust"))
            .expect("the grammar loads");
        for (text, kind) in [
            (
                "pub const trait Add<Rhs = Self> {\n    type Output;\n}\n",
                "trait_item",
            ),
            (
                "pub const unsafe trait Shelf: [const] Named + ~const Sized {}\n",
                "trait_item",
            ),
            ("pub impl(self) const trait Near {}\n", "trait_item"),
            (
                "const impl<T: [const] Add> Add for Bin<T> {}\n",
                "impl_item",
            ),
            ("const TRAITS: [u8; 1] = [1];\n", "const_item"),
        ] {
            let tree = parsed(&mut parser, "rust", text.as_bytes()).expect("a tree");
            let root = tree.root_node();
            assert!(!root.has_error(), "{text}{}", root.to_sexp());
            let item = root.named_child(0).map(|item| item.kind());
            assert_eq!(item, Some(kind), "{text}");
        }
    }

    #[test]
    fn a_macro_that_decorates_a_declaration_is_kept_from_the_grammar() {
        for (text, expected) in [
            ("class SHOP_API Shelf {\n};\n", "SHOP_API"),
            (
                "struct SHOP_API Shelf final : Base<int> {\n};\n",
                "SHOP_API",
            ),
            ("class SHOP_API Shelf;\n", "SHOP_API"),
            ("enum class SHOP_API Kind : int { One };\n", "SHOP_API"),
            (
                "class VISIBLE(\"default\") Shelf {\n};\n",
                "VISIBLE(\"default\")",
            ),
            (
                "namespace shop VISIBLE(default)\n{\n}\n",
                "VISIBLE(default)",
            ),
            ("SHOP_API void sweep(int deep);\n", "SHOP_API"),
            ("SHOP_API Shelf *made(void);\n", "SHOP_API"),
            ("SHOP_API void (*sweep)(int deep);\n", "SHOP_API"),
            (
                "#include <bin.h>\n\nSHOP_BEGIN\n\nclass Shelf {};\n",
                "SHOP_BEGIN",
            ),
            ("void f() {}\nSHOP_END\n}\n", "SHOP_END"),
        ] {
            assert_eq!(left_out("cpp", text), [expected], "{text}");
        }
    }

    #[test]
    fn a_name_in_capitals_that_says_something_is_left_to_the_grammar() {
        for text in [
            "struct SHELF held;\n",
            "struct SHELF held = { 1 };\n",
            "struct SHELF sweep(int deep) { }\n",
            "struct bits { enum KIND kind : 3; };\n",
            "class SHELF {\n};\n",
            "HANDLE opened(int deep);\n",
            "    return LIMIT;\n",
            "    LIMIT *held = made(1);\n",
            "    CHECK(sweep(1));\n",
            "enum kind {\nONE,\nTWO\n};\n",
            "int limit =\nLIMIT\n;\n",
        ] {
            assert_eq!(left_out("cpp", text), Vec::<String>::new(), "{text}");
        }
        assert_eq!(
            left_out("java", "class SHOP Shelf {\n}\n"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn what_is_kept_from_the_grammar_moves_nothing() {
        let text = "class SHOP_API Shelf {\n    int deep;\n};\n";
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&grammar_named("cpp").expect("a grammar"))
            .expect("the grammar loads");
        let tree = parsed(&mut parser, "cpp", text.as_bytes()).expect("the text is parsed");
        let class = tree.root_node().named_child(0).expect("the class");
        assert_eq!(class.kind(), "class_specifier");
        let name = class.child_by_field_name("name").expect("its name");
        assert_eq!(name.utf8_text(text.as_bytes()), Ok("Shelf"));
    }

    #[test]
    fn every_built_in_outline_query_compiles_against_its_own_grammar() {
        let (readable, refused) = readable();
        assert!(
            refused.is_empty(),
            "an outline query the editor ships does not compile: {refused:?}"
        );
        // Twenty-nine directories ship an outline query, and every one of them
        // has to be readable -- including JavaScript, which is parsed by the TSX
        // grammar and would be dropped by anything walking the grammars.
        assert_eq!(
            readable.len(),
            29,
            "readable: {:?}",
            readable
                .iter()
                .map(|language| language.name.as_str())
                .collect::<Vec<_>>()
        );
        assert!(
            readable
                .iter()
                .any(|language| language.name == "javascript"),
            "JavaScript borrows the TSX grammar and still has to be measured"
        );
        assert!(
            readable.iter().any(|language| language.name == "rust"),
            "Rust is the language the plan starts from"
        );
    }

    #[test]
    fn what_is_known_of_the_languages_uncompiled_is_what_compiling_them_says() {
        let shipped = Shipped::languages();
        let (readable, _) = readable();
        assert_eq!(shipped.languages.len(), readable.len());
        let claimed = suffixes_of(&readable);
        assert_eq!(shipped.by_suffix.len(), claimed.len());
        for (suffix, at) in claimed {
            assert_eq!(shipped.by_suffix.get(suffix), Some(&at), "{suffix}");
        }
        for (at, language) in readable.iter().enumerate() {
            let compiled = shipped.compiled(at).expect("the query compiles");
            assert_eq!(compiled.name, language.name);
            assert!(compiled.grammar == language.grammar);
            assert_eq!(
                compiled.outline.capture_names(),
                language.outline.capture_names()
            );
        }
    }

    #[test]
    fn a_language_is_compiled_once() {
        let once = readable_named("rust").expect("Rust is shipped");
        assert!(std::ptr::eq(
            once,
            readable_named("rust").expect("Rust is shipped")
        ));
        assert!(readable_named("no such language").is_err());
    }

    #[test]
    fn a_language_that_borrows_a_grammar_is_parsed_by_the_one_its_config_names() {
        for language in readable().0 {
            let named = grammars::load_config(&language.name)
                .grammar
                .map(|grammar| grammar.to_string())
                .unwrap_or_else(|| language.name.clone());
            assert!(
                grammar_parsing(&language.name) == grammar_named(&named),
                "{} is parsed by {named}",
                language.name
            );
        }
    }

    #[test]
    fn a_file_with_no_suffix_belongs_to_the_language_its_first_line_names() {
        let (readable, _) = readable();
        let named = |first_line: &str| {
            claimant_by_first_line(first_line, &readable).map(|at| readable[at].name.as_str())
        };
        assert_eq!(named("#!/usr/bin/env bash"), Some("bash"));
        assert_eq!(named("#!/bin/sh"), Some("bash"));
        assert_eq!(named("#!/usr/bin/env python3"), Some("python"));
        assert_eq!(named("#!/usr/bin/env ruby"), Some("ruby"));
        assert_eq!(named("#!/usr/local/share/bin/python3"), Some("python"));
        // Claimed by JavaScript and TypeScript at the same length, and the tie
        // has to fall the same way every run rather than on whichever the
        // maximum happened to keep.
        assert_eq!(named("#!/usr/bin/env node"), Some("javascript"));
        assert_eq!(named("just a note, not a script"), None);
    }

    #[test]
    fn a_file_belongs_to_the_language_that_claims_the_longest_suffix() {
        let claimed = by_suffix();
        assert_eq!(of_file("main.rs", &claimed), Some("rust"));
        assert_eq!(of_file("go.mod", &claimed), Some("gomod"));
        assert_eq!(of_file("notes.txt", &claimed), None);

        // `go.mod` is claimed whole by one language while `go` is claimed by
        // another: the longest suffix has to win or every module file would be
        // recorded as Go source.
        let mut two = HashMap::new();
        two.insert("go".to_string(), "go".to_string());
        two.insert("go.mod".to_string(), "gomod".to_string());
        assert_eq!(of_file("go.mod", &two), Some("gomod"));
        assert_eq!(of_file("main.go", &two), Some("go"));
        assert_eq!(of_file("one.two.go", &two), Some("go"));
        assert_eq!(of_file("cargo", &two), None);
        assert_eq!(of_file("go", &two), Some("go"));
    }

    #[test]
    fn the_suffix_map_is_the_same_every_time_it_is_built() {
        // Two languages may claim one suffix; which of them gets it must not
        // depend on the order a hash map happened to hand them over, or a file's
        // recorded language would change between runs for no reason.
        let once = by_suffix();
        for _ in 0..5 {
            assert_eq!(by_suffix(), once);
        }
    }
}
