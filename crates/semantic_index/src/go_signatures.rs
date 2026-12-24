use std::cell::OnceCell;

use tree_sitter::Node;

use crate::go_packages::{self, GoModules};
use crate::written_types::is_a_type_parameter;

/// The types every Go file has without a word about them.
pub(crate) const TYPES_OF_GO_ITSELF: &[&str] = &[
    "any",
    "bool",
    "byte",
    "complex128",
    "complex64",
    "error",
    "float32",
    "float64",
    "int",
    "int16",
    "int32",
    "int64",
    "int8",
    "rune",
    "string",
    "uint",
    "uint16",
    "uint32",
    "uint64",
    "uint8",
    "uintptr",
];

/// Written before a type of the file's own package. No Go type is spelled with
/// one.
const OF_ITS_OWN_PACKAGE: char = '@';

/// What the Go method `method` takes and gives, spelled so that two methods of
/// one signature are spelled alike: without the names, with every parameter of
/// `a, b int` on its own, and with the import path in the place of a
/// qualifier.
///
/// `None` where the text does not say it all: a type parameter, a qualifier no
/// import binds, a file that imports everything of another package.
pub(crate) fn signature_of(method: Node, contents: &[u8]) -> Option<String> {
    Signature {
        method,
        contents,
        imports: OnceCell::new(),
    }
    .taken_and_given_by(method)
}

/// `signature` as it reads from anywhere in the project, where the file it was
/// written in is in `directory`: a package of the project is its directory,
/// whichever way it is spelled.
pub(crate) fn placed(signature: &str, directory: &str, modules: Option<&GoModules>) -> String {
    let own_package = match directory.rsplit_once("vendor/") {
        Some((before, import)) if before.is_empty() || before.ends_with('/') => {
            format!("\"{import}\".")
        }
        _ => format!("<{directory}>."),
    };
    let mut placed = String::with_capacity(signature.len());
    let mut rest = signature;
    while let Some((before, after)) = rest.split_once([OF_ITS_OWN_PACKAGE, '"']) {
        placed.push_str(before);
        let is_an_import = rest
            .get(before.len()..)
            .is_some_and(|from| from.starts_with('"'));
        rest = match after.split_once('"').filter(|_| is_an_import) {
            Some((import, after)) => {
                match modules.and_then(|modules| modules.directory_of(import)) {
                    Some(directory) => placed.push_str(&format!("<{directory}>")),
                    None => placed.push_str(&format!("\"{import}\"")),
                }
                after
            }
            None => {
                placed.push_str(&own_package);
                after
            }
        };
    }
    placed.push_str(rest);
    placed
}

struct Signature<'a> {
    method: Node<'a>,
    contents: &'a [u8],
    /// `None` where they cannot be read.
    imports: OnceCell<Option<Vec<Import<'a>>>>,
}

struct Import<'a> {
    /// The name the line gives it, `.` and `_` among them.
    name: Option<&'a str>,
    path: &'a str,
}

/// What an import that is given no name is known by, as far as its path says.
fn called_without_a_name<'a>(import: &Import<'a>) -> Option<&'a str> {
    match import.name {
        Some(_) => None,
        None => go_packages::package_name_of(import.path),
    }
}

fn parts_of<'tree>(node: Node<'tree>) -> impl Iterator<Item = Node<'tree>> {
    (0..node.named_child_count() as u32)
        .filter_map(move |at| node.named_child(at))
        .filter(|part| part.kind() != "comment")
}

fn the_only_part_of(node: Node) -> Option<Node> {
    let mut parts = parts_of(node);
    parts.next().filter(|_| parts.next().is_none())
}

