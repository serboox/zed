use std::collections::{HashMap, HashSet};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::rc::Rc;
use std::str::FromStr as _;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use editor::SemanticsProvider as _;
use futures::io::AllowStdIo;
use gpui::{Entity, TestAppContext};
use project::Project;
use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
use semantic_index::against_the_server::{read_message, write_message};
use semantic_index::dependencies::{Dependencies, Toolchains};
use semantic_index::{languages, per_language, walk};
use serde_json::{Value, json};
use settings::SettingsStore;
use text::ToOffset as _;
use tree_sitter::{Node, Point, Tree};

use crate::index_semantics::{IndexFirst, point_of, word_at};
use crate::{State, SymbolIndex};

const SAMPLE: usize = 1000;
const WRONG_ONES_SHOWN: usize = 25;

const OUR_SIDE_MAY_TAKE: Duration = Duration::from_secs(20 * 60);
const WARMING_UP_MAY_TAKE: Duration = Duration::from_secs(15 * 60);
const THE_SERVER_MAY_TAKE: Duration = Duration::from_secs(25 * 60);

const INITIALIZING_MAY_TAKE: Duration = Duration::from_secs(120);
const A_QUESTION_MAY_TAKE: Duration = Duration::from_secs(2);
/// The first question about a file also pays for reading that file.
const A_FIRST_QUESTION_MAY_TAKE: Duration = Duration::from_secs(20);
const QUIET_BEFORE_READY: Duration = Duration::from_secs(5);
const FILES_TO_PROBE: usize = 10;

struct Settings {
    root: PathBuf,
    language: String,
    server: String,
    sample: usize,
    seed: u64,
}

impl Settings {
    fn from_the_environment() -> Self {
        let set = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let needed = |name: &str| set(name).unwrap_or_else(|| panic!("{name} has to be set"));
        let number = |name: &str, otherwise: u64| {
            set(name).map_or(otherwise, |value| {
                value
                    .parse()
                    .unwrap_or_else(|_| panic!("{name} has to be a number"))
            })
        };
        Self {
            root: std::fs::canonicalize(needed("MEASURE_PROJECT"))
                .expect("MEASURE_PROJECT is a directory"),
            language: needed("MEASURE_LANGUAGE"),
            server: needed("MEASURE_SERVER"),
            sample: number("MEASURE_SAMPLE", SAMPLE as u64) as usize,
            seed: number("MEASURE_SEED", 1),
        }
    }
}

/// A row and a column in bytes, both from zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Position {
    row: u32,
    column: u32,
}

/// How a name is written, as far as its own file can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Written {
    Member,
    Qualified,
    Plain,
}

#[derive(Debug, Clone)]
struct Occurrence {
    path: Arc<str>,
    at: Position,
    name: String,
    written: Written,
}

struct SourceFile {
    language: String,
    text: String,
    tree: Tree,
}

/// A node with the field its parent holds it in.
#[derive(Clone, Copy)]
struct Step<'tree> {
    node: Node<'tree>,
    field: Option<&'tree str>,
}

impl SourceFile {
    fn parsed(language: &str, text: String) -> Option<Self> {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&languages::grammar_parsing(language)?)
            .ok()?;
        let tree = parser.parse(&text, None)?;
        Some(Self {
            language: language.to_string(),
            text,
            tree,
        })
    }

    fn line(&self, row: u32) -> &str {
        self.text.split('\n').nth(row as usize).unwrap_or_default()
    }

    /// The protocol counts columns in UTF-16 units.
    fn position_of(&self, row: u32, character: u32) -> Position {
        let mut left = character as usize;
        let column = self
            .line(row)
            .char_indices()
            .find(|(_, letter)| {
                let is_here = left == 0;
                left = left.saturating_sub(letter.len_utf16());
                is_here
            })
            .map_or(self.line(row).len(), |(at, _)| at);
        Position {
            row,
            column: column as u32,
        }
    }

    fn word_at(&self, at: Position) -> &str {
        let rest = self.line(at.row).get(at.column as usize..).unwrap_or("");
        let end = rest
            .find(|letter: char| !letter.is_alphanumeric() && letter != '_')
            .unwrap_or(rest.len());
        &rest[..end]
    }

    fn node_at(&self, at: Position) -> Option<Node<'_>> {
        let line = self.line(at.row);
        let mut column = at.column as usize;
        while line
            .as_bytes()
            .get(column)
            .is_some_and(u8::is_ascii_whitespace)
        {
            column += 1;
        }
        let row = at.row as usize;
        // One column wide: a range of nothing also touches the node before it.
        self.tree
            .root_node()
            .named_descendant_for_point_range(Point::new(row, column), Point::new(row, column + 1))
    }

    fn declaration_at(&self, at: Position) -> Option<Node<'_>> {
        let mut node = self.node_at(at)?;
        while !is_a_declaration_kind(node.kind()) {
            node = node.parent()?;
        }
        match node.parent() {
            Some(around) if around.kind() == "type_definition" => Some(around),
            _ => Some(node),
        }
    }

    /// What is declared at `at` with everything it is written inside of, as in
    /// `Shelf.sell.price`.
    fn python_name_at(&self, at: Position) -> Vec<&str> {
        let mut names = vec![self.word_at(at)];
        let mut node = self.node_at(at);
        while let Some(current) = node {
            node = current.parent();
            if !matches!(current.kind(), "class_definition" | "function_definition") {
                continue;
            }
            let Some(name) = current.child_by_field_name("name") else {
                continue;
            };
            let start = name.start_position();
            if (start.row, start.column) != (at.row as usize, at.column as usize) {
                names.push(name.utf8_text(self.text.as_bytes()).unwrap_or_default());
            }
        }
        names.reverse();
        names
    }

    fn is_one_declaration(&self, one: Position, other: Position) -> bool {
        if one.row == other.row {
            return true;
        }
        // A name assigned twice in one scope is one thing, as are a property
        // and its setter; what surrounds two names says nothing here.
        if self.language == "python" {
            return !self.word_at(one).is_empty()
                && self.python_name_at(one) == self.python_name_at(other);
        }
        let (first, second) = (self.declaration_at(one), self.declaration_at(other));
        let is_above = |at: Position, node: Option<Node>| {
            node.is_some_and(|node| {
                (first_row_of(node)..node.start_position().row).contains(&(at.row as usize))
            })
        };
        (first.is_some() && first == second) || is_above(other, first) || is_above(one, second)
    }

    /// Whether what is declared at `declared` is local to a function that
    /// `asked` is in too.
    fn is_local(&self, declared: Position, asked: Position) -> bool {
        let (Some(name), Some(asked)) = (self.node_at(declared), self.node_at(asked)) else {
            return false;
        };
        let mut around = name.parent();
        while let Some(node) = around {
            if is_a_function_kind(node.kind())
                && node.byte_range().contains(&asked.start_byte())
                && name_of_a_function(node) != Some(name)
            {
                return true;
            }
            around = node.parent();
        }
        false
    }

    /// Whether what is written here only announces `name`, whose body or storage
    /// is somewhere else: a prototype, an `extern`, a `typedef` or a `using` of
    /// what goes by the same name already.
    fn announces(&self, at: Position, name: &str) -> bool {
        if self.word_at(at) != name {
            return false;
        }
        let mut node = self.node_at(at);
        while let Some(current) = node {
            let text = current.utf8_text(self.text.as_bytes()).unwrap_or_default();
            match current.kind() {
                "using_declaration" | "type_definition" => return true,
                "struct_specifier" | "class_specifier" | "union_specifier" | "enum_specifier" => {
                    return current.child_by_field_name("body").is_none();
                }
                "declaration" | "field_declaration" => {
                    return text.starts_with("extern") || text.contains('(') && !text.contains('{');
                }
                "function_definition" | "compound_statement" => return false,
                _ => node = current.parent(),
            }
        }
        false
    }

    fn occurrences(&self, language: &str, path: &Arc<str>) -> Vec<Occurrence> {
        let text = self.text.as_bytes();
        let packages = match language {
            "python" => self.python_modules_imported(),
            _ => per_language::foreign_qualifiers(language, self.tree.root_node(), text, ""),
        };
        let mut found = Vec::new();
        self.each_leaf(|steps| {
            let Some(leaf) = steps.last() else {
                return;
            };
            if !matches!(
                leaf.node.kind(),
                "identifier"
                    | "field_identifier"
                    | "type_identifier"
                    | "shorthand_field_identifier"
            ) {
                return;
            }
            let Ok(name) = leaf.node.utf8_text(text) else {
                return;
            };
            if name.is_empty()
                || name == "_"
                || language == "java" && name == "var"
                || match language {
                    "python" => is_no_use_in_python(steps),
                    _ => is_no_use(steps, name),
                }
            {
                return;
            }
            let start = leaf.node.start_position();
            found.push(Occurrence {
                path: path.clone(),
                at: Position {
                    row: start.row as u32,
                    column: start.column as u32,
                },
                name: name.to_string(),
                written: how_it_is_written(steps, text, &packages),
            });
        });
        found
    }

    /// The names an `import shop` or an `import shop.shelves as shelves` gives
    /// to modules. What a `from` brings in may be anything.
    fn python_modules_imported(&self) -> HashSet<String> {
        let mut modules = HashSet::new();
        let mut walking = vec![self.tree.root_node()];
        while let Some(node) = walking.pop() {
            if node.kind() != "import_statement" {
                walking.extend(node.named_children(&mut node.walk()));
                continue;
            }
            for named in node.children_by_field_name("name", &mut node.walk()) {
                let name = match named.kind() {
                    "aliased_import" => named.child_by_field_name("alias"),
                    _ => named.named_child(0),
                };
                if let Some(name) = name.and_then(|name| name.utf8_text(self.text.as_bytes()).ok())
                {
                    modules.insert(name.to_string());
                }
            }
        }
        modules
    }

    /// Hands over every leaf with all the nodes it is in, outermost first.
    fn each_leaf<'tree>(&'tree self, mut seen: impl FnMut(&[Step<'tree>])) {
        let mut cursor = self.tree.walk();
        let mut steps = vec![Step {
            node: cursor.node(),
            field: None,
        }];
        loop {
            if cursor.goto_first_child() {
                steps.push(Step {
                    node: cursor.node(),
                    field: cursor.field_name(),
                });
                continue;
            }
            seen(&steps);
            loop {
                steps.pop();
                if cursor.goto_next_sibling() {
                    steps.push(Step {
                        node: cursor.node(),
                        field: cursor.field_name(),
                    });
                    break;
                }
                if !cursor.goto_parent() {
                    return;
                }
            }
        }
    }
}

