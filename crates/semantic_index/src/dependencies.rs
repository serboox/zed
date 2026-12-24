use std::cell::RefCell;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env::consts::ARCH;
use std::ffi::OsStr;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, TryLockError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use rayon::prelude::*;
use sha2::{Digest as _, Sha256};
use util::ResultExt as _;

use crate::definitions::{self, Definition, Standing};
use crate::go_packages;
use crate::includes::without_dots;
use crate::languages::{self, Readable};
use crate::meaning::{self, Abroad, JavaTypes, Meant, RustPaths};
use crate::modules;
use crate::per_language;
use crate::receivers::{Seen, Surroundings, Types, keep_what_can_be_written, the_ones_meant};
use crate::said::{self, What};
use crate::symbols::{FactWriting, FileFacts, HowDeclared, Placement, Symbols, Writing};
use crate::written_types;

/// A package with more source than this is generated, or is a whole platform,
/// and is left unread rather than read in part: a part would call a name
/// declared once that is declared twice.
const MOST_SOURCE: u64 = 48 * 1024 * 1024;
const MOST_FILES: usize = 6000;

/// How much room all the packages together may take. What was asked about
/// longest ago goes first.
const MOST_KEPT: u64 = 512 * 1024 * 1024;

/// How many headers one lookup comes to, through everything the asking file
/// includes.
const MOST_HEADERS: usize = 2000;

/// How many declarations of one name are read to find those in the headers that
/// were come to.
const MOST_OF_ONE_NAME: usize = 5000;

/// How many packages one name is followed through: the standard library of Rust
/// hands most of itself on from `core`.
const MOST_PACKAGES: usize = 4;

/// More than a reader would choose from.
pub const MOST_ANSWERS: usize = 20;

/// How long what was found of files that may be edited is taken for how they
/// still are.
const LOOKED_AT_AGAIN_AFTER: Duration = Duration::from_secs(5);

/// The name the fingerprint of everything a package is read from is kept under.
/// No file is called this.
const THE_WHOLE_PACKAGE: &str = "";

/// How long a package that could not be read is left alone.
const REFUSED_FOR: Duration = Duration::from_secs(60);

const MOST_ARCHIVES: usize = 200;

/// How many packages of Go outside of a project are gone through to list what they have.
const MOST_GO_PACKAGES: usize = 3000;

const A_TOOL_HAS: Duration = Duration::from_secs(10);

/// Where cargo unpacks what is published, each version once.
const A_REGISTRY_IN_CARGO_HOME: &str = "registry/src";

/// Who asks: a file of a project, which decides the version of what it uses.
#[derive(Debug, Clone)]
pub struct Asker {
    pub root: PathBuf,
    /// Relative to the root, as the store spells it.
    pub path: String,
    pub language: String,
    /// The include directories the project's compiler is given outside of it.
    pub include_roots: Vec<PathBuf>,
}

/// A declaration of a package, in a file that is on this disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub path: PathBuf,
    pub definition: Definition,
}

/// A member of a type that is declared outside the project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberAbroad {
    /// The types it may be a member of, nearest first.
    pub of: Vec<Abroad>,
    /// `None` for all there are.
    pub name: Option<String>,
    pub called: bool,
    /// How many arguments it is called with, where overloads are told by that.
    pub given: Option<usize>,
    /// Selected from a value and not from the type itself.
    pub on_a_value: bool,
}

/// What a name asked about abroad is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookedFor {
    /// Something declared under this name at one of these places.
    Name(Vec<Abroad>),
    /// The constructor of a type declared at one of these places that is given
    /// this many arguments.
    Made(Vec<Abroad>, usize),
    Member(MemberAbroad),
    /// Every method the Rust library has of this name, for a call on a value
    /// nothing says the type of. All there are, however many: a name the library
    /// has too often to choose from is not the project's either.
    MethodOfTheRustLibrary(String),
    /// Everything the Go package at this import path lets others use.
    AllOfAGoPackage(String),
}

