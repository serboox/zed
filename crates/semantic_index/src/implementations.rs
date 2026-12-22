use std::collections::{HashSet, VecDeque};

use anyhow::Result;

use crate::candidates::directory_of;
use crate::definitions::{Definition, Standing};
use crate::go_signatures;
use crate::per_language;
use crate::receivers::{Seen, Surroundings, Types};
use crate::symbols::Symbols;
use crate::written_types::{Base, GO_INTERFACE};

/// How many types are worth listing for one interface. A reader does not go
/// through more, and every one listed is a file opened.
pub const MOST_IMPLEMENTATIONS: usize = 200;

/// How many declarations of one method name are read to find the types that
/// satisfy a Go interface.
const MOST_OF_ONE_METHOD: usize = 5000;

/// The interfaces every Go type satisfies as far as its methods go, and which
/// are declared nowhere.
const ASKS_FOR_NO_METHOD: &[&str] = &["any", "comparable"];

/// Which types are built on which, out of what each declaration says.
///
/// Go declares no such thing: a type satisfies an interface by having its
/// methods, so there the names of the methods and their whole signatures are
/// compared instead.
pub struct Hierarchy<'a> {
    types: Types<'a>,
}

/// A type found to be built on another, and where it says so.
struct Built {
    path: String,
    base: Base,
    /// The type itself, or -- for one from outside the project -- the `impl`
    /// block that is about it.
    shown_as: Definition,
}

impl<'a> Hierarchy<'a> {
    pub fn new(store: &'a Symbols, language: &'a str, surroundings: &'a Surroundings<'a>) -> Self {
        Self {
            types: Types {
                store,
                language,
                surroundings,
            },
        }
    }

    /// What implements `asked`: for an interface, a trait or a base class the
    /// types built on it, however far down; for a method of one, what those
    /// types declare for it.
    pub fn implementations_of(&self, asked: &Definition) -> Result<Vec<Definition>> {
        let mut found = if per_language::declares_a_type(&asked.language, &asked.kind) {
            self.types_implementing(asked)?
        } else {
            self.methods_implementing(asked)?
        };
        in_order(&mut found);
        Ok(found)
    }

    /// The types `asked` says it is built on, one step up. What is declared
    /// outside the project is left out: there is nowhere to go.
    pub fn supertypes_of(&self, asked: &Definition) -> Result<Vec<Definition>> {
        let mut found = Vec::new();
        let Some(said) = self.types.said(&Seen::plain(&asked.name, &asked.path))? else {
            return Ok(found);
        };
        if !said
            .declared
            .as_ref()
            .is_some_and(|one| is_same(one, asked))
        {
            return Ok(found);
        }
        for (path, base) in self
            .types
            .store
            .bases_of(self.types.language, &asked.name)?
        {
            if !self.types.is_said_of(&said, &path)? {
                continue;
            }
            let base = self.types.said(&Seen::plain(&base.written, &path))?;
            found.extend(base.and_then(|base| base.declared));
        }
        in_order(&mut found);
        Ok(found)
    }

    /// The types built on `asked`, one step down.
    pub fn subtypes_of(&self, asked: &Definition) -> Result<Vec<Definition>> {
        let mut found: Vec<Definition> = self
            .built_directly_on(asked)?
            .into_iter()
            .map(|built| built.shown_as)
            .collect();
        if is_a_go_interface(asked) {
            found.extend(self.types_with_the_methods_of(asked)?);
        }
        in_order(&mut found);
        Ok(found)
    }

    fn built_directly_on(&self, asked: &Definition) -> Result<Vec<Built>> {
        let mut found = Vec::new();
        for (path, base) in self
            .types
            .store
            .built_on(self.types.language, &asked.name)?
        {
            if found.len() >= MOST_IMPLEMENTATIONS {
                break;
            }
            let is_about_it = self
                .types
                .said(&Seen::plain(&base.written, &path))?
                .and_then(|said| said.declared)
                .is_some_and(|declared| is_same(&declared, asked));
            if !is_about_it {
                continue;
            }
            if let Some(shown_as) = self.the_type_a_base_is_said_of(&path, &base)? {
                found.push(Built {
                    path,
                    base,
                    shown_as,
                });
            }
        }
        Ok(found)
    }

