use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::OnceLock;

use anyhow::{Context as _, Result};
use streaming_iterator::StreamingIterator as _;
use util::ResultExt as _;

use crate::languages;
use crate::per_language;

/// A name bound in a scope of one file -- a parameter, a local variable, a type
/// parameter -- and every place the file writes it.
///
/// Every range is one of bytes of the text that was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalName {
    /// Where it is bound first. `x, err := f()` binds `err` again under an
    /// earlier `err` of the same scope, and the two are one variable.
    pub declared: Range<usize>,
    /// Every place that means it, the bindings among them, in order.
    pub written: Vec<Range<usize>>,
    /// Where a name spelled this way can mean this one.
    pub seen_over: Range<usize>,
    pub is_a_type: bool,
    /// A field of an anonymous class. Not a local, and held because it hides one.
    pub(crate) is_a_member: bool,
}

/// What a word written at one place of a file means to the scopes around it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InScope<'a> {
    Local(&'a LocalName),
    /// Some scope of the file binds the name, and nothing here says over what
    /// rows: the language has no scopes query.
    PerhapsLocal,
    NotLocal,
}

/// The names one file binds in its scopes, worked out from its text.
///
/// Never stored. The question is always about one file, reading one takes
/// milliseconds, and a large project binds millions of these. What the store
/// keeps instead is what is left without them: an occurrence that means a local
/// is not recorded at all, so it cannot answer for a declaration of the project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalNames {
    names: Vec<LocalName>,
    /// Which of `names` is written at a byte.
    at: BTreeMap<usize, usize>,
    by_name: HashMap<String, Vec<usize>>,
    bound_somewhere: HashSet<String>,
    /// The items that see nothing of what is bound around them.
    walls: Vec<Range<usize>>,
}

impl LocalNames {
    pub fn in_text(language: &str, contents: &[u8]) -> Result<Self> {
        let scoping = scoping_of(language);
        if scoping.is_none() && !per_language::bindings_are_listed(language) {
            return Ok(Self::default());
        }
        let grammar = languages::grammar_parsing(language)
            .with_context(|| format!("the editor ships no grammar for {language}"))?;
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&grammar)
            .with_context(|| format!("loading the {language} grammar"))?;
        let tree = languages::parsed(&mut parser, language, contents)
            .with_context(|| format!("parsing this {language} text"))?;
        if let Some(scoping) = scoping {
            return Ok(Self::read(scoping, tree.root_node(), contents));
        }

        let mut bound_somewhere = HashSet::new();
        let mut walking = vec![tree.root_node()];
        while let Some(node) = walking.pop() {
            bound_somewhere.extend(per_language::names_bound_in_a_scope(
                language, node, contents,
            ));
            let mut cursor = node.walk();
            walking.extend(node.named_children(&mut cursor));
        }
        Ok(Self {
            bound_somewhere,
            ..Self::default()
        })
    }

    /// The same for a file already parsed. Nothing where the language has no
    /// scopes query.
    pub(crate) fn in_tree(language: &str, tree: &tree_sitter::Tree, contents: &[u8]) -> Self {
        scoping_of(language)
            .map(|scoping| Self::read(scoping, tree.root_node(), contents))
            .unwrap_or_default()
    }

    pub(crate) fn all(&self) -> &[LocalName] {
        &self.names
    }

    /// What `name`, written from byte `start` on, means.
    pub fn meaning_of(&self, name: &str, start: usize) -> InScope<'_> {
        if let Some(local) = self.at.get(&start).and_then(|at| self.names.get(*at)) {
            return InScope::Local(local);
        }
        match self.bound_somewhere.contains(name) {
            true => InScope::PerhapsLocal,
            false => InScope::NotLocal,
        }
    }

    /// Whether `name` would mean a local if it were written at byte `offset`.
    pub fn would_be_local(&self, name: &str, offset: usize) -> bool {
        self.would_be(name, offset, true)
    }

    /// The same for a place where only a type can be written, such as in front
    /// of a `::`.
    pub(crate) fn would_be_a_local_type(&self, name: &str, offset: usize) -> bool {
        self.would_be(name, offset, false)
    }

    fn would_be(&self, name: &str, offset: usize, may_name_a_value: bool) -> bool {
        self.seen_from(name, &(offset..offset), may_name_a_value)
            .and_then(|at| self.names.get(at))
            .is_some_and(|local| !local.is_a_member)
    }

    /// The row and the byte column of every place that means a local, as
    /// tree-sitter counts them.
    pub(crate) fn places(&self, contents: &[u8]) -> HashSet<(u32, u32)> {
        let mut places = HashSet::with_capacity(self.at.len());
        let mut row = 0u32;
        let mut line_starts_at = 0;
        let mut read_to = 0;
        for start in self.at.keys().copied() {
            for (at, byte) in contents.iter().enumerate().take(start).skip(read_to) {
                if *byte == b'\n' {
                    row += 1;
                    line_starts_at = at + 1;
                }
            }
            read_to = start;
            places.insert((row, (start - line_starts_at) as u32));
        }
        places
    }

    fn read(scoping: &Scoping, root: tree_sitter::Node, contents: &[u8]) -> Self {
        let Captured {
            scopes,
            mut bindings,
            references,
            walls,
        } = Captured::of(scoping, root, contents);
        put_in_their_scopes(&mut bindings, scopes);

        // A binding whose scope a pattern names is preferred to the same name
        // caught by a general one, which knows only what encloses it.
        bindings.sort_by_key(|binding| (binding.name.start, !binding.scope_is_named));
        let mut found = Self {
            walls,
            ..Self::default()
        };
        let mut held: HashMap<(usize, &str, bool), (usize, usize)> = HashMap::new();
        for binding in &bindings {
            let Some(scope) = &binding.scope else {
                continue;
            };
            if found.at.contains_key(&binding.name.start) {
                continue;
            }
            let is_a_type = binding.how == Bound::Type;
            let key = (scope.id, binding.text, is_a_type);
            // `Some(one) | Ok(one)` binds one variable in two places.
            if let Some((at, bound_by)) = held.get(&key).copied()
                && (binding.how != Bound::Anew || bound_by == binding.captured.id)
                && let Some(known) = found.names.get_mut(at)
            {
                known.written.push(binding.name.clone());
                found.at.insert(binding.name.start, at);
                continue;
            }
            let seen_from = match binding.scope_is_named {
                true => scope.over.start,
                false => binding.seen_after.unwrap_or(binding.name.start),
            };
            let at = found.names.len();
            found.names.push(LocalName {
                declared: binding.name.clone(),
                written: vec![binding.name.clone()],
                seen_over: seen_from..scope.over.end.max(seen_from),
                is_a_type,
                is_a_member: binding.how == Bound::Member,
            });
            held.insert(key, (at, binding.captured.id));
            found.at.insert(binding.name.start, at);
            found
                .by_name
                .entry(binding.text.to_string())
                .or_default()
                .push(at);
        }

        let Self { names, by_name, .. } = &mut found;
        for same_name in by_name.values_mut() {
            same_name.sort_by_key(|at| {
                names
                    .get(*at)
                    .map(|local| (local.seen_over.start, Reverse(local.seen_over.end)))
            });
        }

        for reference in &references {
            if found.at.contains_key(&reference.place.start) {
                continue;
            }
            let Some(at) =
                found.seen_from(reference.text, &reference.place, reference.may_name_a_value)
            else {
                continue;
            };
            if let Some(local) = found.names.get_mut(at) {
                local.written.push(reference.place.clone());
                found.at.insert(reference.place.start, at);
            }
        }

        for local in &mut found.names {
            local.written.sort_by_key(|place| place.start);
        }
        let names = &found.names;
        found
            .at
            .retain(|_, at| names.get(*at).is_some_and(|local| !local.is_a_member));
        found
    }

    /// The innermost of the names spelled `name` that can be meant at `place`.
    ///
    /// The one seen from the latest byte on is the innermost: what an outer
    /// scope binds later than that is bound past the inner scope's end.
    fn seen_from(&self, name: &str, place: &Range<usize>, may_name_a_value: bool) -> Option<usize> {
        let same_name = self.by_name.get(name)?;
        let begun = same_name.partition_point(|at| {
            self.names
                .get(*at)
                .is_some_and(|local| local.seen_over.start <= place.start)
        });
        same_name.iter().take(begun).rev().copied().find(|at| {
            self.names.get(*at).is_some_and(|local| {
                local.seen_over.end >= place.end
                    && (local.is_a_type || may_name_a_value)
                    && !self.walls.iter().any(|wall| {
                        wall.start <= place.start
                            && place.end <= wall.end
                            && local.declared.start < wall.start
                    })
            })
        })
    }
}

