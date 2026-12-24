use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use rayon::prelude::*;
use tree_sitter::{Node, Tree};

use super::{
    BODY_ENDS, BODY_STARTS, Implementing, Import, LONGEST_FILE, Member, Place, Source, Stubs,
    everything_in, parts_of, past_the_indentation,
};
use crate::candidates::directory_of;
use crate::definitions::Definition;
use crate::dependencies::{LookedFor, MemberAbroad};
use crate::go_packages::{self, GoImport, GoModules};
use crate::go_signatures::{self, TYPES_OF_GO_ITSELF};
use crate::per_language;
use crate::receivers::{Seen, Types};

/// How deep interfaces are followed into the ones they embed.
const MOST_STEPS: usize = 16;

const MOST_MEMBERS: usize = 2000;

/// How many files of a package are looked at for the receiver its methods have.
const MOST_FILES_FOR_A_RECEIVER: usize = 3;

/// Of a project or of a module somebody generated: nobody chooses among more.
const MOST_CHOICES: usize = 20_000;

/// A package of Go and how a file of another one reaches it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Package {
    /// `None` in a project that is no module, whose packages nothing can import.
    import_path: Option<String>,
    /// Where it is in the project, for one of the project.
    directory: Option<String>,
    name: String,
    /// The name is one that a file has given it, and not its own.
    is_an_alias: bool,
}

impl Package {
    fn is(&self, other: &Self) -> bool {
        match (&self.directory, &other.directory) {
            (Some(one), Some(other)) => one == other,
            _ => self.import_path.is_some() && self.import_path == other.import_path,
        }
    }

    /// Where a signature written in it is, the way [`go_signatures::placed`] wants it.
    fn place(&self) -> String {
        match (&self.directory, &self.import_path) {
            (Some(directory), _) => directory.clone(),
            (None, Some(import_path)) => format!("vendor/{import_path}"),
            (None, None) => String::new(),
        }
    }
}

/// A part of a written type, for it to be written again in another file.
#[derive(Debug, Clone)]
enum Piece {
    Text(String),
    /// A type parameter of the interface.
    Parameter(String),
    Type {
        name: String,
        package: Arc<Package>,
    },
}

/// A method an interface asks for, with all it takes to write it.
#[derive(Debug, Clone)]
pub struct GoMethod {
    name: String,
    takes_and_gives: Vec<Piece>,
    /// Those of the parameters and of the results.
    names: Vec<String>,
    /// Spelled alike wherever it is declared. `None` where the text does not say it whole.
    signature: Option<String>,
}

impl GoMethod {
    pub fn name(&self) -> &str {
        &self.name
    }

    fn given(&self, arguments: &HashMap<String, Vec<Piece>>) -> Self {
        Self {
            takes_and_gives: given(&self.takes_and_gives, arguments),
            ..self.clone()
        }
    }
}

fn given(pieces: &[Piece], arguments: &HashMap<String, Vec<Piece>>) -> Vec<Piece> {
    pieces
        .iter()
        .flat_map(|piece| match piece {
            Piece::Parameter(name) => match arguments.get(name) {
                Some(argument) => argument.clone(),
                None => vec![Piece::Text(name.clone())],
            },
            piece => vec![piece.clone()],
        })
        .collect()
}

#[derive(Debug, Clone)]
enum Element {
    Method(GoMethod),
    Embedded {
        name: String,
        package: Arc<Package>,
        arguments: Vec<Vec<Piece>>,
    },
    /// `~int | string`, which no type satisfies by its methods.
    Constraint,
}

#[derive(Debug, Clone)]
struct Interface {
    name: String,
    package: Arc<Package>,
    /// The type parameters, and whether any type will do for each.
    parameters: Vec<(String, bool)>,
    elements: Vec<Element>,
}

/// An interface that a type could implement.
#[derive(Debug, Clone)]
pub struct GoChoice {
    pub name: String,
    /// What is written before the name in the file of the type: nothing where both are of
    /// one package.
    pub package: Option<String>,
    pub import_path: String,
    pub is_of_the_project: bool,
    pub missing: Vec<GoMethod>,
    /// What the type has under the name of a method, and with other parameters or results.
    pub taken: Vec<String>,
    /// The interfaces it embeds whose declarations are nowhere to be found.
    pub unknown: Vec<String>,
}

/// A file that may declare interfaces, and the package it is of.
struct GoFile {
    path: PathBuf,
    import_path: Option<String>,
    directory: Option<String>,
}

