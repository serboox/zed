use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;

use anyhow::Result;
use tree_sitter::Node;

use super::{
    BODY_ENDS, BODY_STARTS, BuiltOn, Implementing, Lacking, Member, Place, Source, Stubs,
    everything_in, is_inside, on_one_line, part_of_kind, parts_of,
};
use crate::meaning::{Meaning, Meant, in_the_rust_prelude, inline_modules_around};
use crate::modules;
use crate::said::{What, said_by_a_use};

const A_TRAIT: &str = "trait_item";

/// How many `use` lines one name is followed through.
const MOST_STEPS: usize = 8;

pub(super) fn lacking_at(
    asked: &Implementing,
    at: usize,
    of: Option<&str>,
) -> Result<Option<Lacking>> {
    let source = asked.open_source();
    let Some(block) = block_around(&source, at) else {
        return Ok(None);
    };
    let (Some(named), Some(body)) = (
        block.child_by_field_name("trait"),
        block.child_by_field_name("body"),
    ) else {
        return Ok(None);
    };
    let is_a_refusal = everything_in(block).iter().any(|part| part.kind() == "!");
    if is_a_refusal {
        return Ok(None);
    }
    let (path, given) = match named.kind() {
        "generic_type" => (
            named.child_by_field_name("type").unwrap_or(named),
            named.child_by_field_name("type_arguments"),
        ),
        _ => (named, None),
    };
    let last = path.child_by_field_name("name").unwrap_or(path);
    let name = source.text_of(last).to_string();
    if of.is_some_and(|of| of != name) {
        return Ok(None);
    }

    let Some(declared) = trait_named(asked, last, &name)? else {
        return Ok(Some(Lacking {
            built_on: vec![BuiltOn { name, lacks: None }],
            count: 0,
            are_methods: true,
            stubs: None,
        }));
    };
    let Some(declaration) = declared
        .source
        .declaration(&[A_TRAIT], &declared.name, declared.line)
    else {
        return Ok(None);
    };
    let place = Place::at_the_end_of(
        body,
        end_of_the_last_in(body),
        block,
        &source.text,
        asked.indentation,
    );
    let writing = Writing {
        there: &declared.source,
        given: arguments_given(&source, given, &declared.source, declaration),
        paths: Paths::between(
            asked,
            (&source, block, source.text_of(path)),
            (&declared.source, declaration),
        )?,
        room: place.as_ref().map_or(usize::MAX, Place::room),
    };
    let written = written_in(&source, body);
    let missing: Vec<(Member, bool)> = writing.members_beside(declaration, &written);
    let count = missing.len();
    let are_methods = missing.iter().all(|(_, is_a_method)| *is_a_method);
    let is_under_a_line = parts_of(body)
        .last()
        .is_some_and(|last| !matches!(last.kind(), "function_item" | "macro_invocation"));
    let members: Vec<Member> = missing.into_iter().map(|(member, _)| member).collect();
    let stubs = place.and_then(|mut place| {
        if is_under_a_line && members.first().is_some_and(|first| first.is_a_line) {
            place.before = "\n".to_string();
        }
        let (change, first_body) = place.filled_with(&members)?;
        Some(Stubs {
            changes: vec![change],
            first_body: (0, first_body),
            imports: Vec::new(),
        })
    });
    Ok(Some(Lacking {
        built_on: vec![BuiltOn {
            name,
            lacks: Some(count),
        }],
        count,
        are_methods,
        stubs,
    }))
}

/// The `impl` around a place, with no body of a function between the two.
fn block_around<'tree>(source: &'tree Source, at: usize) -> Option<Node<'tree>> {
    let mut node = source.tree.root_node().descendant_for_byte_range(at, at)?;
    loop {
        match node.kind() {
            "impl_item" => return Some(node),
            "block" | "parameters" | "mod_item" | "function_item" | "macro_invocation"
                if is_inside(node, at) =>
            {
                return None;
            }
            _ => node = node.parent()?,
        }
    }
}

fn end_of_the_last_in(body: Node) -> Option<usize> {
    let last = body.named_child_count().checked_sub(1)?;
    Some(body.named_child(last as u32)?.end_byte())
}

struct Declared {
    source: Rc<Source>,
    /// Its own name, which a `use … as` may have changed where it is implemented.
    name: String,
    line: Option<u32>,
}

fn trait_named(asked: &Implementing, word: Node, name: &str) -> Result<Option<Declared>> {
    let meaning = Meaning::new(
        asked.store,
        asked.surroundings,
        &asked.asker.path,
        asked.text,
    );
    let found = match meaning.of(word.start_byte())? {
        Meant::This(one) => asked.source_of(&one).map(|source| (source, one)),
        Meant::Outside { among, .. } => asked.found_abroad(among),
        Meant::CannotTell => None,
    };
    if let Some((source, one)) = found.filter(|(_, one)| one.kind == A_TRAIT) {
        return Ok(Some(Declared {
            source,
            line: Some(one.line),
            name: one.name,
        }));
    }
    // One written since the file was saved is in no index yet.
    let source = asked.open_source();
    let is_in_the_file = source.declaration(&[A_TRAIT], name, None).is_some();
    Ok(is_in_the_file.then(|| Declared {
        source,
        name: name.to_string(),
        line: None,
    }))
}