fn is_a_declaration_kind(kind: &str) -> bool {
    match kind {
        "attribute_item" | "inner_attribute_item" => false,
        "struct_specifier" | "class_specifier" | "union_specifier" | "enum_specifier" => true,
        "parameter"
        | "type_parameter"
        | "variable_declarator"
        | "enumerator"
        | "enum_constant"
        | "enum_variant"
        | "associated_type"
        | "preproc_def"
        | "preproc_function_def"
        | "type_alias"
        | "method_elem" => true,
        _ => ["declaration", "_definition", "_item", "_spec", "_parameter"]
            .iter()
            .any(|ending| kind.ends_with(ending)),
    }
}

fn is_a_function_kind(kind: &str) -> bool {
    matches!(
        kind,
        "function_item"
            | "function_signature_item"
            | "closure_expression"
            | "function_declaration"
            | "method_declaration"
            | "func_literal"
            | "function_definition"
            | "lambda_expression"
            | "lambda"
            | "constructor_declaration"
            | "compact_constructor_declaration"
            | "static_initializer"
    )
}

fn name_of_a_function(function: Node) -> Option<Node> {
    let mut named = inside_a_declarator(function)?;
    while let Some(inside) = inside_a_declarator(named) {
        named = inside;
    }
    Some(named)
}

fn inside_a_declarator(node: Node) -> Option<Node> {
    node.child_by_field_name("declarator")
        .or_else(|| node.child_by_field_name("name"))
        .or_else(|| {
            // The C++ grammar gives this child no field.
            (node.kind() == "reference_declarator")
                .then(|| node.named_child(0))
                .flatten()
        })
}

/// The row of the first comment or attribute that belongs to a declaration.
fn first_row_of(declaration: Node) -> usize {
    let mut first = declaration;
    while let Some(above) = first.prev_named_sibling()
        && (above.kind().contains("comment") || above.kind().contains("attribute"))
        && above.end_position().row + 1 >= first.start_position().row
    {
        first = above;
    }
    first.start_position().row
}

/// Whether the last of `steps` declares its name, or is a word such as a label
/// that no go-to is asked about.
fn is_no_use(steps: &[Step], name: &str) -> bool {
    let [before @ .., leaf] = steps else {
        return true;
    };
    let Some(parent) = before.last() else {
        return true;
    };
    if steps
        .iter()
        .any(|step| matches!(step.node.kind(), "package_declaration" | "module_name"))
    {
        return true;
    }
    // A name in a pattern may be a constant or a variant, which only its first
    // letter tells here.
    let is_bound = !name.starts_with(char::is_uppercase);
    match (parent.node.kind(), leaf.field) {
        (
            "destructor_name" | "operator_name" | "lifetime" | "label" | "labeled_statement"
            | "break_statement" | "continue_statement",
            _,
        ) => true,
        ("qualified_identifier" | "template_function", Some("name")) => is_no_use(before, name),
        (
            "method_invocation"
            | "annotation"
            | "marker_annotation"
            | "scoped_identifier"
            | "scoped_type_identifier"
            | "qualified_type"
            | "struct_expression"
            | "template_type"
            | "template_method"
            | "attribute"
            | "macro_type_specifier"
            | "type_binding"
            | "preproc_ifdef"
            | "preproc_elifdef",
            Some("name"),
        )
        | ("qualified_type", Some("alias"))
        | ("parameter_pack_expansion", Some("pattern")) => false,
        (
            "struct_specifier" | "class_specifier" | "union_specifier" | "enum_specifier",
            Some("name"),
        ) => parent.node.child_by_field_name("body").is_some() || parent.field != Some("type"),
        ("field_pattern", Some("name")) => leaf.node.kind() == "shorthand_field_identifier",
        ("lambda_expression", Some("parameters"))
        | ("lambda_capture_initializer", Some("left"))
        | (_, Some("name" | "declarator" | "alias")) => true,
        (_, Some("pattern"))
        | (
            "captured_pattern"
            | "mut_pattern"
            | "or_pattern"
            | "ref_pattern"
            | "reference_pattern"
            | "slice_pattern"
            | "tuple_pattern"
            | "match_pattern"
            | "tuple_struct_pattern"
            | "closure_parameters",
            None,
        ) => is_bound,
        (
            "reference_declarator"
            | "variadic_declarator"
            | "attributed_declarator"
            | "parenthesized_declarator"
            | "structured_binding_declarator"
            | "type_parameter_declaration"
            | "variadic_type_parameter_declaration"
            | "preproc_params"
            | "parameter_list"
            | "inferred_parameters"
            | "type_parameter",
            None,
        ) => true,
        ("type_pattern" | "record_pattern_component", None) => leaf.node.kind() == "identifier",
        ("expression_list", None) => matches!(
            (
                before
                    .len()
                    .checked_sub(2)
                    .and_then(|at| before.get(at))
                    .map(|around| around.node.kind()),
                parent.field
            ),
            (
                Some("short_var_declaration" | "range_clause" | "receive_statement"),
                Some("left")
            ) | (Some("type_switch_statement"), Some("alias"))
        ),
        _ => false,
    }
}