impl Implementing<'_> {
    /// The type of Go a place is about: the one declared around it, the one of the method
    /// around it, or the one it is the name of. Only one that the open file has something
    /// of.
    pub fn go_type_at(&self, at: usize) -> Option<String> {
        let source = self.open_source();
        let at = past_the_indentation(&source.text, at);
        let mut node = node_at(&source, at)?;
        if node.kind() == "type_identifier" {
            let name = source.text_of(node);
            if type_named(&source, name).is_some() {
                return Some(name.to_string());
            }
        }
        loop {
            match node.kind() {
                "type_spec" | "type_declaration" => {
                    return Some(name_of(&source, a_type_with_methods(node)?).to_string());
                }
                "method_declaration" => return Some(receiver_of(&source, node)?.named),
                _ => node = node.parent()?,
            }
        }
    }

    /// The type of Go whose declaration starts on the line of a place.
    pub fn go_type_declared_at(&self, at: usize) -> Option<String> {
        let source = self.open_source();
        let at = past_the_indentation(&source.text, at);
        let mut node = node_at(&source, at)?;
        let row = source.text.get(..at)?.matches('\n').count();
        while !matches!(node.kind(), "type_spec" | "type_declaration") {
            node = node.parent()?;
        }
        let declared = a_type_with_methods(node)?;
        (declared.start_position().row == row).then(|| name_of(&source, declared).to_string())
    }

    /// The interfaces of the project that the type of the open file called `named` could
    /// implement.
    pub fn go_interfaces_of_the_project(&self, named: &str) -> Result<Vec<GoChoice>> {
        let choosing = Choosing::over(self);
        let here = directory_of(&self.asker.path);
        let is_a_test = |path: &str| path.ends_with("_test.go");
        let files = self
            .store
            .files_declaring_go_interfaces()?
            .into_iter()
            .filter(|path| {
                let is_seen =
                    !is_a_test(path) || is_a_test(&self.asker.path) && directory_of(path) == here;
                let is_built = !path
                    .split('/')
                    .any(|part| part == "vendor" || part == "testdata");
                is_seen && is_built && *path != self.asker.path
            })
            .map(|path| choosing.file_of_the_project(&path))
            .collect::<Vec<_>>();
        let mut found = read_all(&files, self.surroundings.go_modules())?;
        found.extend(choosing.in_the_open_file());
        choosing.keep(&found);
        choosing.among(found, named, true)
    }

    /// The same from outside the project: of the library of Go and of the modules the
    /// project asks for.
    pub fn go_interfaces_from_outside(&self, named: &str) -> Result<Vec<GoChoice>> {
        let Some(dependencies) = self.dependencies else {
            return Ok(Vec::new());
        };
        let choosing = Choosing::over(self);
        let files: Vec<GoFile> = dependencies
            .go_packages_around(self.asker)
            .into_iter()
            .flat_map(|(import_path, directory)| {
                files_in(&directory).into_iter().map(move |path| GoFile {
                    path,
                    import_path: Some(import_path.clone()),
                    directory: None,
                })
            })
            .collect();
        let found = read_all(&files, self.surroundings.go_modules())?;
        choosing.keep(&found);
        choosing.among(found, named, false)
    }

    /// The methods as the type called `named` would have them, after the last of its own.
    pub fn go_stubs(&self, named: &str, missing: &[GoMethod]) -> Result<Option<Stubs>> {
        let source = self.open_source();
        let last = methods_in(&source)
            .filter(|method| {
                receiver_of(&source, *method).is_some_and(|receiver| receiver.named == named)
            })
            .last();
        let after = match last {
            Some(last) => last,
            None => match type_named(&source, named) {
                Some(declared) => match declared.parent() {
                    Some(declaration) if declaration.kind() == "type_declaration" => declaration,
                    _ => declared,
                },
                None => return Ok(None),
            },
        };
        let ends_at = after.end_byte();
        let line_ends_at = source
            .text
            .get(ends_at..)
            .and_then(|rest| rest.find('\n'))
            .map(|length| ends_at + length);
        let at = line_ends_at.unwrap_or(source.text.len());

        let receiver = self.receiver_for(&source, named)?;
        let mut here = Here {
            own: Choosing::over(self).own,
            text: &source.text,
            imports: go_packages::grammar()
                .map(|grammar| go_packages::imports_of(&source.text, grammar))
                .unwrap_or_default(),
            wanted: Vec::new(),
        };
        let members: Vec<Member> = missing
            .iter()
            .map(|method| Member {
                text: format!(
                    "func ({}) {}{} {{\n\t{BODY_STARTS}panic(\"not implemented\"){BODY_ENDS}\n}}",
                    receiver.written_for(method),
                    method.name,
                    here.written(&method.takes_and_gives),
                ),
                is_a_line: false,
            })
            .collect();
        let place = Place {
            range: at..at,
            before: "\n\n".to_string(),
            after: match line_ends_at {
                Some(_) => String::new(),
                None => "\n".to_string(),
            },
            indentation: String::new(),
            level: "\t".to_string(),
        };
        Ok(place
            .filled_with(&members)
            .map(|(change, first_body)| Stubs {
                changes: vec![change],
                first_body: (0, first_body),
                imports: here.wanted,
            }))
    }

    /// The receiver the other methods of the type have, or for its first one a pointer and
    /// the first letter.
    fn receiver_for(&self, source: &Source, named: &str) -> Result<Receiver> {
        let receivers_in = |source: &Source| -> Vec<Receiver> {
            methods_in(source)
                .filter_map(|method| receiver_of(source, method))
                .filter(|receiver| receiver.named == named)
                .collect()
        };
        let mut receivers = receivers_in(source);
        if receivers.is_empty() {
            let mut elsewhere: Vec<String> = self
                .declared_beside(named)?
                .into_iter()
                .filter(|one| one.kind == "method_declaration")
                .map(|one| one.path)
                .collect();
            elsewhere.dedup();
            for path in elsewhere.iter().take(MOST_FILES_FOR_A_RECEIVER) {
                if let Some(source) = self.source_at(&self.asker.root.join(path), Some(path)) {
                    receivers.extend(receivers_in(&source));
                }
            }
        }
        // The other methods may give the parameters of the type names of their own, and the
        // signature is written with those of the declaration.
        let parameters = type_named(source, named)
            .map(|declared| parameters_of(source, declared))
            .unwrap_or_default();
        let written = match parameters.is_empty() {
            true => named.to_string(),
            false => {
                let names: Vec<&str> = parameters.iter().map(|(name, _)| name.as_str()).collect();
                format!("{named}[{}]", names.join(", "))
            }
        };
        if receivers.is_empty() {
            return Ok(Receiver {
                name: named
                    .chars()
                    .find(|character| character.is_alphabetic())
                    .map(|letter| letter.to_lowercase().collect()),
                is_a_pointer: true,
                written,
                named: named.to_string(),
            });
        }
        let mut names: Vec<(String, usize)> = Vec::new();
        for name in receivers
            .iter()
            .filter_map(|receiver| receiver.name.as_ref())
        {
            match names.iter_mut().find(|(known, _)| known == name) {
                Some((_, times)) => *times += 1,
                None => names.push((name.clone(), 1)),
            }
        }
        let pointers = receivers
            .iter()
            .filter(|receiver| receiver.is_a_pointer)
            .count();
        Ok(Receiver {
            name: names
                .into_iter()
                .max_by_key(|(_, times)| *times)
                .map(|(name, _)| name),
            is_a_pointer: pointers * 2 >= receivers.len(),
            written,
            named: named.to_string(),
        })
    }

    /// What the other files of the package declare as members of the type.
    fn declared_beside(&self, named: &str) -> Result<Vec<Definition>> {
        let here = directory_of(&self.asker.path);
        let mut found = self.store.members_of("go", named, None, MOST_MEMBERS)?;
        found.retain(|one| directory_of(&one.path) == here && one.path != self.asker.path);
        Ok(found)
    }
}

/// The smallest node at a place, which at the end of a line is the one that ends there.
fn node_at<'tree>(source: &'tree Source, at: usize) -> Option<Node<'tree>> {
    let root = source.tree.root_node();
    let node = root.descendant_for_byte_range(at, at)?;
    if node.id() != root.id() {
        return Some(node);
    }
    let before = at.checked_sub(1)?;
    root.descendant_for_byte_range(before, before)
}

/// Puts what an interface asks for beside what the type has.
struct Choosing<'a> {
    asked: &'a Implementing<'a>,
    own: Package,
    /// The interfaces of the packages read by now, by the place of each.
    packages: RefCell<HashMap<String, Rc<Vec<Interface>>>>,
}

#[derive(Default)]
struct MethodSet {
    methods: Vec<GoMethod>,
    unknown: Vec<String>,
    is_a_constraint: bool,
}