/// What the members of a body are, by kind and name: a type may be called as a function is.
fn written_in(source: &Source, body: Node) -> HashSet<(&'static str, String)> {
    parts_of(body)
        .filter_map(|member| {
            let kind = kind_of(member)?;
            let name = member.child_by_field_name("name")?;
            Some((kind, source.text_of(name).to_string()))
        })
        .collect()
}

fn kind_of(member: Node) -> Option<&'static str> {
    Some(match member.kind() {
        "function_item" | "function_signature_item" => "fn",
        "type_item" | "associated_type" => "type",
        "const_item" => "const",
        _ => return None,
    })
}

/// The names of the generic parameters of a declaration, lifetimes with their quote.
fn parameters_of<'tree, 'source>(
    source: &'source Source,
    declaration: Node<'tree>,
) -> Vec<(Node<'tree>, &'source str)> {
    declaration
        .child_by_field_name("type_parameters")
        .into_iter()
        .flat_map(parts_of)
        .filter_map(|parameter| {
            let name = parameter.child_by_field_name("name")?;
            Some((parameter, source.text_of(name)))
        })
        .collect()
}

/// What stands for the parameters of a trait in one `impl` of it, as the `impl` writes it.
fn arguments_given(
    here: &Source,
    given: Option<Node>,
    there: &Source,
    declaration: Node,
) -> HashMap<String, String> {
    let (lifetimes, others): (Vec<Node>, Vec<Node>) = given
        .into_iter()
        .flat_map(parts_of)
        .partition(|argument| argument.kind() == "lifetime");
    let (mut lifetimes, mut others) = (lifetimes.into_iter(), others.into_iter());
    let mut arguments = HashMap::new();
    for (parameter, name) in parameters_of(there, declaration) {
        let argument = match parameter.kind() {
            "lifetime_parameter" => lifetimes.next(),
            _ => others.next(),
        };
        let left_out = || {
            parameter
                .child_by_field_name("default_type")
                .or_else(|| parameter.child_by_field_name("value"))
                .map(|default| on_one_line(&with_arguments(there, default, &arguments)))
        };
        let argument = argument
            .map(|argument| on_one_line(here.text_of(argument)))
            .or_else(left_out);
        if let Some(argument) = argument {
            arguments.insert(name.to_string(), argument);
        }
    }
    arguments
}

/// A type with the arguments in place of the parameters it names.
fn with_arguments(source: &Source, node: Node, arguments: &HashMap<String, String>) -> String {
    if node.child_count() == 0 {
        let text = source.text_of(node);
        return match arguments.get(text) {
            Some(argument) if node.kind() == "type_identifier" => argument.clone(),
            _ => text.to_string(),
        };
    }
    let mut written = String::new();
    let mut ended_at = node.start_byte();
    let mut cursor = node.walk();
    for part in node.children(&mut cursor) {
        written.push_str(
            source
                .text
                .get(ended_at..part.start_byte())
                .unwrap_or_default(),
        );
        written.push_str(&with_arguments(source, part, arguments));
        ended_at = part.end_byte();
    }
    written
}

/// The names of one module, as far as its own text says.
struct Module {
    /// `crate::stock`, or nothing where it is not known.
    path: String,
    /// What each name brought in by a `use` stands for, and whether it is handed on.
    uses: Vec<(String, String, bool)>,
    globs: Vec<String>,
    declared: HashSet<String>,
}

impl Module {
    /// The module `node` is written in, whose file is the module `path`.
    fn around(source: &Source, node: Node, path: &str) -> Self {
        let mut items = node;
        while let Some(parent) = items.parent() {
            items = parent;
            let is_a_module = items.kind() == "declaration_list"
                && items
                    .parent()
                    .is_some_and(|module| module.kind() == "mod_item");
            if is_a_module {
                break;
            }
        }
        let mut module = Self {
            path: inline_modules_around(node, source.text.as_bytes())
                .iter()
                .fold(path.to_string(), |path, inline| format!("{path}::{inline}")),
            uses: Vec::new(),
            globs: Vec::new(),
            declared: HashSet::new(),
        };
        for item in parts_of(items) {
            if item.kind() == "use_declaration" {
                let is_handed_on = part_of_kind(item, "visibility_modifier").is_some();
                for said in said_by_a_use(item, source.text.as_bytes()) {
                    match said.what {
                        What::ImportsAll => module.globs.push(said.means),
                        _ => module.uses.push((said.name, said.means, is_handed_on)),
                    }
                }
            } else if let Some(name) = item.child_by_field_name("name") {
                module.declared.insert(source.text_of(name).to_string());
            }
        }
        module
    }