impl<'a> Signature<'a> {
    fn text_of(&self, node: Node) -> Option<&'a str> {
        node.utf8_text(self.contents).ok()
    }

    fn taken_and_given_by(&self, function: Node) -> Option<String> {
        let taken = self.listed(function.child_by_field_name("parameters")?)?;
        let given = match function.child_by_field_name("result") {
            None => "()".to_string(),
            Some(result) if result.kind() == "parameter_list" => self.listed(result)?,
            Some(result) => format!("({})", self.written(result)?),
        };
        Some(taken + &given)
    }

    fn listed(&self, list: Node) -> Option<String> {
        if list.has_error() {
            return None;
        }
        let mut listed = Vec::new();
        for declared in parts_of(list) {
            let written = self.written(declared.child_by_field_name("type")?)?;
            let written = match declared.kind() {
                "parameter_declaration" => written,
                "variadic_parameter_declaration" => format!("...{written}"),
                _ => return None,
            };
            let mut naming = declared.walk();
            let times = declared
                .children_by_field_name("name", &mut naming)
                .count()
                .max(1);
            listed.extend(std::iter::repeat_n(written, times));
        }
        Some(format!("({})", listed.join(",")))
    }

    fn written(&self, node: Node) -> Option<String> {
        let through = |field: &str| self.written(node.child_by_field_name(field)?);
        match node.kind() {
            "type_identifier" => self.named(node),
            "qualified_type" => {
                let package = self.text_of(node.child_by_field_name("package")?)?;
                let name = self.text_of(node.child_by_field_name("name")?)?;
                Some(format!("\"{}\".{name}", self.imported_as(package)?))
            }
            "parenthesized_type" | "type_elem" => self.written(the_only_part_of(node)?),
            "pointer_type" => Some(format!("*{}", self.written(the_only_part_of(node)?)?)),
            "slice_type" => Some(format!("[]{}", through("element")?)),
            "array_type" => {
                // A length that is a name or a sum is known to a compiler only.
                let length = self.text_of(node.child_by_field_name("length")?)?;
                let is_plain =
                    length.bytes().all(|byte| byte.is_ascii_digit()) && !length.starts_with('0');
                is_plain.then_some(())?;
                Some(format!("[{length}]{}", through("element")?))
            }
            "map_type" => Some(format!("map[{}]{}", through("key")?, through("value")?)),
            "channel_type" => {
                let mut cursor = node.walk();
                let direction: String = node
                    .children(&mut cursor)
                    .filter(|part| !part.is_named())
                    .map(|part| part.kind())
                    .collect();
                Some(format!("{direction} ({})", through("value")?))
            }
            "function_type" => Some(format!("func{}", self.taken_and_given_by(node)?)),
            "generic_type" => {
                let arguments = parts_of(node.child_by_field_name("type_arguments")?)
                    .map(|argument| self.written(argument))
                    .collect::<Option<Vec<_>>>()?;
                Some(format!("{}[{}]", through("type")?, arguments.join(",")))
            }
            "interface_type" => parts_of(node)
                .next()
                .is_none()
                .then(|| "interface{}".to_string()),
            "struct_type" => parts_of(the_only_part_of(node)?)
                .next()
                .is_none()
                .then(|| "struct{}".to_string()),
            _ => None,
        }
    }

    fn named(&self, node: Node) -> Option<String> {
        let name = self.text_of(node)?;
        if is_a_type_parameter("go", node, name, self.contents) {
            return None;
        }
        // Three of Go's own types are other names of others.
        match name {
            "any" => return Some("interface{}".to_string()),
            "byte" => return Some("uint8".to_string()),
            "rune" => return Some("int32".to_string()),
            name if TYPES_OF_GO_ITSELF.contains(&name) => return Some(name.to_string()),
            _ => {}
        }
        let may_be_imported = self
            .imports()?
            .iter()
            .any(|import| import.name == Some("."));
        (!may_be_imported).then(|| format!("{OF_ITS_OWN_PACKAGE}{name}"))
    }

    fn imported_as(&self, qualifier: &str) -> Option<&'a str> {
        let imports = self.imports()?;
        let the_only = |is_meant: &dyn Fn(&Import) -> bool| {
            let mut meant = imports.iter().filter(|import| is_meant(import));
            meant
                .next()
                .filter(|_| meant.next().is_none())
                .map(|import| import.path)
        };
        the_only(&|import| import.name == Some(qualifier))
            .or_else(|| the_only(&|import| called_without_a_name(import) == Some(qualifier)))
            // The package of `gopkg.in/yaml.v3` is `yaml` and that of
            // `go-redis` is `redis`, which only the packages themselves say.
            .or_else(|| {
                the_only(&|import| {
                    called_without_a_name(import)
                        .is_some_and(|name| name.split(['.', '-']).any(|part| part == qualifier))
                })
            })
    }

    fn imports(&self) -> Option<&[Import<'a>]> {
        self.imports
            .get_or_init(|| self.read_the_imports())
            .as_deref()
    }

    fn read_the_imports(&self) -> Option<Vec<Import<'a>>> {
        let mut root = self.method;
        while let Some(parent) = root.parent() {
            root = parent;
        }
        let mut found = Vec::new();
        for line in parts_of(root) {
            match line.kind() {
                "package_clause" => {}
                "import_declaration" if line.has_error() => return None,
                "import_declaration" => {
                    for part in parts_of(line) {
                        match part.kind() {
                            "import_spec" => found.push(self.import(part)?),
                            _ => {
                                for spec in parts_of(part) {
                                    found.push(self.import(spec)?);
                                }
                            }
                        }
                    }
                }
                // Go has every import before anything else.
                _ => break,
            }
        }
        Some(found)
    }

    fn import(&self, spec: Node) -> Option<Import<'a>> {
        Some(Import {
            name: match spec.child_by_field_name("name") {
                Some(name) => Some(self.text_of(name)?),
                None => None,
            },
            path: self
                .text_of(spec.child_by_field_name("path")?)?
                .trim_matches(['"', '`']),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::go_packages::Module;

    /// The signature of every method of a Go file, by its name.
    fn signatures(source: &str) -> Vec<(String, Option<String>)> {
        let grammar = go_packages::grammar().expect("the Go grammar is built in");
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(grammar).expect("the grammar");
        let tree = parser.parse(source, None).expect("a tree");
        let mut found = Vec::new();
        let mut waiting = vec![tree.root_node()];
        while let Some(node) = waiting.pop() {
            if matches!(node.kind(), "method_declaration" | "method_elem") {
                let name = node.child_by_field_name("name").expect("a name");
                let name = name.utf8_text(source.as_bytes()).expect("text");
                found.push((name.to_string(), signature_of(node, source.as_bytes())));
            }
            waiting.extend(parts_of(node));
        }
        found.sort();
        found
    }

    /// The signature of the one method that is declared as `written`.
    fn signature(imports: &str, written: &str) -> Option<String> {
        let source =
            format!("package shop\n\n{imports}\n\ntype Asked interface {{\n\t{written}\n}}\n");
        let found = signatures(&source);
        let [(_, only)] = found.as_slice() else {
            panic!("one method in {source}, and not {found:?}");
        };
        only.clone()
    }

    #[test]
    fn a_signature_is_spelled_without_names_and_with_every_parameter_on_its_own() {
        for (written, expected) in [
            ("Read()", "()()"),
            ("Read(a, b int, c string) error", "(int,int,string)(error)"),
            (
                "Read(int, int, string) (err error)",
                "(int,int,string)(error)",
            ),
            ("Read(p []byte) (n int, err error)", "([]uint8)(int,error)"),
            ("Read(rest ...any)", "(...interface{})()"),
            ("Read(rest []interface{})", "([]interface{})()"),
            ("Read(*Bin, map[rune][4]Bin)", "(*@Bin,map[int32][4]@Bin)()"),
            (
                "Read(a chan int, b <-chan int, c chan<- struct{})",
                "(chan (int),<-chan (int),chan<- (struct{}))()",
            ),
            (
                "Read(each func(at int, one Bin) bool) Set[string]",
                "(func(int,@Bin)(bool))(@Set[string])",
            ),
        ] {
            assert_eq!(
                signature("", written).as_deref(),
                Some(expected),
                "{written}"
            );
        }
    }

    #[test]
    fn a_qualifier_is_spelled_as_the_import_it_stands_for() {
        let imports = "import (\n\t\"bytes\"\n\tnear \"shop/bytes\"\n\t\"gopkg.in/yaml.v3\"\n\
                       \t\"github.com/redis/go-redis/v9\"\n)";
        for (written, expected) in [
            ("Read(bytes.Buffer)", Some("(\"bytes\".Buffer)()")),
            ("Read(near.Buffer)", Some("(\"shop/bytes\".Buffer)()")),
            ("Read(*yaml.Node)", Some("(*\"gopkg.in/yaml.v3\".Node)()")),
            (
                "Read(redis.Client)",
                Some("(\"github.com/redis/go-redis/v9\".Client)()"),
            ),
            ("Read(other.Buffer)", None),
        ] {
            assert_eq!(
                signature(imports, written).as_deref(),
                expected,
                "{written}"
            );
        }
    }

    #[test]
    fn a_signature_the_text_does_not_say_whole_is_no_signature() {
        assert_eq!(signature("import . \"bytes\"", "Read(Buffer)"), None);
        assert_eq!(
            signature("import . \"bytes\"", "Read(int)").as_deref(),
            Some("(int)()")
        );
        for written in [
            "Read([Most]int)",
            "Read(struct{ held int })",
            "Read(interface{ Close() })",
        ] {
            let source = format!("package shop\n\nfunc (s Shelf) {written} {{}}\n");
            assert!(
                signatures(&source).contains(&("Read".to_string(), None)),
                "{written}"
            );
        }
        assert_eq!(
            signatures("package shop\n\nfunc (s *Stack[T]) Pop() T { return s.last }\n"),
            vec![("Pop".to_string(), None)],
            "a type parameter is whatever it is given"
        );
    }

    #[test]
    fn one_type_reads_the_same_from_inside_its_package_and_from_outside() {
        let modules = GoModules::of([Module {
            path: "example.com/shop".to_string(),
            directory: String::new(),
        }]);
        let modules = Some(&modules);
        let inside = placed("(*@Buffer,...int)()", "bytes", modules);
        assert_eq!(inside, "(*<bytes>.Buffer,...int)()");
        assert_eq!(
            placed(
                "(*\"example.com/shop/bytes\".Buffer,...int)()",
                "other",
                modules
            ),
            inside
        );
        assert_ne!(
            placed("(*\"bytes\".Buffer,...int)()", "other", modules),
            inside,
            "the standard library has one of that name as well"
        );
        assert_eq!(
            placed("(@Bin)(@Bin)", "vendor/a.b/bins", modules),
            placed("(\"a.b/bins\".Bin)(\"a.b/bins\".Bin)", "", modules)
        );
    }
}