impl<'a> Choosing<'a> {
    fn over(asked: &'a Implementing<'a>) -> Self {
        let directory = directory_of(&asked.asker.path).to_string();
        Self {
            asked,
            own: Package {
                import_path: asked
                    .surroundings
                    .go_modules()
                    .and_then(|modules| modules.import_path_of(&directory)),
                directory: Some(directory),
                name: go_packages::package_said_in(asked.text.text())
                    .unwrap_or_default()
                    .to_string(),
                is_an_alias: false,
            },
            packages: RefCell::default(),
        }
    }

    fn file_of_the_project(&self, path: &str) -> GoFile {
        let directory = directory_of(path).to_string();
        GoFile {
            path: self.asked.asker.root.join(path),
            import_path: self
                .asked
                .surroundings
                .go_modules()
                .and_then(|modules| modules.import_path_of(&directory)),
            directory: Some(directory),
        }
    }

    /// As it reads now, and not as it was saved.
    fn in_the_open_file(&self) -> Vec<Interface> {
        let source = self.asked.open_source();
        interfaces_in(
            &source.text,
            &source.tree,
            self.own.import_path.as_deref(),
            self.own.directory.as_deref(),
            self.asked.surroundings.go_modules(),
        )
    }

    fn keep(&self, found: &[Interface]) {
        let mut packages: HashMap<String, Vec<Interface>> = HashMap::new();
        for interface in found {
            packages
                .entry(interface.package.place())
                .or_default()
                .push(interface.clone());
        }
        self.packages.borrow_mut().extend(
            packages
                .into_iter()
                .map(|(place, interfaces)| (place, Rc::new(interfaces))),
        );
    }

    fn declared_as(&self, package: &Package, name: &str) -> Result<Option<Interface>> {
        let place = package.place();
        let known = self.packages.borrow().get(&place).cloned();
        let interfaces = match known {
            Some(interfaces) => interfaces,
            None => {
                let read = Rc::new(self.read(package)?);
                self.packages.borrow_mut().insert(place, read.clone());
                read
            }
        };
        Ok(interfaces.iter().find(|one| one.name == name).cloned())
    }

    fn read(&self, package: &Package) -> Result<Vec<Interface>> {
        let directory = match (&package.directory, &package.import_path) {
            (Some(directory), _) => Some(self.asked.asker.root.join(directory)),
            (None, Some(import_path)) => self.asked.dependencies.and_then(|dependencies| {
                dependencies.go_directory_of(self.asked.asker, import_path)
            }),
            (None, None) => None,
        };
        let open = self.asked.asker.root.join(&self.asked.asker.path);
        let files: Vec<GoFile> = directory
            .iter()
            .flat_map(|directory| files_in(directory))
            .filter(|path| *path != open)
            .map(|path| GoFile {
                path,
                import_path: package.import_path.clone(),
                directory: package.directory.clone(),
            })
            .collect();
        let mut found = read_all(&files, self.asked.surroundings.go_modules())?;
        if package.is(&self.own) {
            found.extend(self.in_the_open_file());
        }
        Ok(found)
    }

    /// Everything an interface asks for, what it embeds among it where that is written.
    fn asked_for(
        &self,
        interface: &Interface,
        arguments: &HashMap<String, Vec<Piece>>,
        steps: usize,
        set: &mut MethodSet,
    ) -> Result<()> {
        let Some(steps) = steps.checked_sub(1) else {
            return Ok(());
        };
        for element in &interface.elements {
            match element {
                Element::Method(method) => {
                    if !set.methods.iter().any(|known| known.name == method.name) {
                        set.methods.push(method.given(arguments));
                    }
                }
                Element::Constraint => set.is_a_constraint = true,
                Element::Embedded {
                    name,
                    package,
                    arguments: handed_on,
                } => match self.declared_as(package, name)? {
                    Some(embedded) => {
                        let handed_on = embedded
                            .parameters
                            .iter()
                            .zip(handed_on)
                            .map(|((parameter, _), argument)| {
                                (parameter.clone(), given(argument, arguments))
                            })
                            .collect();
                        self.asked_for(&embedded, &handed_on, steps, set)?;
                    }
                    None => set.unknown.push(match package.is(&self.own) {
                        true => name.clone(),
                        false => format!("{}.{name}", package.name),
                    }),
                },
            }
        }
        Ok(())
    }

    fn among(
        &self,
        interfaces: Vec<Interface>,
        named: &str,
        is_of_the_project: bool,
    ) -> Result<Vec<GoChoice>> {
        let has = self.what_the_type_has(named)?;
        let source = self.asked.open_source();
        let own_parameters = type_named(&source, named)
            .map(|declared| parameters_of(&source, declared))
            .unwrap_or_default();
        let asking = self.own.import_path.clone().unwrap_or_default();
        let is_exported = |name: &str| name.starts_with(char::is_uppercase);

        let mut choices = Vec::new();
        for interface in interfaces {
            let package = &interface.package;
            let is_its_own = package.is(&self.own);
            let import_path = package.import_path.clone().unwrap_or_default();
            let is_seen = match is_its_own {
                true => package.name == self.own.name,
                false => {
                    is_exported(&interface.name)
                        && package.name != "main"
                        && !package.name.ends_with("_test")
                        && !import_path.is_empty()
                        && go_packages::may_import(&asking, &import_path)
                }
            };
            if !is_seen {
                continue;
            }
            let are_as_many = own_parameters.len() == interface.parameters.len();
            let is_constrained = interface.parameters.iter().any(|(_, takes_any)| !takes_any);
            if is_constrained && !are_as_many {
                // Which type stands for the parameter is for the reader to say.
                continue;
            }
            let arguments = interface
                .parameters
                .iter()
                .enumerate()
                .map(|(at, (parameter, _))| {
                    let argument = match own_parameters.get(at).filter(|_| are_as_many) {
                        Some((own, _)) => own.clone(),
                        None => "any".to_string(),
                    };
                    (parameter.clone(), vec![Piece::Text(argument)])
                })
                .collect();
            let mut set = MethodSet::default();
            self.asked_for(&interface, &arguments, MOST_STEPS, &mut set)?;
            let is_out_of_reach =
                !is_its_own && set.methods.iter().any(|method| !is_exported(&method.name));
            if set.is_a_constraint
                || is_out_of_reach
                || (set.methods.is_empty() && set.unknown.is_empty())
            {
                continue;
            }
            let (there, missing): (Vec<GoMethod>, Vec<GoMethod>) = set
                .methods
                .into_iter()
                .partition(|method| has.contains_key(&method.name));
            let taken = there
                .into_iter()
                .filter(|method| {
                    let signature = has.get(&method.name).cloned().flatten();
                    signature.is_some()
                        && method.signature.is_some()
                        && signature != method.signature
                })
                .map(|method| method.name)
                .collect();
            choices.push(GoChoice {
                name: interface.name.clone(),
                package: (!is_its_own).then(|| package.name.clone()),
                import_path,
                is_of_the_project,
                missing,
                taken,
                unknown: set.unknown,
            });
            if choices.len() == MOST_CHOICES {
                break;
            }
        }
        choices.sort_by_cached_key(|choice| {
            (
                choice.missing.is_empty(),
                choice.package.clone(),
                choice.name.clone(),
            )
        });
        Ok(choices)
    }