    fn the_type_a_base_is_said_of(&self, path: &str, base: &Base) -> Result<Option<Definition>> {
        let written_there = || -> Result<Option<Definition>> {
            Ok(self
                .types
                .store
                .in_file(path)?
                .into_iter()
                .find(|one| {
                    one.line == base.line
                        && (one.kind == "impl_item"
                            || per_language::declares_a_type(&one.language, &one.kind))
                })
                .map(|one| Definition {
                    name: base.of.clone(),
                    ..one
                }))
        };
        if self.types.language != "rust" {
            return written_there();
        }
        match self.types.said(&Seen::plain(&base.of, path))? {
            Some(said) if said.declared.is_some() => Ok(said.declared),
            _ => written_there(),
        }
    }

    /// Everything built on `asked` through any number of steps.
    fn built_on(&self, asked: &Definition) -> Result<Vec<Built>> {
        let mut found = Vec::new();
        let mut looked_at: HashSet<(String, u32)> = HashSet::new();
        let mut waiting = VecDeque::from([asked.clone()]);
        while let Some(one) = waiting.pop_front() {
            if found.len() >= MOST_IMPLEMENTATIONS || !looked_at.insert(place_of(&one)) {
                continue;
            }
            for built in self.built_directly_on(&one)? {
                waiting.push_back(built.shown_as.clone());
                found.push(built);
            }
        }
        Ok(found)
    }

    fn types_implementing(&self, asked: &Definition) -> Result<Vec<Definition>> {
        if asked.language == "go" {
            return match is_a_go_interface(asked) {
                true => self.types_with_the_methods_of(asked),
                // Embedding a struct is having one, not being one.
                false => Ok(Vec::new()),
            };
        }
        let mut found: Vec<Definition> = self
            .built_on(asked)?
            .into_iter()
            .map(|built| built.shown_as)
            .collect();
        // `trait Sweeps: Counts` asks for an implementation and is none.
        found.retain(|one| !matches!(one.kind.as_str(), "trait_item" | "interface_declaration"));
        Ok(found)
    }

    fn methods_implementing(&self, asked: &Definition) -> Result<Vec<Definition>> {
        let Some(owner) = &asked.owner else {
            return Ok(Vec::new());
        };
        let Some(declared) = self
            .types
            .said(&Seen::plain(owner, &asked.path))?
            .and_then(|said| said.declared)
        else {
            return Ok(Vec::new());
        };
        let mut found = Vec::new();
        if asked.language == "go" {
            if !is_a_go_interface(&declared) {
                return Ok(found);
            }
            for one in self.types_with_the_methods_of(&declared)? {
                let methods = self
                    .types
                    .members(&Seen::plain(&one.name, &one.path), Some(&asked.name))?;
                found.extend(methods.unwrap_or_default());
            }
            found.retain(|one| one.kind == "method_declaration");
            return Ok(found);
        }
        for built in self.built_on(&declared)? {
            let methods = self.types.store.members_of(
                self.types.language,
                &built.base.of,
                Some(&asked.name),
                MOST_IMPLEMENTATIONS,
            )?;
            for one in methods {
                let is_its_own = match self.types.language {
                    // The type may have a method of the same name that is no
                    // part of the trait.
                    "rust" => {
                        one.path == built.path
                            && (built.base.line..=built.base.last_line).contains(&one.line)
                    }
                    _ => match self.types.said(&Seen::plain(&built.base.of, &built.path))? {
                        Some(said) => self.types.is_said_of(&said, &one.path)?,
                        None => false,
                    },
                };
                if is_its_own {
                    found.push(one);
                }
            }
        }
        let has_a_body = |one: &Definition| one.standing == Standing::Defines;
        let written_out: HashSet<Option<String>> = found
            .iter()
            .filter(|one| has_a_body(one))
            .map(|one| one.owner.clone())
            .collect();
        found.retain(|one| has_a_body(one) || !written_out.contains(&one.owner));
        Ok(found)
    }