    fn brings_in(&self, name: &str) -> Option<(&str, bool)> {
        self.uses
            .iter()
            .find(|(bound, _, _)| bound == name)
            .map(|(_, means, is_handed_on)| (means.as_str(), *is_handed_on))
    }

    /// The path from the root of a crate that `path` stands for where it is written in the
    /// module. What nothing says anything of stays as it is.
    fn whole(&self, path: &str) -> String {
        let mut path = path.to_string();
        for _ in 0..MOST_STEPS {
            let (first, rest) = split_off(&path);
            let further = match first {
                "crate" => break,
                "self" => joined(&self.path, rest),
                "super" => match self.path.rsplit_once("::") {
                    Some((above, _)) => {
                        let mut above = above;
                        let mut rest = rest;
                        while let Some(below) = rest
                            .map(split_off)
                            .filter(|(first, _)| *first == "super")
                            .map(|(_, below)| below)
                        {
                            above = above.rsplit_once("::").map_or(above, |(above, _)| above);
                            rest = below;
                        }
                        joined(above, rest)
                    }
                    None => break,
                },
                first => match self.brings_in(first) {
                    Some((means, _)) if split_off(means).0 != first => joined(means, rest),
                    Some((means, _)) => return joined(means, rest),
                    None => break,
                },
            };
            path = further;
        }
        path
    }
}

fn split_off(path: &str) -> (&str, Option<&str>) {
    match path.split_once("::") {
        Some((first, rest)) => (first, Some(rest)),
        None => (path, None),
    }
}

fn joined(path: &str, rest: Option<&str>) -> String {
    match rest {
        Some(rest) => format!("{path}::{rest}"),
        None => path.to_string(),
    }
}

/// `std` hands on what `core` and `alloc` declare, and one name of theirs is as good as the
/// other to tell whether two paths lead to the same.
fn by_the_name_of_std(path: &str) -> String {
    match split_off(path) {
        ("core" | "alloc", rest) => joined("std", rest),
        _ => path.to_string(),
    }
}

/// How what the file of a trait names is written in the file of its `impl`.
struct Paths {
    here: Module,
    there: Module,
    /// The module the `impl` reaches the trait in. `None` where it needs no path to it.
    through: Option<String>,
    /// What `crate` of the trait's file is called here.
    crate_there: String,
}

impl Paths {
    fn between(
        asked: &Implementing,
        (source, block, written): (&Source, Node, &str),
        (there, declaration): (&Source, Node),
    ) -> Result<Self> {
        let placed_here = asked.store.placement_of(&asked.asker.path)?;
        let module_here = placed_here
            .as_ref()
            .map_or("crate", |placed| placed.path.as_str());
        let here = Module::around(source, block, module_here);
        let written: String = written.split_whitespace().collect();
        let whole = here.whole(&written);
        let through = match whole.rsplit_once("::") {
            Some((through, _)) => Some(through.to_string()),
            None if here.declared.contains(&whole) => None,
            None => in_the_rust_prelude(&whole, false).map(str::to_string),
        };

        let placed_there = match &there.of_the_project {
            Some(path) => asked.store.placement_of(path)?,
            None => None,
        };
        let module_there = match &placed_there {
            Some(placed) => placed.path.clone(),
            None => module_of_the_file(&there.path),
        };
        let is_the_same_crate = there.of_the_project.is_some()
            && match (&placed_here, &placed_there) {
                (Some(here), Some(there)) => here.unit == there.unit,
                _ => true,
            };
        let crate_there = match &placed_there {
            _ if is_the_same_crate => "crate".to_string(),
            Some(placed) => placed.unit.clone(),
            // By the name it is reached under, which may be that of a crate that only hands
            // the trait on.
            None => through
                .as_deref()
                .map(|through| split_off(through).0.to_string())
                .filter(|first| !matches!(first.as_str(), "crate" | "self" | "super"))
                .or_else(|| crate_of_the_file(&there.path))
                .unwrap_or_else(|| "std".to_string()),
        };
        Ok(Self {
            here,
            there: Module::around(there, declaration, &module_there),
            through,
            crate_there,
        })
    }

    /// How a path that the trait's file writes is written beside the `impl`.
    fn written_here(&self, path: &str) -> String {
        let (first, rest) = split_off(path);
        let whole = match first {
            "crate" | "super" => self.there.whole(path),
            "self" => return rest.map_or_else(|| path.to_string(), |rest| self.beside(rest)),
            _ => match self.there.brings_in(first) {
                Some((_, true)) => return self.beside(path),
                Some((_, false)) => self.there.whole(path),
                None if self.there.declared.contains(first) => return self.beside(path),
                None if rest.is_some() => path.to_string(),
                None => match (
                    in_the_rust_prelude(first, false),
                    self.there.globs.as_slice(),
                ) {
                    (Some(from), _) => return self.of_the_prelude(first, from),
                    (None, [only]) => self.there.whole(&format!("{only}::{first}")),
                    (None, _) => return self.beside(path),
                },
            },
        };
        self.shortened(&match whole.strip_prefix("crate::") {
            Some(below) => format!("{}::{below}", self.crate_there),
            None => whole,
        })
    }

