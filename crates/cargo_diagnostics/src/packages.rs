use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use project::project_checks::CheckScope;
use serde::Deserialize;

/// Past this many packages a list of them saves little over the whole
/// workspace, and on Windows it nears the longest command line allowed.
const MOST_PACKAGES_NAMED: usize = 100;

/// Up to this many packages that depend on the changed ones are checked with
/// them. More of them are what makes a save in a large workspace cost minutes,
/// so there they wait for the next whole check.
const MOST_DEPENDENTS_CHECKED: usize = 12;

/// The packages of a workspace, as `cargo metadata --no-deps` lists them.
#[derive(Deserialize)]
pub struct Packages {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    manifest_path: PathBuf,
    #[serde(default)]
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    /// Only a dependency that lives in the workspace or beside it has one.
    #[serde(default)]
    path: Option<PathBuf>,
}

impl Package {
    fn directory(&self) -> Option<&Path> {
        self.manifest_path.parent()
    }
}

impl Packages {
    pub fn read(metadata: &[u8]) -> Result<Self> {
        serde_json::from_slice(metadata).context("cargo's metadata is not readable")
    }

    /// The names of the packages to check, or nothing where only the whole
    /// workspace will do.
    ///
    /// `reporting` are the directories of the packages with diagnostics on
    /// screen. They are checked along with the changed ones, because an edit
    /// in one package is what usually fixes an error in another, and a
    /// diagnostic that is gone must not stay up.
    pub fn to_check(
        &self,
        scope: &CheckScope,
        reporting: &HashSet<PathBuf>,
    ) -> Option<BTreeSet<&str>> {
        let CheckScope::ChangedFiles(files) = scope else {
            return None;
        };
        let mut names = BTreeSet::new();
        for file in files {
            names.insert(self.owner_of(file)?.name.as_str());
        }
        let dependents = self.dependents_of(&names);
        if dependents.len() <= MOST_DEPENDENTS_CHECKED {
            names.extend(dependents);
        }
        names.extend(
            self.packages
                .iter()
                .filter(|package| {
                    package
                        .directory()
                        .is_some_and(|directory| reporting.contains(directory))
                })
                .map(|package| package.name.as_str()),
        );
        (names.len() <= MOST_PACKAGES_NAMED).then_some(names)
    }

    /// The packages that use these ones, directly or through one another.
    fn dependents_of<'a>(&'a self, names: &BTreeSet<&'a str>) -> BTreeSet<&'a str> {
        let mut found = names.clone();
        loop {
            let directories: HashSet<&Path> = self
                .packages
                .iter()
                .filter(|package| found.contains(package.name.as_str()))
                .filter_map(Package::directory)
                .collect();
            let known = found.len();
            found.extend(
                self.packages
                    .iter()
                    .filter(|package| {
                        package.dependencies.iter().any(|dependency| {
                            dependency
                                .path
                                .as_deref()
                                .is_some_and(|path| directories.contains(path))
                        })
                    })
                    .map(|package| package.name.as_str()),
            );
            if found.len() == known {
                return found.difference(names).copied().collect();
            }
        }
    }

    /// Whether the run reached every package it was asked for: those named, or
    /// all of them. The rest are still owed a check.
    pub fn were_all_checked(&self, asked_for: Option<&BTreeSet<&str>>, checked: &Checked) -> bool {
        self.packages
            .iter()
            .filter(|package| asked_for.is_none_or(|names| names.contains(package.name.as_str())))
            .all(|package| checked.covers(package.directory()))
    }

    /// The innermost package that holds the file: one package may sit inside
    /// the directory of another.
    fn owner_of(&self, file: &Path) -> Option<&Package> {
        self.packages
            .iter()
            .filter_map(|package| Some((package.directory()?, package)))
            .filter(|(directory, _)| file.starts_with(directory))
            .max_by_key(|(directory, _)| directory.components().count())
            .map(|(_, package)| package)
    }
}

/// The packages a check said anything about. An error in one package keeps
/// cargo from reaching the ones that depend on it, so the packages asked for
/// are not always the packages checked.
#[derive(Debug, PartialEq, Eq)]
pub enum Checked {
    Everything,
    Packages(HashSet<PathBuf>),
}

impl Checked {
    pub fn covers(&self, package: Option<&Path>) -> bool {
        match (self, package) {
            (Self::Everything, _) | (_, None) => true,
            (Self::Packages(packages), Some(package)) => packages.contains(package),
        }
    }
}

#[derive(Deserialize)]
struct Line {
    reason: String,
    #[serde(default)]
    manifest_path: Option<PathBuf>,
    #[serde(default)]
    success: Option<bool>,
}

/// Which packages this output is an answer for, or nothing where cargo did not
/// get as far as building: a manifest it cannot read, a package it does not
/// know.
pub fn what_was_checked(output: &str, whole_workspace: bool) -> Option<Checked> {
    let mut packages = HashSet::new();
    let mut succeeded = None;
    for line in output.lines() {
        let Ok(line) = serde_json::from_str::<Line>(line) else {
            continue;
        };
        match line.reason.as_str() {
            "build-finished" => succeeded = line.success,
            "compiler-artifact" | "compiler-message" => packages.extend(
                line.manifest_path
                    .as_deref()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf),
            ),
            _ => {}
        }
    }
    if succeeded? && whole_workspace {
        return Some(Checked::Everything);
    }
    Some(Checked::Packages(packages))
}