/// The same for Python, whose grammar calls nearly every name an `identifier`
/// and leaves it to the nodes around to say what it is.
fn is_no_use_in_python(steps: &[Step]) -> bool {
    let [before @ .., leaf] = steps else {
        return true;
    };
    // `(first, *rest)` binds what the pattern around it does.
    let mut around = before.iter().rev().skip_while(|step| {
        matches!(
            step.node.kind(),
            "pattern_list" | "tuple_pattern" | "list_pattern" | "list_splat_pattern"
        )
    });
    let Some(parent) = around.next() else {
        return true;
    };
    let field = match before.last() {
        Some(direct) if direct.node == parent.node => leaf.field,
        _ => before
            .iter()
            .rev()
            .take_while(|step| step.node != parent.node)
            .last()
            .and_then(|step| step.field),
    };
    match (parent.node.kind(), field) {
        ("keyword_argument", Some("name")) => false,
        (_, Some("name" | "alias")) => true,
        (
            "assignment" | "for_statement" | "for_in_clause" | "type_alias_statement",
            Some("left"),
        ) => true,
        (
            "parameters"
            | "lambda_parameters"
            | "typed_parameter"
            | "dictionary_splat_pattern"
            | "as_pattern_target"
            | "global_statement"
            | "nonlocal_statement",
            _,
        ) => true,
        _ => false,
    }
}

fn how_it_is_written(steps: &[Step], text: &[u8], packages: &HashSet<String>) -> Written {
    let [before @ .., leaf] = steps else {
        return Written::Plain;
    };
    let Some(parent) = before.last() else {
        return Written::Plain;
    };
    let text_of = |field: &str| {
        parent
            .node
            .child_by_field_name(field)
            .and_then(|node| node.utf8_text(text).ok())
    };
    match (parent.node.kind(), leaf.field) {
        ("selector_expression", Some("field")) => match text_of("operand") {
            Some(operand) if packages.contains(operand) => Written::Qualified,
            _ => Written::Member,
        },
        ("attribute", Some("attribute")) => match text_of("object") {
            Some(object) if packages.contains(object) => Written::Qualified,
            _ => Written::Member,
        },
        // Java writes a type and a value before the dot alike, and only the
        // convention for names tells them apart.
        ("field_access", Some("field")) | ("method_invocation", Some("name")) => {
            match text_of("object") {
                Some(object) if object.starts_with(char::is_uppercase) => Written::Qualified,
                Some(_) => Written::Member,
                None => Written::Plain,
            }
        }
        ("template_function" | "template_type", Some("name")) => {
            how_it_is_written(before, text, packages)
        }
        (
            "qualified_type"
            | "qualified_identifier"
            | "scoped_identifier"
            | "scoped_type_identifier",
            Some("name"),
        ) => Written::Qualified,
        ("scoped_type_identifier", None) if leaf.node.prev_sibling().is_some() => {
            Written::Qualified
        }
        ("method_reference", None) if leaf.node.prev_sibling().is_some() => Written::Member,
        _ if leaf.node.kind() == "field_identifier" => Written::Member,
        _ => Written::Plain,
    }
}

fn every_occurrence(root: &Path, language: &str) -> Vec<Occurrence> {
    let mut paths: Vec<String> = walk::files_under(root)
        .into_iter()
        .filter_map(|path| {
            let inside = path.strip_prefix(root).ok()?;
            Some(inside.to_string_lossy().replace('\\', "/"))
        })
        .filter(|path| languages::claiming(path) == Some(language))
        .collect();
    // The walk is in the order of the disk, and the seed has to mean the same
    // sample everywhere.
    paths.sort();
    let mut found = Vec::new();
    for path in paths {
        let Ok(text) = std::fs::read_to_string(root.join(&path)) else {
            continue;
        };
        if let Some(file) = SourceFile::parsed(language, text) {
            found.extend(file.occurrences(language, &Arc::from(path)));
        }
    }
    found
}

fn next_random(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut mixed = *state;
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    mixed ^ (mixed >> 31)
}

fn chosen<T>(mut among: Vec<T>, count: usize, seed: u64) -> Vec<T> {
    let mut state = seed;
    let count = count.min(among.len());
    for at in 0..count {
        let left = (among.len() - at) as u64;
        among.swap(at, at + (next_random(&mut state) % left) as usize);
    }
    among.truncate(count);
    among
}

/// Puts the questions about one file together. The files keep their random
/// order, so a run that is out of time has still asked about a fair part.
fn file_by_file(mut sample: Vec<Occurrence>) -> Vec<Occurrence> {
    let mut order: HashMap<Arc<str>, usize> = HashMap::new();
    for one in &sample {
        let next = order.len();
        order.entry(one.path.clone()).or_insert(next);
    }
    sample.sort_by_key(|one| {
        (
            order.get(&one.path).copied().unwrap_or(usize::MAX),
            one.at.row,
            one.at.column,
        )
    });
    sample
}

#[derive(Debug, Clone)]
struct Place {
    path: PathBuf,
    at: Position,
}

/// The project as the editor holds it, with the provider every editor asks.
struct OurSide {
    // The index lives in here for as long as it is asked.
    _held: tempfile::TempDir,
    root: PathBuf,
    project: Entity<Project>,
    _index: Entity<SymbolIndex>,
    over: IndexFirst,
}

impl OurSide {
    async fn open(root: &Path, cx: &mut TestAppContext) -> Self {
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            trusted_worktrees::init(Default::default(), cx);
            // Before the project, whose events it follows, as in the editor.
            python_types::init(cx);
        });
        let project = Project::test(fs::RealFs::new(None, cx.executor()), [root], cx).await;
        let held = tempfile::tempdir().expect("a directory for the index");
        let index = cx.update(|cx| {
            crate::ensure_index_at(project.clone(), held.path().join("symbol_index"), cx)
        });
        let dependencies = Dependencies::new(
            held.path().join("dependencies"),
            Toolchains::of_this_machine(),
        );
        index.update(cx, |index, _| {
            index.use_dependencies(Arc::new(dependencies));
        });

        let worktree_id = index
            .read_with(cx, |index, _| index.worktree_id())
            .expect("the project has a directory");
        let worktree_store = project.read_with(cx, |project, _| project.worktree_store());
        cx.update(|cx| {
            TrustedWorktrees::try_get_global(cx)
                .expect("trust is kept")
                .update(cx, |trusted_worktrees, cx| {
                    trusted_worktrees.trust(
                        &worktree_store,
                        collections::HashSet::from_iter([PathTrust::Worktree(worktree_id)]),
                        cx,
                    );
                });
        });

        let until = Instant::now() + OUR_SIDE_MAY_TAKE;
        loop {
            cx.run_until_parked();
            match index.read_with(cx, |index, _| index.state().clone()) {
                State::Ready { symbols, .. } => {
                    println!("the index is ready with {symbols} symbols");
                    break;
                }
                State::Failed { reason } => panic!("the index could not be built: {reason}"),
                State::NotBuilt | State::Building => {}
            }
            assert!(Instant::now() < until, "the index was not built in time");
            cx.executor().timer(Duration::from_millis(200)).await;
        }

        let over = IndexFirst::over(&project, &index);
        Self {
            _held: held,
            root: root.to_path_buf(),
            project,
            _index: index,
            over,
        }
    }

    /// Where the editor would go from here, or `None` where the file could not
    /// be asked about.
    async fn definitions(&self, asked: &Occurrence, cx: &mut TestAppContext) -> Option<Vec<Place>> {
        let buffer = self
            .project
            .update(cx, |project, cx| {
                project.open_local_buffer(self.root.join(&*asked.path), cx)
            })
            .await
            .ok()?;
        let position = buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let start = point_of(&snapshot, asked.at.row, asked.at.column)?;
            let (range, name) = word_at(&snapshot, start)?;
            (range.start == start && name == asked.name).then(|| snapshot.anchor_before(start))
        })?;
        let Some(answering) = cx.update(|cx| {
            self.over
                .definitions(&buffer, position, editor::GotoDefinitionKind::Symbol, cx)
        }) else {
            return Some(Vec::new());
        };
        // The editor shows a failed lookup as no answer.
        let links = answering.await.ok().flatten().unwrap_or_default();
        Some(
            links
                .iter()
                .filter_map(|link| {
                    link.target.buffer.read_with(cx, |buffer, cx| {
                        let path = buffer.file()?.as_local()?.abs_path(cx);
                        let snapshot = buffer.snapshot();
                        let start =
                            snapshot.offset_to_point(link.target.range.start.to_offset(&snapshot));
                        Some(Place {
                            path: std::fs::canonicalize(&path).unwrap_or(path),
                            at: Position {
                                row: start.row,
                                column: start.column,
                            },
                        })
                    })
                })
                .collect(),
        )
    }
}