    /// Of the module the trait is reached in, whatever module it is declared in: that one
    /// may be private to its crate.
    fn beside(&self, path: &str) -> String {
        match &self.through {
            Some(through) => self.shortened(&format!("{through}::{path}")),
            None => path.to_string(),
        }
    }

    fn of_the_prelude(&self, name: &str, from: &str) -> String {
        let whole = format!("{from}::{name}");
        let is_something_else_here = match self.here.brings_in(name) {
            Some(_) => by_the_name_of_std(&self.here.whole(name)) != whole,
            None => self.here.declared.contains(name),
        };
        match is_something_else_here {
            true => whole,
            false => name.to_string(),
        }
    }

    /// The shortest way to a path by what the file of the `impl` brings in.
    fn shortened(&self, path: &str) -> String {
        let wanted = by_the_name_of_std(path);
        let mut nearest: Option<(usize, String)> = None;
        for (name, _, _) in self.here.uses.iter().filter(|(name, _, _)| name != "_") {
            let means = by_the_name_of_std(&self.here.whole(name));
            let below = match wanted.strip_prefix(means.as_str()) {
                Some("") => None,
                Some(rest) if rest.starts_with("::") => rest.strip_prefix("::"),
                _ => continue,
            };
            if nearest
                .as_ref()
                .is_none_or(|(length, _)| means.len() > *length)
            {
                nearest = Some((means.len(), joined(name, below)));
            }
        }
        if let Some((_, nearest)) = nearest {
            return nearest;
        }
        let Some((within, last)) = wanted.rsplit_once("::") else {
            return path.to_string();
        };
        let is_seen = within == self.here.path
            || self
                .here
                .globs
                .iter()
                .any(|glob| by_the_name_of_std(&self.here.whole(glob)) == within);
        match is_seen {
            true => last.to_string(),
            false => path.to_string(),
        }
    }
}

/// The module a file of a crate is, where only its place on the disk says it.
fn module_of_the_file(path: &Path) -> String {
    let mut segments: Vec<String> = Vec::new();
    for part in path.with_extension("").components() {
        match &*part.as_os_str().to_string_lossy() {
            "src" => segments.clear(),
            part => segments.push(part.to_string()),
        }
    }
    if matches!(
        segments.last().map(String::as_str),
        Some("lib" | "mod" | "main")
    ) {
        segments.pop();
    }
    segments.iter().fold("crate".to_string(), |path, segment| {
        format!("{path}::{segment}")
    })
}

fn crate_of_the_file(path: &Path) -> Option<String> {
    let manifest = path
        .ancestors()
        .skip(1)
        .find_map(|directory| std::fs::read_to_string(directory.join("Cargo.toml")).ok())?;
    let name = modules::package_name(&manifest)?;
    Some(match matches!(name.as_str(), "core" | "alloc") {
        true => "std".to_string(),
        false => name,
    })
}

/// Writes members of a trait again in the file of an `impl`.
struct Writing<'a> {
    there: &'a Source,
    given: HashMap<String, String>,
    paths: Paths,
    room: usize,
}