#[derive(Debug, Clone, Default)]
pub struct GoSources {
    pub root: Option<PathBuf>,
    pub module_cache: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct RustSources {
    pub cargo_home: Option<PathBuf>,
    /// The directory that holds `std`, `core` and `alloc`.
    pub library: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct JavaSources {
    /// The `src.zip` of the JDK.
    pub platform: Option<PathBuf>,
    pub maven: Option<PathBuf>,
    pub gradle: Option<PathBuf>,
}

/// Where the sources of what projects use are kept on this machine, each
/// language's found out when it is first asked about.
///
/// Nothing is downloaded and nothing is built: a tool is only ever asked where
/// it keeps its files.
#[derive(Debug, Default)]
pub struct Toolchains {
    go: OnceLock<GoSources>,
    rust: OnceLock<RustSources>,
    java: OnceLock<JavaSources>,
    c: OnceLock<Vec<PathBuf>>,
}

impl Toolchains {
    pub fn of_this_machine() -> Self {
        Self::default()
    }

    /// Exactly these and nothing of the machine's own, for tests.
    pub fn at(go: GoSources, rust: RustSources, java: JavaSources, c: Vec<PathBuf>) -> Self {
        Self {
            go: OnceLock::from(go),
            rust: OnceLock::from(rust),
            java: OnceLock::from(java),
            c: OnceLock::from(c),
        }
    }

    fn go(&self) -> &GoSources {
        self.go.get_or_init(|| {
            let said = said_by_a_tool("go", &["env", "GOROOT", "GOMODCACHE"]).unwrap_or_default();
            let mut lines = said.lines();
            let (root, module_cache) = (lines.next(), lines.next());
            GoSources {
                root: from_the_environment("GOROOT").or_else(|| a_directory(root?)),
                module_cache: from_the_environment("GOMODCACHE")
                    .or_else(|| a_directory(module_cache?))
                    .or_else(|| {
                        Some(under_home("go/pkg/mod")).filter(|directory| directory.is_dir())
                    }),
            }
        })
    }

    fn rust(&self) -> &RustSources {
        self.rust.get_or_init(|| RustSources {
            cargo_home: from_the_environment("CARGO_HOME")
                .or_else(|| Some(under_home(".cargo")).filter(|directory| directory.is_dir())),
            library: said_by_a_tool("rustc", &["--print", "sysroot"])
                .map(|sysroot| Path::new(sysroot.trim()).join("lib/rustlib/src/rust/library"))
                .filter(|library| library.is_dir()),
        })
    }

    fn java(&self) -> &JavaSources {
        self.java.get_or_init(|| {
            let home = from_the_environment("JAVA_HOME").or_else(|| {
                let binary = which::which("java").ok()?.canonicalize().ok()?;
                binary.parent()?.parent().map(Path::to_path_buf)
            });
            JavaSources {
                platform: home.and_then(|home| {
                    ["lib/src.zip", "src.zip", "../src.zip"]
                        .into_iter()
                        .map(|name| home.join(name))
                        .find(|archive| archive.is_file())
                }),
                maven: Some(under_home(".m2/repository")).filter(|directory| directory.is_dir()),
                gradle: from_the_environment("GRADLE_USER_HOME")
                    .or_else(|| Some(under_home(".gradle")))
                    .map(|home| home.join("caches/modules-2/files-2.1"))
                    .filter(|directory| directory.is_dir()),
            }
        })
    }

    fn c(&self) -> &[PathBuf] {
        self.c.get_or_init(|| {
            ["c++", "cc", "clang"]
                .into_iter()
                .filter_map(|compiler| {
                    let arguments = ["-E", "-v", "-x", "c++", "/dev/null"];
                    let output = answered_by_a_tool(compiler, &arguments, Stdio::piped())?;
                    Some(include_directories_in(&String::from_utf8_lossy(
                        &output.stderr,
                    )))
                })
                .find(|directories| !directories.is_empty())
                .unwrap_or_else(|| usual_include_directories(Path::new("/"), ARCH))
        })
    }
}

fn under_home(path: &str) -> PathBuf {
    util::paths::home_dir().join(path)
}

fn a_directory(written: &str) -> Option<PathBuf> {
    Some(PathBuf::from(written.trim())).filter(|path| path.is_absolute() && path.is_dir())
}

fn from_the_environment(name: &str) -> Option<PathBuf> {
    a_directory(&std::env::var(name).ok()?)
}

/// What a tool prints, or `None` where it is not installed, fails or takes too
/// long.
///
/// Run beside its own binary and never in the project: `go` and `rustc` both
/// read the directory they are started in for which version of themselves to
/// fetch and become.
fn said_by_a_tool(name: &str, arguments: &[&str]) -> Option<String> {
    let output = answered_by_a_tool(name, arguments, Stdio::null())?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn answered_by_a_tool(name: &str, arguments: &[&str], complaints: Stdio) -> Option<Output> {
    let binary = which::which(name).ok()?;
    let mut command = smol::process::Command::new(&binary);
    command
        .args(arguments)
        .current_dir(binary.parent()?)
        .env("GOTOOLCHAIN", "local")
        .env("RUSTUP_AUTO_INSTALL", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(complaints)
        .kill_on_drop(true);
    let answered = command.output();
    let output = smol::block_on(smol::future::or(async { Some(answered.await) }, async {
        // A wait for another process, with no gpui executor to be on.
        #[allow(clippy::disallowed_methods)]
        async_io::Timer::after(A_TOOL_HAS).await;
        None
    }));
    let Some(output) = output else {
        log::warn!("{name} did not say where its sources are in {A_TOOL_HAS:?}");
        return None;
    };
    let output = output.log_err()?;
    output.status.success().then_some(output)
}

/// The directories a compiler run with `-v` says it looks for headers in, in
/// its own order.
fn include_directories_in(said: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let lines = said
        .lines()
        .skip_while(|line| !line.starts_with("#include \"...\" search starts here"))
        .take_while(|line| !line.starts_with("End of search list"));
    for line in lines {
        // The others are the headings of the two lists.
        let Some(written) = line.strip_prefix(' ') else {
            continue;
        };
        let directory = without_dots(Path::new(written.trim()));
        if directory.is_absolute() && directory.is_dir() && !found.contains(&directory) {
            found.push(directory);
        }
    }
    found
}

/// Whether the headers of C++ are right in this directory, some of them under
/// the names of those of C.
fn holds_the_cpp_library(directory: &Path) -> bool {
    directory.join("cstdlib").is_file()
}

/// Where the compiler of a system looks for headers by habit, for a machine
/// that has the headers and no compiler to ask.
fn usual_include_directories(system: &Path, architecture: &str) -> Vec<PathBuf> {
    let newest_in = |directory: &Path| {
        let mut versions = directories_in(directory);
        versions.sort_by_key(|version| {
            version
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(|name| name.split('.').next()?.parse::<u32>().ok())
        });
        versions.pop()
    };
    let include = system.join("usr/include");
    let platforms: Vec<PathBuf> = directories_in(&include)
        .into_iter()
        .filter(|directory| directory.join("bits").is_dir() && directory.join("sys").is_dir())
        .collect();
    // Another C library or another processor is there to build for, and is not
    // what a compiler reads unless it is told to.
    let is_the_default = |directory: &PathBuf| {
        directory
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.starts_with(architecture) && !name.contains("musl"))
    };
    let platform = platforms
        .iter()
        .find(|directory| is_the_default(directory))
        .cloned();

    let mut found = Vec::new();
    if let Some(cpp) = newest_in(&include.join("c++")) {
        found.push(cpp.clone());
        // The part of the C++ library that differs by platform.
        if let (Some(platform), Some(version)) = (&platform, cpp.file_name()) {
            found.push(platform.join("c++").join(version));
        }
        found.extend(
            directories_in(&cpp)
                .into_iter()
                .filter(|directory| directory.join("bits/c++config.h").is_file()),
        );
        found.push(cpp.join("backward"));
    }
    let compilers = directories_in(&system.join("usr/lib/gcc"));
    let compiler = compilers
        .iter()
        .find(|directory| is_the_default(directory))
        .or(compilers.first());
    found.extend(
        compiler
            .and_then(|compiler| newest_in(compiler))
            .map(|newest| newest.join("include")),
    );
    found.push(system.join("usr/local/include"));
    match platform {
        Some(platform) => found.push(platform),
        // A system of another C library altogether keeps its headers right in
        // the directory they share, and any other is better than none.
        None if !include.join("stdio.h").is_file() => found.extend(platforms),
        None => {}
    }
    found.push(include);
    found.push(system.join("Library/Developer/CommandLineTools/SDKs/MacOSX.sdk/usr/include"));
    found.retain(|directory| directory.is_dir());
    found
}

fn entries_of(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    found.sort();
    found
}

fn directories_in(directory: &Path) -> Vec<PathBuf> {
    let mut found = entries_of(directory);
    found.retain(|path| path.is_dir());
    found
}

/// The definitions of what projects use from outside themselves: one store per
/// package and version, shared by every project, read when a name first leads
/// into it.
pub struct Dependencies {
    directory: PathBuf,
    most_kept: u64,
    most_source: u64,
    looked_at_again_after: Duration,
    toolchains: Toolchains,
    /// Held while a package is read, so two questions about one do not read it
    /// twice. One for each, by its key: nobody waits for a package of somebody
    /// else's.
    reading: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    making_room: Mutex<()>,
    refused: Mutex<HashMap<String, Instant>>,
    /// When the files of each package that may be edited were last looked at.
    looked_at: Mutex<HashMap<String, Instant>>,
    /// The same for each header, and what it was like.
    headers: Mutex<HashMap<PathBuf, (Instant, SourceFile)>>,
    /// The directories each archive of sources has files in.
    archived: Mutex<HashMap<PathBuf, Arc<HashSet<String>>>>,
    /// The packages of Go's own library by their names.
    go_library: OnceLock<HashMap<String, Vec<String>>>,
}

/// One package of one version: where its sources are and which of them are it.
#[derive(Debug, Clone)]
struct Package {
    language: &'static str,
    /// What the paths of its definitions are relative to.
    root: PathBuf,
    sources: Sources,
    /// Kept under its version by a tool that never writes there again, or told
    /// apart by date, so it is read once and never compared with the disk.
    is_fixed: bool,
    /// The crate the package is, for what it uses in its turn.
    is_the_crate: Option<LockedCrate>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Sources {
    /// The files right in the root: a Go package is a directory.
    OneDirectory,
    WholeCrate,
    /// Every header anybody came to, each read when it is first come to. What
    /// one lookup may see of them is up to what it follows.
    Headers,
    /// One directory of an archive.
    Archived(PathBuf, String),
}

/// The same one read, and open to be asked.
struct Opened {
    package: Package,
    root: PathBuf,
    store: Symbols,
}

/// A file to read, as it was when it was looked at.
#[derive(Debug, Clone)]
struct SourceFile {
    path: PathBuf,
    size: u64,
    changed: u128,
}

impl SourceFile {
    fn at(path: &Path) -> Option<Self> {
        let about = std::fs::metadata(path)
            .ok()
            .filter(|about| about.is_file())?;
        Some(Self {
            path: path.to_path_buf(),
            size: about.len(),
            changed: about
                .modified()
                .ok()
                .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_nanos()),
        })
    }

    fn fingerprint(&self) -> String {
        format!("{} {}", self.size, self.changed)
    }
}

/// The headers one lookup has come to. A file includes many that have most of
/// what they include in common, so all of them share one of these: each is
/// followed once, and all together are held to one bound.
#[derive(Default)]
struct HeadersReached {
    store: Option<Symbols>,
    files: HashSet<String>,
    bytes: u64,
    /// There was more to read than is worth it, and nothing is said rather than
    /// what a part of it says.
    is_too_much: bool,
    /// The names already looked for among all of `files`.
    asked: HashSet<String>,
    readable: HashMap<&'static str, &'static Readable>,
}

/// The file or the package a name is written in, on the way from package to
/// package.
#[derive(Clone)]
struct Standpoint<'a> {
    asker: &'a Asker,
    headers: &'a RefCell<HeadersReached>,
    /// `None` for the project itself.
    within: Option<LockedCrate>,
}

fn unpoisoned<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Dependencies {
    pub fn new(directory: PathBuf, toolchains: Toolchains) -> Self {
        Self {
            directory,
            most_kept: MOST_KEPT,
            most_source: MOST_SOURCE,
            looked_at_again_after: LOOKED_AT_AGAIN_AFTER,
            toolchains,
            reading: Mutex::default(),
            making_room: Mutex::default(),
            refused: Mutex::default(),
            looked_at: Mutex::default(),
            headers: Mutex::default(),
            archived: Mutex::default(),
            go_library: OnceLock::new(),
        }
    }

    /// What is looked for, wherever the sources of it are on this machine. Reads
    /// the package where nobody has yet, so never on the foreground thread.
    pub fn find(&self, asker: &Asker, looked_for: &LookedFor) -> Vec<Found> {
        let headers = RefCell::default();
        let from = Standpoint {
            asker,
            headers: &headers,
            within: None,
        };
        let found = match looked_for {
            LookedFor::Name(among) => self
                .first_declaring(&from, among, MOST_PACKAGES)
                .map(|(opened, found)| all_in(&opened, found)),
            LookedFor::Made(among, given) => {
                self.first_declaring(&from, among, MOST_PACKAGES)
                    .map(|(opened, found)| {
                        let made = match found.as_slice() {
                            [class] => meaning::constructors_of(&opened.store, class, *given)
                                .log_err()
                                .filter(|made| !made.is_empty()),
                            _ => None,
                        };
                        all_in(&opened, made.unwrap_or(found))
                    })
            }
            LookedFor::Member(member) => Some(self.members(&from, member, MOST_PACKAGES)),
            LookedFor::MethodOfTheRustLibrary(name) => ["core", "alloc", "std"]
                .into_iter()
                .map(|library| self.methods_called(&from, library, name))
                .collect::<Result<Vec<_>>>()
                .log_err()
                .map(|found| found.into_iter().flatten().collect()),
            LookedFor::AllOfAGoPackage(import_path) => self
                .go_package(asker, import_path)
                .and_then(|package| self.opened(package).log_err().flatten())
                .and_then(|opened| {
                    let mut found = opened.store.everything().log_err()?;
                    found.retain(is_offered_by_its_go_package);
                    Some(all_in(&opened, found))
                }),
        };
        let mut found = found.unwrap_or_default();
        if looked_for_one(looked_for) && found.len() > MOST_ANSWERS {
            found.clear();
        }
        found
    }

    /// The import paths of Go's own library whose package has this name.
    pub fn of_the_go_library(&self, name: &str) -> Vec<String> {
        self.go_library
            .get_or_init(|| {
                let mut packages = HashMap::new();
                if let Some(root) = &self.toolchains.go().root {
                    packages_of_the_go_library(&root.join("src"), "", &mut packages);
                }
                packages
            })
            .get(name)
            .cloned()
            .unwrap_or_default()
    }

    /// Where the sources of a Go package from outside the project are.
    pub(crate) fn go_directory_of(&self, asker: &Asker, import_path: &str) -> Option<PathBuf> {
        self.go_package(asker, import_path)
            .map(|package| package.root)
    }

    /// The Go packages a file of the project may import from outside of it, with the
    /// directory of each: those of the library, and those of the modules its `go.mod` asks
    /// for by itself and not on behalf of another.
    pub(crate) fn go_packages_around(&self, asker: &Asker) -> Vec<(String, PathBuf)> {
        let mut found = Vec::new();
        if let Some(root) = &self.toolchains.go().root {
            go_packages_below(&root.join("src"), "", &mut found);
        }
        let Some(module) = asker.nearest("go.mod") else {
            return found;
        };
        let (Some(directory), Ok(written)) = (module.parent(), std::fs::read_to_string(&module))
        else {
            return found;
        };
        let its_own: String = written
            .lines()
            .filter(|line| !line.trim_end().ends_with("// indirect"))
            .flat_map(|line| [line, "\n"])
            .collect();
        for (module, _) in GoRequirements::read(&its_own).required {
            let sources = Some(directory.join("vendor").join(&module))
                .filter(|vendored| vendored.is_dir())
                .or_else(|| self.go_directory_of(asker, &module));
            if let Some(sources) = sources {
                go_packages_below(&sources, &module, &mut found);
            }
        }
        found
    }

    /// Whether there is a library of Rust to look a method up in.
    pub fn has_the_rust_library(&self) -> bool {
        self.toolchains.rust().library.is_some()
    }

    /// The methods of this name a crate declares, a trait's own and not every
    /// implementation of it.
    fn methods_called(&self, from: &Standpoint, library: &str, name: &str) -> Result<Vec<Found>> {
        let Some(package) = self.rust_crate(from, library) else {
            return Ok(Vec::new());
        };
        let Some(opened) = self.opened(package)? else {
            return Ok(Vec::new());
        };
        let mut found = opened
            .store
            .every_declaration("rust", name, MOST_OF_ONE_NAME)?;
        found.retain(|one| {
            matches!(
                one.kind.as_str(),
                "function_item" | "function_signature_item"
            )
        });
        let mut built_on: HashMap<String, Vec<(String, written_types::Base)>> = HashMap::new();
        let mut own = Vec::new();
        for one in found {
            let Some(owner) = one.owner.clone() else {
                continue;
            };
            let bases = match built_on.entry(owner.clone()) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(unknown) => unknown.insert(opened.store.bases_of("rust", &owner)?),
            };
            // The lines of `impl Trait for Type`, or of a trait built on another.
            let is_in_one_of_a_trait = bases.iter().any(|(path, base)| {
                *path == one.path && (base.line..=base.last_line).contains(&one.line)
            });
            let is_of_a_trait = is_in_one_of_a_trait
                && opened
                    .store
                    .types_named("rust", &owner, MOST_ANSWERS)?
                    .iter()
                    .any(|declared| declared.kind == "trait_item");
            if !is_in_one_of_a_trait || is_of_a_trait {
                own.push(one);
            }
        }
        Ok(all_in(&opened, own))
    }

    fn first_declaring(
        &self,
        from: &Standpoint,
        among: &[Abroad],
        left: usize,
    ) -> Option<(Opened, Vec<Definition>)> {
        among
            .iter()
            .find_map(|abroad| self.declared(from, abroad, left).log_err().flatten())
    }

    fn declared(
        &self,
        from: &Standpoint,
        abroad: &Abroad,
        left: usize,
    ) -> Result<Option<(Opened, Vec<Definition>)>> {
        let Some(left) = left.checked_sub(1) else {
            return Ok(None);
        };
        if matches!(from.asker.language.as_str(), "c" | "cpp") {
            return self.declared_in_headers(from, abroad);
        }
        let Some(package) = self.package_of(from, &abroad.from) else {
            return Ok(None);
        };
        let Some(opened) = self.opened(package)? else {
            return Ok(None);
        };
        let found = match from.asker.language.as_str() {
            "go" => declared_in_go(&opened, &abroad.name)?,
            "java" => declared_in_java(&opened, abroad)?,
            "rust" => match declared_in_rust(&opened, abroad)? {
                InTheCrate::Here(found) => found,
                InTheCrate::HandedOnFrom(among) => {
                    let from = Standpoint {
                        asker: from.asker,
                        headers: from.headers,
                        within: opened.package.is_the_crate.clone(),
                    };
                    return Ok(self.first_declaring(&from, &among, left));
                }
            },
            _ => Vec::new(),
        };
        Ok((!found.is_empty()).then_some((opened, found)))
    }

    fn members(&self, from: &Standpoint, member: &MemberAbroad, left: usize) -> Vec<Found> {
        for abroad in &member.of {
            let Some((opened, declared)) = self.declared(from, abroad, left).log_err().flatten()
            else {
                continue;
            };
            let found = self
                .members_of(from, &opened, &declared, member, left)
                .log_err()
                .unwrap_or_default();
            if !found.is_empty() {
                return found;
            }
        }
        Vec::new()
    }

    fn members_of(
        &self,
        from: &Standpoint,
        opened: &Opened,
        declared: &[Definition],
        member: &MemberAbroad,
        left: usize,
    ) -> Result<Vec<Found>> {
        let [declared] = declared else {
            return Ok(Vec::new());
        };
        if !per_language::declares_a_type(&declared.language, &declared.kind) {
            return Ok(Vec::new());
        }
        let surroundings = Surroundings::new(&opened.root, None, None);
        let types = Types {
            store: &opened.store,
            language: &declared.language,
            surroundings: &surroundings,
        };
        let receiver = Seen::plain(&declared.name, &declared.path);
        let own = types
            .members(&receiver, member.name.as_deref())?
            .unwrap_or_default();
        let own = match member.name {
            Some(_) => the_ones_meant(own, member.called, member.given),
            None => {
                let mut own = own;
                keep_what_can_be_written(&mut own, member.on_a_value);
                keep_what_others_may_use(&opened.root, &mut own);
                own
            }
        };
        let mut found = all_in(opened, own);
        if (member.name.is_some() && !found.is_empty()) || left == 0 {
            return Ok(found);
        }
        // What it is built on may be another package's.
        let further = MemberAbroad {
            of: types.outside_types(&receiver)?,
            ..member.clone()
        };
        let from = Standpoint {
            asker: from.asker,
            headers: from.headers,
            within: opened.package.is_the_crate.clone(),
        };
        found.extend(self.members(&from, &further, left - 1));
        Ok(found)
    }

    fn reading_of(&self, key: &str) -> Arc<Mutex<()>> {
        unpoisoned(&self.reading)
            .entry(key.to_string())
            .or_default()
            .clone()
    }

    fn kept_at(&self, key: &str) -> PathBuf {
        self.directory.join(format!("{key}.db"))
    }

    /// The package as a store to ask, read first where nobody has read it or
    /// where its files are no longer what was read. `None` for one that has
    /// nothing to read or too much of it.
    fn opened(&self, package: Package) -> Result<Option<Opened>> {
        let key = package.key();
        let root = match &package.sources {
            Sources::Archived(..) => self.directory.join(&key),
            _ => package.root.clone(),
        };

        let reading = self.reading_of(&key);
        let _one_at_a_time = unpoisoned(&reading);
        let refused_at = unpoisoned(&self.refused).get(&key).copied();
        if refused_at.is_some_and(|at| at.elapsed() < REFUSED_FOR) {
            return Ok(None);
        }
        std::fs::create_dir_all(&self.directory)
            .context("creating the directory dependencies are kept in")?;
        let store = Symbols::open(&self.kept_at(&key))?;
        let as_read = store.fingerprint_of(THE_WHOLE_PACKAGE)?;
        let looked_at = unpoisoned(&self.looked_at).get(&key).copied();
        let is_as_read = as_read.is_some()
            && (package.is_fixed
                || looked_at.is_some_and(|at| at.elapsed() < self.looked_at_again_after));
        if !is_as_read {
            match self.brought_in_line(&store, &package, &root, as_read.as_deref()) {
                Ok(InLine::AsItWas) => {}
                Ok(InLine::ReadAnew) => {
                    self.make_room(&key).log_err();
                }
                refused => {
                    unpoisoned(&self.refused).insert(key, Instant::now());
                    refused.log_err();
                    return Ok(None);
                }
            }
            unpoisoned(&self.looked_at).insert(key.clone(), Instant::now());
        }
        self.was_asked_about(&key);
        Ok(Some(Opened {
            package,
            root,
            store,
        }))
    }

    /// Reads the package where what its files look like is not `as_read`.
    fn brought_in_line(
        &self,
        store: &Symbols,
        package: &Package,
        root: &Path,
        as_read: Option<&str>,
    ) -> Result<InLine> {
        let files: Vec<SourceFile> = package
            .sources_to_read(root)?
            .iter()
            .filter_map(|path| SourceFile::at(path))
            .collect();
        let room: u64 = files.iter().map(|file| file.size).sum();
        if files.is_empty() || files.len() > MOST_FILES || room > self.most_source {
            log::info!(
                "{:?} is left unread: {} files of {room} bytes",
                package.root,
                files.len()
            );
            return Ok(InLine::LeftUnread);
        }
        let fingerprint = package.fingerprint_of(&files);
        if as_read == Some(fingerprint.as_str()) {
            return Ok(InLine::AsItWas);
        }
        Ok(
            match read_into(store, package, root, &files, &fingerprint)? {
                true => InLine::ReadAnew,
                false => InLine::LeftUnread,
            },
        )
    }

    /// The date is what tells which package was asked about longest ago.
    fn was_asked_about(&self, key: &str) {
        std::fs::File::options()
            .append(true)
            .open(self.kept_at(key))
            .and_then(|file| file.set_modified(SystemTime::now()))
            .log_err();
    }

    /// What the header `abroad` names and everything it includes declare.
    ///
    /// All headers are kept together, so one that many include is read once
    /// whoever asks, and the answer is out of those that were come to.
    fn declared_in_headers(
        &self,
        from: &Standpoint,
        abroad: &Abroad,
    ) -> Result<Option<(Opened, Vec<Definition>)>> {
        let mut reached = from.headers.borrow_mut();
        if reached.is_too_much {
            return Ok(None);
        }
        let mut roots = from.asker.include_roots.clone();
        let is_cpp = from.asker.language == "cpp";
        roots.extend(
            self.toolchains
                .c()
                .iter()
                .filter(|root| is_cpp || !holds_the_cpp_library(root))
                .cloned(),
        );
        let Some(header) = roots
            .iter()
            .map(|root| without_dots(&root.join(&abroad.from)))
            .find(|path| path.is_file())
        else {
            return Ok(None);
        };
        let package = Package {
            language: "cpp",
            // Headers may be on any disk, so their paths are kept whole.
            root: PathBuf::new(),
            sources: Sources::Headers,
            is_fixed: false,
            is_the_crate: None,
        };
        let key = package.key();
        let store = match reached.store.take() {
            Some(store) => store,
            None => self.store_of_headers(&key)?,
        };

        let come_to_before = reached.files.len();
        self.follow_the_includes(&key, &store, header, &roots, &mut reached)?;
        if reached.files.len() > come_to_before {
            reached.asked.clear();
        }
        let found = match !reached.is_too_much && reached.asked.insert(abroad.name.clone()) {
            true => declared_in_c(&store, &from.asker.language, &abroad.name, &reached.files)?,
            false => Vec::new(),
        };
        if found.is_empty() {
            reached.store = Some(store);
            return Ok(None);
        }
        self.was_asked_about(&key);
        let opened = Opened {
            root: package.root.clone(),
            package,
            store: store.narrowed_to(&reached.files)?,
        };
        Ok(Some((opened, found)))
    }

    fn store_of_headers(&self, key: &str) -> Result<Symbols> {
        let reading = self.reading_of(key);
        let _one_at_a_time = unpoisoned(&reading);
        std::fs::create_dir_all(&self.directory)
            .context("creating the directory dependencies are kept in")?;
        // It is never the one that makes room while it is in use, and holds
        // every version of every header there ever was.
        if room_taken_by(&self.kept_at(key)) > self.most_kept / 2 {
            for path in entries_of(&self.directory) {
                if key_of(&path) == Some(key) {
                    drop_from_the_disk(&path).log_err();
                }
            }
        }
        Symbols::open(&self.kept_at(key))
    }

    /// Adds `header` and all it includes to what was come to, reading those
    /// nobody has read yet.
    fn follow_the_includes(
        &self,
        key: &str,
        store: &Symbols,
        header: PathBuf,
        roots: &[PathBuf],
        reached: &mut HeadersReached,
    ) -> Result<()> {
        let mut has_read = false;
        let mut waiting = vec![header];
        while !waiting.is_empty() {
            let mut come_to = Vec::new();
            for path in std::mem::take(&mut waiting) {
                let named = spelled(&path);
                if reached.files.len() >= MOST_HEADERS || reached.files.contains(&named) {
                    continue;
                }
                let Some(file) = self.header_at(&path) else {
                    continue;
                };
                reached.bytes = reached.bytes.saturating_add(file.size);
                if reached.bytes > self.most_source {
                    log::info!("{path:?} and what was come to before it are too much to read");
                    reached.is_too_much = true;
                    come_to.clear();
                    break;
                }
                reached.files.insert(named);
                come_to.push(file);
            }
            has_read |= self.read_the_headers(key, store, &come_to, &mut reached.readable)?;
            for file in &come_to {
                for include in store.said_by(&spelled(&file.path))? {
                    let looked_past = match include.what {
                        What::IncludesFromHere | What::Includes => 0,
                        What::IncludesTheNext => roots
                            .iter()
                            .position(|root| file.path == without_dots(&root.join(&include.means)))
                            .or_else(|| roots.iter().position(|root| file.path.starts_with(root)))
                            .map_or(0, |own| own + 1),
                        _ => continue,
                    };
                    let included = file
                        .path
                        .parent()
                        .into_iter()
                        .filter(|_| include.what == What::IncludesFromHere)
                        .chain(roots.iter().skip(looked_past).map(PathBuf::as_path))
                        .map(|root| without_dots(&root.join(&include.means)))
                        .find(|path| path.is_file());
                    waiting.extend(included);
                }
            }
        }
        if has_read {
            self.make_room(key).log_err();
        }
        Ok(())
    }

    fn header_at(&self, path: &Path) -> Option<SourceFile> {
        let known = unpoisoned(&self.headers)
            .get(path)
            .filter(|(at, _)| at.elapsed() < self.looked_at_again_after)
            .map(|(_, file)| file.clone());
        if known.is_some() {
            return known;
        }
        let file = SourceFile::at(path)?;
        unpoisoned(&self.headers).insert(path.to_path_buf(), (Instant::now(), file.clone()));
        Some(file)
    }

    /// Reads those of `files` that are not in the store as they are now, and
    /// says whether there were any. Whoever else wants a header waits for these
    /// few and not for all that is left to follow.
    fn read_the_headers(
        &self,
        key: &str,
        store: &Symbols,
        files: &[SourceFile],
        readable: &mut HashMap<&'static str, &'static Readable>,
    ) -> Result<bool> {
        let not_read_yet = || -> Result<Vec<SourceFile>> {
            let mut found = Vec::new();
            for file in files {
                let as_read = store.fingerprint_of(&spelled(&file.path))?;
                if as_read != Some(file.fingerprint()) {
                    found.push(file.clone());
                }
            }
            Ok(found)
        };
        if not_read_yet()?.is_empty() {
            return Ok(false);
        }
        let reading = self.reading_of(key);
        let _one_at_a_time = unpoisoned(&reading);
        let to_read = not_read_yet()?;
        if to_read.is_empty() {
            return Ok(false);
        }
        let read = read_all(Path::new(""), "cpp", &to_read, readable)?;
        let have_been_read: HashSet<&str> = read.iter().map(|(path, _, _)| path.as_str()).collect();
        store.in_one_transaction(|store| {
            let unreadable = to_read
                .iter()
                .map(|file| spelled(&file.path))
                .filter(|named| !have_been_read.contains(named.as_str()));
            write_down(store, unreadable, &read, &HashMap::new())?;
            for file in &to_read {
                store.record_fingerprint(&spelled(&file.path), &file.fingerprint())?;
            }
            Ok(())
        })?;
        Ok(true)
    }

    /// Drops what was asked about longest ago until the rest fits, and never
    /// the one just read nor one that is being read.
    fn make_room(&self, just_read: &str) -> Result<()> {
        let _one_at_a_time = unpoisoned(&self.making_room);
        let mut kept: BTreeMap<String, (SystemTime, u64, Vec<PathBuf>)> = BTreeMap::new();
        for path in entries_of(&self.directory) {
            let Some(key) = key_of(&path) else {
                continue;
            };
            let one = kept
                .entry(key.to_string())
                .or_insert((UNIX_EPOCH, 0, Vec::new()));
            if path.extension().is_some_and(|extension| extension == "db") {
                one.0 = std::fs::metadata(&path)?.modified()?;
            }
            one.1 += room_taken_by(&path);
            one.2.push(path);
        }
        let mut total: u64 = kept.values().map(|(_, room, _)| room).sum();
        let mut oldest_first: Vec<_> = kept
            .into_iter()
            .filter(|(key, _)| key != just_read)
            .collect();
        oldest_first.sort_by_key(|(_, (asked, _, _))| *asked);
        for (key, (_, room, paths)) in oldest_first {
            if total <= self.most_kept {
                break;
            }
            let reading = self.reading_of(&key);
            let _nobody_reads_it = match reading.try_lock() {
                Ok(held) => held,
                Err(TryLockError::Poisoned(held)) => held.into_inner(),
                Err(TryLockError::WouldBlock) => continue,
            };
            for path in paths {
                drop_from_the_disk(&path)?;
            }
            total = total.saturating_sub(room);
        }
        Ok(())
    }

    fn package_of(&self, from: &Standpoint, named: &str) -> Option<Package> {
        match from.asker.language.as_str() {
            "go" => self.go_package(from.asker, named),
            "rust" => self.rust_crate(from, named.split("::").next()?),
            "java" => self.java_package(from.asker, named),
            _ => None,
        }
    }

    fn go_package(&self, asker: &Asker, import: &str) -> Option<Package> {
        if import.split('/').any(|part| part == ".." || part == ".") {
            return None;
        }
        let sources = self.toolchains.go();
        let a_directory = |root: PathBuf| {
            root.is_dir().then(|| Package {
                language: "go",
                sources: Sources::OneDirectory,
                is_fixed: sources
                    .module_cache
                    .as_ref()
                    .is_some_and(|module_cache| root.starts_with(module_cache)),
                is_the_crate: None,
                root,
            })
        };
        // A path that starts with no host is the standard library's.
        if !import.split('/').next()?.contains('.')
            && let Some(root) = &sources.root
            && let Some(found) = a_directory(root.join("src").join(import))
        {
            return Some(found);
        }
        let module = asker.nearest("go.mod")?;
        let directory = module.parent()?;
        if let Some(vendored) = a_directory(directory.join("vendor").join(import)) {
            return Some(vendored);
        }
        let written = GoRequirements::read(&std::fs::read_to_string(&module).ok()?);
        let sums = std::fs::read_to_string(directory.join("go.sum")).unwrap_or_default();
        a_directory(written.directory_of(
            import,
            directory,
            sources.module_cache.as_deref(),
            &sums,
        )?)
    }

    fn rust_crate(&self, from: &Standpoint, named: &str) -> Option<Package> {
        let sources = self.toolchains.rust();
        let whole_crate = |root: PathBuf, is_the_crate: Option<LockedCrate>| {
            root.join("Cargo.toml").is_file().then(|| Package {
                language: "rust",
                sources: Sources::WholeCrate,
                is_fixed: sources
                    .cargo_home
                    .as_ref()
                    .is_some_and(|home| root.starts_with(home.join(A_REGISTRY_IN_CARGO_HOME))),
                is_the_crate,
                root,
            })
        };
        // `std` hands `alloc` on under a name of its own.
        let of_the_library = match named {
            "alloc_crate" => "alloc",
            named => named,
        };
        if matches!(of_the_library, "std" | "core" | "alloc" | "proc_macro") {
            return whole_crate(sources.library.as_ref()?.join(of_the_library), None);
        }

        let lock =
            LockedCrate::all_in(&std::fs::read_to_string(from.asker.nearest("Cargo.lock")?).ok()?);
        let mut named = named.to_string();
        let asking = match &from.within {
            Some(within) => lock.iter().find(|one| *one == within)?,
            None => {
                let manifest = std::fs::read_to_string(from.asker.nearest("Cargo.toml")?).ok()?;
                if let Some(package) = package_renamed_to(&manifest, &named) {
                    named = package;
                }
                let own = modules::package_name(&manifest)?;
                lock.iter()
                    .find(|one| one.is_called(&own) && one.source.is_none())?
            }
        };
        let used = asking
            .dependencies
            .iter()
            .map(|written| {
                let mut words = written.split_whitespace();
                (words.next().unwrap_or_default(), words.next())
            })
            .find(|(name, _)| name.replace('-', "_") == named)?;
        let mut locked = lock.iter().filter(|one| {
            one.name == used.0 && used.1.is_none_or(|version| one.version == version)
        });
        let (Some(only), None) = (locked.next(), locked.next()) else {
            return None;
        };
        let root = only.directory(sources.cargo_home.as_ref()?)?;
        whole_crate(root, Some(only.clone()))
    }

    fn java_package(&self, asker: &Asker, named: &str) -> Option<Package> {
        let (package, _) = java_package_and_types(named);
        if package.is_empty() {
            return None;
        }
        let sources = self.toolchains.java();
        let archive = sources
            .platform
            .iter()
            .find(|archive| self.holds(archive, &package))
            .cloned()
            .or_else(|| self.library_holding(asker, sources, &package))?;
        Some(Package {
            language: "java",
            root: archive.clone(),
            sources: Sources::Archived(archive, package),
            is_fixed: true,
            is_the_crate: None,
        })
    }

    /// The one archive of library sources a Java package is in, by the version
    /// the project's build files write where several are on this disk.
    fn library_holding(
        &self,
        asker: &Asker,
        sources: &JavaSources,
        package: &str,
    ) -> Option<PathBuf> {
        let mut archives = Vec::new();
        if let Some(root) = &sources.maven {
            // The group is the head of the package for most of what is
            // published, and `com` alone is every company there is.
            let mut group = root.clone();
            for segment in package.split('.').take(2) {
                group.push(segment);
            }
            source_archives_under(&group, 6, &mut archives);
        }
        if let Some(root) = &sources.gradle {
            let head: Vec<&str> = package.split('.').take(2).collect();
            let head = head.join(".");
            for group in directories_in(root) {
                let is_of_the_group = group
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| name == head || name.starts_with(&format!("{head}.")));
                if is_of_the_group {
                    source_archives_under(&group, 4, &mut archives);
                }
            }
        }
        archives.retain(|archive| self.holds(archive, package));
        if archives.len() > 1 {
            let build = asker.build_files();
            archives.retain(|archive| {
                version_in_the_name_of(archive).is_some_and(|version| build.contains(&version))
            });
        }
        match <[PathBuf; 1]>::try_from(archives) {
            Ok([only]) => Some(only),
            Err(_) => None,
        }
    }