/// One place a server names, as the protocol spells it.
#[derive(Debug, Clone)]
struct Target {
    uri: String,
    row: u32,
    character: u32,
}

#[derive(Debug, Clone)]
enum Said {
    Late,
    These(Vec<Target>),
}

struct Server {
    child: Child,
    stdin: AllowStdIo<ChildStdin>,
    messages: mpsc::Receiver<Value>,
    root: PathBuf,
    language: String,
    next_id: u64,
    working_on: HashSet<String>,
    last_news: Instant,
    /// `None` for a server that never says it is ready.
    says_it_is_ready: Option<bool>,
    is_gone: bool,
    shown: Option<Arc<str>>,
}

impl Server {
    // Runs on a thread of its own, where blocking is the point.
    #[allow(clippy::disallowed_methods)]
    fn start(settings: &Settings) -> Self {
        let mut words = settings.server.split_whitespace();
        let program = words.next().expect("MEASURE_SERVER names a program");
        let mut child = Command::new(program)
            .args(words)
            .current_dir(&settings.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap_or_else(|error| panic!("{program} did not start: {error}"));
        let stdin = child.stdin.take().expect("its input is piped");
        let stdout = child.stdout.take().expect("its output is piped");
        let (heard, messages) = mpsc::channel();
        std::thread::spawn(move || {
            let mut stdout = AllowStdIo::new(BufReader::new(stdout));
            while let Ok(Some(body)) = futures::executor::block_on(read_message(&mut stdout)) {
                let Ok(message) = serde_json::from_slice::<Value>(&body) else {
                    continue;
                };
                if heard.send(message).is_err() {
                    break;
                }
            }
        });

        let mut server = Self {
            child,
            stdin: AllowStdIo::new(stdin),
            messages,
            root: settings.root.clone(),
            language: settings.language.clone(),
            next_id: 1,
            working_on: HashSet::new(),
            last_news: Instant::now(),
            says_it_is_ready: matches!(settings.language.as_str(), "java" | "rust")
                .then_some(false),
            is_gone: false,
            shown: None,
        };
        let root = uri_of(&settings.root);
        let options = match settings.language.as_str() {
            // Without this jdtls has no answer at all inside a library.
            "java" => json!({"extendedClientCapabilities": {"classFileContentsSupport": true}}),
            _ => json!({}),
        };
        server
            .request(
                "initialize",
                json!({
                    "processId": std::process::id(),
                    "rootUri": root,
                    "workspaceFolders": [{"uri": root, "name": "project"}],
                    "capabilities": {
                        "window": {"workDoneProgress": true},
                        "textDocument": {"definition": {"linkSupport": true}},
                        "experimental": {"serverStatusNotification": true},
                    },
                    "initializationOptions": options,
                }),
                INITIALIZING_MAY_TAKE,
            )
            .expect("the server answers `initialize`");
        server.notify("initialized", json!({}));
        server
    }

    fn write(&mut self, message: Value) {
        let body = message.to_string();
        if let Err(error) =
            futures::executor::block_on(write_message(&mut self.stdin, body.as_bytes()))
        {
            eprintln!("the server does not listen: {error}");
            self.is_gone = true;
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.write(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// The whole response, or `None` where it did not come in time.
    fn request(&mut self, method: &str, params: Value, within: Duration) -> Option<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let until = Instant::now() + within;
        while !self.is_gone {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.notify("$/cancelRequest", json!({"id": id}));
                return None;
            }
            if let Some(response) = self.hear(left)
                && response.get("id").and_then(Value::as_u64) == Some(id)
            {
                return Some(response);
            }
        }
        None
    }

    /// Takes one message in and hands it back where it is a response.
    fn hear(&mut self, within: Duration) -> Option<Value> {
        let message = match self.messages.recv_timeout(within) {
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Timeout) => return None,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.is_gone = true;
                return None;
            }
        };
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return Some(message);
        };
        let params = message.get("params").unwrap_or(&Value::Null);
        match method {
            "$/progress" => {
                let token = params.get("token").map(Value::to_string);
                match (token, params.pointer("/value/kind").and_then(Value::as_str)) {
                    (Some(token), Some("begin")) => {
                        self.working_on.insert(token);
                    }
                    (Some(token), Some("end")) => {
                        self.working_on.remove(&token);
                    }
                    _ => {}
                }
                self.last_news = Instant::now();
            }
            "window/workDoneProgress/create" => self.last_news = Instant::now(),
            "language/status" => {
                if params.get("type").and_then(Value::as_str) == Some("ServiceReady") {
                    self.says_it_is_ready = Some(true);
                }
                self.last_news = Instant::now();
            }
            "experimental/serverStatus" => {
                self.says_it_is_ready = params.get("quiescent").and_then(Value::as_bool);
                self.last_news = Instant::now();
            }
            _ => {}
        }
        if let Some(id) = message.get("id") {
            let result = match params.get("items").and_then(Value::as_array) {
                Some(items) if method == "workspace/configuration" => {
                    Value::Array(vec![Value::Null; items.len()])
                }
                _ => Value::Null,
            };
            let answer = json!({"jsonrpc": "2.0", "id": id, "result": result});
            self.write(answer);
        }
        None
    }

    /// Opens a file and closes the one before it. Says whether it was closed
    /// until now.
    fn show(&mut self, path: &Arc<str>) -> bool {
        if self.shown.as_ref() == Some(path) {
            return false;
        }
        if let Some(before) = self.shown.take() {
            let uri = uri_of(&self.root.join(&*before));
            self.notify(
                "textDocument/didClose",
                json!({"textDocument": {"uri": uri}}),
            );
        }
        let full = self.root.join(&**path);
        let text = std::fs::read_to_string(&full).expect("a file of the sample can be read");
        let language = self.language.clone();
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {
                "uri": uri_of(&full),
                "languageId": language,
                "version": 1,
                "text": text,
            }}),
        );
        self.shown = Some(path.clone());
        true
    }

    fn definitions(&mut self, asked: &Occurrence, within: Duration) -> Said {
        let is_first = self.show(&asked.path);
        let full = self.root.join(&*asked.path);
        let character = std::fs::read_to_string(&full)
            .ok()
            .and_then(|text| {
                let line = text.split('\n').nth(asked.at.row as usize)?;
                Some(line.get(..asked.at.column as usize)?.encode_utf16().count())
            })
            .expect("the sampled name is still in its file");
        let within = match is_first {
            true => within.max(A_FIRST_QUESTION_MAY_TAKE),
            false => within,
        };
        let response = self.request(
            "textDocument/definition",
            json!({
                "textDocument": {"uri": uri_of(&full)},
                "position": {"line": asked.at.row, "character": character},
            }),
            within,
        );
        match response {
            None => Said::Late,
            // A refusal is no answer to the reader either.
            Some(response) => {
                Said::These(targets_of(response.get("result").unwrap_or(&Value::Null)))
            }
        }
    }

    /// Waits for the server to have nothing left to announce and to answer at
    /// least one question.
    fn warm_up(&mut self, sample: &[Occurrence]) {
        let mut probes: Vec<&Occurrence> = Vec::new();
        for one in sample {
            if probes.len() < FILES_TO_PROBE
                && probes.last().is_none_or(|before| before.path != one.path)
            {
                probes.push(one);
            }
        }
        if let Some(first) = probes.first() {
            self.show(&first.path);
        }
        let until = Instant::now() + WARMING_UP_MAY_TAKE;
        loop {
            assert!(!self.is_gone, "the server went away while it was starting");
            let is_out_of_time = Instant::now() >= until;
            let is_settled = self.working_on.is_empty()
                && self.says_it_is_ready != Some(false)
                && self.last_news.elapsed() >= QUIET_BEFORE_READY;
            if is_settled || is_out_of_time {
                for probe in &probes {
                    if let Said::These(targets) = self.definitions(probe, A_FIRST_QUESTION_MAY_TAKE)
                        && !targets.is_empty()
                    {
                        if is_out_of_time {
                            println!("WARNING: the server answers but never said it was ready");
                        }
                        return;
                    }
                }
                assert!(
                    !is_out_of_time,
                    "the server answered nothing in {WARMING_UP_MAY_TAKE:?}: this run says nothing"
                );
                self.last_news = Instant::now();
            }
            self.hear(Duration::from_secs(1));
        }
    }

    fn stop(&mut self) {
        if self
            .request("shutdown", Value::Null, Duration::from_secs(10))
            .is_none()
        {
            return;
        }
        self.notify("exit", Value::Null);
        for _ in 0..50 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Err(error) = self.child.kill().and_then(|()| self.child.wait()) {
            eprintln!("the server could not be stopped: {error}");
        }
    }
}