impl Writing<'_> {
    /// The members without which the `impl` does not compile and that are not `written`
    /// yet, and whether each is a method.
    fn members_beside(
        &self,
        declaration: Node,
        written: &HashSet<(&'static str, String)>,
    ) -> Vec<(Member, bool)> {
        let mut missing = Vec::new();
        let mut conditions = String::new();
        for member in declaration
            .child_by_field_name("body")
            .into_iter()
            .flat_map(parts_of)
        {
            if member.kind() == "attribute_item" {
                // A member that is there for some builds only.
                let attribute = self.there.text_of(member);
                if attribute.starts_with("#[cfg(") {
                    conditions.push_str(&on_one_line(attribute));
                    conditions.push('\n');
                }
                continue;
            }
            let conditions = std::mem::take(&mut conditions);
            let (Some(kind), Some(name)) = (kind_of(member), member.child_by_field_name("name"))
            else {
                continue;
            };
            let name = self.there.text_of(name);
            if written.contains(&(kind, name.to_string())) {
                continue;
            }
            let text = match member.kind() {
                "function_signature_item" => self.function(member, name),
                "associated_type" => self.associated_type(member, name),
                "const_item" if member.child_by_field_name("value").is_none() => {
                    self.constant(member, name)
                }
                _ => continue,
            };
            missing.push((
                Member {
                    text: conditions + &text,
                    is_a_line: kind != "fn",
                },
                kind == "fn",
            ));
        }
        missing
    }

    fn function(&self, member: Node, name: &str) -> String {
        let mut head = part_of_kind(member, "function_modifiers")
            .map(|modifiers| on_one_line(self.there.text_of(modifiers)) + " ")
            .unwrap_or_default();
        head.push_str("fn ");
        head.push_str(name);
        if let Some(parameters) = member.child_by_field_name("type_parameters") {
            head.push_str(&self.written(parameters));
        }
        let parameters: Vec<String> = member
            .child_by_field_name("parameters")
            .into_iter()
            .flat_map(parts_of)
            .filter(|parameter| parameter.kind() != "attribute_item")
            .map(|parameter| self.parameter(parameter))
            .collect();
        let mut tail = member
            .child_by_field_name("return_type")
            .map(|gives| format!(" -> {}", self.written(gives)))
            .unwrap_or_default();
        let conditions: Vec<String> = part_of_kind(member, "where_clause")
            .into_iter()
            .flat_map(parts_of)
            .map(|condition| self.written(condition))
            .collect();
        if conditions.is_empty() {
            tail.push_str(" {");
        }

        let in_one_line = format!("{head}({}){tail}", parameters.join(", "));
        let mut text = match in_one_line.chars().count() <= self.room || parameters.is_empty() {
            true => in_one_line,
            false => {
                let parameters: String = parameters
                    .iter()
                    .map(|parameter| format!("\t{parameter},\n"))
                    .collect();
                format!("{head}(\n{parameters}){tail}")
            }
        };
        if !conditions.is_empty() {
            text.push_str("\nwhere\n");
            for condition in &conditions {
                text.push_str(&format!("\t{condition},\n"));
            }
            text.push('{');
        }
        text + &format!("\n\t{BODY_STARTS}todo!(){BODY_ENDS}\n}}")
    }

    fn parameter(&self, parameter: Node) -> String {
        match parameter.kind() {
            "parameter" => {
                let name = parameter
                    .child_by_field_name("pattern")
                    .map_or("_", |pattern| self.there.text_of(pattern));
                let kind = parameter
                    .child_by_field_name("type")
                    .map(|kind| self.written(kind))
                    .unwrap_or_default();
                format!("{name}: {kind}")
            }
            "self_parameter" | "variadic_parameter" => self.written(parameter),
            // Rust of 2015 names no parameters it does not have to.
            _ => format!("_: {}", self.written(parameter)),
        }
    }

    fn associated_type(&self, member: Node, name: &str) -> String {
        let parameters = member
            .child_by_field_name("type_parameters")
            .map(|parameters| self.written(parameters))
            .unwrap_or_default();
        let conditions: Vec<String> = part_of_kind(member, "where_clause")
            .into_iter()
            .flat_map(parts_of)
            .map(|condition| self.written(condition))
            .collect();
        let conditions = match conditions.is_empty() {
            true => String::new(),
            false => format!(" where {}", conditions.join(", ")),
        };
        format!("type {name}{parameters} = {BODY_STARTS}(){BODY_ENDS}{conditions};")
    }

    fn constant(&self, member: Node, name: &str) -> String {
        let kind = member
            .child_by_field_name("type")
            .map(|kind| self.written(kind))
            .unwrap_or_default();
        format!("const {name}: {kind} = {BODY_STARTS}todo!(){BODY_ENDS};")
    }

    fn written(&self, node: Node) -> String {
        let mut written = String::new();
        self.write(node, &mut written);
        written
    }

    fn write(&self, node: Node, into: &mut String) {
        let text = self.there.text_of(node);
        let is_the = |field: &str| {
            node.parent()
                .is_some_and(|parent| parent.child_by_field_name(field) == Some(node))
        };
        match node.kind() {
            "scoped_type_identifier" | "scoped_identifier" if is_a_plain_path(node) => {
                let path: String = text.split_whitespace().collect();
                let (first, rest) = split_off(&path);
                if first == "Self" {
                    into.push_str(&path);
                } else if self.is_a_parameter(node, first) {
                    let argument = self.argument_for(node, first);
                    // `Vec<u8>::Item` reads as a comparison.
                    match argument.contains(['<', ' ', '&', '[', '(']) {
                        true => into.push_str(&joined(&format!("<{argument}>"), rest)),
                        false => into.push_str(&joined(&argument, rest)),
                    }
                } else {
                    into.push_str(&self.paths.written_here(&path));
                }
            }
            "type_identifier" | "identifier" => {
                let is_a_name_of_its_own = match node.parent().map(|parent| parent.kind()) {
                    Some(
                        "scoped_type_identifier"
                        | "scoped_identifier"
                        | "type_binding"
                        | "type_parameter"
                        | "const_parameter",
                    ) => is_the("name"),
                    Some("array_type" | "type_arguments" | "block") => false,
                    _ => node.kind() == "identifier",
                };
                if is_a_name_of_its_own || text == "Self" {
                    into.push_str(text);
                } else if self.is_a_parameter(node, text) {
                    let argument = self.argument_for(node, text);
                    let is_behind_a_reference = node.parent().is_some_and(|parent| {
                        matches!(parent.kind(), "reference_type" | "pointer_type")
                    });
                    match is_behind_a_reference && argument.contains(" + ") {
                        true => into.push_str(&format!("({argument})")),
                        false => into.push_str(&argument),
                    }
                } else {
                    into.push_str(&self.paths.written_here(text));
                }
            }
            "lifetime" => into.push_str(&self.argument_for(node, text)),
            "attribute_item" | "line_comment" | "block_comment" => {}
            _ if node.child_count() == 0 => into.push_str(text),
            _ => {
                let mut ended_at: Option<usize> = None;
                for part in everything_in(node) {
                    if ended_at.is_some_and(|end| end < part.start_byte()) && !into.ends_with(' ') {
                        into.push(' ');
                    }
                    self.write(part, into);
                    ended_at = Some(part.end_byte());
                }
            }
        }
    }

    fn is_a_parameter(&self, node: Node, name: &str) -> bool {
        self.declared_with(node, name).is_some()
    }

    /// The declaration around a place that has a generic parameter of this name.
    fn declared_with<'tree>(&self, node: Node<'tree>, name: &str) -> Option<Node<'tree>> {
        let mut current = node;
        while let Some(parent) = current.parent() {
            if parameters_of(self.there, parent)
                .iter()
                .any(|(_, parameter)| *parameter == name)
            {
                return Some(parent);
            }
            current = parent;
        }
        None
    }

    /// What the `impl` puts in the place of a parameter of the trait, or the name itself.
    fn argument_for(&self, node: Node, name: &str) -> String {
        self.declared_with(node, name)
            .filter(|declaration| declaration.kind() == A_TRAIT)
            .and_then(|_| self.given.get(name).cloned())
            .unwrap_or_else(|| name.to_string())
    }
}