    /// The Go types whose methods cover those of the interface `asked`, the
    /// methods of what they embed among them.
    fn types_with_the_methods_of(&self, asked: &Definition) -> Result<Vec<Definition>> {
        let Some(asked_for) = self.methods_asked_for(asked)? else {
            return Ok(Vec::new());
        };
        let mut having_them_all: Option<HashSet<(String, String)>> = None;
        for (name, signature) in asked_for {
            let having_it = self.go_types_having(&name, &signature)?;
            let left: HashSet<(String, String)> = match having_them_all {
                Some(before) => before.intersection(&having_it).cloned().collect(),
                None => having_it,
            };
            if left.is_empty() {
                return Ok(Vec::new());
            }
            having_them_all = Some(left);
        }

        let mut found = Vec::new();
        for (directory, name) in having_them_all.unwrap_or_default() {
            let declared = self
                .types
                .store
                .types_named(self.types.language, &name, MOST_OF_ONE_METHOD)?
                .into_iter()
                .filter(|one| directory_of(&one.path) == directory)
                .find(|one| !is_a_go_interface(one));
            found.extend(declared);
        }
        in_order(&mut found);
        found.truncate(MOST_IMPLEMENTATIONS);
        Ok(found)
    }

    /// The methods an interface asks for, with the signature of each. `None`
    /// where one of them or an interface it embeds cannot be read, since a type
    /// lacking what that one asks for would be named as satisfying it.
    fn methods_asked_for(&self, asked: &Definition) -> Result<Option<HashSet<(String, String)>>> {
        let mut methods = HashSet::new();
        let mut looked_at: HashSet<(String, u32)> = HashSet::new();
        let mut waiting = VecDeque::from([asked.clone()]);
        while let Some(interface) = waiting.pop_front() {
            if !looked_at.insert(place_of(&interface)) {
                continue;
            }
            let own = self.types.store.members_of(
                self.types.language,
                &interface.name,
                None,
                MOST_OF_ONE_METHOD,
            )?;
            for one in own {
                if one.kind != "method_elem" || one.path != interface.path {
                    continue;
                }
                let Some(signature) = self.signature_anywhere(&one) else {
                    return Ok(None);
                };
                methods.insert((one.name, signature));
            }
            for (path, base) in self
                .types
                .store
                .bases_of(self.types.language, &interface.name)?
            {
                if path != interface.path || base.line != interface.line {
                    continue;
                }
                if ASKS_FOR_NO_METHOD.contains(&base.written.as_str()) {
                    continue;
                }
                match self
                    .types
                    .said(&Seen::plain(&base.written, &path))?
                    .and_then(|said| said.declared)
                {
                    Some(embedded) => waiting.push_back(embedded),
                    None => return Ok(None),
                }
            }
        }
        Ok((!methods.is_empty()).then_some(methods))
    }

    /// What a Go method takes and gives, spelled alike wherever it is declared.
    fn signature_anywhere(&self, method: &Definition) -> Option<String> {
        Some(go_signatures::placed(
            method.signature.of_a_go_method.as_deref()?,
            directory_of(&method.path),
            self.types.surroundings.go_modules(),
        ))
    }