    fn holds(&self, archive: &Path, package: &str) -> bool {
        let known = unpoisoned(&self.archived).get(archive).cloned();
        let directories = match known {
            Some(directories) => directories,
            None => {
                let read = Arc::new(packages_in(archive).log_err().unwrap_or_default());
                unpoisoned(&self.archived).insert(archive.to_path_buf(), read.clone());
                read
            }
        };
        directories.contains(package)
    }
}

/// What became of a package that was compared with the disk.
enum InLine {
    AsItWas,
    ReadAnew,
    LeftUnread,
}

/// How a store spells the path of a file it holds.
fn spelled(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// The package a file of the directory they are kept in belongs to.
fn key_of(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()?.split('.').next()
}

fn drop_from_the_disk(path: &Path) -> Result<()> {
    let dropped = match path.is_dir() {
        true => std::fs::remove_dir_all(path),
        false => std::fs::remove_file(path),
    };
    match dropped {
        // sqlite takes the files beside a store away itself once nobody has it
        // open.
        Err(trouble) if trouble.kind() == std::io::ErrorKind::NotFound => Ok(()),
        dropped => dropped.with_context(|| format!("dropping {path:?}")),
    }
}

fn looked_for_one(looked_for: &LookedFor) -> bool {
    !matches!(
        looked_for,
        LookedFor::Member(MemberAbroad { name: None, .. })
            | LookedFor::MethodOfTheRustLibrary(_)
            | LookedFor::AllOfAGoPackage(_)
    )
}

fn all_in(opened: &Opened, found: Vec<Definition>) -> Vec<Found> {
    found
        .into_iter()
        .map(|definition| Found {
            path: opened.root.join(&definition.path),
            definition,
        })
        .collect()
}

/// Leaves out the members a package keeps to itself, as far as the line that
/// declares one says so.
fn keep_what_others_may_use(root: &Path, found: &mut Vec<Definition>) {
    let mut read: HashMap<String, Vec<String>> = HashMap::new();
    found.retain(|one| {
        if one.language == "go" {
            return one.name.starts_with(char::is_uppercase);
        }
        let lines = read.entry(one.path.clone()).or_insert_with(|| {
            let contents = std::fs::read(root.join(&one.path)).unwrap_or_default();
            String::from_utf8_lossy(&contents)
                .lines()
                .map(str::to_string)
                .collect()
        });
        let Some(line) = (one.line as usize)
            .checked_sub(1)
            .and_then(|at| lines.get(at))
        else {
            return true;
        };
        match one.language.as_str() {
            "rust" => {
                let is_public = line.trim_start().starts_with("pub ");
                // A method of a trait says nothing and is everybody's.
                is_public || one.kind != "field_declaration" && !line.contains("pub(")
            }
            "java" => !line.contains("private "),
            _ => true,
        }
    });
}

fn room_taken_by(path: &Path) -> u64 {
    match path.is_dir() {
        true => entries_of(path)
            .iter()
            .map(|inside| room_taken_by(inside))
            .sum(),
        false => std::fs::metadata(path).map_or(0, |about| about.len()),
    }
}

impl Asker {
    /// The nearest file of this name in the directories from the asking file up
    /// to the project's root.
    fn nearest(&self, name: &str) -> Option<PathBuf> {
        let whole = self.root.join(&self.path);
        whole
            .ancestors()
            .skip(1)
            .take_while(|directory| directory.starts_with(&self.root))
            .map(|directory| directory.join(name))
            .find(|path| path.is_file())
    }

    /// What the build files around the asking file say, together.
    fn build_files(&self) -> String {
        let whole = self.root.join(&self.path);
        let mut said = String::new();
        for directory in whole
            .ancestors()
            .skip(1)
            .take_while(|directory| directory.starts_with(&self.root))
        {
            for name in [
                "pom.xml",
                "build.gradle",
                "build.gradle.kts",
                "gradle.properties",
                "gradle/libs.versions.toml",
            ] {
                if let Ok(contents) = std::fs::read_to_string(directory.join(name)) {
                    said.push_str(&contents);
                    said.push('\n');
                }
            }
        }
        said
    }
}

fn a_hash_of(parts: impl IntoIterator<Item = String>) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.as_bytes());
        hash.update([0u8]);
    }
    hash.finalize()
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl Package {
    /// What the package is kept under. An archive is told apart by when it last
    /// changed; of the rest one version replaces the other.
    fn key(&self) -> String {
        let (what, changed) = match &self.sources {
            Sources::OneDirectory | Sources::WholeCrate => (String::new(), 0),
            Sources::Headers => ("headers".to_string(), 0),
            Sources::Archived(archive, package) => (
                package.clone(),
                SourceFile::at(archive).map_or(0, |archive| archive.changed),
            ),
        };
        a_hash_of([
            self.language.to_string(),
            self.root.to_string_lossy().into_owned(),
            what,
            changed.to_string(),
        ])
    }

    /// What everything the package is read from looks like. No file is opened
    /// for it.
    fn fingerprint_of(&self, files: &[SourceFile]) -> String {
        // Says which file is the root of the crate.
        let manifest = match &self.sources {
            Sources::WholeCrate => SourceFile::at(&self.root.join("Cargo.toml")),
            _ => None,
        };
        // Read before `const trait` could be, half of the Rust library is missing.
        let read_with = (self.language == "rust").then(|| "const traits".to_string());
        a_hash_of(
            files
                .iter()
                .chain(&manifest)
                .flat_map(|file| [spelled(&file.path), file.fingerprint()])
                .chain(read_with),
        )
    }

    /// The files that are the package, unpacked first where they are archived.
    fn sources_to_read(&self, root: &Path) -> Result<Vec<PathBuf>> {
        Ok(match &self.sources {
            Sources::OneDirectory => entries_of(root)
                .into_iter()
                .filter(|path| {
                    let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
                    name.ends_with(".go")
                        && !name.ends_with("_test.go")
                        && !per_language::out_of_the_servers_build("go", name)
                })
                .collect(),
            Sources::WholeCrate => {
                let mut found = Vec::new();
                rust_files_in(&root.join("src"), &mut found);
                // A crate may name its root outside `src`.
                let manifest = std::fs::read_to_string(root.join("Cargo.toml"))?;
                if let Some(library) = modules::library_path(&manifest) {
                    let library = without_dots(&root.join(library));
                    if library.starts_with(root)
                        && !library.starts_with(root.join("src"))
                        && let Some(directory) = library.parent()
                    {
                        rust_files_in(directory, &mut found);
                    }
                }
                found.sort();
                found.dedup();
                found
            }
            // Read one by one as they are come to.
            Sources::Headers => Vec::new(),
            Sources::Archived(archive, package) => {
                unpack(archive, package, root)?;
                entries_of(&root.join(package.replace('.', "/")))
            }
        })
    }
}