    /// The methods of the type, those of what it embeds among them, with the signatures as
    /// far as they are known. A field stands in the way of a method of its name.
    fn what_the_type_has(&self, named: &str) -> Result<HashMap<String, Option<String>>> {
        const A_FIELD: &str = "a field";
        let asked = self.asked;
        let source = asked.open_source();
        let modules = asked.surroundings.go_modules();
        let signature_of = |one: &Definition| -> Option<String> {
            match one.kind.as_str() {
                "method_declaration" | "method_elem" => {
                    let written = one.signature.of_a_go_method.as_deref()?;
                    Some(go_signatures::placed(
                        written,
                        directory_of(&one.path),
                        modules,
                    ))
                }
                _ => Some(A_FIELD.to_string()),
            }
        };

        let mut has = HashMap::new();
        for method in methods_in(&source) {
            if receiver_of(&source, method).is_some_and(|receiver| receiver.named == named) {
                let signature = go_signatures::signature_of(method, source.text.as_bytes())
                    .map(|written| go_signatures::placed(&written, &self.own.place(), modules));
                has.insert(name_of(&source, method).to_string(), signature);
            }
        }
        for one in asked.declared_beside(named)? {
            let signature = signature_of(&one);
            has.entry(one.name).or_insert(signature);
        }

        let mut embedded = Vec::new();
        for field in type_named(&source, named).into_iter().flat_map(fields_of) {
            let mut cursor = field.walk();
            let names: Vec<Node> = field.children_by_field_name("name", &mut cursor).collect();
            for name in &names {
                has.entry(source.text_of(*name).to_string())
                    .or_insert_with(|| Some(A_FIELD.to_string()));
            }
            if names.is_empty()
                && let Some(kind) = field.child_by_field_name("type")
            {
                let kind = match kind.kind() {
                    "generic_type" => kind.child_by_field_name("type").unwrap_or(kind),
                    _ => kind,
                };
                embedded.push(source.text_of(kind).replace('.', "::"));
            }
        }
        let types = Types {
            store: asked.store,
            language: "go",
            surroundings: asked.surroundings,
        };
        for name in embedded {
            let seen = Seen::plain(&name, &asked.asker.path);
            for one in types.members(&seen, None)?.unwrap_or_default() {
                if matches!(one.kind.as_str(), "method_declaration" | "method_elem") {
                    let signature = signature_of(&one);
                    has.entry(one.name).or_insert(signature);
                }
            }
            let Some(dependencies) = asked.dependencies else {
                continue;
            };
            for abroad in types.outside_types(&seen)? {
                let everything = LookedFor::Member(MemberAbroad {
                    of: vec![abroad],
                    name: None,
                    called: false,
                    given: None,
                    on_a_value: true,
                });
                for found in dependencies.find(asked.asker, &everything) {
                    let one = found.definition;
                    if matches!(one.kind.as_str(), "method_declaration" | "method_elem") {
                        has.entry(one.name).or_insert(None);
                    }
                }
            }
        }
        Ok(has)
    }
}

/// The files that are built into the package in a directory.
fn files_in(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            name.ends_with(".go")
                && !name.ends_with("_test.go")
                && !per_language::out_of_the_servers_build("go", &name)
        })
        .collect();
    files.sort();
    files
}

/// The interfaces that these files declare.
fn read_all(files: &[GoFile], modules: Option<&GoModules>) -> Result<Vec<Interface>> {
    let read = |file: &GoFile| read_one(file, modules).unwrap_or_default();
    if files.len() < 4 {
        return Ok(files.iter().flat_map(read).collect());
    }
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads((cores / 2).max(1))
        .build()
        .context("building the pool interfaces are read on")?;
    Ok(pool.install(|| files.par_iter().flat_map_iter(read).collect()))
}

fn read_one(file: &GoFile, modules: Option<&GoModules>) -> Option<Vec<Interface>> {
    let about = std::fs::metadata(&file.path).ok()?;
    if about.len() > LONGEST_FILE {
        return None;
    }
    let text = std::fs::read_to_string(&file.path).ok()?;
    let may_declare_one = text
        .lines()
        .any(|line| line.contains(" interface") && line.starts_with(['t', '\t', ' ']));
    if !may_declare_one {
        return None;
    }
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(go_packages::grammar()?).ok()?;
    let tree = parser.parse(&text, None)?;
    Some(interfaces_in(
        &text,
        &tree,
        file.import_path.as_deref(),
        file.directory.as_deref(),
        modules,
    ))
}

/// The interfaces one file declares for its package.
fn interfaces_in(
    text: &str,
    tree: &Tree,
    import_path: Option<&str>,
    directory: Option<&str>,
    modules: Option<&GoModules>,
) -> Vec<Interface> {
    let (Some(name), Some(grammar)) = (go_packages::package_said_in(text), go_packages::grammar())
    else {
        return Vec::new();
    };
    let reading = Reading {
        text,
        package: Arc::new(Package {
            import_path: import_path.map(str::to_string),
            directory: directory.map(str::to_string),
            name: name.to_string(),
            is_an_alias: false,
        }),
        imports: go_packages::imports_of(text, grammar),
        modules,
    };
    parts_of(tree.root_node())
        .filter(|part| part.kind() == "type_declaration")
        .flat_map(parts_of)
        .filter(|part| part.kind() == "type_spec")
        .filter_map(|declared| reading.interface(declared))
        .collect()
}

/// One file whose interfaces are read.
struct Reading<'a> {
    text: &'a str,
    package: Arc<Package>,
    imports: Vec<GoImport>,
    modules: Option<&'a GoModules>,
}