fn uri_of(path: &Path) -> String {
    lsp::Uri::from_file_path(path)
        .expect("an absolute path")
        .to_string()
}

fn targets_of(result: &Value) -> Vec<Target> {
    let places = match result {
        Value::Null => return Vec::new(),
        Value::Array(places) => places.as_slice(),
        one => std::slice::from_ref(one),
    };
    places
        .iter()
        .filter_map(|place| {
            let uri = place.get("targetUri").or_else(|| place.get("uri"))?;
            let start = place
                .get("targetSelectionRange")
                .or_else(|| place.get("range"))?
                .get("start")?;
            Some(Target {
                uri: uri.as_str()?.to_string(),
                row: start.get("line")?.as_u64()? as u32,
                character: start.get("character")?.as_u64()? as u32,
            })
        })
        .collect()
}

fn asked_of_the_server(settings: &Settings, sample: &[Occurrence]) -> Vec<Said> {
    let mut server = Server::start(settings);
    server.warm_up(sample);
    println!("the server is ready");
    let until = Instant::now() + THE_SERVER_MAY_TAKE;
    let mut said = Vec::new();
    for one in sample {
        if Instant::now() >= until {
            println!("WARNING: out of time after {} questions", said.len());
            break;
        }
        said.push(server.definitions(one, A_QUESTION_MAY_TAKE));
        assert!(
            !server.is_gone,
            "the server went away after {} questions",
            said.len()
        );
    }
    server.stop();
    said
}

/// Where a target of the server is, in the terms of this machine's disk.
#[derive(Debug, Clone)]
enum Whereabouts {
    File(PathBuf),
    /// A class of a library, which jdtls names by its package instead of by a
    /// file.
    Class {
        container: String,
        source: String,
    },
}

#[derive(Debug, Clone)]
struct Resolved {
    file: Whereabouts,
    row: u32,
    character: u32,
}

impl Resolved {
    fn of(target: &Target) -> Option<Self> {
        let file = match target.uri.strip_prefix("jdt://contents/") {
            Some(inside) => a_class_file(inside)?,
            None => {
                let path = lsp::Uri::from_str(&target.uri).ok()?.to_file_path().ok()?;
                Whereabouts::File(std::fs::canonicalize(&path).unwrap_or(path))
            }
        };
        Some(Self {
            file,
            row: target.row,
            character: target.character,
        })
    }

    fn shown(&self, root: &Path) -> String {
        let row = self.row + 1;
        match &self.file {
            Whereabouts::File(path) => format!("{}:{row}", inside(path, root)),
            Whereabouts::Class { container, source } => format!("{container}!{source}:{row}"),
        }
    }
}

/// `java.base/java.util/Map$Entry.class?...` is written in `java/util/Map.java`.
fn a_class_file(named: &str) -> Option<Whereabouts> {
    let path = named.split('?').next()?;
    let mut parts = path.split('/');
    let (container, package, file) = (parts.next()?, parts.next()?, parts.next()?);
    let class = file.split(['$', '.']).next()?;
    let class = class.split("%24").next()?;
    Some(Whereabouts::Class {
        container: container.to_string(),
        source: format!("{}/{class}.java", package.replace('.', "/")),
    })
}

fn inside(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Project,
    Dependency,
    StandardLibrary,
}

fn origin_of(file: &Whereabouts, root: &Path, language: &str) -> Origin {
    let path = match file {
        Whereabouts::Class { container, .. } if container.ends_with(".jar") => {
            return Origin::Dependency;
        }
        Whereabouts::Class { .. } => return Origin::StandardLibrary,
        Whereabouts::File(path) => path,
    };
    // The environment is usually inside the project.
    let is_installed = language == "python"
        && path
            .components()
            .any(|part| part.as_os_str() == "site-packages");
    if path.starts_with(root) && !is_installed {
        return Origin::Project;
    }
    let written = path.to_string_lossy();
    let is_standard = match language {
        "python" => is_of_the_python_library(path),
        // A toolchain fetched by `go` itself is kept among the modules.
        "go" => !written.contains("/pkg/mod/") || written.contains("/golang.org/toolchain@"),
        "rust" => written.contains("/rustlib/src/rust/"),
        "c" | "cpp" => written.starts_with("/usr/") && !written.starts_with("/usr/local/"),
        _ => false,
    };
    match is_standard {
        true => Origin::StandardLibrary,
        false => Origin::Dependency,
    }
}

/// The module a file of Python holds, whoever keeps that file: `json/decoder`
/// for a stub of any copy of typeshed and for the interpreter's own source.
///
/// `None` for a file of the project, which is itself and nothing else.
fn python_module_at(path: &Path) -> Option<PathBuf> {
    let parts: Vec<&str> = path.iter().filter_map(|part| part.to_str()).collect();
    let after = |found: &dyn Fn(usize, &str) -> bool| {
        parts
            .iter()
            .enumerate()
            .rposition(|(at, part)| found(at, part))
            .map(|at| at + 1)
    };
    let is_versioned = |part: &str| {
        part.strip_prefix("python3")
            .is_some_and(|version| version.starts_with('.'))
    };
    let start = after(&|_, part| matches!(part, "site-packages" | "dist-packages"))
        // Typeshed keeps the stubs of a library under the library's name.
        .or_else(|| {
            after(&|at, _| {
                at.checked_sub(2).and_then(|before| parts.get(before)) == Some(&"typeshed-fallback")
                    && parts.get(at - 1) == Some(&"stubs")
            })
        })
        .or_else(|| after(&|_, part| part == "stdlib"))
        .or_else(|| after(&|_, part| is_versioned(part)))?;
    let module: PathBuf = parts.get(start..)?.iter().collect();
    // `requests-stubs` is where a package of nothing but stubs is installed.
    let module: PathBuf = module
        .iter()
        .filter_map(|part| part.to_str())
        .map(|part| part.strip_suffix("-stubs").unwrap_or(part))
        .collect();
    match module.file_stem()?.to_str()? {
        "__init__" => module.parent().map(Path::to_path_buf),
        _ => Some(module.with_extension("")),
    }
}

fn is_of_the_python_library(path: &Path) -> bool {
    let is_part = |name: &str| path.iter().any(|part| part == name);
    !is_part("site-packages")
        && !is_part("dist-packages")
        && !is_part("stubs")
        && python_module_at(path).is_some()
}

fn is_a_stub(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "pyi")
}

/// Every file an answer lies in, read and parsed once.
struct Files {
    language: String,
    read: HashMap<PathBuf, Option<Rc<SourceFile>>>,
}

