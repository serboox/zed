use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use collections::{HashMap, HashSet};
use project::project_checks::CheckScope;

/// What `go list` is asked to print for each package: its import path, its
/// directory, what it imports, and what its tests import on top of that.
pub const LISTED: &str = "{{.ImportPath}}\t{{.Dir}}\t{{join .Imports \" \"}}\t{{join .TestImports \" \"}} {{join .XTestImports \" \"}}";

/// Windows allows 32,767 characters in one command line.
const LONGEST_LIST_OF_PACKAGES: usize = 24_000;

/// The packages of a module and which of them import which.
#[derive(Default)]
pub struct Packages {
    by_import_path: HashMap<String, Package>,
}

struct Package {
    directory: PathBuf,
    imports: Vec<String>,
    imported_by_tests: Vec<String>,
}

impl Packages {
    pub fn read(listed: &str) -> Self {
        let by_import_path = listed
            .lines()
            .filter_map(|line| {
                let mut fields = line.split('\t');
                let import_path = fields.next()?.to_string();
                let directory = PathBuf::from(fields.next()?);
                let mut names = || {
                    Some(
                        fields
                            .next()?
                            .split_whitespace()
                            .map(str::to_string)
                            .collect(),
                    )
                };
                let package = Package {
                    directory,
                    imports: names()?,
                    imported_by_tests: names()?,
                };
                Some((import_path, package))
            })
            .collect();
        Self { by_import_path }
    }

    /// The packages of the changed files and everything that depends on them,
    /// or nothing where only the whole module will do.
    ///
    /// No package outside this list can build differently after the change, so
    /// a check of the list is as good as a check of the module.
    pub fn to_check(&self, scope: &CheckScope) -> Option<BTreeSet<&str>> {
        let CheckScope::ChangedFiles(files) = scope else {
            return None;
        };
        let mut changed = BTreeSet::new();
        for file in files {
            changed.insert(self.in_directory(file.parent()?)?);
        }
        let to_check = self.with_dependents(changed);
        let length: usize = to_check.iter().map(|name| name.len() + 1).sum();
        (to_check.len() < self.by_import_path.len() && length <= LONGEST_LIST_OF_PACKAGES)
            .then_some(to_check)
    }

    fn in_directory(&self, directory: &Path) -> Option<&str> {
        self.by_import_path
            .iter()
            .find(|(_, package)| package.directory == directory)
            .map(|(import_path, _)| import_path.as_str())
    }

    fn with_dependents<'a>(&'a self, packages: BTreeSet<&'a str>) -> BTreeSet<&'a str> {
        let mut importers: HashMap<&str, Vec<&str>> = HashMap::default();
        for (importer, package) in &self.by_import_path {
            for imported in &package.imports {
                importers.entry(imported).or_default().push(importer);
            }
        }
        let mut found = packages.clone();
        let mut to_visit: Vec<&str> = packages.into_iter().collect();
        while let Some(package) = to_visit.pop() {
            for importer in importers.get(package).into_iter().flatten().copied() {
                if found.insert(importer) {
                    to_visit.push(importer);
                }
            }
        }
        // Nothing imports a test, so these add no dependents of their own.
        let by_tests: Vec<&str> = self
            .by_import_path
            .iter()
            .filter(|(_, package)| {
                package
                    .imported_by_tests
                    .iter()
                    .any(|imported| found.contains(imported.as_str()))
            })
            .map(|(import_path, _)| import_path.as_str())
            .collect();
        found.extend(by_tests);
        found
    }

    /// The directories whose files this run says nothing about: those it was
    /// not asked to check, and those that import a package that did not
    /// compile, which `go` leaves unbuilt without a word.
    pub fn not_answered_for(
        &self,
        checked: Option<&BTreeSet<&str>>,
        broken: &HashSet<&Path>,
    ) -> HashSet<PathBuf> {
        let broken: BTreeSet<&str> = broken
            .iter()
            .filter_map(|directory| self.in_directory(directory))
            .collect();
        let not_built = self.with_dependents(broken.clone());
        self.by_import_path
            .iter()
            .filter(|(import_path, _)| {
                let import_path = import_path.as_str();
                checked.is_some_and(|checked| !checked.contains(import_path))
                    || (not_built.contains(import_path) && !broken.contains(import_path))
            })
            .map(|(_, package)| package.directory.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `app` imports `store`, `store` imports `base`, the tests of `tool`
    /// import `store`, and `alone` imports nothing of the module.
    const MODULE: &str = "m/app\t/m/app\tfmt m/store\t \n\
        m/store\t/m/store\tm/base\t \n\
        m/base\t/m/base\terrors\ttesting \n\
        m/tool\t/m/tool\t\t m/store\n\
        m/alone\t/m/alone\tfmt\t \n";

    fn scope(files: &[&str]) -> CheckScope {
        CheckScope::ChangedFiles(files.iter().map(PathBuf::from).collect())
    }

    #[test]
    fn a_save_checks_the_package_and_everything_that_depends_on_it() {
        let packages = Packages::read(MODULE);
        assert_eq!(
            packages.to_check(&scope(&["/m/store/store.go"])),
            Some(BTreeSet::from(["m/app", "m/store", "m/tool"]))
        );
        assert_eq!(
            packages.to_check(&scope(&["/m/base/base.go"])),
            Some(BTreeSet::from(["m/app", "m/base", "m/store", "m/tool"]))
        );
        assert_eq!(
            packages.to_check(&scope(&["/m/alone/alone.go"])),
            Some(BTreeSet::from(["m/alone"]))
        );
    }

    #[test]
    fn the_whole_module_is_checked_where_the_package_is_not_known() {
        let packages = Packages::read(MODULE);
        assert_eq!(packages.to_check(&CheckScope::Whole), None);
        assert_eq!(packages.to_check(&scope(&["/elsewhere/main.go"])), None);
        assert_eq!(
            Packages::default().to_check(&scope(&["/m/app/main.go"])),
            None
        );
    }

    #[test]
    fn a_package_that_imports_a_broken_one_is_not_answered_for() {
        let packages = Packages::read(MODULE);
        assert_eq!(
            packages.not_answered_for(None, &HashSet::from_iter([Path::new("/m/store")])),
            HashSet::from_iter([PathBuf::from("/m/app"), PathBuf::from("/m/tool")])
        );
        assert_eq!(
            packages.not_answered_for(None, &HashSet::default()),
            HashSet::default()
        );
        let checked = BTreeSet::from(["m/app", "m/store", "m/tool"]);
        assert_eq!(
            packages.not_answered_for(Some(&checked), &HashSet::default()),
            HashSet::from_iter([PathBuf::from("/m/base"), PathBuf::from("/m/alone")])
        );
    }
}