/// How a scopes query says a name is bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bound {
    /// `@local.binding`. The same name bound again in the same scope is the
    /// same variable.
    Value,
    /// `@local.binding.type`. Where a value is only ever written as a plain
    /// identifier, a type is also written where the grammar expects a type.
    Type,
    /// `@local.binding.anew`: a second variable, from where it is written on.
    Anew,
    /// `@local.member`: not a local, and hides one.
    Member,
}

/// What each capture of a scopes query stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// `@local.scope`: what is bound inside is seen up to its end.
    Scope,
    /// `@local.until`, beside a scope: what is bound inside is seen no further
    /// than the end of this node.
    Until,
    /// `@local.part`: captured as a scope, and a part of the one around it.
    Part,
    /// `@local.wall`: nothing bound around it is seen inside.
    Wall,
    /// The name, or the declarator that holds it, belongs to the nearest scope
    /// around it, and is seen from where it is written on.
    Binding(Bound),
    /// `@local.pattern`: every name a Rust pattern binds, each a variable of
    /// its own.
    Pattern,
    /// `@local.binding.label`: a label or a lifetime, which share no names with
    /// anything else.
    Label,
    /// `@local.after`, beside a binding: it is seen only past this node.
    After,
    /// `@local.within`, beside a binding: it is seen over exactly this node.
    Within,
    /// `@local.reference`: a node that may name a local.
    Reference,
    /// `@local.reference.type`: a reference that can mean nothing but a type.
    TypeReference,
    /// `@local.reference.label`: one to a label or a lifetime.
    LabelReference,
    /// `@local.elsewhere`: a reference that never does, whatever its spelling.
    Elsewhere,
    /// `@local.tokens`: what a Rust macro is given.
    Tokens,
}

impl Role {
    fn named(capture: &str) -> Result<Self> {
        Ok(match capture {
            "local.scope" => Self::Scope,
            "local.until" => Self::Until,
            "local.part" => Self::Part,
            "local.wall" => Self::Wall,
            "local.pattern" => Self::Pattern,
            "local.binding.label" => Self::Label,
            "local.binding" => Self::Binding(Bound::Value),
            "local.binding.type" => Self::Binding(Bound::Type),
            "local.binding.anew" => Self::Binding(Bound::Anew),
            "local.member" => Self::Binding(Bound::Member),
            "local.after" => Self::After,
            "local.within" => Self::Within,
            "local.reference" => Self::Reference,
            "local.reference.type" => Self::TypeReference,
            "local.reference.label" => Self::LabelReference,
            "local.tokens" => Self::Tokens,
            "local.elsewhere" => Self::Elsewhere,
            _ => anyhow::bail!("a scopes query captures nothing called {capture:?}"),
        })
    }
}

struct Scoping {
    query: tree_sitter::Query,
    /// By the index of the capture.
    roles: Vec<Role>,
}

impl Scoping {
    fn written_for(language: &str, query: &str) -> Result<Self> {
        let grammar = languages::grammar_named(language)
            .with_context(|| format!("the editor ships no grammar for {language}"))?;
        let query = tree_sitter::Query::new(&grammar, query)
            .with_context(|| format!("the {language} scopes query does not compile"))?;
        let roles = query
            .capture_names()
            .iter()
            .map(|capture| Role::named(capture))
            .collect::<Result<_>>()?;
        Ok(Self { query, roles })
    }
}

/// The scopes query of a language, compiled once and kept. Only its own: the
/// first question of a session is asked while a reader waits, and compiling the
/// outline query of every language would be felt.
fn scoping_of(language: &str) -> Option<&'static Scoping> {
    static GO: OnceLock<Option<Scoping>> = OnceLock::new();
    static JAVA: OnceLock<Option<Scoping>> = OnceLock::new();
    static C: OnceLock<Option<Scoping>> = OnceLock::new();
    static CPP: OnceLock<Option<Scoping>> = OnceLock::new();
    static RUST: OnceLock<Option<Scoping>> = OnceLock::new();
    let (kept, query) = match language {
        "go" => (&GO, include_str!("go_scopes.scm")),
        "java" => (&JAVA, include_str!("java_scopes.scm")),
        "c" => (&C, include_str!("c_scopes.scm")),
        "cpp" => (&CPP, include_str!("cpp_scopes.scm")),
        "rust" => (&RUST, include_str!("rust_scopes.scm")),
        _ => return None,
    };
    kept.get_or_init(|| Scoping::written_for(language, query).log_err())
        .as_ref()
}

#[derive(Debug, Clone)]
struct Scope {
    id: usize,
    over: Range<usize>,
}