impl Files {
    fn of(&mut self, path: &Path) -> Option<Rc<SourceFile>> {
        if let Some(kept) = self.read.get(path) {
            return kept.clone();
        }
        let language = path
            .to_str()
            .and_then(languages::claiming)
            .unwrap_or(&self.language);
        let file = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| SourceFile::parsed(language, text))
            .map(Rc::new);
        self.read.insert(path.to_path_buf(), file.clone());
        file
    }

    /// Whether both places declare one and the same thing of Python in two
    /// different files, as two copies of typeshed do, or a stub and its source.
    fn is_the_same_in_python(&mut self, ours: &Place, theirs: &Resolved) -> bool {
        let Whereabouts::File(path) = &theirs.file else {
            return false;
        };
        if *path == ours.path
            || self.language != "python"
            || python_module_at(path).is_none()
            || python_module_at(path) != python_module_at(&ours.path)
        {
            return false;
        }
        let (Some(our_file), Some(their_file)) = (self.of(&ours.path), self.of(path)) else {
            return false;
        };
        let their_place = their_file.position_of(theirs.row, theirs.character);
        // The start of a file stands for the module.
        let start = Position { row: 0, column: 0 };
        match (ours.at == start, their_place == start) {
            (true, true) => true,
            (false, false) => {
                our_file.python_name_at(ours.at) == their_file.python_name_at(their_place)
            }
            _ => false,
        }
    }

    fn is_right(&mut self, ours: &Place, theirs: &Resolved) -> bool {
        if let Whereabouts::File(path) = &theirs.file
            && is_a_stub(path) == is_a_stub(&ours.path)
            && self.is_the_same_in_python(ours, theirs)
        {
            return true;
        }
        match &theirs.file {
            Whereabouts::File(path) if *path != ours.path => return false,
            Whereabouts::Class { source, .. } if !ours.path.ends_with(source) => return false,
            // The rows of a class without sources are those of decompiled text.
            Whereabouts::Class { container, .. } if container.ends_with(".jar") => return true,
            Whereabouts::File(_) | Whereabouts::Class { .. } => {}
        }
        self.of(&ours.path)
            .map_or(ours.at.row == theirs.row, |file| {
                let theirs = file.position_of(theirs.row, theirs.character);
                file.is_one_declaration(ours.at, theirs)
            })
    }

    fn why_wrong(&mut self, ours: &Place, theirs: &Resolved, name: &str) -> Why {
        let Whereabouts::File(path) = &theirs.file else {
            return match &theirs.file {
                Whereabouts::Class { source, .. } if ours.path.ends_with(source) => Why::SameFile,
                _ => Why::OtherFile,
            };
        };
        if *path != ours.path {
            let is_named = |part: Option<&std::ffi::OsStr>| part.is_some_and(|part| part == name);
            let is_a_module = theirs.row == 0
                && theirs.character == 0
                && (is_named(path.file_stem())
                    || is_named(path.parent().and_then(Path::file_name)));
            return match is_a_module {
                true => Why::ModuleFile,
                false => Why::OtherFile,
            };
        }
        let is_inside = self.of(path).is_some_and(|file| {
            let theirs = file.position_of(theirs.row, theirs.character);
            file.word_at(theirs) == name
                && file
                    .declaration_at(ours.at)
                    .zip(file.node_at(theirs))
                    .is_some_and(|(around, node)| around.byte_range().contains(&node.start_byte()))
        });
        match is_inside {
            true => Why::SameNameInside,
            false => Why::SameFile,
        }
    }

    /// Whether of our place and the server's one announces what the other
    /// declares. Such an answer is still counted as wrong.
    fn is_the_other_declaration(&mut self, ours: &Place, theirs: &Resolved, name: &str) -> bool {
        let Whereabouts::File(path) = &theirs.file else {
            return false;
        };
        if self.language == "python" {
            return self.is_the_same_in_python(ours, theirs);
        }
        let (Some(our_file), Some(their_file)) = (self.of(&ours.path), self.of(path)) else {
            return false;
        };
        let their_place = their_file.position_of(theirs.row, theirs.character);
        our_file.word_at(ours.at) == name
            && their_file.word_at(their_place) == name
            && (our_file.announces(ours.at, name) || their_file.announces(their_place, name))
    }

    fn judge(&mut self, ours: &[Place], theirs: &[Resolved], name: &str) -> Verdict {
        let mut is_right = |place: &Place| theirs.iter().any(|one| self.is_right(place, one));
        match ours {
            [] => Verdict::Nothing,
            [only] if is_right(only) => Verdict::Right,
            [only] => Verdict::Wrong(
                theirs
                    .first()
                    .map_or(Why::OtherFile, |first| self.why_wrong(only, first, name)),
            ),
            several => match several.iter().position(is_right) {
                Some(before) => Verdict::Among { rank: before + 1 },
                None => Verdict::NotAmong,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// Such as a constructor inside the class that was named instead.
    SameNameInside,
    /// The server went to the file of a module, and not to what declares it.
    ModuleFile,
    SameFile,
    OtherFile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Right,
    Wrong(Why),
    Among { rank: usize },
    NotAmong,
    Nothing,
}

#[derive(Debug, Default)]
struct Tally {
    right: usize,
    wrong: usize,
    wrong_same_name_inside: usize,
    wrong_module_file: usize,
    wrong_same_file: usize,
    listed: usize,
    listed_first: usize,
    ranks: usize,
    not_listed: usize,
    nothing: usize,
}

impl Tally {
    fn add(&mut self, verdict: Verdict) {
        match verdict {
            Verdict::Right => self.right += 1,
            Verdict::Wrong(why) => {
                self.wrong += 1;
                match why {
                    Why::SameNameInside => self.wrong_same_name_inside += 1,
                    Why::ModuleFile => self.wrong_module_file += 1,
                    Why::SameFile => self.wrong_same_file += 1,
                    Why::OtherFile => {}
                }
            }
            Verdict::Among { rank } => {
                self.listed += 1;
                self.listed_first += usize::from(rank == 1);
                self.ranks += rank;
            }
            Verdict::NotAmong => self.not_listed += 1,
            Verdict::Nothing => self.nothing += 1,
        }
    }

    fn answered(&self) -> usize {
        self.right + self.wrong + self.listed + self.not_listed
    }

    fn asked(&self) -> usize {
        self.answered() + self.nothing
    }

    fn mean_rank(&self) -> Option<f64> {
        (self.listed > 0).then(|| self.ranks as f64 / self.listed as f64)
    }

    fn row(&self, title: &str) -> String {
        format!(
            "{title:<18}{:>7}{:>7}{:>7}{:>9}{:>7}{:>9}{:>9}{:>11}{:>12}",
            self.asked(),
            self.right,
            self.wrong,
            self.listed,
            self.mean_rank()
                .map_or("-".to_string(), |rank| format!("{rank:.1}")),
            self.not_listed,
            self.nothing,
            as_share(self.answered(), self.asked()),
            as_share(self.right, self.right + self.wrong),
        )
    }

    fn as_json(&self) -> Value {
        json!({
            "asked": self.asked(),
            "one_right": self.right,
            "one_wrong": self.wrong,
            "one_wrong_same_name_inside": self.wrong_same_name_inside,
            "one_wrong_module_file": self.wrong_module_file,
            "one_wrong_same_file": self.wrong_same_file,
            "several_with_the_right_one": self.listed,
            "several_with_the_right_one_first": self.listed_first,
            "several_mean_rank": self.mean_rank(),
            "several_without_the_right_one": self.not_listed,
            "nothing": self.nothing,
        })
    }
}

fn as_share(part: usize, whole: usize) -> String {
    match whole {
        0 => "-".to_string(),
        _ => format!("{:.1}%", part as f64 * 100.0 / whole as f64),
    }
}

/// What the editor says where the server has no answer to compare it with.
#[derive(Debug, Default)]
struct Unchecked {
    one: usize,
    several: usize,
    nothing: usize,
}

impl Unchecked {
    fn add(&mut self, ours: &[Place]) {
        match ours {
            [] => self.nothing += 1,
            [_] => self.one += 1,
            _ => self.several += 1,
        }
    }

    fn as_json(&self) -> Value {
        json!({"one": self.one, "several": self.several, "nothing": self.nothing})
    }
}

#[derive(Default)]
struct Report {
    all: Tally,
    in_the_project: Tally,
    in_a_dependency: Tally,
    in_the_standard_library: Tally,
    local: Tally,
    member: Tally,
    qualified: Tally,
    plain: Tally,
    server_is_silent: Unchecked,
    server_is_late: Unchecked,
    declarations_left_out: usize,
    not_asked: usize,
    /// How many of the wrong single answers name the other declaration of what
    /// the server names.
    the_other_declaration: usize,
    wrong_ones: Vec<String>,
}

impl Report {
    fn of(
        settings: &Settings,
        sample: &[Occurrence],
        ours: &[Option<Vec<Place>>],
        said: &[Said],
    ) -> Self {
        let mut report = Self::default();
        let mut files = Files {
            language: settings.language.clone(),
            read: HashMap::new(),
        };
        for (at, asked) in sample.iter().enumerate() {
            let (Some(Some(ours)), Some(said)) = (ours.get(at), said.get(at)) else {
                report.not_asked += 1;
                continue;
            };
            let Said::These(targets) = said else {
                report.server_is_late.add(ours);
                continue;
            };
            let theirs: Vec<Resolved> = targets.iter().filter_map(Resolved::of).collect();
            let Some(first) = theirs.first() else {
                report.server_is_silent.add(ours);
                continue;
            };
            let here = settings.root.join(&*asked.path);
            let asked_file = files.of(&here);
            let is_here =
                |one: &Resolved| matches!(&one.file, Whereabouts::File(path) if *path == here);
            let position = |one: &Resolved| {
                asked_file
                    .as_ref()
                    .filter(|_| is_here(one))
                    .map(|file| file.position_of(one.row, one.character))
            };
            if theirs.iter().all(|one| position(one) == Some(asked.at)) {
                report.declarations_left_out += 1;
                continue;
            }

            let verdict = files.judge(ours, &theirs, &asked.name);
            report.all.add(verdict);
            match origin_of(&first.file, &settings.root, &settings.language) {
                Origin::Project => report.in_the_project.add(verdict),
                Origin::Dependency => report.in_a_dependency.add(verdict),
                Origin::StandardLibrary => report.in_the_standard_library.add(verdict),
            }
            let is_local = asked_file
                .as_ref()
                .zip(position(first))
                .is_some_and(|(file, declared)| file.is_local(declared, asked.at));
            match asked.written {
                Written::Member => report.member.add(verdict),
                Written::Qualified => report.qualified.add(verdict),
                Written::Plain if is_local => report.local.add(verdict),
                Written::Plain => report.plain.add(verdict),
            }
            let (Verdict::Wrong(why), [only]) = (verdict, ours.as_slice()) else {
                continue;
            };
            let is_the_other = files.is_the_other_declaration(only, first, &asked.name);
            report.the_other_declaration += usize::from(is_the_other);
            // A stub beside its source is most of what differs in Python, and
            // would leave no room for what is really wrong.
            if is_the_other && settings.language == "python" {
                continue;
            }
            if report.wrong_ones.len() < WRONG_ONES_SHOWN {
                let remark = match is_the_other {
                    true => ", the other declaration",
                    false => "",
                };
                report.wrong_ones.push(format!(
                    "{}:{}:{} {}\n    ours   {}:{}\n    server {} ({why:?}{remark})",
                    asked.path,
                    asked.at.row + 1,
                    asked.at.column + 1,
                    asked.name,
                    inside(&only.path, &settings.root),
                    only.at.row + 1,
                    first.shown(&settings.root),
                ));
            }
        }
        report
    }

    fn print(&self, settings: &Settings, sampled: usize, seconds: [u64; 2]) {
        println!(
            "\ngo-to-definition for {} in {}, against `{}`, {sampled} names, seed {}\n",
            settings.language,
            settings.root.display(),
            settings.server,
            settings.seed
        );
        println!(
            "{:<18}{:>7}{:>7}{:>7}{:>9}{:>7}{:>9}{:>9}{:>11}{:>12}",
            "",
            "asked",
            "right",
            "wrong",
            "in list",
            "rank",
            "not in",
            "nothing",
            "answered",
            "right of 1"
        );
        for (title, tally) in [
            ("all", &self.all),
            ("in the project", &self.in_the_project),
            ("in a dependency", &self.in_a_dependency),
            ("standard library", &self.in_the_standard_library),
            ("local", &self.local),
            ("member", &self.member),
            ("qualified", &self.qualified),
            ("plain", &self.plain),
        ] {
            println!("{}", tally.row(title));
        }
        for (title, unchecked) in [
            ("no answer from the server", &self.server_is_silent),
            ("the server was too slow", &self.server_is_late),
        ] {
            println!(
                "{title}: ours one {}, several {}, nothing {}",
                unchecked.one, unchecked.several, unchecked.nothing
            );
        }
        println!(
            "left out: {} declarations, {} not asked",
            self.declarations_left_out, self.not_asked
        );
        println!(
            "of the wrong single answers {} name the other declaration of the same thing",
            self.the_other_declaration
        );
        println!("\nwrong single answers ({} shown):", self.wrong_ones.len());
        for wrong in &self.wrong_ones {
            println!("  {wrong}");
        }
        let [our_seconds, server_seconds] = seconds;
        println!(
            "\n{}",
            json!({
                "language": settings.language,
                "project": settings.root.display().to_string(),
                "server": settings.server,
                "seed": settings.seed,
                "sampled": sampled,
                "all": self.all.as_json(),
                "by_origin": {
                    "project": self.in_the_project.as_json(),
                    "dependency": self.in_a_dependency.as_json(),
                    "standard_library": self.in_the_standard_library.as_json(),
                },
                "by_kind": {
                    "local": self.local.as_json(),
                    "member": self.member.as_json(),
                    "qualified": self.qualified.as_json(),
                    "plain": self.plain.as_json(),
                },
                "server_silent": self.server_is_silent.as_json(),
                "server_late": self.server_is_late.as_json(),
                "wrong_but_the_other_declaration": self.the_other_declaration,
                "declarations_left_out": self.declarations_left_out,
                "not_asked": self.not_asked,
                "our_seconds": our_seconds,
                "server_seconds": server_seconds,
            })
        );
    }
}

#[gpui::test]
#[ignore = "reads a real project and starts a real language server, so it is run by hand"]
async fn how_often_go_to_definition_is_right(cx: &mut TestAppContext) {
    let settings = Settings::from_the_environment();
    let every = every_occurrence(&settings.root, &settings.language);
    println!("{} names are written in the project", every.len());
    let sample = file_by_file(chosen(every, settings.sample, settings.seed));
    assert!(!sample.is_empty(), "no names of this language to ask about");

    // Our side first: a server may write files into the project, and the index
    // would read them.
    let started = Instant::now();
    let our_side = OurSide::open(&settings.root, cx).await;
    let mut ours = Vec::new();
    for one in &sample {
        if started.elapsed() >= OUR_SIDE_MAY_TAKE {
            println!("WARNING: our side is out of time after {}", ours.len());
            break;
        }
        ours.push(our_side.definitions(one, cx).await);
    }
    let our_seconds = started.elapsed().as_secs();

    let started = Instant::now();
    let said = std::thread::scope(|scope| {
        scope
            .spawn(|| asked_of_the_server(&settings, &sample))
            .join()
    })
    .expect("the server is asked to the end");
    let server_seconds = started.elapsed().as_secs();

    Report::of(&settings, &sample, &ours, &said).print(
        &settings,
        sample.len(),
        [our_seconds, server_seconds],
    );
}

fn names_used(language: &str, text: &str) -> Vec<(String, Written)> {
    let file = SourceFile::parsed(language, text.to_string()).expect("the text is parsed");
    file.occurrences(language, &Arc::from("a file"))
        .into_iter()
        .map(|one| (one.name, one.written))
        .collect()
}

fn used(name: &str, written: Written) -> (String, Written) {
    (name.to_string(), written)
}

#[test]
fn only_uses_are_sampled_and_never_declarations() {
    assert_eq!(
        names_used(
            "go",
            "package shop\n\nimport \"fmt\"\n\n\
             func sell(shelf Shelf) {\n\tprice := shelf.Price\n\tfmt.Println(price)\n}\n"
        ),
        [
            used("Shelf", Written::Plain),
            used("shelf", Written::Plain),
            used("Price", Written::Member),
            used("fmt", Written::Plain),
            used("Println", Written::Qualified),
            used("price", Written::Plain),
        ]
    );
    assert_eq!(
        names_used(
            "rust",
            "fn sell(shelf: &Shelf) {\n    let price = shelf.price();\n    shop::pay(price);\n}\n"
        ),
        [
            used("Shelf", Written::Plain),
            used("shelf", Written::Plain),
            used("price", Written::Member),
            used("shop", Written::Plain),
            used("pay", Written::Qualified),
            used("price", Written::Plain),
        ]
    );
    assert_eq!(
        names_used(
            "c",
            "struct shelf { int price; };\n\
             int sell(struct shelf *held) {\n    int price = held->price;\n    return price;\n}\n"
        ),
        [
            used("shelf", Written::Plain),
            used("held", Written::Plain),
            used("price", Written::Member),
            used("price", Written::Plain),
        ]
    );
    assert_eq!(
        names_used(
            "java",
            "class Shop {\n    int sell(Shelf shelf) {\n        int price = shelf.price();\n        \
             return Math.abs(price);\n    }\n}\n"
        ),
        [
            used("Shelf", Written::Plain),
            used("shelf", Written::Plain),
            used("price", Written::Member),
            used("Math", Written::Plain),
            used("abs", Written::Qualified),
            used("price", Written::Plain),
        ]
    );
}

#[test]
fn a_name_python_binds_is_no_use_of_it() {
    assert_eq!(
        names_used(
            "python",
            "import shop.shelves as shelves\n\n\n\
             def sell(shelf: Shelf, *rest, count=LIMIT):\n    \
             first, (second, *others) = shelf.prices\n    \
             for price in rest:\n        first += price\n    \
             with shelves.open(path=second) as held:\n        held.close()\n"
        ),
        [
            used("shop", Written::Plain),
            used("shelves", Written::Plain),
            used("Shelf", Written::Plain),
            used("LIMIT", Written::Plain),
            used("shelf", Written::Plain),
            used("prices", Written::Member),
            used("rest", Written::Plain),
            used("first", Written::Plain),
            used("price", Written::Plain),
            used("shelves", Written::Plain),
            used("open", Written::Qualified),
            used("path", Written::Plain),
            used("second", Written::Plain),
            used("held", Written::Plain),
            used("close", Written::Member),
        ]
    );
}

#[test]
fn a_module_of_python_is_known_by_its_name_wherever_it_is_kept() {
    let module = |path: &str| python_module_at(Path::new(path));
    for same in [
        "/cache/python_stubs/stdlib/json/__init__.pyi",
        "/npm/pyright/dist/typeshed-fallback/stdlib/json/__init__.pyi",
        "/usr/lib/python3.12/json/__init__.py",
    ] {
        assert_eq!(module(same), Some(PathBuf::from("json")), "{same}");
        assert!(is_of_the_python_library(Path::new(same)), "{same}");
    }
    for same in [
        "/work/shop/.venv/lib/python3.12/site-packages/requests/api.py",
        "/npm/pyright/dist/typeshed-fallback/stubs/requests/requests/api.pyi",
        "/work/shop/.venv/lib/python3.12/site-packages/requests-stubs/api.pyi",
    ] {
        assert_eq!(module(same), Some(PathBuf::from("requests/api")), "{same}");
        assert!(!is_of_the_python_library(Path::new(same)), "{same}");
    }
    assert_eq!(module("/work/shop/shelves.py"), None);
}

#[test]
fn two_copies_of_one_python_declaration_are_told_from_two_declarations() {
    let held = tempfile::tempdir().expect("a directory");
    let written = |path: &str, text: &str| {
        let path = held.path().join(path);
        std::fs::create_dir_all(path.parent().expect("a directory")).expect("the directory");
        std::fs::write(&path, text).expect("the file");
        path
    };
    const STUB: &str =
        "class list:\n    def append(self): ...\nclass deque:\n    def append(self): ...\n";
    let ours = written("ours/stdlib/shelves.pyi", STUB);
    let theirs = written("theirs/stdlib/shelves.pyi", &format!("import os\n{STUB}"));
    let source = written(
        "lib/python3.12/shelves.py",
        "class list:\n    def append(self):\n        pass\n",
    );
    let mut files = Files {
        language: "python".to_string(),
        read: HashMap::new(),
    };
    let place = Place {
        path: ours,
        at: Position { row: 1, column: 8 },
    };
    let mut judged = |path: &Path, row| {
        let theirs = Resolved {
            file: Whereabouts::File(path.to_path_buf()),
            row,
            character: 8,
        };
        (
            files.is_right(&place, &theirs),
            files.is_the_other_declaration(&place, &theirs, "append"),
        )
    };
    assert_eq!(judged(&theirs, 2), (true, true), "the other copy");
    assert_eq!(judged(&theirs, 4), (false, false), "of another class");
    assert_eq!(judged(&source, 1), (false, true), "the source of a stub");
}

#[test]
fn a_python_name_assigned_twice_in_one_scope_is_one_declaration() {
    let file = SourceFile::parsed(
        "python",
        "def sell():\n    price = 1\n    price = 2\n    count = 3\n\n\ndef buy():\n    price = 4\n"
            .to_string(),
    )
    .expect("the text is parsed");
    let at = |row| Position { row, column: 4 };
    assert!(file.is_one_declaration(at(1), at(2)));
    assert!(!file.is_one_declaration(at(1), at(3)));
    assert!(!file.is_one_declaration(at(1), at(7)));
}

#[test]
fn a_seed_always_means_the_same_sample() {
    let sample = |seed| chosen((0..100).collect::<Vec<_>>(), 10, seed);
    assert_eq!(sample(1), sample(1));
    assert_ne!(sample(1), sample(2));
    let distinct: HashSet<_> = sample(1).into_iter().collect();
    assert_eq!(distinct.len(), 10);
}

#[test]
fn an_attribute_is_part_of_a_declaration_and_a_field_of_a_type_is_not() {
    let file = SourceFile::parsed(
        "rust",
        "#[derive(Clone)]\npub struct Shelf {\n    price: u32,\n}\n".to_string(),
    )
    .expect("the text is parsed");
    let at = |row, column| Position { row, column };
    assert!(file.is_one_declaration(at(1, 11), at(0, 9)));
    assert!(!file.is_one_declaration(at(1, 11), at(2, 4)));
}

#[test]
fn a_line_that_only_announces_is_told_from_the_one_that_declares() {
    let file = SourceFile::parsed(
        "cpp",
        "typedef struct shelf shelf;\nstruct shelf { int price; };\nextern int limit;\n\
         int limit = 1;\nint sell(int price);\nint sell(int price) { return price; }\n"
            .to_string(),
    )
    .expect("the text is parsed");
    for (row, column, name, expected) in [
        (0, 21, "shelf", true),
        (1, 7, "shelf", false),
        (2, 11, "limit", true),
        (3, 4, "limit", false),
        (4, 4, "sell", true),
        (5, 4, "sell", false),
        (5, 4, "limit", false),
    ] {
        assert_eq!(
            file.announces(Position { row, column }, name),
            expected,
            "{name} on row {row}"
        );
    }
}

#[test]
fn a_class_of_a_library_is_found_by_its_package() {
    let Some(Whereabouts::Class { container, source }) =
        a_class_file("java.base/java.util/Map$Entry.class?=shop/")
    else {
        panic!("a class is named");
    };
    assert_eq!(container, "java.base");
    assert_eq!(source, "java/util/Map.java");
}