    /// The Go types, by directory and name, that have a method of this
    /// signature, their own or that of something they embed.
    fn go_types_having(&self, method: &str, signature: &str) -> Result<HashSet<(String, String)>> {
        let mut having: HashSet<(String, String)> = HashSet::new();
        let mut waiting: VecDeque<(String, String)> = self
            .types
            .store
            .every_declaration(self.types.language, method, MOST_OF_ONE_METHOD)?
            .into_iter()
            .filter(|one| matches!(one.kind.as_str(), "method_declaration" | "method_elem"))
            .filter(|one| self.signature_anywhere(one).as_deref() == Some(signature))
            .filter_map(|one| Some((directory_of(&one.path).to_string(), one.owner?)))
            .collect();
        while let Some((directory, name)) = waiting.pop_front() {
            if !having.insert((directory.clone(), name.clone())) {
                continue;
            }
            for (path, base) in self.types.store.built_on(self.types.language, &name)? {
                let is_about_it = self
                    .types
                    .said(&Seen::plain(&base.written, &path))?
                    .and_then(|said| said.declared)
                    .is_some_and(|declared| directory_of(&declared.path) == directory);
                if is_about_it {
                    waiting.push_back((directory_of(&path).to_string(), base.of));
                }
            }
        }
        Ok(having)
    }
}

fn is_a_go_interface(one: &Definition) -> bool {
    one.language == "go" && one.signature.gives.as_deref() == Some(GO_INTERFACE)
}

fn place_of(one: &Definition) -> (String, u32) {
    (one.path.clone(), one.line)
}

fn is_same(one: &Definition, other: &Definition) -> bool {
    one.path == other.path && one.line == other.line && one.name == other.name
}