fn rust_files_in(directory: &Path, found: &mut Vec<PathBuf>) {
    for path in entries_of(directory) {
        if found.len() > MOST_FILES {
            return;
        }
        // A link may lead back up.
        if path.is_symlink() {
            continue;
        }
        if path.is_dir() {
            rust_files_in(&path, found);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            found.push(path);
        }
    }
}

type ReadFile = (String, Vec<Definition>, FileFacts);

/// Reads what the files declare into the store in the place of what it holds.
/// `false` where they declare nothing that can be read.
fn read_into(
    store: &Symbols,
    package: &Package,
    root: &Path,
    files: &[SourceFile],
    fingerprint: &str,
) -> Result<bool> {
    let mut readable = HashMap::new();
    let read = read_all(root, package.language, files, &mut readable)?;
    if read.is_empty() {
        return Ok(false);
    }

    let all: HashSet<String> = read.iter().map(|(path, _, _)| path.clone()).collect();
    let placements: HashMap<String, Placement> = match readable.get("rust") {
        Some(rust) => {
            let tree = modules::read_over(root, rust, &all, std::iter::empty())?;
            tree.placements()
                .map(|(path, placed)| {
                    let placement = Placement {
                        unit: placed.crate_name.clone(),
                        path: placed.module_path.clone(),
                    };
                    (path.to_string(), placement)
                })
                .collect()
        }
        None => HashMap::new(),
    };
    store.in_one_transaction(|store| {
        let gone = store
            .file_paths()?
            .into_iter()
            .filter(|path| !all.contains(path));
        write_down(store, gone, &read, &placements)?;
        store.record_fingerprint(THE_WHOLE_PACKAGE, fingerprint)
    })?;
    Ok(true)
}

/// Replaces what the store holds of the files in `read` and drops the ones that
/// are `gone`.
fn write_down(
    store: &Symbols,
    gone: impl Iterator<Item = String>,
    read: &[ReadFile],
    placements: &HashMap<String, Placement>,
) -> Result<()> {
    let mut writing = Writing::on(&store.connection)?;
    let mut facts = FactWriting::on(&store.connection)?;
    for path in gone {
        writing.forget(&path)?;
    }
    for (path, found, of_the_file) in read {
        writing.replace(path, found)?;
        facts.replace(path, of_the_file)?;
        facts.replace_placement(path, placements.get(path))?;
    }
    Ok(())
}

fn read_all(
    root: &Path,
    of_a_package_in: &'static str,
    files: &[SourceFile],
    readable: &mut HashMap<&'static str, &'static Readable>,
) -> Result<Vec<ReadFile>> {
    let mut to_read = Vec::with_capacity(files.len());
    for file in files {
        // The headers of the C++ library have no suffix to be known by.
        let language = file
            .path
            .to_str()
            .and_then(languages::claiming)
            .filter(|language| per_language::share_names(language, of_a_package_in))
            .unwrap_or(of_a_package_in);
        if !readable.contains_key(language) {
            readable.insert(language, languages::readable_named(language)?);
        }
        to_read.push((file, language));
    }
    let readable = &*readable;

    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads((cores / 2).max(1))
        .build()
        .context("building the pool a package is read on")?;
    Ok(pool.install(|| {
        to_read
            .par_iter()
            .filter_map(|(file, language)| {
                read_the_definitions(root, file, readable.get(language)?)
            })
            .collect()
    }))
}

fn read_the_definitions(root: &Path, file: &SourceFile, language: &Readable) -> Option<ReadFile> {
    let mut contents = Vec::new();
    // No more than was counted, whatever has been written to it since.
    std::fs::File::open(&file.path)
        .ok()?
        .take(file.size)
        .read_to_end(&mut contents)
        .ok()?;
    let named = spelled(file.path.strip_prefix(root).ok()?);
    let mut parser = tree_sitter::Parser::new();
    let found = definitions::in_file(&named, &contents, language, &mut parser).ok()?;
    let tree = languages::parsed(&mut parser, &language.name, &contents)?;
    let facts = FileFacts {
        language: Some(language.name.clone()),
        bases: written_types::bases_in(&language.name, tree.root_node(), &contents),
        said: said::said_in(&language.name, tree.root_node(), &contents),
        ..FileFacts::default()
    };
    Some((named, found, facts))
}

/// Whether a declaration is one that a file of another package writes after the name of
/// this one.
pub fn is_offered_by_its_go_package(one: &Definition) -> bool {
    one.owner.is_none()
        && one.standing == Standing::Defines
        && one.name.starts_with(char::is_uppercase)
        && per_language::declares_at_package_level("go", &one.kind)
        && !per_language::out_of_the_servers_build("go", &one.path)
        && !one.path.ends_with("_test.go")
}

/// The packages in a directory and below it that others may import, with their import
/// paths.
fn go_packages_below(directory: &Path, import_path: &str, found: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut has_sources = false;
    let mut below = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let is_left_out = matches!(name.as_str(), "internal" | "vendor" | "testdata" | "cmd")
                || name.starts_with(['.', '_']);
            if !is_left_out {
                below.push(name);
            }
        } else {
            has_sources |= name.ends_with(".go") && !name.ends_with("_test.go");
        }
    }
    if has_sources && !import_path.is_empty() {
        found.push((import_path.to_string(), directory.to_path_buf()));
    }
    below.sort();
    for name in below {
        let inside = directory.join(&name);
        // Another module, which is asked for by itself.
        if inside.join("go.mod").is_file() {
            continue;
        }
        if found.len() >= MOST_GO_PACKAGES {
            return;
        }
        let import_path = match import_path.is_empty() {
            true => name,
            false => format!("{import_path}/{name}"),
        };
        go_packages_below(&inside, &import_path, found);
    }
}

fn packages_of_the_go_library(
    directory: &Path,
    import_path: &str,
    into: &mut HashMap<String, Vec<String>>,
) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut has_sources = false;
    let mut below = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            if !matches!(name.as_str(), "internal" | "vendor" | "testdata" | "cmd") {
                below.push(name);
            }
        } else {
            has_sources |= name.ends_with(".go") && !name.ends_with("_test.go");
        }
    }
    if has_sources
        && !import_path.is_empty()
        && let Some(name) = go_packages::package_name_of(import_path)
    {
        into.entry(name.to_string())
            .or_default()
            .push(import_path.to_string());
    }
    below.sort();
    for name in below {
        let import_path = match import_path.is_empty() {
            true => name.clone(),
            false => format!("{import_path}/{name}"),
        };
        packages_of_the_go_library(&directory.join(&name), &import_path, into);
    }
}

fn declared_in_go(opened: &Opened, name: &str) -> Result<Vec<Definition>> {
    let mut found = opened
        .store
        .every_declaration("go", name, MOST_ANSWERS + 1)?;
    found.retain(|one| per_language::declares_at_package_level(&one.language, &one.kind));
    Ok(found)
}

fn declared_in_java(opened: &Opened, abroad: &Abroad) -> Result<Vec<Definition>> {
    let surroundings = Surroundings::new(&opened.root, None, None);
    let types = JavaTypes {
        store: &opened.store,
        surroundings: &surroundings,
    };
    if let Meant::This(found) = types.at_the_path(&format!("{}.{}", abroad.from, abroad.name))? {
        return Ok(vec![found]);
    }
    let (_, around) = java_package_and_types(&abroad.from);
    let Some(class) = around.last() else {
        return Ok(Vec::new());
    };
    let mut found = opened
        .store
        .members_of("java", class, Some(&abroad.name), MOST_ANSWERS + 1)?;
    found.retain(|one| one.standing == Standing::Defines);
    Ok(found)
}