/// Whether a path is made of names alone, with no type in brackets on the way.
fn is_a_plain_path(node: Node) -> bool {
    match node.kind() {
        "scoped_type_identifier" | "scoped_identifier" => {
            node.child_by_field_name("path").is_none_or(is_a_plain_path)
        }
        kind => matches!(
            kind,
            "identifier" | "type_identifier" | "crate" | "self" | "super"
        ),
    }
}

#[cfg(test)]
mod tests {
    use crate::implementing::tests::a_world;

    const MANIFEST: (&str, &str) = ("project/Cargo.toml", "[package]\nname = \"shop\"\n");

    /// What is written in `src/till.rs` of a crate that has `files` beside it.
    fn written(files: &[(&str, &str)], till: &str) -> String {
        const TILL: &str = "src/till.rs";
        let saved = till.replacen('|', "", 1);
        let mut files = files.to_vec();
        if files.iter().all(|(path, _)| *path != MANIFEST.0) {
            files.push(MANIFEST);
        }
        files.push(("project/src/till.rs", &saved));
        let (written, imports) = a_world(&files).written(TILL, till);
        assert!(imports.is_empty(), "paths are written out: {imports:?}");
        written
    }

    const SHELF: &[(&str, &str)] = &[
        (
            "project/src/lib.rs",
            "pub mod stock;\npub mod till;\n\npub struct Order;\n",
        ),
        (
            "project/src/stock.rs",
            "\
use std::fmt;

use crate::Order;

pub trait Shelf<'a, T: Clone, const N: usize = 3>: fmt::Debug {
    type Slot;
    type Out = u8;
    const WIDTH: usize;
    const DEEP: usize = 1;

    /// Puts a book.
    #[must_use]
    fn put(&mut self, book: &'a T, at: [u8; N]) -> Result<Self::Slot, Full>;
    fn orders(&self, by: impl Fn(&Order) -> bool) -> Vec<Order>;
    fn shown(&self, out: &mut fmt::Formatter<'_>, first: <T as IntoIterator>::Item) -> fmt::Result;
    fn is_empty(&self) -> bool {
        true
    }
    #[cfg(test)]
    unsafe fn swept<F, T2: Into<T>>(self: Box<Self>, by: F) -> bool
    where
        F: Fn(&T) -> T2;
}

pub struct Full;
",
        ),
    ];

    #[test]
    fn everything_without_a_default_is_written() {
        assert_eq!(
            written(
                SHELF,
                "\
use crate::stock::Shelf;

pub struct Till;

impl<'b> Shelf<'b, Vec<u8>> for Till {|}
",
            ),
            "\
use crate::stock::Shelf;

pub struct Till;

impl<'b> Shelf<'b, Vec<u8>> for Till {
    type Slot = «()»;
    const WIDTH: usize = todo!();

    fn put(&mut self, book: &'b Vec<u8>, at: [u8; 3]) -> Result<Self::Slot, crate::stock::Full> {
        todo!()
    }

    fn orders(&self, by: impl Fn(&crate::Order) -> bool) -> Vec<crate::Order> {
        todo!()
    }

    fn shown(
        &self,
        out: &mut std::fmt::Formatter<'_>,
        first: <Vec<u8> as IntoIterator>::Item,
    ) -> std::fmt::Result {
        todo!()
    }

    #[cfg(test)]
    unsafe fn swept<F, T2: Into<Vec<u8>>>(self: Box<Self>, by: F) -> bool
    where
        F: Fn(&Vec<u8>) -> T2,
    {
        todo!()
    }
}
"
        );
    }

    #[test]
    fn a_default_and_another_name_lead_to_what_the_trait_declares() {
        let files = [
            ("project/src/lib.rs", "pub mod stock;\npub mod till;\n"),
            (
                "project/src/stock.rs",
                "pub trait Kept<T, U = Vec<T>> {\n    fn put(&self, x: U);\n}\n",
            ),
        ];
        for (imported, named) in [("Kept", "Kept"), ("Kept as Held", "Held")] {
            let written = written(
                &files,
                &format!(
                    "use crate::stock::{imported};\n\npub struct Till;\n\n\
                     impl {named}<u8> for Till {{|}}\n"
                ),
            );
            assert!(
                written.contains("fn put(&self, x: Vec<u8>)"),
                "{named}: {written}"
            );
        }
    }

    #[test]
    fn a_path_is_as_short_as_the_file_lets_it_be() {
        let written = written(
            SHELF,
            "\
use std::fmt::{self, Result as Shown};

use crate::stock::{self, Full, Shelf as Kept};
use crate::*;

pub struct Till;

impl stock::Shelf<'static, &'static [u8], 7> for Till {
    type Slot = u8;
    const WIDTH: usize = 1;

    fn put(&mut self, _: &'static &'static [u8], _: [u8; 7]) -> Result<u8, Full> {
        Ok(1)
    }

    #[cfg(test)]
    unsafe fn swept<F, T2>(self: Box<Self>, by: F) -> bool {
        true
    }|
}
",
        );
        let (_, added) = written
            .split_once("        true\n    }\n")
            .expect("all there was");
        assert_eq!(
            added,
            "
    fn orders(&self, by: impl Fn(&Order) -> bool) -> Vec<Order> {
        «todo!()»
    }

    fn shown(
        &self,
        out: &mut fmt::Formatter<'_>,
        first: <&'static [u8] as IntoIterator>::Item,
    ) -> Shown {
        todo!()
    }
}
"
        );
    }