struct Binding<'a> {
    text: &'a str,
    name: Range<usize>,
    how: Bound,
    /// The node the query captured, which for C is a whole declarator and may
    /// itself be a scope.
    captured: Scope,
    scope: Option<Scope>,
    scope_is_named: bool,
    seen_after: Option<usize>,
}

struct Reference<'a> {
    text: &'a str,
    place: Range<usize>,
    may_name_a_value: bool,
}

/// What one run of a scopes query found.
struct Captured<'a> {
    scopes: Vec<Scope>,
    bindings: Vec<Binding<'a>>,
    references: Vec<Reference<'a>>,
    walls: Vec<Range<usize>>,
}

impl<'a> Captured<'a> {
    fn of(scoping: &Scoping, root: tree_sitter::Node, contents: &'a [u8]) -> Self {
        let mut scopes: HashMap<usize, Range<usize>> = HashMap::new();
        let mut parts: HashSet<usize> = HashSet::new();
        let mut elsewhere: HashSet<usize> = HashSet::new();
        let mut only_types: HashSet<usize> = HashSet::new();
        let mut bindings = Vec::new();
        let mut references = Vec::new();
        let mut labels = Vec::new();
        let mut walls = Vec::new();

        let mut cursor = tree_sitter::QueryCursor::new();
        let mut matches = cursor.matches(&scoping.query, root, contents);
        while let Some(matched) = matches.next() {
            let mut bound = None;
            let mut within = None;
            let mut seen_after = None;
            let mut scope = None;
            let mut until = None;
            for capture in matched.captures() {
                let node = capture.node;
                let Some(role) = scoping.roles.get(capture.index as usize) else {
                    continue;
                };
                match role {
                    Role::Scope => scope = Some(node),
                    Role::Until => until = Some(node.end_byte()),
                    Role::Wall => walls.push(node.byte_range()),
                    Role::Part => {
                        parts.insert(node.id());
                    }
                    Role::Binding(how) => bound = Some((node, Names::Declared(*how))),
                    Role::Pattern => bound = Some((node, Names::InAPattern)),
                    Role::Label => bound = Some((node, Names::OfALabel)),
                    Role::After => seen_after = Some(node.end_byte()),
                    Role::Within => {
                        within = Some(Scope {
                            id: node.id(),
                            over: node.byte_range(),
                        });
                    }
                    Role::Reference => {
                        if let Ok(text) = node.utf8_text(contents) {
                            references.push(Reference {
                                text,
                                place: node.byte_range(),
                                may_name_a_value: node.kind() == "identifier",
                            });
                        }
                    }
                    Role::TypeReference => {
                        only_types.insert(node.start_byte());
                    }
                    Role::LabelReference => {
                        if let (Some(name), Ok(text)) =
                            (node.named_child(0), node.utf8_text(contents))
                        {
                            elsewhere.insert(name.start_byte());
                            labels.push(Reference {
                                text,
                                place: name.byte_range(),
                                may_name_a_value: true,
                            });
                        }
                    }
                    Role::Elsewhere => {
                        elsewhere.insert(node.start_byte());
                    }
                    Role::Tokens => {
                        let around = node.parent().map_or("", |around| around.kind());
                        if around != "token_tree" {
                            MacroTokens {
                                contents,
                                is_an_attribute: around == "attribute",
                                bindings: &mut bindings,
                                elsewhere: &mut elsewhere,
                                only_types: &mut only_types,
                            }
                            .read(node, false);
                        }
                    }
                }
            }
            if let Some(scope) = scope {
                let end = until.unwrap_or(scope.end_byte());
                scopes.insert(scope.id(), scope.start_byte()..end);
            }
            let Some((captured, held)) = bound else {
                continue;
            };
            let mut names = Vec::new();
            let how = match held {
                Names::Declared(how) => {
                    names_declared_by(captured, &mut names);
                    how
                }
                Names::InAPattern => {
                    names_in_a_rust_pattern(captured, contents, &mut names);
                    Bound::Anew
                }
                Names::OfALabel => {
                    names.extend(captured.named_child(0));
                    Bound::Value
                }
            };
            for name in names {
                let spelled = match held {
                    Names::OfALabel => captured,
                    Names::Declared(_) | Names::InAPattern => name,
                };
                let Ok(text) = spelled.utf8_text(contents) else {
                    continue;
                };
                // Bound any number of times over and never read.
                if text == "_" {
                    continue;
                }
                bindings.push(Binding {
                    text,
                    name: name.byte_range(),
                    how,
                    captured: Scope {
                        id: captured.id(),
                        over: captured.byte_range(),
                    },
                    scope: within.clone(),
                    scope_is_named: within.is_some(),
                    seen_after,
                });
            }
        }

        references.retain(|reference| !elsewhere.contains(&reference.place.start));
        for reference in &mut references {
            reference.may_name_a_value &= !only_types.contains(&reference.place.start);
        }
        references.extend(labels);
        Self {
            scopes: scopes
                .into_iter()
                .filter(|(id, _)| !parts.contains(id))
                .map(|(id, over)| Scope { id, over })
                .collect(),
            bindings,
            references,
            walls,
        }
    }
}

/// How the names of a binding are found in the node that was captured for it.
#[derive(Clone, Copy)]
enum Names {
    Declared(Bound),
    InAPattern,
    OfALabel,
}

/// Rust tells a constant or a variant in a pattern from a variable by what is
/// declared, and everybody who writes it by the first letter.
fn is_spelled_as_a_rust_variable(name: &str) -> bool {
    !name.starts_with(char::is_uppercase)
}

fn names_in_a_rust_pattern<'tree>(
    pattern: tree_sitter::Node<'tree>,
    contents: &[u8],
    into: &mut Vec<tree_sitter::Node<'tree>>,
) {
    match pattern.kind() {
        "identifier" => {
            if pattern
                .utf8_text(contents)
                .is_ok_and(is_spelled_as_a_rust_variable)
            {
                into.push(pattern);
            }
        }
        "shorthand_field_identifier" => into.push(pattern),
        "scoped_identifier" | "range_pattern" | "macro_invocation" | "const_block" => {}
        _ => {
            let mut cursor = pattern.walk();
            if !cursor.goto_first_child() {
                return;
            }
            loop {
                let is_a_part = !matches!(cursor.field_name(), Some("type" | "condition"));
                if is_a_part && cursor.node().is_named() {
                    names_in_a_rust_pattern(cursor.node(), contents, into);
                }
                if !cursor.goto_next_sibling() {
                    return;
                }
            }
        }
    }
}