#[cfg(test)]
mod tests {
    use super::*;

    const METADATA: &str = r#"{"packages": [
        {"name": "root", "manifest_path": "/w/Cargo.toml"},
        {"name": "app", "manifest_path": "/w/crates/app/Cargo.toml"},
        {"name": "base", "manifest_path": "/w/crates/base/Cargo.toml"}
    ]}"#;

    fn scope(files: &[&str]) -> CheckScope {
        CheckScope::ChangedFiles(files.iter().map(PathBuf::from).collect())
    }

    fn names<const N: usize>(names: [&str; N]) -> Option<BTreeSet<&str>> {
        Some(BTreeSet::from(names))
    }

    #[test]
    fn a_save_checks_the_package_of_the_file_and_the_ones_with_diagnostics() {
        let packages = Packages::read(METADATA.as_bytes()).unwrap();
        let nothing = HashSet::new();
        let saved = scope(&["/w/crates/base/src/base.rs"]);
        assert_eq!(packages.to_check(&saved, &nothing), names(["base"]));
        assert_eq!(
            packages.to_check(&scope(&["/w/src/main.rs"]), &nothing),
            names(["root"])
        );
        assert_eq!(
            packages.to_check(&saved, &HashSet::from([PathBuf::from("/w/crates/app")])),
            names(["app", "base"]),
            "an error on screen in `app` may be what this save fixed"
        );
    }

    /// `count` packages, each using the one before it.
    fn a_chain_of(count: usize) -> Packages {
        let packages = (0..count)
            .map(|number| {
                let dependencies = match number.checked_sub(1) {
                    Some(used) => format!(
                        r#"{{"name": "p{used}", "path": "/w/p{used}"}}, {{"name": "serde"}}"#
                    ),
                    None => String::new(),
                };
                format!(
                    r#"{{"name": "p{number}", "manifest_path": "/w/p{number}/Cargo.toml",
                        "dependencies": [{dependencies}]}}"#
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        Packages::read(format!(r#"{{"packages": [{packages}]}}"#).as_bytes()).unwrap()
    }

    #[test]
    fn a_save_also_checks_what_depends_on_the_package_unless_that_is_a_lot() {
        let nothing = HashSet::new();
        let few = a_chain_of(4);
        assert_eq!(
            few.to_check(&scope(&["/w/p1/src/lib.rs"]), &nothing),
            names(["p1", "p2", "p3"])
        );
        let many = a_chain_of(MOST_DEPENDENTS_CHECKED + 2);
        assert_eq!(
            many.to_check(&scope(&["/w/p0/src/lib.rs"]), &nothing),
            names(["p0"])
        );
        assert_eq!(
            many.to_check(&scope(&["/w/p1/src/lib.rs"]), &nothing)
                .map(|names| names.len()),
            Some(MOST_DEPENDENTS_CHECKED + 1)
        );
    }

    #[test]
    fn the_whole_workspace_is_checked_where_the_package_is_not_known() {
        let packages = Packages::read(METADATA.as_bytes()).unwrap();
        let nothing = HashSet::new();
        assert_eq!(packages.to_check(&CheckScope::Whole, &nothing), None);
        assert_eq!(
            packages.to_check(&scope(&["/elsewhere/lib.rs"]), &nothing),
            None
        );
    }

    #[test]
    fn a_package_the_build_did_not_reach_is_not_counted_as_checked() {
        let output = r#"{"reason":"compiler-message","manifest_path":"/w/crates/base/Cargo.toml"}
{"reason":"build-finished","success":false}"#;
        let checked = what_was_checked(output, true).unwrap();
        assert!(checked.covers(Some(Path::new("/w/crates/base"))));
        assert!(!checked.covers(Some(Path::new("/w/crates/app"))));

        let output = r#"{"reason":"build-finished","success":true}"#;
        assert_eq!(what_was_checked(output, true), Some(Checked::Everything));
        assert_eq!(
            what_was_checked(output, false),
            Some(Checked::Packages(HashSet::new()))
        );
    }

    #[test]
    fn a_check_that_stopped_early_still_owes_the_packages_it_did_not_reach() {
        let packages = Packages::read(METADATA.as_bytes()).unwrap();
        let checked = Checked::Packages(HashSet::from([PathBuf::from("/w/crates/base")]));
        assert!(packages.were_all_checked(names(["base"]).as_ref(), &checked));
        assert!(!packages.were_all_checked(names(["app", "base"]).as_ref(), &checked));
        assert!(!packages.were_all_checked(None, &checked));
        assert!(packages.were_all_checked(None, &Checked::Everything));
    }

    #[test]
    fn an_output_with_no_build_in_it_is_not_an_answer() {
        assert_eq!(what_was_checked("", true), None);
    }
}