    const LIBRARY: &[(&str, &str)] = &[
        ("project/src/lib.rs", "pub mod till;\n"),
        ("library/std/Cargo.toml", "[package]\nname = \"std\"\n"),
        (
            "library/std/src/lib.rs",
            "pub use core::convert;\npub use core::fmt;\npub use core::iter;\npub use core::ops;\n\
             pub use core::str;\n",
        ),
        ("library/core/Cargo.toml", "[package]\nname = \"core\"\n"),
        (
            "library/core/src/lib.rs",
            "pub mod convert;\npub mod fmt;\npub mod iter;\npub mod ops;\npub mod str;\n",
        ),
        (
            "library/core/src/convert.rs",
            "pub const trait From<T>: Sized {\n    fn from(value: T) -> Self;\n}\n",
        ),
        (
            "library/core/src/fmt/mod.rs",
            "\
use crate::result;

pub type Result = result::Result<(), Error>;

pub struct Error;

pub struct Formatter<'a> {}

pub trait Display {
    #[stable(feature = \"rust1\", since = \"1.0.0\")]
    fn fmt(&self, f: &mut Formatter<'_>) -> Result;
}
",
        ),
        (
            "library/core/src/iter/mod.rs",
            "mod traits;\n\npub use self::traits::Iterator;\n",
        ),
        (
            "library/core/src/iter/traits.rs",
            "\
pub trait Iterator {
    type Item;

    fn next(&mut self) -> Option<Self::Item>;

    fn count(self) -> usize
    where
        Self: Sized,
    {
        0
    }
}
",
        ),
        (
            "library/core/src/ops.rs",
            "\
const impl Add for u8 {}

pub const trait Add<Rhs = Self> {
    type Output;

    fn add(self, rhs: Rhs) -> Self::Output;
}
",
        ),
        (
            "library/core/src/str.rs",
            "pub const trait FromStr: [const] Sized {\n    type Err;\n\n    \
             fn from_str(s: &str) -> Result<Self, Self::Err>;\n}\n",
        ),
    ];