impl Reading<'_> {
    fn text_of(&self, node: Node) -> &str {
        self.text.get(node.byte_range()).unwrap_or_default()
    }

    fn interface(&self, declared: Node) -> Option<Interface> {
        let body = declared
            .child_by_field_name("type")
            .filter(|kind| kind.kind() == "interface_type")?;
        let name = self.text_of(declared.child_by_field_name("name")?);
        let parameters = parameters_in(self.text, declared);
        let mut elements = Vec::new();
        for part in parts_of(body) {
            match part.kind() {
                "method_elem" => elements.extend(self.method(part, &parameters)),
                _ => elements.extend(self.embedded(part, &parameters)),
            }
        }
        Some(Interface {
            name: name.to_string(),
            package: self.package.clone(),
            parameters,
            elements,
        })
    }

    fn method(&self, node: Node, parameters: &[(String, bool)]) -> Option<Element> {
        let taken = node.child_by_field_name("parameters")?;
        let result = node.child_by_field_name("result");
        let mut takes_and_gives = Vec::new();
        self.write(taken, parameters, &mut takes_and_gives);
        if let Some(result) = result {
            takes_and_gives.push(Piece::Text(" ".to_string()));
            self.write(result, parameters, &mut takes_and_gives);
        }
        let mut names = Vec::new();
        for declared in [Some(taken), result]
            .into_iter()
            .flatten()
            .filter(|list| list.kind() == "parameter_list")
            .flat_map(parts_of)
        {
            names.extend(self.names_in(declared).into_iter().map(str::to_string));
        }
        Some(Element::Method(GoMethod {
            name: self.text_of(node.child_by_field_name("name")?).to_string(),
            takes_and_gives,
            names,
            signature: go_signatures::signature_of(node, self.text.as_bytes()).map(|written| {
                go_signatures::placed(&written, &self.package.place(), self.modules)
            }),
        }))
    }

    /// `None` for what asks for nothing.
    fn embedded(&self, element: Node, parameters: &[(String, bool)]) -> Option<Element> {
        let only = match element.kind() {
            "type_elem" => {
                let mut parts = parts_of(element);
                match (parts.next(), parts.next()) {
                    (Some(only), None) => only,
                    _ => return Some(Element::Constraint),
                }
            }
            _ => element,
        };
        let (named, given) = match only.kind() {
            "generic_type" => (
                only.child_by_field_name("type")?,
                only.child_by_field_name("type_arguments"),
            ),
            _ => (only, None),
        };
        if !matches!(named.kind(), "type_identifier" | "qualified_type") {
            return Some(Element::Constraint);
        }
        match self.text_of(named) {
            "any" => return None,
            "error" => {
                return Some(Element::Method(GoMethod {
                    name: "Error".to_string(),
                    takes_and_gives: vec![Piece::Text("() string".to_string())],
                    names: Vec::new(),
                    signature: Some("()(string)".to_string()),
                }));
            }
            _ => {}
        }
        let mut written = Vec::new();
        self.write(named, parameters, &mut written);
        let [Piece::Type { name, package }] = written.as_slice() else {
            return Some(Element::Constraint);
        };
        Some(Element::Embedded {
            name: name.clone(),
            package: package.clone(),
            arguments: given
                .into_iter()
                .flat_map(parts_of)
                .map(|argument| {
                    let mut written = Vec::new();
                    self.write(argument, parameters, &mut written);
                    written
                })
                .collect(),
        })
    }

    fn names_in(&self, declared: Node) -> Vec<&str> {
        let mut cursor = declared.walk();
        declared
            .children_by_field_name("name", &mut cursor)
            .map(|name| self.text_of(name))
            .collect()
    }

    fn write(&self, node: Node, parameters: &[(String, bool)], into: &mut Vec<Piece>) {
        let text = self.text_of(node);
        let as_it_is = || Piece::Text(text.to_string());
        match node.kind() {
            "type_identifier" => {
                let is_a_parameter = parameters.iter().any(|(name, _)| name == text);
                into.push(match is_a_parameter {
                    true => Piece::Parameter(text.to_string()),
                    false if TYPES_OF_GO_ITSELF.contains(&text) || text == "comparable" => {
                        as_it_is()
                    }
                    false => Piece::Type {
                        name: text.to_string(),
                        package: self.package.clone(),
                    },
                });
            }
            "qualified_type" => {
                let field = |name: &str| node.child_by_field_name(name);
                let imported = field("package").and_then(|package| self.imported_as(package));
                into.push(match (imported, field("name")) {
                    (Some(package), Some(name)) => Piece::Type {
                        name: self.text_of(name).to_string(),
                        package,
                    },
                    _ => as_it_is(),
                });
            }
            "parameter_list" => {
                into.push(Piece::Text("(".to_string()));
                for (at, declared) in parts_of(node).enumerate() {
                    if at > 0 {
                        into.push(Piece::Text(", ".to_string()));
                    }
                    let names = self.names_in(declared);
                    if !names.is_empty() {
                        into.push(Piece::Text(format!("{} ", names.join(", "))));
                    }
                    if declared.kind() == "variadic_parameter_declaration" {
                        into.push(Piece::Text("...".to_string()));
                    }
                    if let Some(kind) = declared.child_by_field_name("type") {
                        self.write(kind, parameters, into);
                    }
                }
                into.push(Piece::Text(")".to_string()));
            }
            "struct_type" | "interface_type" => {
                self.write_as_laid_out(node, parameters, into);
            }
            _ if node.child_count() == 0 => into.push(as_it_is()),
            _ => {
                let mut ended_at: Option<usize> = None;
                for part in everything_in(node) {
                    if ended_at.is_some_and(|end| end < part.start_byte()) {
                        into.push(Piece::Text(" ".to_string()));
                    }
                    self.write(part, parameters, into);
                    ended_at = Some(part.end_byte());
                }
            }
        }
    }

    /// A type that is written out in full names its fields on lines of their own, and what
    /// is between them has to stay.
    fn write_as_laid_out(&self, node: Node, parameters: &[(String, bool)], into: &mut Vec<Piece>) {
        if node.child_count() == 0 || node.kind() == "qualified_type" {
            return self.write(node, parameters, into);
        }
        let mut ended_at = node.start_byte();
        for part in everything_in(node) {
            if let Some(between) = self.text.get(ended_at..part.start_byte())
                && !between.is_empty()
            {
                into.push(Piece::Text(between.to_string()));
            }
            self.write_as_laid_out(part, parameters, into);
            ended_at = part.end_byte();
        }
    }

    fn imported_as(&self, qualifier: Node) -> Option<Arc<Package>> {
        let qualifier = self.text_of(qualifier);
        let import = go_packages::what_a_qualifier_means(&self.imports, qualifier)?;
        Some(Arc::new(Package {
            directory: self
                .modules
                .and_then(|modules| modules.directory_of(&import.path)),
            is_an_alias: go_packages::package_name_of(&import.path) != Some(qualifier),
            import_path: Some(import.path.clone()),
            name: qualifier.to_string(),
        }))
    }
}