fn declared_in_c(
    store: &Symbols,
    language: &str,
    name: &str,
    reached: &HashSet<String>,
) -> Result<Vec<Definition>> {
    let (scope, name) = match name.rsplit_once("::") {
        Some((scope, name)) => (Some(scope), name),
        None => (None, name),
    };
    let mut found = store.declared_or_announced(language, name, MOST_OF_ONE_NAME)?;
    found.retain(|one| reached.contains(&one.path));
    if let Some(scope) = scope {
        // `std::tm` is the one of C, and a library hides its own versions in
        // namespaces nobody writes, such as `std::__cxx11`.
        let is_in = |one: &Definition| one.owner.as_deref().unwrap_or_default() == scope;
        let may_be_in = |one: &Definition| {
            !scope.is_empty()
                && one
                    .owner
                    .as_ref()
                    .is_none_or(|owner| owner.starts_with('_'))
        };
        match found.iter().any(is_in) {
            true => found.retain(is_in),
            false => found.retain(may_be_in),
        }
    }
    let (bodies, announced): (Vec<_>, Vec<_>) = found
        .into_iter()
        .filter(|one| !matches!(one.kind.as_str(), "field_declaration" | "field_identifier"))
        .partition(|one| one.standing == Standing::Defines);
    Ok(match bodies.is_empty() {
        true => announced,
        false => bodies,
    })
}

enum InTheCrate {
    Here(Vec<Definition>),
    HandedOnFrom(Vec<Abroad>),
}

fn declared_in_rust(opened: &Opened, abroad: &Abroad) -> Result<InTheCrate> {
    let store = &opened.store;
    let manifest = std::fs::read_to_string(opened.root.join("Cargo.toml"))?;
    let root = Placement {
        unit: modules::package_name(&manifest).context("a crate has a name")?,
        path: "crate".to_string(),
    };
    let (name, is_a_macro) = match abroad.name.strip_suffix('!') {
        Some(name) => (name, true),
        None => (abroad.name.as_str(), false),
    };
    let paths = RustPaths::over(store).for_macros(is_a_macro);
    if name.is_empty() {
        return Ok(InTheCrate::Here(
            paths.root_of(&root.unit)?.into_iter().collect(),
        ));
    }
    let below = match abroad.from.split_once("::") {
        Some((_, modules)) => format!("crate::{modules}::{name}"),
        None => format!("crate::{name}"),
    };
    match paths.path_from(&root, &below)? {
        Meant::This(found) => return Ok(InTheCrate::Here(vec![found])),
        Meant::Outside { among, .. } => return Ok(InTheCrate::HandedOnFrom(among)),
        Meant::CannotTell => {}
    }
    if is_a_macro {
        // `#[macro_export]` puts a macro in the root of its crate, wherever it
        // is written.
        let mut macros = store.every_declaration("rust", name, MOST_ANSWERS + 1)?;
        macros.retain(|one| one.kind == "macro_definition");
        if macros.is_empty() && root.unit == "std" {
            let handed_on = ["alloc", "core"].map(|from| Abroad {
                from: from.to_string(),
                name: abroad.name.clone(),
            });
            return Ok(InTheCrate::HandedOnFrom(handed_on.to_vec()));
        }
        return Ok(InTheCrate::Here(macros));
    }
    let around = last_segment(&abroad.from);
    if around.starts_with(char::is_uppercase) {
        // `std::option::Option::Some`
        let members = store.members_of("rust", around, Some(&abroad.name), MOST_ANSWERS + 1)?;
        return Ok(InTheCrate::Here(members));
    }
    // Modules a macro writes are in no tree. The path says the crate has it, and
    // one declaration is all it can then mean.
    Ok(InTheCrate::Here(
        match store.how_declared("rust", &abroad.name)? {
            HowDeclared::Once(only) if only.owner.is_none() => vec![only],
            _ => Vec::new(),
        },
    ))
}

fn last_segment(path: &str) -> &str {
    path.rsplit("::").next().unwrap_or(path)
}

/// What a `go.mod` asks for, and what it puts in the place of it.
#[derive(Debug, Default, PartialEq, Eq)]
struct GoRequirements {
    required: Vec<(String, String)>,
    /// The module, its replacement, and the version of that where it is not a
    /// directory.
    replaced: Vec<(String, String, Option<String>)>,
}

impl GoRequirements {
    fn read(contents: &str) -> Self {
        let mut read = Self::default();
        let mut inside = "";
        for line in contents.lines() {
            let line = line.split("//").next().unwrap_or_default().trim();
            if line == ")" {
                inside = "";
                continue;
            }
            let (verb, rest) = match inside {
                "" => line.split_once(char::is_whitespace).unwrap_or((line, "")),
                verb => (verb, line),
            };
            let rest = rest.trim();
            if rest == "(" {
                inside = match verb {
                    "require" => "require",
                    "replace" => "replace",
                    _ => "other",
                };
                continue;
            }
            let word = |text: &str, at: usize| {
                text.split_whitespace()
                    .nth(at)
                    .map(|word| word.trim_matches('"').to_string())
            };
            match verb {
                "require" => {
                    if let (Some(module), Some(version)) = (word(rest, 0), word(rest, 1)) {
                        read.required.push((module, version));
                    }
                }
                "replace" => {
                    if let Some((left, right)) = rest.split_once("=>")
                        && let (Some(module), Some(target)) = (word(left, 0), word(right, 0))
                    {
                        read.replaced.push((module, target, word(right, 1)));
                    }
                }
                _ => {}
            }
        }
        read
    }

    fn directory_of(
        &self,
        import: &str,
        beside: &Path,
        module_cache: Option<&Path>,
        sums: &str,
    ) -> Option<PathBuf> {
        let below = |module: &str| {
            let rest = import.strip_prefix(module)?;
            (rest.is_empty() || rest.starts_with('/')).then(|| rest.trim_start_matches('/'))
        };
        let in_the_cache = |module: &str, version: &str, below: &str| {
            let name = format!("{}@{}", escaped(module), escaped(version));
            Some(module_cache?.join(name).join(below))
        };
        let replacement = self
            .replaced
            .iter()
            .filter_map(|(module, target, version)| Some((module, target, version, below(module)?)))
            .max_by_key(|(module, ..)| module.len());
        if let Some((_, target, version, below)) = replacement {
            return match version {
                Some(version) => in_the_cache(target, version, below),
                None => Some(without_dots(&beside.join(target)).join(below)),
            };
        }
        let required = self
            .required
            .iter()
            .filter_map(|(module, version)| {
                Some((module.as_str(), version.as_str(), below(module)?))
            })
            .max_by_key(|(module, ..)| module.len());
        if let Some((module, version, below)) = required {
            return in_the_cache(module, version, below);
        }
        // Before Go 1.17 a `go.mod` left out what its own dependencies use, and
        // the sums list every version that was ever weighed.
        let mut summed: Vec<(&str, &str, &str)> = sums
            .lines()
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                let (module, version) = (words.next()?, words.next()?);
                (!version.ends_with("/go.mod")).then_some((module, version, below(module)?))
            })
            .collect();
        let deepest = summed.iter().map(|(module, ..)| module.len()).max()?;
        summed.retain(|(module, ..)| module.len() == deepest);
        match summed.as_slice() {
            [(module, version, below)] => in_the_cache(module, version, below),
            _ => None,
        }
    }
}

/// How the module cache spells a path on a disk that cannot tell capitals apart.
fn escaped(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for character in path.chars() {
        if character.is_ascii_uppercase() {
            escaped.push('!');
        }
        escaped.push(character.to_ascii_lowercase());
    }
    escaped
}

/// One `[[package]]` of a `Cargo.lock`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct LockedCrate {
    name: String,
    version: String,
    /// `None` for a crate of the project itself.
    source: Option<String>,
    dependencies: Vec<String>,
}

impl LockedCrate {
    fn all_in(lock: &str) -> Vec<Self> {
        let mut found: Vec<Self> = Vec::new();
        let mut is_a_package = false;
        let mut lists_dependencies = false;
        for line in lock.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                is_a_package = line == "[[package]]";
                lists_dependencies = false;
                if is_a_package {
                    found.push(Self::default());
                }
                continue;
            }
            let Some(one) = found.last_mut().filter(|_| is_a_package) else {
                continue;
            };
            if lists_dependencies {
                match line.trim_end_matches(',').trim_matches('"') {
                    "]" => lists_dependencies = false,
                    "" => {}
                    dependency => one.dependencies.push(dependency.to_string()),
                }
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim().trim_matches('"').to_string();
            match key.trim() {
                "name" => one.name = value,
                "version" => one.version = value,
                "source" => one.source = Some(value),
                "dependencies" => lists_dependencies = value == "[",
                _ => {}
            }
        }
        found
    }

    fn is_called(&self, name: &str) -> bool {
        self.name.replace('-', "_") == name.replace('-', "_")
    }

    fn directory(&self, cargo_home: &Path) -> Option<PathBuf> {
        let source = self.source.as_deref()?;
        if source.starts_with("registry+") || source.starts_with("sparse+") {
            let name = format!("{}-{}", self.name, self.version);
            return directories_in(&cargo_home.join(A_REGISTRY_IN_CARGO_HOME))
                .into_iter()
                .map(|registry| registry.join(&name))
                .find(|directory| directory.is_dir());
        }
        let (_, commit) = source.strip_prefix("git+")?.rsplit_once('#')?;
        let commit = commit.get(..7)?;
        directories_in(&cargo_home.join("git/checkouts"))
            .into_iter()
            .map(|repository| repository.join(commit))
            .filter(|checkout| checkout.is_dir())
            .find_map(|checkout| self.manifest_under(&checkout, 5))
    }

    /// The directory of the crate inside a checkout that may hold many.
    fn manifest_under(&self, directory: &Path, deep: usize) -> Option<PathBuf> {
        if let Ok(manifest) = std::fs::read_to_string(directory.join("Cargo.toml"))
            && modules::package_name(&manifest).is_some_and(|name| self.is_called(&name))
        {
            return Some(directory.to_path_buf());
        }
        let deep = deep.checked_sub(1)?;
        directories_in(directory)
            .into_iter()
            .filter(|inside| {
                !inside.is_symlink()
                    && !inside
                        .file_name()
                        .is_some_and(|name| name == ".git" || name == "target")
            })
            .find_map(|inside| self.manifest_under(&inside, deep))
    }
}

/// The package a manifest uses under another name: `short = { package = "long" }`.
fn package_renamed_to(manifest: &str, name: &str) -> Option<String> {
    manifest.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        if key.trim().trim_matches('"').replace('-', "_") != name {
            return None;
        }
        let (before, after) = value.split_once("package")?;
        if !before.trim_end().ends_with(['{', ',']) {
            return None;
        }
        let package = after.trim_start().strip_prefix('=')?.trim_start();
        let package = package.strip_prefix('"')?.split('"').next()?;
        Some(package.replace('-', "_"))
    })
}

/// `java.util.Map.Entry` is the package `java.util` and two types.
fn java_package_and_types(path: &str) -> (String, Vec<&str>) {
    let segments: Vec<&str> = path.split('.').collect();
    let at = segments
        .iter()
        .position(|segment| segment.starts_with(char::is_uppercase))
        .unwrap_or(segments.len());
    let (package, types) = segments.split_at(at);
    (package.join("."), types.to_vec())
}

fn source_archives_under(directory: &Path, deep: usize, found: &mut Vec<PathBuf>) {
    for path in entries_of(directory) {
        if found.len() >= MOST_ARCHIVES {
            return;
        }
        if path.is_dir() {
            if let Some(deep) = deep.checked_sub(1) {
                source_archives_under(&path, deep, found);
            }
        } else if path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.ends_with("-sources.jar"))
        {
            found.push(path);
        }
    }
}

/// `guava-32.1.3-jre-sources.jar` is of version `32.1.3-jre`.
fn version_in_the_name_of(archive: &Path) -> Option<String> {
    let name = archive
        .file_name()?
        .to_str()?
        .strip_suffix("-sources.jar")?;
    let at = name.match_indices('-').map(|(at, _)| at + 1).find(|at| {
        name.get(*at..)
            .is_some_and(|rest| rest.starts_with(|first: char| first.is_ascii_digit()))
    })?;
    name.get(at..).map(str::to_string)
}

fn an_archive(path: &Path) -> Result<zip::ZipArchive<std::io::BufReader<std::fs::File>>> {
    let file = std::fs::File::open(path).with_context(|| format!("opening {path:?}"))?;
    zip::ZipArchive::new(std::io::BufReader::new(file))
        .with_context(|| format!("reading {path:?} as an archive"))
}

/// The package a file of an archive is in. The JDK keeps each module's under a
/// directory of the module's own name.
fn package_of_an_entry(name: &str) -> Option<String> {
    let (directory, file) = name.rsplit_once('/')?;
    if !file.ends_with(".java") {
        return None;
    }
    let below = match directory.split_once('/') {
        Some((module, below)) if module.contains('.') => below,
        _ => directory,
    };
    Some(below.replace('/', "."))
}

fn packages_in(archive: &Path) -> Result<HashSet<String>> {
    Ok(an_archive(archive)?
        .file_names()
        .filter_map(package_of_an_entry)
        .collect())
}