/// Reads the tokens a Rust macro is given for the closures, the `let`s, the
/// loops and the matches among them, which is what a macro nearly always hands
/// on as it stands.
struct MacroTokens<'a, 'into> {
    contents: &'a [u8],
    is_an_attribute: bool,
    bindings: &'into mut Vec<Binding<'a>>,
    elsewhere: &'into mut HashSet<usize>,
    only_types: &'into mut HashSet<usize>,
}

impl<'a> MacroTokens<'a, '_> {
    fn text_of(&self, token: tree_sitter::Node) -> &'a str {
        token.utf8_text(self.contents).unwrap_or_default()
    }

    fn read(&mut self, group: tree_sitter::Node, is_a_match: bool) {
        let mut cursor = group.walk();
        let tokens: Vec<tree_sitter::Node> = group.children(&mut cursor).collect();
        let kind = |at: usize| tokens.get(at).map_or("", |token| token.kind());
        let contents = self.contents;
        let is_a_block = |at: usize| {
            tokens.get(at).is_some_and(|token| {
                token.kind() == "token_tree" && contents.get(token.start_byte()) == Some(&b'{')
            })
        };
        let first_from = |from: usize, kinds: &[&str]| {
            (from..tokens.len()).find(|at| kinds.contains(&kind(*at)))
        };
        let end = tokens
            .last()
            .map_or(group.end_byte(), |last| last.start_byte());
        let start_of = |at: Option<usize>| {
            at.and_then(|at| tokens.get(at))
                .map_or(end, |token| token.start_byte())
        };

        let mut bound: Vec<(Range<usize>, Range<usize>)> = Vec::new();
        let mut inside: Vec<(usize, bool)> = Vec::new();
        let mut awaits_the_arms = false;
        let mut arm_starts_at = 1;
        let mut last_closed = 0;
        for at in 0..tokens.len() {
            let before = at.checked_sub(1).map_or("", kind);
            match kind(at) {
                "token_tree" => {
                    let is_the_arms = awaits_the_arms && is_a_block(at);
                    awaits_the_arms &= !is_the_arms;
                    inside.push((at, is_the_arms));
                }
                "match" => awaits_the_arms = true,
                "|" if at != last_closed
                    && (at == 1 || at == last_closed + 1 || self.follows_no_value(&tokens, at)) =>
                {
                    let Some(closing) = first_from(at + 1, &["|", ";"]) else {
                        continue;
                    };
                    if kind(closing) == "|" {
                        last_closed = closing;
                        let body_ends = start_of(first_from(closing + 1, &[",", ";"]));
                        bound.push((at + 1..closing, tokens[closing].end_byte()..body_ends));
                    }
                }
                "let" => {
                    let Some(given) = first_from(at + 1, &["=", ";"]) else {
                        continue;
                    };
                    let seen_over = match before {
                        "if" | "while" | "&&" => (given..tokens.len())
                            .find(|at| is_a_block(*at))
                            .map(|body| tokens[body].byte_range()),
                        _ => first_from(given, &[";"]).map(|last| tokens[last].end_byte()..end),
                    };
                    bound.extend(seen_over.map(|seen_over| (at + 1..given, seen_over)));
                }
                "for" => {
                    let given = (at + 1..tokens.len()).find(|at| self.text_of(tokens[*at]) == "in");
                    if let Some(given) = given
                        && let Some(body) = (given..tokens.len()).find(|at| is_a_block(*at))
                    {
                        bound.push((at + 1..given, tokens[body].byte_range()));
                    }
                }
                "=>" if is_a_match && arm_starts_at < at => {
                    let guard = (arm_starts_at..at).find(|at| kind(*at) == "if");
                    let next = match is_a_block(at + 1) {
                        true => at + 2,
                        false => first_from(at + 1, &[","]).unwrap_or(tokens.len()),
                    };
                    let pattern = arm_starts_at..guard.unwrap_or(at);
                    bound.push((
                        pattern.clone(),
                        start_of(Some(pattern.end))..start_of(Some(next)),
                    ));
                    arm_starts_at = next + usize::from(kind(next) == ",");
                }
                "identifier" => {
                    let start = tokens[at].start_byte();
                    let after = kind(at + 1);
                    if self.is_an_attribute
                        || matches!(before, "." | "::" | "'")
                        || matches!(after, "!" | ":")
                    {
                        self.elsewhere.insert(start);
                    } else if after == "::" {
                        self.only_types.insert(start);
                    }
                }
                _ => {}
            }
        }

        for (pattern, seen_over) in bound {
            let Some(tokens) = tokens.get(pattern) else {
                continue;
            };
            let Some(first) = tokens.first() else {
                continue;
            };
            let captured = Scope {
                id: first.id(),
                over: first.byte_range(),
            };
            let mut names = Vec::new();
            self.names_in(tokens, false, &mut names);
            for name in names {
                let text = self.text_of(name);
                self.bindings.push(Binding {
                    text,
                    name: name.byte_range(),
                    how: Bound::Anew,
                    captured: captured.clone(),
                    scope: Some(Scope {
                        id: captured.id,
                        over: seen_over.clone(),
                    }),
                    scope_is_named: true,
                    seen_after: None,
                });
            }
        }
        for (at, is_a_match) in inside {
            self.read(tokens[at], is_a_match);
        }
    }

    /// Whether the token at `at` stands where a value starts. A `|` there starts
    /// a closure, and any other stands between two values.
    fn follows_no_value(&self, tokens: &[tree_sitter::Node], at: usize) -> bool {
        let Some(before) = at.checked_sub(1).and_then(|before| tokens.get(before)) else {
            return true;
        };
        match before.kind() {
            "," | "=" | "=>" | ";" | ":" | "&" | "&&" | "||" | "return" | "async" | "static" => {
                true
            }
            "identifier" => self.text_of(*before) == "move",
            _ => false,
        }
    }

    fn names_in<'tree>(
        &self,
        pattern: &[tree_sitter::Node<'tree>],
        is_of_fields: bool,
        into: &mut Vec<tree_sitter::Node<'tree>>,
    ) {
        let mut is_in_a_type = false;
        for (at, token) in pattern.iter().enumerate() {
            let after = pattern.get(at + 1).map_or("", |token| token.kind());
            match token.kind() {
                "," => is_in_a_type = false,
                ":" => is_in_a_type = !is_of_fields,
                _ if is_in_a_type => {}
                "identifier" => {
                    let is_a_path = matches!(after, "::" | "token_tree" | "!")
                        || at.checked_sub(1).is_some_and(|before| {
                            pattern
                                .get(before)
                                .is_some_and(|token| token.kind() == "::")
                        });
                    let names_a_field = is_of_fields && after == ":";
                    let text = self.text_of(*token);
                    if !is_a_path
                        && !names_a_field
                        && text != "_"
                        && is_spelled_as_a_rust_variable(text)
                    {
                        into.push(*token);
                    }
                }
                "token_tree" => {
                    let mut cursor = token.walk();
                    let tokens: Vec<_> = token.children(&mut cursor).collect();
                    self.names_in(&tokens, self.text_of(*token).starts_with('{'), into);
                }
                _ => {}
            }
        }
    }
}