/// How types are written in the file of the type, which imports what it does not yet.
struct Here<'a> {
    own: Package,
    text: &'a str,
    imports: Vec<GoImport>,
    wanted: Vec<Import>,
}

impl Here<'_> {
    fn written(&mut self, pieces: &[Piece]) -> String {
        let mut written = String::new();
        for piece in pieces {
            match piece {
                Piece::Text(text) | Piece::Parameter(text) => written.push_str(text),
                Piece::Type { name, package } => {
                    if let Some(qualifier) = self.qualifier_of(package) {
                        written.push_str(&qualifier);
                        written.push('.');
                    }
                    written.push_str(name);
                }
            }
        }
        written
    }

    /// `None` where the names of the package are seen without one.
    fn qualifier_of(&mut self, package: &Package) -> Option<String> {
        if package.is(&self.own) {
            return None;
        }
        let Some(import_path) = &package.import_path else {
            return Some(package.name.clone());
        };
        let is_seen_whole = self.text.contains(&format!(". \"{import_path}\""));
        if is_seen_whole {
            return None;
        }
        let by_the_path = go_packages::package_name_of(import_path);
        let imported = self
            .imports
            .iter()
            .find(|import| import.path == *import_path);
        if let Some(import) = imported {
            let has_its_own_name =
                by_the_path == Some(import.binds.as_str()) && !package.is_an_alias;
            return Some(match has_its_own_name {
                true => package.name.clone(),
                false => import.binds.clone(),
            });
        }
        let mut binds = package.name.clone();
        let mut number = 2;
        while go_packages::any_import_binds(&self.imports, &binds) {
            binds = format!("{}{number}", package.name);
            number += 1;
        }
        self.imports.push(GoImport {
            binds: binds.clone(),
            path: import_path.clone(),
        });
        self.wanted.push(Import {
            path: import_path.clone(),
            alias: (by_the_path != Some(binds.as_str())).then(|| binds.clone()),
        });
        Some(binds)
    }
}

struct Receiver {
    name: Option<String>,
    is_a_pointer: bool,
    /// The type with its parameters.
    written: String,
    /// The type without them.
    named: String,
}

impl Receiver {
    /// A receiver cannot have the name of a parameter, and need not have any.
    fn written_for(&self, method: &GoMethod) -> String {
        let name = self
            .name
            .as_ref()
            .filter(|name| !method.names.contains(name))
            .map(|name| format!("{name} "))
            .unwrap_or_default();
        let pointer = if self.is_a_pointer { "*" } else { "" };
        format!("{name}{pointer}{}", self.written)
    }
}

fn receiver_of(source: &Source, method: Node) -> Option<Receiver> {
    let declared = parts_of(method.child_by_field_name("receiver")?).next()?;
    let kind = declared.child_by_field_name("type")?;
    let is_a_pointer = kind.kind() == "pointer_type";
    let kind = match is_a_pointer {
        true => parts_of(kind).next()?,
        false => kind,
    };
    let named = match kind.kind() {
        "generic_type" => kind.child_by_field_name("type")?,
        _ => kind,
    };
    Some(Receiver {
        name: declared
            .child_by_field_name("name")
            .map(|name| source.text_of(name).to_string())
            .filter(|name| name != "_"),
        is_a_pointer,
        written: source.text_of(kind).to_string(),
        named: source.text_of(named).to_string(),
    })
}

fn methods_in(source: &Source) -> impl Iterator<Item = Node<'_>> {
    parts_of(source.tree.root_node()).filter(|part| part.kind() == "method_declaration")
}

fn name_of<'source>(source: &'source Source, declared: Node) -> &'source str {
    declared
        .child_by_field_name("name")
        .map_or("", |name| source.text_of(name))
}

/// The declaration of a type of the package in this file.
fn type_named<'tree>(source: &'tree Source, name: &str) -> Option<Node<'tree>> {
    parts_of(source.tree.root_node())
        .filter(|part| part.kind() == "type_declaration")
        .flat_map(parts_of)
        .find(|declared| name_of(source, *declared) == name)
        .and_then(a_type_with_methods)
}

/// The type a node declares, where it is one of the package that can have methods.
fn a_type_with_methods(node: Node) -> Option<Node> {
    let declared = match node.kind() {
        "type_declaration" => {
            let mut parts = parts_of(node);
            parts.next().filter(|_| parts.next().is_none())?
        }
        _ => node,
    };
    let is_of_the_package = declared
        .parent()
        .and_then(|declaration| declaration.parent())
        .is_some_and(|outer| outer.kind() == "source_file");
    let has_methods = declared.kind() == "type_spec"
        && declared
            .child_by_field_name("type")
            .is_some_and(|kind| !matches!(kind.kind(), "interface_type" | "pointer_type"));
    (is_of_the_package && has_methods).then_some(declared)
}

fn fields_of<'tree>(declared: Node<'tree>) -> Vec<Node<'tree>> {
    declared
        .child_by_field_name("type")
        .filter(|kind| kind.kind() == "struct_type")
        .into_iter()
        .flat_map(parts_of)
        .flat_map(parts_of)
        .filter(|part| part.kind() == "field_declaration")
        .collect()
}

fn parameters_of(source: &Source, declared: Node) -> Vec<(String, bool)> {
    parameters_in(&source.text, declared)
}