fn in_order(found: &mut Vec<Definition>) {
    found.sort_by(|one, other| (&one.path, one.line).cmp(&(&other.path, other.line)));
    found.dedup_by(|one, other| is_same(one, other));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::go_packages::GoModules;
    use crate::symbols;

    #[derive(Clone, Copy)]
    enum Ask {
        Implementations,
        Supertypes,
        Subtypes,
    }

    /// The names and lines of what the answer about the declaration of `name`
    /// on `line` of the first file holds.
    fn told(files: &[(&str, &str)], ask: Ask, name: &str, line: u32) -> Vec<(String, u32)> {
        let project = tempfile::tempdir().expect("a directory");
        for (path, contents) in files {
            let path = project.path().join(path);
            let directory = path.parent().expect("a file is in a directory");
            std::fs::create_dir_all(directory).expect("the file's directory");
            std::fs::write(path, contents).expect("a file");
        }
        let store = Symbols::open_in_memory().expect("a store");
        symbols::build(project.path(), 2, &store).expect("the build");
        let (path, _) = files.first().expect("a file to ask about");
        let asked = store
            .in_file(path)
            .expect("its declarations")
            .into_iter()
            .find(|one| one.name == name && one.line == line)
            .expect("the declaration asked about");
        let modules = GoModules::read(project.path());
        let surroundings = Surroundings::new(project.path(), None, Some(&modules));
        let hierarchy = Hierarchy::new(&store, &asked.language, &surroundings);
        let found = match ask {
            Ask::Implementations => hierarchy.implementations_of(&asked),
            Ask::Supertypes => hierarchy.supertypes_of(&asked),
            Ask::Subtypes => hierarchy.subtypes_of(&asked),
        };
        found
            .expect("an answer")
            .into_iter()
            .map(|one| (one.name, one.line))
            .collect()
    }

    fn named(expected: &[(&str, u32)]) -> Vec<(String, u32)> {
        expected
            .iter()
            .map(|(name, line)| (name.to_string(), *line))
            .collect()
    }

    #[test]
    fn a_rust_trait_leads_to_the_types_it_is_implemented_for() {
        let shelves = "\
pub trait Sweeps { fn sweep(&self); }
pub struct Near;
impl Sweeps for Near {
    fn sweep(&self) {}
}
impl Near {
    pub fn other(&self) {}
}
pub struct Far;
impl Far { pub fn sweep(&self) {} }
impl Sweeps for Box<Far> {
    fn sweep(&self) {}
}
impl Sweeps for String { fn sweep(&self) {} }
pub struct Neither;
impl Neither { pub fn sweep(&self) {} }
";
        let files = [("shelf.rs", shelves)];
        assert_eq!(
            told(&files, Ask::Implementations, "Sweeps", 1),
            named(&[("Near", 2), ("Far", 9), ("String", 14)]),
            "a type from outside is shown by the block that is about it"
        );
        assert_eq!(
            told(&files, Ask::Implementations, "sweep", 1),
            named(&[("sweep", 4), ("sweep", 12), ("sweep", 14)]),
            "a method of the same name outside the block is no part of the trait"
        );
        assert_eq!(
            told(&files, Ask::Supertypes, "Near", 2),
            named(&[("Sweeps", 1)])
        );
        assert!(told(&files, Ask::Supertypes, "Neither", 15).is_empty());
    }

    #[test]
    fn a_java_interface_leads_to_the_classes_under_it() {
        let shelves = "\
interface Sweeps { void sweep(); }
interface Dusts extends Sweeps { void dust(); }
class Near implements Dusts {
    public void sweep() {}
    public void dust() {}
}
class Nearer extends Near {
    public void sweep() {}
}
class Neither { public void sweep() {} }
";
        let files = [("Shelves.java", shelves)];
        assert_eq!(
            told(&files, Ask::Implementations, "Sweeps", 1),
            named(&[("Near", 3), ("Nearer", 7)])
        );
        assert_eq!(
            told(&files, Ask::Implementations, "sweep", 1),
            named(&[("sweep", 4), ("sweep", 8)])
        );
        assert_eq!(
            told(&files, Ask::Subtypes, "Sweeps", 1),
            named(&[("Dusts", 2)])
        );
        assert_eq!(
            told(&files, Ask::Supertypes, "Nearer", 7),
            named(&[("Near", 3)])
        );
    }

    #[test]
    fn a_cpp_base_class_leads_to_the_bodies_of_what_overrides_it() {
        let header = "\
class Sweeps { public: virtual void sweep() = 0; };
class Near : public Sweeps {
  void sweep() override;
};
class Far : public Near {
  void sweep() override {}
};
class Neither { void sweep() {} };
";
        let files = [
            ("shelf.h", header),
            (
                "shelf.cpp",
                "#include \"shelf.h\"\n\nvoid Near::sweep() {}\n",
            ),
        ];
        assert_eq!(
            told(&files, Ask::Implementations, "Sweeps", 1),
            named(&[("Near", 2), ("Far", 5)])
        );
        assert_eq!(
            told(&files, Ask::Implementations, "sweep", 1),
            named(&[("sweep", 3), ("sweep", 6)]),
            "the body beside the header and the one inside it"
        );
        assert_eq!(
            told(&files, Ask::Subtypes, "Sweeps", 1),
            named(&[("Near", 2)])
        );
    }

    #[test]
    fn a_go_interface_leads_to_the_types_whose_methods_cover_it() {
        let shelves = "\
package shop

type Sweeper interface {
	Duster
	Sweep(depth int) error
}

type Duster interface{ Dust() }

type Near struct{}

func (n *Near) Sweep(deep int) error { return nil }
func (n *Near) Dust()                {}

type Embeds struct{ *Near }

type Half struct{}

func (h Half) Sweep(depth int) error { return nil }

type Other struct{}

func (o Other) Sweep(depth, width int) error { return nil }
func (o Other) Dust()                        {}
";
        let files = [("shelf.go", shelves)];
        assert_eq!(
            told(&files, Ask::Implementations, "Sweeper", 3),
            named(&[("Near", 10), ("Embeds", 15)]),
            "lacking a method and taking other parameters both leave a type out"
        );
        assert_eq!(
            told(&files, Ask::Implementations, "Sweep", 5),
            named(&[("Sweep", 12)])
        );
        assert_eq!(
            told(&files, Ask::Implementations, "Duster", 8),
            named(&[("Near", 10), ("Embeds", 15), ("Other", 21)])
        );
        assert_eq!(
            told(&files, Ask::Supertypes, "Sweeper", 3),
            named(&[("Duster", 8)])
        );
    }

    #[test]
    fn a_go_type_whose_method_is_of_another_signature_is_left_out() {
        let shelves = "\
package shop

type Reader interface{ Read(name string) error }

type Near struct{}

func (n Near) Read(from string) (err error) { return nil }

type Takes struct{}

func (t Takes) Read(name int) error { return nil }

type Gives struct{}

func (g Gives) Read(name string) bool { return false }

type Nothing struct{}

func (n Nothing) Read(name string) {}

type Many struct{}

func (m Many) Read(name ...string) error { return nil }

type Two interface{ Put(one, other int) }

type Together struct{}

func (t Together) Put(int, int) {}

type Apart struct{}

func (a Apart) Put(one int, other string) {}
";
        let files = [("shelf.go", shelves)];
        assert_eq!(
            told(&files, Ask::Implementations, "Reader", 3),
            named(&[("Near", 5)])
        );
        assert_eq!(
            told(&files, Ask::Implementations, "Two", 25),
            named(&[("Together", 27)])
        );
    }

    #[test]
    fn a_go_type_is_the_same_one_however_its_package_is_spelled() {
        let files = [
            (
                "bytes/buffer.go",
                "package bytes\n\ntype Buffer struct{}\n\n\
                 type Fills interface{ Fill(into *Buffer) }\n",
            ),
            ("go.mod", "module example.com/shop\n"),
            (
                "near/near.go",
                "package near\n\nimport held \"example.com/shop/bytes\"\n\n\
                 type Near struct{}\n\nfunc (n Near) Fill(into *held.Buffer) {}\n",
            ),
            (
                "far/far.go",
                "package far\n\nimport \"bytes\"\n\n\n\n\
                 type Far struct{}\n\nfunc (f Far) Fill(into *bytes.Buffer) {}\n",
            ),
            (
                "own/own.go",
                "package own\n\ntype Buffer struct{}\n\n\n\n\n\
                 type Own struct{}\n\nfunc (o Own) Fill(into *Buffer) {}\n",
            ),
        ];
        assert_eq!(
            told(&files, Ask::Implementations, "Fills", 5),
            named(&[("Near", 5)]),
            "neither the standard library's nor another package's of that name"
        );
    }

    #[test]
    fn a_go_interface_that_embeds_one_from_outside_names_no_type() {
        let shelves = "\
package shop

import \"io\"

type Sweeper interface {
	io.Reader
	Sweep()
}

type Near struct{}

func (n Near) Sweep() {}
";
        assert!(
            told(
                &[("shelf.go", shelves), ("go.mod", "module shop\n")],
                Ask::Implementations,
                "Sweeper",
                5
            )
            .is_empty()
        );
    }

    #[test]
    fn of_two_traits_of_a_name_only_the_one_a_file_means_is_implemented_there() {
        const TRAIT: &str = "pub trait Sweeps { fn sweep(&self); }\n";
        let files = [
            ("a/src/lib.rs", TRAIT),
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\n    \"a\",\n    \"b\",\n    \"c\",\n]\n",
            ),
            ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
            ("b/Cargo.toml", "[package]\nname = \"b\"\n"),
            ("b/src/lib.rs", TRAIT),
            ("c/Cargo.toml", "[package]\nname = \"c\"\n"),
            (
                "c/src/lib.rs",
                "pub struct Near;\npub struct Far;\n\
                 impl a::Sweeps for Near { fn sweep(&self) {} }\n\
                 impl b::Sweeps for Far { fn sweep(&self) {} }\n",
            ),
        ];
        assert_eq!(
            told(&files, Ask::Implementations, "Sweeps", 1),
            named(&[("Near", 1)])
        );
    }
}