    #[test]
    fn a_trait_of_the_library_is_written_with_the_names_the_file_has_for_it() {
        for (above, header, members) in [
            (
                "use std::fmt;\n",
                "fmt::Display for Till",
                "    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {\n        \
                 «todo!()»\n    }\n",
            ),
            (
                "use std::fmt::{Display, Formatter};\n",
                "Display for Till",
                "    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {\n        \
                 «todo!()»\n    }\n",
            ),
            (
                "",
                "core::fmt::Display for Till",
                "    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {\n        \
                 «todo!()»\n    }\n",
            ),
            (
                "",
                "Iterator for Till",
                "    type Item = «()»;\n\n    \
                 fn next(&mut self) -> Option<Self::Item> {\n        todo!()\n    }\n",
            ),
            (
                "",
                "From<Vec<Order>> for Till",
                "    fn from(value: Vec<Order>) -> Self {\n        «todo!()»\n    }\n",
            ),
            (
                "",
                "std::ops::Add for Till",
                "    type Output = «()»;\n\n    \
                 fn add(self, rhs: Self) -> Self::Output {\n        todo!()\n    }\n",
            ),
            (
                "use std::io::Result;\nuse std::str::FromStr;\n",
                "FromStr for Till",
                "    type Err = «()»;\n\n    \
                 fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {\n        \
                 todo!()\n    }\n",
            ),
        ] {
            let before = format!("{above}pub struct Till;\n\nimpl {header} {{|\n}}\n");
            let after = format!("{above}pub struct Till;\n\nimpl {header} {{\n{members}}}\n");
            assert_eq!(written(LIBRARY, &before), after, "{header}");
        }
    }

    #[test]
    fn what_is_declared_beside_the_trait_needs_no_path_beside_it() {
        let shop = [("project/src/lib.rs", "pub mod till;\n")];
        assert_eq!(
            written(
                &shop,
                "\
use crate::Order;

pub struct Book;

pub trait Shelf {
    type Slot;

    fn put(&mut self, book: Book, order: Order) -> Self::Slot;
}

mod tests {
    use super::*;

    struct Near;

    impl Shelf for Near {
        type Slot = u8;|
    }
}
",
            ),
            "\
use crate::Order;

pub struct Book;

pub trait Shelf {
    type Slot;

    fn put(&mut self, book: Book, order: Order) -> Self::Slot;
}

mod tests {
    use super::*;

    struct Near;

    impl Shelf for Near {
        type Slot = u8;

        fn put(&mut self, book: Book, order: crate::Order) -> Self::Slot {
            «todo!()»
        }
    }
}
"
        );
    }

    #[test]
    fn a_trait_another_crate_hands_on_leads_to_what_is_beside_it_there() {
        let files = [
            (
                "project/Cargo.toml",
                "[workspace]\nmembers = [\"stock\"]\n\n[package]\nname = \"shop\"\n",
            ),
            ("project/stock/Cargo.toml", "[package]\nname = \"stock\"\n"),
            (
                "project/stock/src/lib.rs",
                "mod kept;\nmod order;\n\npub use kept::{Shelf, Slot};\npub use order::Order;\n",
            ),
            ("project/stock/src/order.rs", "pub struct Order;\n"),
            (
                "project/stock/src/kept.rs",
                "use crate::Order;\n\npub struct Slot;\n\npub trait Shelf {\n    \
                 fn put(&mut self, order: Order) -> Slot;\n}\n",
            ),
            ("project/src/lib.rs", "pub mod till;\n"),
        ];
        assert!(
            written(
                &files,
                "use stock::Shelf;\n\npub struct Till;\n\nimpl Shelf for Till {|}\n"
            )
            .contains("fn put(&mut self, order: stock::Order) -> stock::Slot {"),
        );
    }

    #[test]
    fn only_an_impl_of_a_trait_is_a_place_for_it() {
        let mut files = SHELF.to_vec();
        files.push(MANIFEST);
        files.push(("project/src/till.rs", "pub struct Till;\n"));
        let world = a_world(&files);
        for (text, expected) in [
            ("struct Till;\nimpl Till {|}\n", None),
            ("struct Till;\nimpl !Sync for Till {|}\n", None),
            (
                "use crate::stock::Shelf;\nimpl Shelf for Till { fn a() {|} }\n",
                None,
            ),
            ("impl Unknown for Till {|}\n", Some(None)),
            (
                "pub trait Near { fn a() {} }\nimpl Near for Till {|}\n",
                Some(Some(0)),
            ),
        ] {
            let lacking = world
                .asked("src/till.rs", text, |asked, at| asked.lacking_at(at, None))
                .expect("an answer");
            let lacks = lacking
                .as_ref()
                .map(|lacking| lacking.built_on.first().and_then(|one| one.lacks));
            assert_eq!(lacks, expected, "{text}");
            assert!(lacking.is_none_or(|lacking| lacking.stubs.is_none()));
        }
    }
}