/// Writes the files of one package out of an archive, for the editor to open as
/// it opens any other.
fn unpack(archive: &Path, package: &str, into: &Path) -> Result<()> {
    let directory = into.join(package.replace('.', "/"));
    std::fs::create_dir_all(&directory).context("creating a directory for unpacked sources")?;
    let mut archive = an_archive(archive)?;
    let mut left = MOST_SOURCE;
    for at in 0..archive.len() {
        let mut entry = archive.by_index(at).context("reading an archive")?;
        if package_of_an_entry(entry.name()).as_deref() != Some(package) {
            continue;
        }
        // Its last part alone: a path of an archive may lead anywhere.
        let Some(name) = entry
            .name()
            .rsplit('/')
            .next()
            .filter(|name| !name.contains('\\'))
            .map(str::to_string)
        else {
            continue;
        };
        let mut file = std::fs::File::create(directory.join(name))
            .context("creating a file for unpacked sources")?;
        let mut bounded = entry.by_ref().take(left);
        let written =
            std::io::copy(&mut bounded, &mut file).context("unpacking a file of sources")?;
        left = left.saturating_sub(written);
        anyhow::ensure!(
            left > 0,
            "{package} has more sources than are worth reading"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    struct Machine {
        held: tempfile::TempDir,
        dependencies: Dependencies,
    }

    fn written_under(root: &Path, files: &[(&str, &str)]) {
        for (name, contents) in files {
            let path = root.join(name);
            let directory = path.parent().expect("a file is in a directory");
            std::fs::create_dir_all(directory).expect("the file's directory");
            std::fs::write(path, contents).expect("a file");
        }
    }

    /// A project beside every toolchain it may use, all in one directory and
    /// none of it the machine's own.
    fn a_machine(files: &[(&str, &str)]) -> Machine {
        let held = tempfile::tempdir().expect("a directory");
        let at = held.path();
        written_under(at, files);
        let toolchains = Toolchains::at(
            GoSources {
                root: Some(at.join("goroot")),
                module_cache: Some(at.join("modules")),
            },
            RustSources {
                cargo_home: Some(at.join("cargo")),
                library: Some(at.join("library")),
            },
            JavaSources {
                platform: Some(at.join("jdk/src.zip")),
                maven: Some(at.join("maven")),
                gradle: Some(at.join("gradle")),
            },
            vec![at.join("include")],
        );
        let mut dependencies = Dependencies::new(at.join("kept"), toolchains);
        dependencies.looked_at_again_after = Duration::ZERO;
        Machine { held, dependencies }
    }

    fn an_archive_at(path: &Path, files: &[(&str, &str)]) {
        let directory = path.parent().expect("an archive is in a directory");
        std::fs::create_dir_all(directory).expect("the archive's directory");
        let mut archive =
            zip::ZipWriter::new(std::fs::File::create(path).expect("creating the archive"));
        for (name, contents) in files {
            archive
                .start_file(*name, zip::write::FileOptions::default())
                .expect("starting a file");
            archive
                .write_all(contents.as_bytes())
                .expect("writing a file");
        }
        archive.finish().expect("finishing the archive");
    }

    impl Machine {
        fn write(&self, name: &str, contents: &str) {
            written_under(self.held.path(), &[(name, contents)]);
        }

        fn stores(&self) -> Vec<PathBuf> {
            entries_of(&self.held.path().join("kept"))
                .into_iter()
                .filter(|path| path.extension().is_some_and(|extension| extension == "db"))
                .collect()
        }

        fn among_headers(&self, headers: &[&str], name: &str) -> Vec<(String, u32)> {
            let among = headers.iter().map(|header| abroad(header, name)).collect();
            self.found("uses.cpp", LookedFor::Name(among))
        }

        fn found(&self, path: &str, looked_for: LookedFor) -> Vec<(String, u32)> {
            let root = self.held.path().join("project");
            let asker = Asker {
                root,
                path: path.to_string(),
                language: languages::claiming(path).expect("a language").to_string(),
                include_roots: Vec::new(),
            };
            self.dependencies
                .find(&asker, &looked_for)
                .into_iter()
                .map(|found| {
                    assert!(found.path.is_file(), "{:?} can be opened", found.path);
                    let path = found
                        .path
                        .strip_prefix(self.held.path())
                        .expect("nothing of the machine's own")
                        .to_string_lossy()
                        .replace('\\', "/");
                    (path, found.definition.line)
                })
                .collect()
        }

        fn named(&self, path: &str, from: &str, name: &str) -> Vec<(String, u32)> {
            self.found(path, LookedFor::Name(vec![abroad(from, name)]))
        }

        fn member(&self, path: &str, from: &str, of: &str, name: &str) -> Vec<(String, u32)> {
            self.found(
                path,
                LookedFor::Member(MemberAbroad {
                    of: vec![abroad(from, of)],
                    name: Some(name.to_string()),
                    called: true,
                    given: None,
                    on_a_value: true,
                }),
            )
        }
    }

    fn abroad(from: &str, name: &str) -> Abroad {
        Abroad {
            from: from.to_string(),
            name: name.to_string(),
        }
    }

    fn at(path: &str, line: u32) -> Vec<(String, u32)> {
        vec![(path.to_string(), line)]
    }

    const NOTHING: Vec<(String, u32)> = Vec::new();

    #[test]
    fn a_go_name_is_found_in_the_standard_library_and_in_the_version_asked_for() {
        let machine = a_machine(&[
            (
                "goroot/src/net/http/client.go",
                "package http\n\nimport \"io\"\n\ntype Response struct {\n\tio.Reader\n}\n\n\
                 func (r *Response) Close() {}\n\nfunc Get(url string) *Response { return nil }\n",
            ),
            (
                "goroot/src/net/http/client_test.go",
                "package http\n\nfunc Get(url string) {}\n",
            ),
            (
                "goroot/src/io/io.go",
                "package io\n\ntype Reader interface {\n\tRead(p []byte) (int, error)\n}\n",
            ),
            (
                "modules/github.com/!big/shelf@v1.2.0/bins/bin.go",
                "package bins\n\nfunc Sweep() {}\n",
            ),
            (
                "modules/github.com/!big/shelf@v1.3.0/bins/bin.go",
                "package bins\n\n\n\nfunc Sweep() {}\n",
            ),
            (
                "project/go.mod",
                "module example.com/shop\n\nrequire (\n\tgithub.com/Big/shelf v1.3.0 // indirect\n)\n",
            ),
            ("project/uses.go", "package shop\n"),
        ]);
        assert_eq!(
            machine.named("uses.go", "net/http", "Get"),
            at("goroot/src/net/http/client.go", 11)
        );
        assert_eq!(
            machine.member("uses.go", "net/http", "Response", "Close"),
            at("goroot/src/net/http/client.go", 9)
        );
        assert_eq!(
            machine.member("uses.go", "net/http", "Response", "Read"),
            at("goroot/src/io/io.go", 4),
            "and on into the package an embedded type is of"
        );
        assert_eq!(
            machine.found(
                "uses.go",
                LookedFor::Member(MemberAbroad {
                    of: vec![abroad("net/http", "Response")],
                    name: None,
                    called: false,
                    given: None,
                    on_a_value: true,
                })
            ),
            [
                at("goroot/src/net/http/client.go", 9),
                at("goroot/src/io/io.go", 4)
            ]
            .concat(),
            "all there is to write after a value of the type"
        );
        assert_eq!(
            machine.named("uses.go", "github.com/Big/shelf/bins", "Sweep"),
            at("modules/github.com/!big/shelf@v1.3.0/bins/bin.go", 5)
        );
        assert_eq!(
            machine.named("uses.go", "github.com/other/shelf", "Sweep"),
            NOTHING
        );
        assert_eq!(machine.named("uses.go", "net/http", "Post"), NOTHING);
        assert_eq!(machine.named("uses.go", "../../kept", "Get"), NOTHING);
    }

    #[test]
    fn a_vendored_go_package_comes_before_the_module_cache() {
        let machine = a_machine(&[
            (
                "modules/github.com/big/shelf@v1.0.0/shelf.go",
                "package shelf\n\nfunc Sweep() {}\n",
            ),
            (
                "project/vendor/github.com/big/shelf/shelf.go",
                "package shelf\n\nfunc Sweep() {}\n",
            ),
            (
                "project/go.mod",
                "module example.com/shop\n\nrequire github.com/big/shelf v1.0.0\n",
            ),
            ("project/inside/uses.go", "package shop\n"),
        ]);
        assert_eq!(
            machine.named("inside/uses.go", "github.com/big/shelf", "Sweep"),
            at("project/vendor/github.com/big/shelf/shelf.go", 3)
        );
    }

    #[test]
    fn a_go_mod_says_which_directory_an_import_is_in() {
        let written = GoRequirements::read(
            "module shop\nrequire a.b/c v1.0.0\nrequire (\n\ta.b/c/deep v2.0.0\n\ta.b/near v1.0.0\n\
             \ta.b/moved v1.0.0\n)\nreplace a.b/near => ../near\n\
             replace a.b/moved v1.0.0 => c.d/moved v3.0.0\nexclude (\n\ta.b/old v1.0.0\n)\n",
        );
        let cache = Path::new("/cache");
        let found = |import: &str, sums: &str| {
            written
                .directory_of(import, Path::new("/work/shop"), Some(cache), sums)
                .map(|path| path.to_string_lossy().trim_end_matches('/').to_string())
        };
        for (import, expected) in [
            ("a.b/c/one", Some("/cache/a.b/c@v1.0.0/one")),
            ("a.b/c/deep/one", Some("/cache/a.b/c/deep@v2.0.0/one")),
            ("a.b/near/one", Some("/work/near/one")),
            ("a.b/moved", Some("/cache/c.d/moved@v3.0.0")),
            ("a.b/cart", None),
            ("a.b/old", None),
        ] {
            assert_eq!(found(import, "").as_deref(), expected, "{import}");
        }
        let one = "x.y/z v1.0.0 h1:a=\nx.y/z v1.0.0/go.mod h1:b=\nx.y/z v0.9.0/go.mod h1:c=\n";
        assert_eq!(found("x.y/z", one).as_deref(), Some("/cache/x.y/z@v1.0.0"));
        let two = format!("{one}x.y/z v0.9.0 h1:d=\n");
        assert_eq!(found("x.y/z", &two), None, "either may be the one in use");
    }

    const A_LOCK: &str = "\
version = 4

[[package]]
name = \"shop\"
version = \"0.1.0\"
dependencies = [
 \"big-shelf 2.0.0\",
 \"near\",
]

[[package]]
name = \"other\"
version = \"0.1.0\"
dependencies = [
 \"big-shelf 1.0.0\",
]

[[package]]
name = \"big-shelf\"
version = \"1.0.0\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"

[[package]]
name = \"big-shelf\"
version = \"2.0.0\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"
dependencies = [
 \"near\",
]

[[package]]
name = \"near\"
version = \"0.3.0\"
source = \"git+https://example.com/near?rev=abc#0123456789abcdef\"
";

    #[test]
    fn a_rust_name_is_found_in_the_version_the_lock_gives_the_asking_crate() {
        let machine = a_machine(&[
            (
                "project/Cargo.toml",
                "[workspace]\nmembers = [\n    \"shop\",\n]\n",
            ),
            ("project/Cargo.lock", A_LOCK),
            ("project/shop/Cargo.toml", "[package]\nname = \"shop\"\n"),
            ("project/shop/src/lib.rs", "\n"),
            (
                "cargo/registry/src/index-1/big-shelf-1.0.0/Cargo.toml",
                "[package]\nname = \"big-shelf\"\n",
            ),
            (
                "cargo/registry/src/index-1/big-shelf-1.0.0/src/lib.rs",
                "pub fn sweep() {}\n",
            ),
            (
                "cargo/registry/src/index-1/big-shelf-2.0.0/Cargo.toml",
                "[package]\nname = \"big-shelf\"\n",
            ),
            (
                "cargo/registry/src/index-1/big-shelf-2.0.0/src/lib.rs",
                "mod bins;\npub mod prelude;\npub use near::Broom;\n",
            ),
            (
                "cargo/registry/src/index-1/big-shelf-2.0.0/src/bins.rs",
                "pub struct Bin;\nimpl Bin {\n    pub fn sweep(&self) {}\n}\npub fn sweep() {}\n",
            ),
            (
                "cargo/registry/src/index-1/big-shelf-2.0.0/src/prelude.rs",
                "pub use crate::bins::*;\n",
            ),
            (
                "cargo/git/checkouts/near-1f/0123456/crates/near/Cargo.toml",
                "[package]\nname = \"near\"\n",
            ),
            (
                "cargo/git/checkouts/near-1f/0123456/crates/near/src/lib.rs",
                "\npub struct Broom;\n",
            ),
        ]);
        let bins = "cargo/registry/src/index-1/big-shelf-2.0.0/src/bins.rs";
        let uses = "shop/src/lib.rs";
        assert_eq!(
            machine.named(uses, "big_shelf::prelude", "Bin"),
            at(bins, 1)
        );
        assert_eq!(
            machine.named(uses, "big_shelf::prelude", "sweep"),
            at(bins, 5)
        );
        assert_eq!(
            machine.member(uses, "big_shelf::prelude", "Bin", "sweep"),
            at(bins, 3)
        );
        assert_eq!(
            machine.named(uses, "big_shelf", "Broom"),
            at(
                "cargo/git/checkouts/near-1f/0123456/crates/near/src/lib.rs",
                2
            ),
            "through the crate that hands it on, into the one that declares it"
        );
        assert_eq!(machine.named(uses, "other_shelf", "Bin"), NOTHING);
    }

    #[test]
    fn the_rust_library_is_followed_into_core() {
        let machine = a_machine(&[
            ("project/src/lib.rs", "\n"),
            ("library/std/Cargo.toml", "[package]\nname = \"std\"\n"),
            (
                "library/std/src/lib.rs",
                "extern crate alloc as alloc_crate;\npub use core::option;\n\
                 pub use alloc_crate::vec;\n#[macro_use]\nmod macros;\n",
            ),
            (
                "library/std/src/macros.rs",
                "macro_rules! println {\n    () => {};\n}\n",
            ),
            ("library/core/Cargo.toml", "[package]\nname = \"core\"\n"),
            ("library/core/src/lib.rs", "pub mod option;\n"),
            (
                "library/core/src/option.rs",
                "pub enum Option<T> {\n    None,\n    Some(T),\n}\nimpl<T> Option<T> {\n    \
                 pub fn is_some(&self) -> bool { true }\n}\n",
            ),
            ("library/alloc/Cargo.toml", "[package]\nname = \"alloc\"\n"),
            ("library/alloc/src/lib.rs", "pub mod vec;\n"),
            (
                "library/alloc/src/vec/mod.rs",
                "\n\npub struct Vec<T>(T);\n",
            ),
        ]);
        let uses = "src/lib.rs";
        assert_eq!(
            machine.named(uses, "std::option", "Option"),
            at("library/core/src/option.rs", 1)
        );
        assert_eq!(
            machine.named(uses, "std::option::Option", "Some"),
            at("library/core/src/option.rs", 3)
        );
        assert_eq!(
            machine.member(uses, "std::option", "Option", "is_some"),
            at("library/core/src/option.rs", 6)
        );
        assert_eq!(
            machine.named(uses, "std::vec", "Vec"),
            at("library/alloc/src/vec/mod.rs", 3)
        );
        assert_eq!(
            machine.named(uses, "std", "println"),
            at("library/std/src/macros.rs", 1)
        );
    }

    #[test]
    fn a_rust_macro_is_told_from_the_module_and_the_trait_called_the_same() {
        let machine = a_machine(&[
            ("project/src/lib.rs", "\n"),
            ("library/std/Cargo.toml", "[package]\nname = \"std\"\n"),
            (
                "library/std/src/lib.rs",
                "pub use alloc_crate::fmt;\npub use alloc_crate::vec;\n",
            ),
            ("library/core/Cargo.toml", "[package]\nname = \"core\"\n"),
            (
                "library/core/src/lib.rs",
                "pub mod fmt;\n#[macro_use]\nmod macros;\n",
            ),
            (
                "library/core/src/fmt.rs",
                "pub trait Debug {}\npub trait Display {}\n\
                 pub(crate) mod macros {\n    pub macro Debug($item:item) {}\n}\n",
            ),
            (
                "library/core/src/macros.rs",
                "\nmacro_rules! assert {\n    () => {};\n}\n",
            ),
            ("library/alloc/Cargo.toml", "[package]\nname = \"alloc\"\n"),
            (
                "library/alloc/src/lib.rs",
                "#[macro_use]\nmod macros;\npub mod vec;\npub mod fmt;\n",
            ),
            (
                "library/alloc/src/macros.rs",
                "\n\nmacro_rules! vec {\n    () => {};\n}\n",
            ),
            ("library/alloc/src/vec.rs", "pub struct Vec;\n"),
            (
                "library/alloc/src/fmt.rs",
                "pub use core::fmt::{Debug, Display};\n",
            ),
        ]);
        let uses = "src/lib.rs";
        for (from, name, expected) in [
            ("std", "vec!", at("library/alloc/src/macros.rs", 3)),
            ("std", "vec", at("library/alloc/src/vec.rs", 1)),
            ("std", "assert!", at("library/core/src/macros.rs", 2)),
            ("std::fmt", "Debug!", at("library/core/src/fmt.rs", 4)),
            ("std::fmt", "Debug", at("library/core/src/fmt.rs", 1)),
            ("std::fmt", "Display!", NOTHING),
            ("std", "", at("library/std/src/lib.rs", 1)),
        ] {
            assert_eq!(machine.named(uses, from, name), expected, "{from} {name}");
        }
    }

    #[test]
    fn a_method_of_the_rust_library_is_the_one_a_trait_declares_and_not_what_implements_it() {
        let machine = a_machine(&[
            ("project/src/lib.rs", "\n"),
            ("library/core/Cargo.toml", "[package]\nname = \"core\"\n"),
            (
                "library/core/src/lib.rs",
                "pub trait Sweeps {\n    fn sweep(&self);\n}\npub struct Shelf;\n\
                 impl Sweeps for Shelf {\n    fn sweep(&self) {}\n}\n\
                 impl Shelf {\n    pub fn dust(&self) {}\n}\npub fn dust() {}\n",
            ),
            ("library/alloc/Cargo.toml", "[package]\nname = \"alloc\"\n"),
            (
                "library/alloc/src/lib.rs",
                "pub struct Bin;\nimpl Bin {\n    pub fn dust(&self) {}\n}\n",
            ),
        ]);
        let called = |name: &str| {
            machine.found(
                "src/lib.rs",
                LookedFor::MethodOfTheRustLibrary(name.to_string()),
            )
        };
        assert_eq!(called("sweep"), at("library/core/src/lib.rs", 2));
        assert_eq!(
            called("dust"),
            [
                at("library/core/src/lib.rs", 9),
                at("library/alloc/src/lib.rs", 3)
            ]
            .concat()
        );
        assert_eq!(called("trim"), NOTHING);
    }

    #[test]
    fn a_crate_used_under_another_name_is_the_one_the_manifest_says() {
        let manifest = "[dependencies]\nshort = { version = \"1\", package = \"big-shelf\" }\n\
                        plain = \"1\"\npackage-list = { path = \"package\" }\n";
        assert_eq!(
            package_renamed_to(manifest, "short").as_deref(),
            Some("big_shelf")
        );
        assert_eq!(package_renamed_to(manifest, "plain"), None);
        assert_eq!(package_renamed_to(manifest, "package_list"), None);
    }

    #[test]
    fn a_c_name_is_found_in_the_header_that_is_included_and_below_it() {
        let machine = a_machine(&[
            (
                "include/stdio.h",
                "#include <bits/print.h>\nint puts(const char *text);\n",
            ),
            (
                "include/bits/print.h",
                "#ifndef PRINT\n#define PRINT\nint printf(const char *format, ...);\n#endif\n",
            ),
            ("include/other.h", "int other(void);\n"),
            (
                "include/vector",
                "namespace std {\ntemplate <typename T> class vector {\n public:\n  \
                 void push_back(T one) {}\n};\n}\n",
            ),
            ("project/uses.cpp", "\n"),
        ]);
        assert_eq!(
            machine.named("uses.cpp", "stdio.h", "printf"),
            at("include/bits/print.h", 3)
        );
        assert_eq!(
            machine.named("uses.cpp", "stdio.h", "puts"),
            at("include/stdio.h", 2)
        );
        assert_eq!(machine.named("uses.cpp", "stdio.h", "other"), NOTHING);
        assert_eq!(
            machine.member("uses.cpp", "vector", "vector", "push_back"),
            at("include/vector", 4),
            "a header with no suffix is read as C++"
        );
    }

    #[test]
    fn a_cpp_name_of_one_namespace_is_not_the_same_name_of_another() {
        let machine = a_machine(&[
            (
                "include/shelf",
                "namespace std VISIBLE(default)\n{\nstruct shelf {};\nnamespace __inner {\n\
                 struct bin {};\n}\n}\nstruct tray {};\n",
            ),
            ("project/uses.cpp", "\n"),
        ]);
        for (name, expected) in [
            ("std::shelf", at("include/shelf", 3)),
            ("::shelf", NOTHING),
            ("other::shelf", NOTHING),
            ("shelf", at("include/shelf", 3)),
            ("std::bin", at("include/shelf", 5)),
            ("::tray", at("include/shelf", 8)),
            ("std::tray", at("include/shelf", 8)),
        ] {
            assert_eq!(machine.named("uses.cpp", "shelf", name), expected, "{name}");
        }
    }

    #[test]
    fn a_header_that_includes_the_next_of_its_name_is_followed_past_itself() {
        let held = tempfile::tempdir().expect("a directory");
        written_under(
            held.path(),
            &[
                (
                    "cpp/stdlib.h",
                    "#include <cstdlib>\nint of_the_wrapper(void);\n",
                ),
                ("cpp/cstdlib", "#include_next <stdlib.h>\n"),
                ("c/stdlib.h", "\nint sweep(void);\n"),
                ("project/uses.cpp", "\n"),
                ("project/uses.c", "\n"),
            ],
        );
        let toolchains = Toolchains::at(
            GoSources::default(),
            RustSources::default(),
            JavaSources::default(),
            vec![held.path().join("cpp"), held.path().join("c")],
        );
        let dependencies = Dependencies::new(held.path().join("kept"), toolchains);
        let found = |path: &str, name: &str| -> Vec<(PathBuf, u32)> {
            let asker = Asker {
                root: held.path().join("project"),
                path: path.to_string(),
                language: languages::claiming(path).expect("a language").to_string(),
                include_roots: Vec::new(),
            };
            dependencies
                .find(&asker, &LookedFor::Name(vec![abroad("stdlib.h", name)]))
                .into_iter()
                .map(|found| (found.path, found.definition.line))
                .collect()
        };
        let sweep = vec![(held.path().join("c/stdlib.h"), 2)];
        assert_eq!(found("uses.cpp", "sweep"), sweep);
        assert_eq!(found("uses.c", "sweep"), sweep);
        assert_eq!(found("uses.cpp", "of_the_wrapper").len(), 1);
        assert!(
            found("uses.c", "of_the_wrapper").is_empty(),
            "a C file does not see the headers of C++"
        );
    }

    #[test]
    fn headers_are_looked_for_where_the_compiler_says_it_does() {
        let held = tempfile::tempdir().expect("a directory");
        written_under(
            held.path(),
            &[("gcc/14/include/stddef.h", "\n"), ("include/stdio.h", "\n")],
        );
        let root = held.path().display();
        let said = format!(
            "ignoring nonexistent directory \"{root}/nowhere\"\n\
             #include \"...\" search starts here:\n\
             #include <...> search starts here:\n \
             {root}/gcc/14/include\n {root}/gcc/14/../../include\n {root}/nowhere\n\
             End of search list.\n {root}/gcc\n"
        );
        assert_eq!(
            include_directories_in(&said),
            [
                held.path().join("gcc/14/include"),
                held.path().join("include"),
            ]
        );
        assert!(include_directories_in("no such option\n").is_empty());
    }

    #[test]
    fn without_a_compiler_the_headers_of_another_c_library_are_left_alone() {
        let held = tempfile::tempdir().expect("a directory");
        let under = |platforms: &[&str]| {
            let system = held.path().join(platforms.join("+"));
            let mut files = vec![
                "usr/include/stdio.h".to_string(),
                "usr/include/c++/9/cstdlib".to_string(),
                "usr/include/c++/14/cstdlib".to_string(),
                "usr/include/c++/14/backward/hash_map".to_string(),
                "usr/lib/gcc/x86_64-linux-gnu/14/include/stddef.h".to_string(),
            ];
            for platform in platforms {
                files.push(format!("usr/include/{platform}/bits/types.h"));
                files.push(format!("usr/include/{platform}/sys/types.h"));
                files.push(format!("usr/include/{platform}/c++/14/bits/c++config.h"));
            }
            let files: Vec<(&str, &str)> = files.iter().map(|file| (file.as_str(), "\n")).collect();
            written_under(&system, &files);
            usual_include_directories(&system, "x86_64")
                .into_iter()
                .map(|directory| {
                    let inside = directory.strip_prefix(&system).expect("of this system");
                    inside.to_string_lossy().replace('\\', "/")
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            under(&["aarch64-linux-gnu", "x86_64-linux-gnu", "x86_64-linux-musl"]),
            [
                "usr/include/c++/14",
                "usr/include/x86_64-linux-gnu/c++/14",
                "usr/include/c++/14/backward",
                "usr/lib/gcc/x86_64-linux-gnu/14/include",
                "usr/include/x86_64-linux-gnu",
                "usr/include",
            ]
        );
        assert_eq!(
            under(&["x86_64-linux-musl"]),
            [
                "usr/include/c++/14",
                "usr/include/c++/14/backward",
                "usr/lib/gcc/x86_64-linux-gnu/14/include",
                "usr/include",
            ]
        );
    }

    #[test]
    fn a_java_name_is_found_in_the_archives_of_the_platform_and_of_a_library() {
        let machine = a_machine(&[
            (
                "project/pom.xml",
                "<project><version>2.0</version></project>\n",
            ),
            ("project/src/Uses.java", "class Uses {}\n"),
        ]);
        let held = machine.held.path();
        an_archive_at(
            &held.join("jdk/src.zip"),
            &[
                (
                    "java.base/java/util/Map.java",
                    "package java.util;\npublic interface Map {\n    interface Entry {}\n    \
                     int size();\n}\n",
                ),
                (
                    "java.base/java/util/HashMap.java",
                    "package java.util;\npublic class HashMap implements Map {}\n",
                ),
                (
                    "java.base/java/lang/String.java",
                    "package java.lang;\npublic class String {}\n",
                ),
                (
                    "java.base/java/lang/Error.java",
                    "package java.lang;\npublic class Error {\n    public Error() {}\n    \
                     public Error(String said) {}\n}\n",
                ),
            ],
        );
        for (version, lines) in [("1.0", ""), ("2.0", "\n\n")] {
            an_archive_at(
                &held.join(format!(
                    "maven/com/big/shelf/{version}/shelf-{version}-sources.jar"
                )),
                &[(
                    "com/big/shelf/Bin.java",
                    &format!("package com.big.shelf;\n{lines}public class Bin {{}}\n"),
                )],
            );
        }
        let found = |looked_for: LookedFor| {
            let found = machine.dependencies.find(
                &Asker {
                    root: held.join("project"),
                    path: "src/Uses.java".to_string(),
                    language: "java".to_string(),
                    include_roots: Vec::new(),
                },
                &looked_for,
            );
            found
                .into_iter()
                .map(|one| {
                    assert!(one.path.is_file(), "{:?} is unpacked", one.path);
                    (one.definition.path, one.definition.line)
                })
                .collect::<Vec<_>>()
        };
        let named = |from: &str, name: &str| found(LookedFor::Name(vec![abroad(from, name)]));
        assert_eq!(named("java.util", "Map"), at("java/util/Map.java", 2));
        assert_eq!(named("java.util.Map", "Entry"), at("java/util/Map.java", 3));
        assert_eq!(named("java.util", "String"), NOTHING);
        let made = |name: &str, given: usize| {
            found(LookedFor::Made(vec![abroad("java.lang", name)], given))
        };
        assert_eq!(made("Error", 1), at("java/lang/Error.java", 4));
        assert_eq!(
            made("String", 1),
            at("java/lang/String.java", 2),
            "a class that writes no constructor stands for the one it has"
        );
        assert_eq!(
            named("com.big.shelf", "Bin"),
            at("com/big/shelf/Bin.java", 4),
            "the version the build file writes"
        );
        assert_eq!(
            found(LookedFor::Member(MemberAbroad {
                of: vec![abroad("java.util", "HashMap")],
                name: Some("size".to_string()),
                called: true,
                given: None,
                on_a_value: true,
            })),
            at("java/util/Map.java", 4),
            "a member of what the class implements"
        );
    }

    #[test]
    fn what_was_asked_about_longest_ago_makes_room_for_the_rest() {
        let mut machine = a_machine(&[
            ("goroot/src/one/one.go", "package one\n\nfunc One() {}\n"),
            ("goroot/src/two/two.go", "package two\n\nfunc Two() {}\n"),
            ("project/uses.go", "package shop\n"),
        ]);
        machine.dependencies.most_kept = 1;
        assert_eq!(
            machine.named("uses.go", "one", "One"),
            at("goroot/src/one/one.go", 3)
        );
        let first = machine.stores();
        assert_eq!(first.len(), 1, "the one just read stays, whatever its size");
        assert_eq!(
            machine.named("uses.go", "two", "Two"),
            at("goroot/src/two/two.go", 3)
        );
        let second = machine.stores();
        assert_eq!(second.len(), 1, "{second:?}");
        assert_ne!(first, second);
        assert_eq!(
            machine.named("uses.go", "one", "One"),
            at("goroot/src/one/one.go", 3),
            "and what was dropped is read again when it is asked about"
        );
    }

    #[test]
    fn a_file_edited_where_files_may_be_is_read_again() {
        let machine = a_machine(&[
            (
                "project/vendor/a.b/shelf/shelf.go",
                "package shelf\n\nfunc Sweep() {}\n",
            ),
            (
                "near/shelf.go",
                "package near\n\nfunc Sweep() {}\n\nfunc Gone() {}\n",
            ),
            (
                "project/go.mod",
                "module example.com/shop\n\nreplace a.b/near => ../near\n",
            ),
            ("project/uses.go", "package shop\n"),
            ("library/std/Cargo.toml", "[package]\nname = \"std\"\n"),
            ("library/std/src/lib.rs", "pub fn sweep() {}\n"),
            ("project/src/lib.rs", "\n"),
        ]);
        let vendored = "project/vendor/a.b/shelf/shelf.go";
        let replaced = "near/shelf.go";
        let library = "library/std/src/lib.rs";
        for (asking, from, name, path, line) in [
            ("uses.go", "a.b/shelf", "Sweep", vendored, 3),
            ("uses.go", "a.b/near", "Sweep", replaced, 3),
            ("src/lib.rs", "std", "sweep", library, 1),
        ] {
            assert_eq!(machine.named(asking, from, name), at(path, line));
        }
        let stores = machine.stores();

        machine.write(vendored, "package shelf\n\n\n\nfunc Sweep() {}\n");
        machine.write(replaced, "package near\n\n\n\n\nfunc Sweep() {}\n");
        machine.write(library, "\npub fn sweep() {}\n");
        for (asking, from, name, path, line) in [
            ("uses.go", "a.b/shelf", "Sweep", vendored, 5),
            ("uses.go", "a.b/near", "Sweep", replaced, 6),
            ("src/lib.rs", "std", "sweep", library, 2),
        ] {
            assert_eq!(
                machine.named(asking, from, name),
                at(path, line),
                "{path} was edited in place"
            );
        }
        assert_eq!(machine.named("uses.go", "a.b/near", "Gone"), NOTHING);
        assert_eq!(
            machine.stores(),
            stores,
            "what is read again takes the place of what it was"
        );

        machine.write("near/more.go", "package near\n\nfunc More() {}\n");
        assert_eq!(
            machine.named("uses.go", "a.b/near", "More"),
            at("near/more.go", 3)
        );
        std::fs::remove_file(machine.held.path().join("near/more.go")).expect("removing it");
        assert_eq!(machine.named("uses.go", "a.b/near", "More"), NOTHING);
    }

    #[test]
    fn a_published_version_is_never_compared_with_the_disk() {
        let shelf = "modules/a.b/shelf@v1.0.0/shelf.go";
        let machine = a_machine(&[
            (shelf, "package shelf\n\nfunc Sweep() {}\n"),
            (
                "project/go.mod",
                "module example.com/shop\n\nrequire a.b/shelf v1.0.0\n",
            ),
            ("project/uses.go", "package shop\n"),
        ]);
        assert_eq!(machine.named("uses.go", "a.b/shelf", "Sweep"), at(shelf, 3));
        machine.write(shelf, "package shelf\n\n\n\nfunc Sweep() {}\n");
        assert_eq!(machine.named("uses.go", "a.b/shelf", "Sweep"), at(shelf, 3));
    }

    #[test]
    fn files_that_may_be_edited_are_not_looked_at_on_every_question() {
        let mut machine = a_machine(&[
            ("goroot/src/one/one.go", "package one\n\nfunc One() {}\n"),
            ("include/one.h", "int one(void);\n"),
            ("project/uses.go", "package shop\n"),
            ("project/uses.cpp", "\n"),
        ]);
        machine.dependencies.looked_at_again_after = Duration::from_secs(3600);
        let answers = |machine: &Machine| {
            [
                machine.named("uses.go", "one", "One"),
                machine.named("uses.cpp", "one.h", "one"),
            ]
        };
        let before = [at("goroot/src/one/one.go", 3), at("include/one.h", 1)];
        assert_eq!(answers(&machine), before);
        machine.write("goroot/src/one/one.go", "package one\n\n\nfunc One() {}\n");
        machine.write("include/one.h", "\nint one(void);\n");
        assert_eq!(answers(&machine), before);
        machine.dependencies.looked_at_again_after = Duration::ZERO;
        assert_eq!(
            answers(&machine),
            [at("goroot/src/one/one.go", 4), at("include/one.h", 2)]
        );
    }

    #[test]
    fn an_edited_header_is_read_again_and_followed_where_it_now_leads() {
        let machine = a_machine(&[
            ("include/shelf.h", "#include <near.h>\nint shelf(void);\n"),
            ("include/near.h", "int bin(void);\n"),
            ("include/far.h", "\n\nint bin(void);\n"),
            ("project/uses.cpp", "\n"),
        ]);
        assert_eq!(
            machine.named("uses.cpp", "shelf.h", "bin"),
            at("include/near.h", 1)
        );
        machine.write("include/near.h", "\nint bin(void);\n");
        assert_eq!(
            machine.named("uses.cpp", "shelf.h", "bin"),
            at("include/near.h", 2)
        );
        machine.write("include/shelf.h", "#include <far.h>\n\nint shelf(void);\n");
        assert_eq!(
            machine.named("uses.cpp", "shelf.h", "bin"),
            at("include/far.h", 3)
        );
        assert_eq!(
            machine.named("uses.cpp", "shelf.h", "shelf"),
            at("include/shelf.h", 3)
        );
    }

    #[test]
    fn headers_that_include_the_same_share_one_store_and_one_bound() {
        let padding = "// a line to take up room\n".repeat(40);
        let common = format!("{padding}int common(void);\n");
        let includes = |name: &str| format!("#include <common.h>\nint {name}(void);\n");
        let (one, two) = (includes("one"), includes("two"));
        let mut machine = a_machine(&[
            ("include/common.h", &common),
            ("include/one.h", &one),
            ("include/two.h", &two),
            ("project/uses.cpp", "\n"),
        ]);
        // Room for what both include once and not twice.
        machine.dependencies.most_source = (common.len() + one.len() + two.len()) as u64;
        let both = ["one.h", "two.h"];
        assert_eq!(machine.among_headers(&both, "nowhere"), NOTHING);
        assert_eq!(machine.stores().len(), 1);
        assert_eq!(
            machine.among_headers(&both, "two"),
            at("include/two.h", 2),
            "what the first one includes is not counted again for the second"
        );
        assert_eq!(
            machine.among_headers(&both, "common"),
            at("include/common.h", 41)
        );
    }

    #[test]
    fn a_header_read_for_somebody_else_is_no_answer_where_it_is_not_included() {
        let machine = a_machine(&[
            ("include/near.h", "struct bin { int near; };\n"),
            (
                "include/far.h",
                "struct bin { int far; };\nint only(void);\n",
            ),
            ("project/uses.cpp", "\n"),
        ]);
        assert_eq!(
            machine.named("uses.cpp", "far.h", "only"),
            at("include/far.h", 2)
        );
        assert_eq!(machine.named("uses.cpp", "near.h", "only"), NOTHING);
        assert_eq!(
            machine.named("uses.cpp", "near.h", "bin"),
            at("include/near.h", 1)
        );
        let members = |header: &str| {
            machine.found(
                "uses.cpp",
                LookedFor::Member(MemberAbroad {
                    of: vec![abroad(header, "bin")],
                    name: None,
                    called: false,
                    given: None,
                    on_a_value: true,
                }),
            )
        };
        assert_eq!(members("near.h"), at("include/near.h", 1));
        assert_eq!(members("far.h"), at("include/far.h", 1));
    }

    #[test]
    fn following_includes_stops_before_the_header_that_is_too_much() {
        let huge = format!("int huge(void);\n{}", "// filling\n".repeat(1000));
        let mut machine = a_machine(&[
            ("include/shelf.h", "#include <huge.h>\nint shelf(void);\n"),
            ("include/huge.h", &huge),
            ("include/later.h", "int later(void);\n"),
            ("project/uses.cpp", "\n"),
        ]);
        machine.dependencies.most_source = 1000;
        assert_eq!(
            machine.among_headers(&["shelf.h", "later.h"], "later"),
            NOTHING,
            "nor is anything followed after it"
        );
        let [store] = <[PathBuf; 1]>::try_from(machine.stores()).expect("one store");
        let read = Symbols::open_for_reading(&store)
            .expect("the store")
            .file_paths()
            .expect("the files in it");
        let read: Vec<&str> = read
            .iter()
            .filter_map(|path| path.rsplit('/').next())
            .collect();
        assert_eq!(read, ["shelf.h"], "the rest was never opened");
        assert_eq!(
            machine.among_headers(&["later.h"], "later"),
            at("include/later.h", 1)
        );
    }

    #[test]
    fn a_package_of_the_go_library_is_found_by_its_name_and_offers_what_it_exports() {
        let machine = a_machine(&[
            (
                "goroot/src/encoding/json/encode.go",
                "package json\n\nfunc Marshal(v any) ([]byte, error) { return nil, nil }\n\nfunc encode() {}\n\ntype Encoder struct{ Deep int }\n\nfunc (e *Encoder) Encode() {}\n",
            ),
            (
                "goroot/src/encoding/json/encode_test.go",
                "package json\n\nfunc TestMarshal() {}\n",
            ),
            ("goroot/src/math/rand/v2/rand.go", "package rand\n"),
            ("goroot/src/crypto/rand/rand.go", "package rand\n"),
            ("goroot/src/internal/json/json.go", "package json\n"),
            ("project/uses.go", "package shop\n"),
        ]);
        let dependencies = &machine.dependencies;
        assert_eq!(dependencies.of_the_go_library("json"), ["encoding/json"]);
        assert_eq!(
            dependencies.of_the_go_library("rand"),
            ["crypto/rand", "math/rand/v2"]
        );
        let asker = Asker {
            root: machine.held.path().join("project"),
            path: "uses.go".to_string(),
            language: "go".to_string(),
            include_roots: Vec::new(),
        };
        let mut offered: Vec<String> = dependencies
            .find(
                &asker,
                &LookedFor::AllOfAGoPackage("encoding/json".to_string()),
            )
            .into_iter()
            .map(|one| one.definition.name)
            .collect();
        offered.sort();
        assert_eq!(offered, ["Encoder", "Marshal"]);
    }

    #[test]
    fn nobody_waits_for_a_package_of_somebody_else() {
        let machine = a_machine(&[
            ("goroot/src/one/one.go", "package one\n\nfunc One() {}\n"),
            ("goroot/src/two/two.go", "package two\n\nfunc Two() {}\n"),
            ("project/uses.go", "package shop\n"),
        ]);
        let asker = Asker {
            root: machine.held.path().join("project"),
            path: "uses.go".to_string(),
            language: "go".to_string(),
            include_roots: Vec::new(),
        };
        let one = machine
            .dependencies
            .go_package(&asker, "one")
            .expect("the directory is there");
        let reading = machine.dependencies.reading_of(&one.key());
        let somebody_reads_it = unpoisoned(&reading);
        std::thread::scope(|scope| {
            let (answered, answer) = std::sync::mpsc::channel();
            let dependencies = &machine.dependencies;
            let asker = &asker;
            scope.spawn(move || {
                let found = dependencies.find(asker, &LookedFor::Name(vec![abroad("two", "Two")]));
                answered.send(found.len()).expect("somebody is waiting");
            });
            let answered = answer.recv_timeout(Duration::from_secs(60));
            drop(somebody_reads_it);
            assert_eq!(answered, Ok(1));
        });
    }

    #[test]
    fn a_package_with_nothing_in_it_is_not_read_over_and_over() {
        let machine = a_machine(&[
            ("goroot/src/empty/notes.txt", "nothing\n"),
            ("project/uses.go", "package shop\n"),
        ]);
        assert_eq!(machine.named("uses.go", "empty", "One"), NOTHING);
        written_under(
            machine.held.path(),
            &[(
                "goroot/src/empty/one.go",
                "package empty\n\nfunc One() {}\n",
            )],
        );
        let package = machine
            .dependencies
            .go_package(
                &Asker {
                    root: machine.held.path().join("project"),
                    path: "uses.go".to_string(),
                    language: "go".to_string(),
                    include_roots: Vec::new(),
                },
                "empty",
            )
            .expect("the directory is there");
        unpoisoned(&machine.dependencies.refused).insert(package.key(), Instant::now());
        assert_eq!(machine.named("uses.go", "empty", "One"), NOTHING);
        unpoisoned(&machine.dependencies.refused).clear();
        assert_eq!(
            machine.named("uses.go", "empty", "One"),
            at("goroot/src/empty/one.go", 3)
        );
    }
}