/// The names a captured node binds: itself where it is a name, and otherwise
/// what a C declarator declares through the pointers, arrays and brackets
/// around it. The sizes, parameters and initialisers inside one are not names
/// it declares, and neither is a name written with a qualifier.
fn names_declared_by<'tree>(
    declarator: tree_sitter::Node<'tree>,
    into: &mut Vec<tree_sitter::Node<'tree>>,
) {
    match declarator.kind() {
        "identifier" | "type_identifier" => into.push(declarator),
        "init_declarator" | "pointer_declarator" | "array_declarator" | "function_declarator" => {
            if let Some(inner) = declarator.child_by_field_name("declarator") {
                names_declared_by(inner, into);
            }
        }
        "reference_declarator"
        | "parenthesized_declarator"
        | "attributed_declarator"
        | "variadic_declarator"
        | "structured_binding_declarator" => {
            let mut cursor = declarator.walk();
            for inner in declarator.named_children(&mut cursor) {
                names_declared_by(inner, into);
            }
        }
        _ => {}
    }
}

/// Finds the nearest scope around every binding whose pattern did not name one.
/// A binding outside every scope is the file's own declaration and is left
/// without.
fn put_in_their_scopes(bindings: &mut [Binding], mut scopes: Vec<Scope>) {
    scopes.sort_by_key(|scope| (scope.over.start, Reverse(scope.over.end)));
    bindings.sort_by_key(|binding| binding.captured.over.start);

    let mut coming = scopes.into_iter().peekable();
    let mut open: Vec<Scope> = Vec::new();
    for binding in bindings {
        let captured = &binding.captured;
        while let Some(scope) = coming.next_if(|scope| scope.over.start <= captured.over.start) {
            while open
                .last()
                .is_some_and(|last| last.over.end <= scope.over.start)
            {
                open.pop();
            }
            open.push(scope);
        }
        if binding.scope.is_none() {
            binding.scope = open
                .iter()
                .rev()
                .find(|scope| scope.over.end >= captured.over.end && scope.id != captured.id)
                .cloned();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::references::{references_in_text, resolution_in_file};

    /// What the word of `text` written at `^` in the fixture means: the rows,
    /// one-based, of every place that means the same local, its first binding
    /// ahead of them, or nothing where it is no local.
    ///
    /// The mark stands right before the word and is taken out of the text.
    fn rows_of_the_marked(language: &str, fixture: &str) -> Option<(usize, Vec<usize>)> {
        let start = fixture.find('^').expect("a marked word");
        let text = fixture.replacen('^', "", 1);
        let name: String = text
            .get(start..)
            .expect("the mark stands in front of a word")
            .chars()
            .take_while(|letter| letter.is_alphanumeric() || *letter == '_')
            .collect();
        let names = LocalNames::in_text(language, text.as_bytes()).expect("the file is read");
        let InScope::Local(local) = names.meaning_of(&name, start) else {
            return None;
        };
        for place in &local.written {
            assert_eq!(text.get(place.clone()), Some(name.as_str()));
        }
        let row = |at: usize| {
            text.as_bytes()
                .iter()
                .take(at)
                .filter(|byte| **byte == b'\n')
                .count()
                + 1
        };
        Some((
            row(local.declared.start),
            local.written.iter().map(|place| row(place.start)).collect(),
        ))
    }

    #[test]
    fn every_scopes_query_compiles_against_its_own_grammar() {
        for (language, query) in [
            ("go", include_str!("go_scopes.scm")),
            ("java", include_str!("java_scopes.scm")),
            ("c", include_str!("c_scopes.scm")),
            ("cpp", include_str!("cpp_scopes.scm")),
            ("rust", include_str!("rust_scopes.scm")),
        ] {
            if let Err(trouble) = Scoping::written_for(language, query) {
                panic!("{trouble:#}");
            }
        }
    }

    #[test]
    fn a_go_parameter_is_one_variable_with_what_its_body_assigns_again() {
        let text = |marked: &str| {
            format!(
                "package shop\n\n\
                 func open(client Client) (err error) {{\n\
                 \theld, err := client.Open()\n\
                 \t{marked}\n\
                 }}\n\n\
                 var client = 1\n"
            )
        };
        assert_eq!(
            rows_of_the_marked("go", &text("use(^client, held)")),
            Some((3, vec![3, 4, 5]))
        );
        assert_eq!(
            rows_of_the_marked("go", &text("return ^err")),
            Some((3, vec![3, 4, 5]))
        );
        assert_eq!(rows_of_the_marked("go", &text("held.^client()")), None);
        assert_eq!(rows_of_the_marked("go", &text("^other(held)")), None);
    }

    #[test]
    fn a_go_name_is_seen_past_the_statement_that_declares_it() {
        let shadowed = "package shop\n\n\
                        func open(x int) {\n\
                        \tif x := x + 1; x > 1 {\n\
                        \t\tx := x\n\
                        \t\tuse(x)\n\
                        \t}\n\
                        \tuse(^x)\n\
                        }\n";
        assert_eq!(
            rows_of_the_marked("go", shadowed),
            Some((3, vec![3, 4, 8])),
            "the parameter is read by the `if` that hides it"
        );
        let inner = shadowed
            .replacen("^x", "x", 1)
            .replacen("\t\tuse(x)", "\t\tuse(^x)", 1);
        assert_eq!(rows_of_the_marked("go", &inner), Some((5, vec![5, 6])));
        let between = shadowed
            .replacen("^x", "x", 1)
            .replacen("; x > 1", "; ^x > 1", 1);
        assert_eq!(
            rows_of_the_marked("go", &between),
            Some((4, vec![4, 4, 5])),
            "and what the block starts from is the one the `if` declares"
        );
    }

    #[test]
    fn go_binds_in_loops_switches_selects_and_closures() {
        for (fixture, expected) in [
            (
                "for at, one := range many {\n\t\tuse(at, ^one)\n\t}",
                Some((4, vec![4, 5])),
            ),
            ("for _, many := range ^many {\n\t\tuse(many)\n\t}", None),
            (
                "for at := 0; at < 3; at++ {\n\t\tuse(^at)\n\t}",
                Some((4, vec![4, 4, 4, 5])),
            ),
            (
                "switch one := given.(type) {\n\tcase int:\n\t\tuse(^one)\n\t}",
                Some((4, vec![4, 6])),
            ),
            (
                "select {\n\tcase one := <-many:\n\t\tuse(^one)\n\t}",
                Some((5, vec![5, 6])),
            ),
            (
                "each(func(one int) {\n\t\tuse(^one)\n\t})",
                Some((4, vec![4, 5])),
            ),
            ("var one, two int\n\tuse(one, ^two)", Some((4, vec![4, 5]))),
            ("const one = 1\n\tuse(^one)", Some((4, vec![4, 5]))),
        ] {
            let text = format!("package shop\n\nfunc open() {{\n\t{fixture}\n}}\n");
            assert_eq!(rows_of_the_marked("go", &text), expected, "{fixture}");
        }
    }

    #[test]
    fn a_go_type_parameter_is_seen_where_its_type_or_function_is() {
        assert_eq!(
            rows_of_the_marked(
                "go",
                "package shop\n\n\
                 func Map[T any](given []T) T {\n\
                 \tvar held ^T\n\
                 \treturn T(held)\n\
                 }\n\n\
                 func other(given T) {}\n",
            ),
            Some((3, vec![3, 3, 3, 4, 5]))
        );
        assert_eq!(
            rows_of_the_marked(
                "go",
                "package shop\n\n\
                 type Stack[T any] struct {\n\titems []T\n}\n\n\
                 func (s *Stack[T]) Push(one ^T) {}\n",
            ),
            Some((7, vec![7, 7])),
            "a method names the parameter of its type anew"
        );
    }

    /// Which of the two a key is depends on the type of the literal, and only
    /// what is written there is read.
    #[test]
    fn the_key_of_a_go_struct_literal_is_a_field_and_not_the_local_beside_it() {
        let text = |literal: &str| {
            format!("package shop\n\nfunc open(client int) {{\n\tuse({literal})\n}}\n")
        };
        assert_eq!(
            rows_of_the_marked("go", &text("Shelf{^client: client}")),
            None
        );
        assert_eq!(
            rows_of_the_marked("go", &text("Shelf{client: ^client}")),
            Some((3, vec![3, 4]))
        );
        assert_eq!(
            rows_of_the_marked("go", &text("map[int]int{^client: client}")),
            Some((3, vec![3, 4, 4]))
        );
    }

    #[test]
    fn a_c_block_hides_what_is_outside_it_until_it_ends() {
        let text = "int depth;\n\
                    int sweep(int depth) {\n\
                    \x20   {\n\
                    \x20       int *depth = 0;\n\
                    \x20       use(depth);\n\
                    \x20   }\n\
                    \x20   for (int step = 0; step < depth; step++) use(step);\n\
                    \x20   return ^depth;\n\
                    }\n\
                    int other(void) { return depth; }\n";
        assert_eq!(rows_of_the_marked("c", text), Some((2, vec![2, 7, 8])));
        let outside = text.replacen("return ^depth", "return depth", 1).replacen(
            "{ return depth",
            "{ return ^depth",
            1,
        );
        assert_eq!(rows_of_the_marked("c", &outside), None);
        let inside = text.replacen("return ^depth", "return depth", 1).replacen(
            "use(depth)",
            "use(^depth)",
            1,
        );
        assert_eq!(rows_of_the_marked("c", &inside), Some((4, vec![4, 5])));
        let looped = text.replacen("return ^depth", "return depth", 1).replacen(
            "use(step)",
            "use(^step)",
            1,
        );
        assert_eq!(
            rows_of_the_marked("c", &looped),
            Some((7, vec![7, 7, 7, 7]))
        );
    }

    #[test]
    fn a_c_declarator_binds_the_name_inside_it_and_nothing_else() {
        for (fixture, expected) in [
            (
                "void sweep(char **given, int (*each)(int one)) {\n    each(^given);\n}\n",
                Some((1, vec![1, 2])),
            ),
            ("void sweep(int (*each)(int one)) {\n    ^one();\n}\n", None),
            (
                "char *sweep(int given) {\n    return names[^given];\n}\n",
                Some((1, vec![1, 2])),
            ),
            (
                "void sweep(int size) {\n    int held[size], other;\n    use(^size);\n}\n",
                Some((1, vec![1, 2, 3])),
            ),
            ("int sweep(int ^given);\n", Some((1, vec![1]))),
            (
                "void sweep(void) {\n    int help(int);\n    ^help(1);\n}\n",
                None,
            ),
            (
                "void sweep(struct shelf *given) {\n    use(given->^given);\n}\n",
                None,
            ),
        ] {
            assert_eq!(rows_of_the_marked("c", fixture), expected, "{fixture}");
        }
    }

    #[test]
    fn cpp_binds_in_the_shapes_it_adds_to_c() {
        for (fixture, expected) in [
            (
                "for (auto &one : many) {\n    use(^one);\n}",
                Some((2, vec![2, 3])),
            ),
            (
                "auto [first, second] = given;\nuse(first, ^second);",
                Some((2, vec![2, 3])),
            ),
            (
                "if (auto found = look()) {\n    use(^found);\n}",
                Some((2, vec![2, 3])),
            ),
            (
                "try {} catch (const Trouble &trouble) {\n    use(^trouble);\n}",
                Some((2, vec![2, 3])),
            ),
            (
                "int held = 1;\nauto add = [held](int one) { return held + one; };\nuse(^held);",
                Some((2, vec![2, 3, 3, 4])),
            ),
            (
                "auto add = [](int one) { return ^one; };",
                Some((2, vec![2, 2])),
            ),
            ("Widget made(size);\n^made.show();", Some((2, vec![2, 3]))),
            ("int held = 1;\nuse(shop::^held);", None),
            ("std::function<void(int one)> each;\nuse(^one);", None),
        ] {
            let text = format!("void work() {{\n{fixture}\n}}\n");
            assert_eq!(rows_of_the_marked("cpp", &text), expected, "{fixture}");
        }
    }

    #[test]
    fn a_cpp_template_parameter_is_seen_over_its_template() {
        let text = "template <typename Element, int size>\n\
                    Element sweep(const Element &given) {\n\
                    \x20   ^Element held = Element(given);\n\
                    \x20   return size > 1 ? held : given;\n\
                    }\n\
                    Element other();\n";
        assert_eq!(
            rows_of_the_marked("cpp", text),
            Some((1, vec![1, 2, 2, 3, 3]))
        );
        let size = text
            .replacen('^', "", 1)
            .replacen("return size", "return ^size", 1);
        assert_eq!(rows_of_the_marked("cpp", &size), Some((1, vec![1, 4])));
    }

    #[test]
    fn java_binds_in_methods_lambdas_loops_and_resources() {
        for (fixture, expected) in [
            ("int held = given;\nuse(^held);", Some((3, vec![3, 4]))),
            ("use(^given);", Some((2, vec![2, 3]))),
            ("each(one -> use(^one));", Some((3, vec![3, 3]))),
            ("each((one, two) -> use(one, ^two));", Some((3, vec![3, 3]))),
            (
                "for (Shelf one : many) {\n    use(^one);\n}",
                Some((3, vec![3, 4])),
            ),
            (
                "try (Shelf one = open()) {\n    use(^one);\n}",
                Some((3, vec![3, 4])),
            ),
            (
                "try {} catch (Trouble trouble) {\n    use(^trouble);\n}",
                Some((3, vec![3, 4])),
            ),
            ("this.^given = given;", None),
            ("^given(1);", None),
            ("use(One::^given);", None),
            ("{ int held = 1; }\nuse(^held);", None),
        ] {
            let text = format!("class Shelf {{\nvoid open(int given) {{\n{fixture}\n}}\n}}\n");
            assert_eq!(rows_of_the_marked("java", &text), expected, "{fixture}");
        }
    }

    #[test]
    fn two_java_patterns_of_one_name_are_two_variables() {
        let text = "class Shelf {\n\
                    void open(Object given) {\n\
                    if (given instanceof Shelf one) use(one);\n\
                    if (given instanceof String one) use(^one);\n\
                    }\n\
                    }\n";
        assert_eq!(rows_of_the_marked("java", text), Some((4, vec![4, 4])));
        let first = text
            .replacen('^', "", 1)
            .replacen("use(one)", "use(^one)", 1);
        assert_eq!(rows_of_the_marked("java", &first), Some((3, vec![3, 3])));
    }

    #[test]
    fn a_java_field_of_an_anonymous_class_hides_the_local_around_it() {
        let text = "class Shelf {\n\
                    void open(int held) {\n\
                    new Runner() {\n\
                    int held = 2;\n\
                    void run() { use(^held); }\n\
                    };\n\
                    use(held);\n\
                    }\n\
                    }\n";
        assert_eq!(rows_of_the_marked("java", text), None);
        let outside = text
            .replacen('^', "", 1)
            .replacen("\nuse(held)", "\nuse(^held)", 1);
        assert_eq!(rows_of_the_marked("java", &outside), Some((2, vec![2, 7])));
    }

    #[test]
    fn a_java_type_parameter_is_seen_over_its_class_or_method() {
        assert_eq!(
            rows_of_the_marked(
                "java",
                "class Shelf<Kept> {\n\
                 Kept held;\n\
                 <Other> ^Kept open(Other given) { return held; }\n\
                 }\n",
            ),
            Some((1, vec![1, 2, 3]))
        );
    }

    #[test]
    fn rust_binds_in_every_kind_of_pattern() {
        for (fixture, expected) in [
            ("let held = given;\nread(^held);", Some((2, vec![2, 3]))),
            ("read(^given);", Some((1, vec![1, 2]))),
            (
                "let (one, mut two) = given;\nread(one, ^two);",
                Some((2, vec![2, 3])),
            ),
            (
                "let Shelf { deep, size: wide } = given;\nread(^deep, wide);",
                Some((2, vec![2, 3])),
            ),
            (
                "let Shelf { deep, size: wide } = given;\nread(deep, ^wide);",
                Some((2, vec![2, 3])),
            ),
            (
                "let Some(one) = given else { return };\nread(^one);",
                Some((2, vec![2, 3])),
            ),
            (
                "for (at, one) in given {\nread(^at, one);\n}",
                Some((2, vec![2, 3])),
            ),
            (
                "while let Some(one) = given {\nread(^one);\n}",
                Some((2, vec![2, 3])),
            ),
            (
                "if let Some(one) = given && let Some(two) = one {\nread(^one);\n}",
                Some((2, vec![2, 2, 3])),
            ),
            (
                "match given {\nSome(one) | Ok(one) if one > 1 => read(^one),\n_ => {}\n}",
                Some((3, vec![3, 3, 3, 3])),
            ),
            (
                "match given {\nwhole @ Some(_) => read(^whole),\n_ => {}\n}",
                Some((3, vec![3, 3])),
            ),
            (
                "let each = |one, &two: &u8| one + ^two;",
                Some((2, vec![2, 2])),
            ),
            (
                "let held = Shelf { given, size: ^given };",
                Some((1, vec![1, 2, 2])),
            ),
            ("match given {\n^None => {}\n_ => {}\n}", None),
            ("match given {\n^LIMIT => {}\n_ => {}\n}", None),
            ("read(shelf.^given);", None),
            ("read(shelf::^given);", None),
            ("^given!(1);", None),
            ("^given::sweep();", None),
            ("let held = Shelf { ^given: 1 };", None),
        ] {
            let text = format!("fn work(given: u8) {{\n{fixture}\n}}\n");
            assert_eq!(rows_of_the_marked("rust", &text), expected, "{fixture}");
        }
    }

    #[test]
    fn a_rust_name_bound_again_is_another_variable_from_there_on() {
        let text = "fn work(held: u8) {\n\
                    let held = held + 1;\n\
                    let held = read(held);\n\
                    read(held);\n\
                    }\n";
        for (marked, expected) in [
            (
                text.replacen("= held + 1", "= ^held + 1", 1),
                (1, vec![1, 2]),
            ),
            (
                text.replacen("= read(held)", "= read(^held)", 1),
                (2, vec![2, 3]),
            ),
            (
                text.replacen("\nread(held)", "\nread(^held)", 1),
                (3, vec![3, 4]),
            ),
        ] {
            assert_eq!(
                rows_of_the_marked("rust", &marked),
                Some(expected),
                "{marked}"
            );
        }
    }

    #[test]
    fn a_rust_binding_ends_with_what_it_is_bound_in() {
        for (fixture, expected) in [
            (
                "if let Some(held) = given {\n} else {\nread(^held);\n}",
                Some((1, vec![1, 4])),
            ),
            ("{\nlet held = 1;\n}\nread(^held);", Some((1, vec![1, 5]))),
            ("fn inner() {\nread(^held);\n}", None),
            (
                "fn inner(held: u8) {\nread(^held);\n}",
                Some((2, vec![2, 3])),
            ),
        ] {
            let text = format!("fn work(held: u8, given: u8) {{\n{fixture}\n}}\n");
            assert_eq!(rows_of_the_marked("rust", &text), expected, "{fixture}");
        }
        assert_eq!(
            rows_of_the_marked("rust", "fn one(held: u8) {}\nfn two() { read(^held); }\n"),
            None
        );
    }

    #[test]
    fn a_rust_generic_a_lifetime_and_a_label_are_seen_over_what_names_them() {
        for (text, expected) in [
            (
                "impl<Kept> Shelf<Kept> {\nfn open(given: ^Kept) { Kept::made() }\n}\n",
                Some((1, vec![1, 1, 2, 2])),
            ),
            (
                "fn open<const SIZE: usize>(given: Shelf<SIZE>) -> [u8; ^SIZE] {}\n",
                Some((1, vec![1, 1, 1])),
            ),
            (
                "fn open<'kept>(kept: &'^kept u8) { read(kept) }\n",
                Some((1, vec![1, 1])),
            ),
            (
                "fn open(kept: u8) {\n'kept: loop {\nbreak '^kept;\n}\n}\n",
                Some((2, vec![2, 3])),
            ),
            (
                "fn open(kept: u8) {\n'kept: loop {\nread(^kept);\n}\n}\n",
                Some((1, vec![1, 3])),
            ),
            ("fn open(given: &'^static u8) {}\n", None),
            ("fn open<Kept>(given: shop::^Kept) {}\n", None),
        ] {
            assert_eq!(rows_of_the_marked("rust", text), expected, "{text}");
        }
    }

    #[test]
    fn what_a_rust_macro_is_given_is_read_as_the_code_it_nearly_always_is() {
        for (fixture, expected) in [
            ("check!(^given);", Some((1, vec![1, 2]))),
            ("check!(shelf.^given);", None),
            ("check!(shelf::^given);", None),
            ("check!(^given::sweep());", None),
            ("check!(Shelf { ^given: 1 });", None),
            (
                "check!(many.all(|one| one.is_new()\n|| ^one == 1));",
                Some((2, vec![2, 2, 3])),
            ),
            (
                "check!(many.fold(0, |sum, (at, one): (u8, u8)| sum + ^one));",
                Some((2, vec![2, 2])),
            ),
            (
                "check!(many.map(|given| given), ^given);",
                Some((1, vec![1, 2])),
            ),
            ("check!(1 | ^given | 2);", Some((1, vec![1, 2]))),
            (
                "check!({ let held = given;\nread(^held); });",
                Some((2, vec![2, 3])),
            ),
            (
                "check!({ if let Some(held) = given { read(^held) } });",
                Some((2, vec![2, 2])),
            ),
            (
                "check!({ for one in given { read(^one) } });",
                Some((2, vec![2, 2])),
            ),
            (
                "check!(match given {\nSome(held) if held > 1 => ^held,\n_ => 0 });",
                Some((3, vec![3, 3, 3])),
            ),
            (
                "check!(match given {\nSome(held) => 1,\n_ => ^held });",
                None,
            ),
            ("table!(held => ^held);", None),
        ] {
            let text = format!("fn work(given: u8) {{\n{fixture}\n}}\n");
            assert_eq!(rows_of_the_marked("rust", &text), expected, "{fixture}");
        }
        assert_eq!(
            rows_of_the_marked(
                "rust",
                "fn work(unix: u8) {\n#[cfg(all(^unix, test))]\nread(unix);\n}\n"
            ),
            None,
            "what an attribute says is no expression"
        );
    }

    /// The word before the cursor may not be written yet, or not be a name the
    /// file writes at all.
    #[test]
    fn a_name_would_be_local_where_its_scope_is_and_nowhere_else() {
        let text = "package shop\n\nfunc open(client func()) {\n\tuse()\n}\n\nfunc other() {}\n";
        let names = LocalNames::in_text("go", text.as_bytes()).expect("the file is read");
        let inside = text.find("use").expect("the call");
        assert!(names.would_be_local("client", inside));
        assert!(!names.would_be_local("other", inside));
        assert!(!names.would_be_local("client", text.len()));
    }

    #[test]
    fn a_language_without_a_scopes_query_says_only_that_a_name_may_be_bound() {
        let text = "def sweep(given):\n    return given\n";
        let names = LocalNames::in_text("python", text.as_bytes()).expect("the file is read");
        assert_eq!(names.meaning_of("given", 10), InScope::PerhapsLocal);
        assert_eq!(names.meaning_of("sweep", 4), InScope::NotLocal);
    }

    /// What the store is given: a reference to the project's `client` in one
    /// function, and nothing of the parameter in the other.
    #[test]
    fn an_occurrence_that_means_a_local_is_not_a_reference() {
        for (language, file, text) in [
            (
                "go",
                "one.go",
                "package shop\nfunc open(client int) { use(client) }\nfunc other() { use(client) }\n",
            ),
            (
                "c",
                "one.c",
                "\nvoid open(int client) { use(client); }\nvoid other(void) { use(client); }\n",
            ),
            (
                "cpp",
                "one.cpp",
                "\nvoid open() { int client = 1; use(client); }\nvoid other() { use(client); }\n",
            ),
            (
                "java",
                "One.java",
                "class One {\nvoid open(int client) { use(client); }\nvoid other() { use(client); }\n}\n",
            ),
            (
                "rust",
                "one.rs",
                "\nfn open(client: u8) { read(client); }\nfn other() { read(client); }\n",
            ),
        ] {
            let rows = |found: Vec<crate::references::FoundInText>| -> Vec<u32> {
                found
                    .into_iter()
                    .filter(|one| one.name == "client")
                    .map(|one| one.row)
                    .collect()
            };
            let found = references_in_text(language, text.as_bytes())
                .expect("the file is read")
                .expect("the language has a references query");
            assert_eq!(rows(found), vec![2], "{language}");
            let resolution = resolution_in_file(file, text.as_bytes())
                .expect("the file is read")
                .expect("the file has a language");
            assert_eq!(rows(resolution.occurrences), vec![2], "{language}");
            // The rows of what a Rust file binds are kept beside its occurrences.
            assert_eq!(resolution.locals.is_empty(), language != "rust");
        }
    }

    #[test]
    fn a_rust_type_parameter_is_bound_over_what_it_is_written_on() {
        let text =
            "pub fn sweep<Kept: Clone, const SIZE: usize>(given: Kept) {\n}\npub struct Kept;\n";
        let resolution = resolution_in_file("one.rs", text.as_bytes())
            .expect("the file is read")
            .expect("the file has a language");
        for name in ["Kept", "SIZE"] {
            let bound: Vec<(u32, u32)> = resolution
                .locals
                .iter()
                .filter(|local| local.name == name)
                .map(|local| (local.from_row, local.to_row))
                .collect();
            assert_eq!(bound, vec![(0, 1)], "{name}");
        }
    }
}