/// The type parameters of a declaration, and whether each takes any type.
fn parameters_in(text: &str, declared: Node) -> Vec<(String, bool)> {
    let text_of = |node: Node| text.get(node.byte_range()).unwrap_or_default().trim();
    let mut found = Vec::new();
    for parameter in declared
        .child_by_field_name("type_parameters")
        .into_iter()
        .flat_map(parts_of)
    {
        let takes_any = parameter
            .child_by_field_name("type")
            .is_some_and(|kind| matches!(text_of(kind), "any" | "interface{}"));
        let mut cursor = parameter.walk();
        found.extend(
            parameter
                .children_by_field_name("name", &mut cursor)
                .map(|name| (text_of(name).to_string(), takes_any)),
        );
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::implementing::tests::{World, a_world, with_the_first_body_marked};

    const SHOP: &[(&str, &str)] = &[
        ("project/go.mod", "module example.com/shop\n\ngo 1.24\n"),
        (
            "project/stock/shelf.go",
            "\
package stock

import (
	\"io\"
	when \"time\"
)

type Book struct{}

type Shelf interface {
	io.Closer
	Named
	// Put puts a book.
	Put(book, other *Book, at when.Time, rest ...string) (slot Slot, err error)
	Len() int
	Each(func(at int, one map[string][]Book) bool) <-chan struct{}
	Set(
		t Slot,
	)
}

type Named interface{ Name() string }

type Slot int

type Hidden interface{ hide() }

type Number interface{ ~int | ~string }

type Store[K comparable, V any] interface {
	Get(key K) (V, bool)
}

type Books interface {
	Store[string, *Book]
	error
}
",
        ),
        (
            "goroot/src/io/io.go",
            "package io\n\ntype Closer interface {\n\tClose() error\n}\n",
        ),
    ];

    const TILL: &str = "project/till/till.go";

    fn a_shop_with(till: &str, others: &[(&str, &str)]) -> World {
        let saved = till.replacen('|', "", 1);
        let mut files = SHOP.to_vec();
        files.extend(others);
        files.push((TILL, &saved));
        a_world(&files)
    }

    fn choices(world: &World, till: &str, named: &str, is_outside: bool) -> Vec<GoChoice> {
        world
            .asked("till/till.go", till, |asked, _| match is_outside {
                true => asked.go_interfaces_from_outside(named),
                false => asked.go_interfaces_of_the_project(named),
            })
            .expect("the choices")
    }

    /// The file with the methods written that the type under the cursor lacks to be
    /// `chosen`, and what has to be imported.
    fn written(till: &str, chosen: &str, others: &[(&str, &str)]) -> (String, Vec<String>) {
        let world = a_shop_with(till, others);
        let named = world
            .asked("till/till.go", till, |asked, at| asked.go_type_at(at))
            .expect("a type under the cursor");
        let choice = choices(&world, till, &named, false)
            .into_iter()
            .find(|choice| choice.name == chosen)
            .expect("the interface is offered");
        let stubs = world
            .asked("till/till.go", till, |asked, _| {
                asked.go_stubs(&named, &choice.missing)
            })
            .expect("an answer")
            .expect("something to write");
        with_the_first_body_marked(&till.replacen('|', "", 1), &stubs)
    }

    #[test]
    fn what_is_missing_is_written_after_the_last_method() {
        let (written, imports) = written(
            "\
package till

type Till| struct {
	open bool
}

func (t *Till) Len() int { return 0 } // None.

func Other() {}
",
            "Shelf",
            &[],
        );
        assert_eq!(
            written,
            "\
package till

type Till struct {
	open bool
}

func (t *Till) Len() int { return 0 } // None.

func (t *Till) Close() error {
	«panic(\"not implemented\")»
}

func (t *Till) Name() string {
	panic(\"not implemented\")
}

func (t *Till) Put(book, other *stock.Book, at when.Time, rest ...string) (slot stock.Slot, err error) {
	panic(\"not implemented\")
}

func (t *Till) Each(func(at int, one map[string][]stock.Book) bool) <-chan struct{} {
	panic(\"not implemented\")
}

func (*Till) Set(t stock.Slot) {
	panic(\"not implemented\")
}

func Other() {}
"
        );
        assert_eq!(imports, ["example.com/shop/stock", "when time"]);
    }

    #[test]
    fn the_receiver_is_the_one_the_other_methods_have() {
        const ELSEWHERE: (&str, &str) = (
            "project/till/other.go",
            "package till\n\nfunc (kept Till) Sweep() {}\n\nfunc (kept Till) Dust() {}\n",
        );
        for (till, others, header) in [
            (
                "type Till struct{|}\n",
                vec![],
                "func (t *Till) Name() string {",
            ),
            (
                "type Till struct{|}\n",
                vec![ELSEWHERE],
                "func (kept Till) Name() string {",
            ),
            (
                "type Till int|\n\nfunc (one Till) A() {}\n\nfunc (two Till) B() {}\n\n\
                 func (two *Till) C() {}\n",
                vec![],
                "func (two Till) Name() string {",
            ),
            (
                "type Till[K comparable, V any] struct{|}\n",
                vec![],
                "func (t *Till[K, V]) Name() string {",
            ),
            (
                "type Till[K any] struct{}\n\nfunc (s *Till[Key]) A() {|}\n",
                vec![],
                "func (s *Till[K]) Name() string {",
            ),
        ] {
            let (written, imports) = written(&format!("package till\n\n{till}"), "Named", &others);
            assert!(written.contains(header), "{header} in {written}");
            assert_eq!(imports, Vec::<String>::new());
        }
    }

    #[test]
    fn a_type_parameter_is_what_it_is_given() {
        const TILL: &str = "package till\n\ntype Till[A comparable, B any] struct{|}\n";
        let (generic, _) = written(TILL, "Store", &[]);
        assert!(
            generic.contains("func (t *Till[A, B]) Get(key A) (B, bool) {"),
            "{generic}"
        );
        let (embedded, _) = written("package till\n\ntype Till struct{|}\n", "Books", &[]);
        assert!(
            embedded.contains(
                "func (t *Till) Get(key string) (*stock.Book, bool) {\n\t\
                 «panic(\"not implemented\")»\n}\n\nfunc (t *Till) Error() string {"
            ),
            "{embedded}"
        );
    }

    #[test]
    fn a_type_parameter_has_one_name_in_the_whole_method() {
        let (written, _) = written(
            "package till\n\ntype Till[A comparable, B any] struct{|}\n\n\
             func (t *Till[K, V]) Open() {}\n",
            "Store",
            &[],
        );
        assert!(
            written.contains("func (t *Till[A, B]) Get(key A) (B, bool)"),
            "{written}"
        );
    }

    #[test]
    fn a_type_written_out_in_full_names_the_packages_in_it() {
        let (written, imported) = written(
            "package till\n\ntype Till struct{|}\n",
            "Timed",
            &[(
                "project/stock/timed.go",
                "package stock\n\nimport \"time\"\n\ntype Timed interface {\n\t\
                 Stamp(struct {\n\t\tAt time.Time\n\t\tSlot Slot\n\t})\n}\n",
            )],
        );
        let words: Vec<&str> = written.split_whitespace().collect();
        assert!(
            words
                .join(" ")
                .contains("Stamp(struct { At time.Time Slot stock.Slot })"),
            "{written}"
        );
        for path in ["example.com/shop/stock", "time"] {
            assert!(
                imported.iter().any(|import| import.ends_with(path)),
                "{path}: {imported:?}"
            );
        }
    }

    #[test]
    fn a_package_is_named_the_way_the_file_names_it() {
        for (imports, name, wanted) in [
            (
                "import kept \"example.com/shop/stock\"\n",
                "kept.Slot",
                vec![],
            ),
            ("import \"example.com/shop/stock\"\n", "stock.Slot", vec![]),
            ("import . \"example.com/shop/stock\"\n", "Slot", vec![]),
            (
                "import \"example.com/other/stock\"\n",
                "stock2.Slot",
                vec!["stock2 example.com/shop/stock"],
            ),
        ] {
            let (written, imported) = written(
                &format!("package till\n\n{imports}\ntype Till struct{{|}}\n"),
                "Placed",
                &[(
                    "project/stock/placed.go",
                    "package stock\n\ntype Placed interface{ Place() Slot }\n",
                )],
            );
            assert!(
                written.contains(&format!("func (t *Till) Place() {name} {{")),
                "{written}"
            );
            assert_eq!(imported, wanted, "{imports}");
        }
        let (written, imported) = written(
            "package till\n\ntype Slot int\n\ntype Till struct{|}\n",
            "Takes",
            &[(
                "project/desk/takes.go",
                "package desk\n\nimport \"example.com/shop/till\"\n\n\
                 type Takes interface{ Take(from till.Slot) }\n",
            )],
        );
        assert!(
            written.contains("func (t *Till) Take(from Slot) {"),
            "a type of the package itself: {written}"
        );
        assert_eq!(imported, Vec::<String>::new());
    }

    /// What is offered by its name, with how many methods are missing.
    fn counted(choices: &[GoChoice]) -> Vec<(String, usize)> {
        choices
            .iter()
            .map(|choice| {
                let name = match &choice.package {
                    Some(package) => format!("{package}.{}", choice.name),
                    None => choice.name.clone(),
                };
                (name, choice.missing.len())
            })
            .collect()
    }

    fn named(expected: &[(&str, usize)]) -> Vec<(String, usize)> {
        expected
            .iter()
            .map(|(name, missing)| (name.to_string(), *missing))
            .collect()
    }

    #[test]
    fn the_interfaces_a_type_could_implement_are_told_with_what_it_lacks() {
        const TILL: &str = "\
package till

import \"io\"

type Near struct{}

func (Near) Name() string { return \"\" }

type Till struct {|
	*Near
	io.Closer
	Len int
}

func (t *Till) Get(key string) int { return 0 }

type Sweeper interface{ sweep(); Len() int }
";
        let world = a_shop_with(
            TILL,
            &[
                (
                    "project/deep/internal/kept/kept.go",
                    "package kept\n\ntype Kept interface{ Keep() }\n",
                ),
                (
                    "project/till/till_test.go",
                    "package till\n\ntype InATest interface{ Test() }\n",
                ),
                (
                    "project/vendor/example.com/vendored/vendored.go",
                    "package vendored\n\ntype Vendored interface{ Vend() }\n",
                ),
            ],
        );
        let offered = choices(&world, TILL, "Till", false);
        assert_eq!(
            counted(&offered),
            named(&[
                ("Sweeper", 1),
                ("stock.Books", 1),
                ("stock.Shelf", 3),
                ("stock.Named", 0),
            ])
        );
        let taken: Vec<(&str, &[String])> = offered
            .iter()
            .filter(|choice| !choice.taken.is_empty())
            .map(|choice| (choice.name.as_str(), choice.taken.as_slice()))
            .collect();
        assert_eq!(
            taken,
            [
                ("Sweeper", ["Len".to_string()].as_slice()),
                ("Shelf", ["Len".to_string()].as_slice()),
            ],
            "a field is no method, and whether a type parameter is what is there nobody can tell"
        );
    }

    #[test]
    fn the_library_and_the_modules_asked_for_are_offered_too() {
        const TILL: &str = "package till\n\ntype Till struct{|}\n";
        let world = a_shop_with(
            TILL,
            &[
                (
                    "project/go.mod",
                    "module example.com/shop\n\nrequire (\n\texample.com/far v1.0.0\n\t\
                     example.com/further v1.0.0 // indirect\n)\n",
                ),
                (
                    "modules/example.com/far@v1.0.0/deep/far.go",
                    "package deep\n\nimport \"io\"\n\n\
                     type Far interface {\n\tio.Closer\n\tGo()\n}\n",
                ),
                (
                    "modules/example.com/further@v1.0.0/further.go",
                    "package further\n\ntype Further interface{ Go() }\n",
                ),
                (
                    "goroot/src/internal/hidden/hidden.go",
                    "package hidden\n\ntype Hidden interface{ Hide() }\n",
                ),
            ],
        );
        let offered = choices(&world, TILL, "Till", true);
        assert_eq!(
            counted(&offered),
            named(&[("deep.Far", 2), ("io.Closer", 1)])
        );
        let far = offered.first().expect("the interface of the module");
        assert_eq!(far.import_path, "example.com/far/deep");
        let stubs = world
            .asked("till/till.go", TILL, |asked, _| {
                asked.go_stubs("Till", &far.missing)
            })
            .expect("an answer")
            .expect("something to write");
        assert_eq!(
            with_the_first_body_marked("package till\n\ntype Till struct{}\n", &stubs).0,
            "package till\n\ntype Till struct{}\n\nfunc (t *Till) Close() error {\n\t\
             «panic(\"not implemented\")»\n}\n\nfunc (t *Till) Go() {\n\t\
             panic(\"not implemented\")\n}\n"
        );
    }

    #[test]
    fn a_place_is_about_a_type_of_the_package_that_has_methods() {
        let world = a_shop_with("package till\n", &[]);
        for (text, around, on_its_line) in [
            ("type Till| struct{}", Some("Till"), Some("Till")),
            ("|type Till struct{}", Some("Till"), Some("Till")),
            ("type Till struct {\n\tone| int\n}", Some("Till"), None),
            (
                "type (\n\tNear int\n\t|Far struct{}\n)",
                Some("Far"),
                Some("Far"),
            ),
            (
                "type Till struct{}\n\nfunc (t Till) A() {|}",
                Some("Till"),
                None,
            ),
            (
                "type Till struct{}\n\nfunc a(t *Ti|ll) {}",
                Some("Till"),
                None,
            ),
            ("type Till| interface{}", None, None),
            ("func a() {\n\ttype Till| struct{}\n}", None, None),
            ("type Till| = Near", None, None),
            ("var a| int", None, None),
        ] {
            let text = format!("package till\n\n{text}\n");
            let answered = world.asked("till/till.go", &text, |asked, at| {
                (asked.go_type_at(at), asked.go_type_declared_at(at))
            });
            assert_eq!(
                (answered.0.as_deref(), answered.1.as_deref()),
                (around, on_its_line),
                "{text}"
            );
        }
    }
}
