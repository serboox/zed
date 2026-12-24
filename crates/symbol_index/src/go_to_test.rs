use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use editor::{Editor, SelectionEffects};
use fs::CreateOptions;
use fuzzy::{StringMatch, StringMatchCandidate, match_strings};
use gpui::{
    Action as _, AnyElement, App, AppContext as _, Context, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, Render, SharedString, Task, WeakEntity, Window,
};
use language::language_settings::LanguageSettings;
use language::{Buffer, Point, ToPoint as _};
use picker::{Picker, PickerDelegate};
use project::{Project, ProjectPath, WorktreeId};
use semantic_index::symbols::Symbols;
use semantic_index::tests_of::{
    self, ReadFile, Subject, Tells, Test, counterparts, is_a_test_file, nearness,
};
use text::LineEnding;
use ui::{Button, HighlightedLabel, KeyBinding, ListItem, ListItemSpacing, cyberpunk, prelude::*};
use util::ResultExt as _;
use util::rel_path::RelPath;
use workspace::item::ItemHandle;
use workspace::notifications::{DetachAndPromptErr as _, NotificationId};
use workspace::{ModalView, Toast, Workspace};
use zed_actions::editor::GoToTest;

use crate::implement_interface::Written;
use crate::index_semantics::{LONGEST_TEXT_READ_FOR_ITS_SCOPES, language_of, path_of};
use crate::the_import_line::directory_of;
use crate::writing_a_test::{Among, NewTest, Tested, new_test};

/// How many files are read for one question, besides those that belong together by name.
const MOST_FILES: usize = 40;

/// How many declarations of one name are looked through for the file a test is about.
const MOST_DECLARATIONS: usize = 16;

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(go_to_test);
    })
    .detach();
}

/// A question about one place of a file, with all it takes to answer it away from the
/// foreground thread.
struct Asked {
    kept_at: PathBuf,
    root: PathBuf,
    worktree_id: WorktreeId,
    language: String,
    path: String,
    at: usize,
    indentation: String,
    /// The text of this file, and of those that are not saved.
    open: HashMap<String, String>,
}

/// One line of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Row {
    /// A test, or something that a test is about.
    Place {
        name: String,
        within: String,
        path: String,
        at: Point,
    },
    File {
        path: String,
    },
    /// A test that is not there yet.
    Write {
        name: String,
        path: String,
        is_a_new_file: bool,
    },
}

struct Answer {
    /// What was asked about: `Till.Put`, or a test.
    about: Option<String>,
    is_from_a_test: bool,
    subject: Option<Subject>,
    rows: Vec<Row>,
    /// The first row is what was meant, without a doubt.
    is_plain: bool,
}

struct Found {
    tells: Tells,
    belongs: bool,
    row: Row,
}

impl Asked {
    fn about(
        project: &Entity<Project>,
        buffer: &Entity<Buffer>,
        at: impl language::ToOffset,
        cx: &App,
    ) -> Result<Self, &'static str> {
        const NOT_KNOWN: &str = "Tests are looked for in files of C, C++, Go, Java, Python, Rust, \
                                 TypeScript and JavaScript that belong to a project.";
        let index = crate::of_project(project, cx).ok_or(NOT_KNOWN)?;
        let index = index.read(cx);
        let language = language_of(index, buffer, cx)
            .filter(|language| tests_of::are_known_for(language))
            .ok_or(NOT_KNOWN)?;
        let worktree_id = index.worktree_id.ok_or(NOT_KNOWN)?;
        let is_of_the_worktree = |buffer: &Entity<Buffer>| {
            buffer
                .read(cx)
                .file()
                .is_some_and(|file| file.worktree_id(cx) == worktree_id)
        };
        let path = path_of(buffer, cx)
            .filter(|_| is_of_the_worktree(buffer))
            .ok_or(NOT_KNOWN)?;
        let snapshot = buffer.read(cx).snapshot();
        if snapshot.len() > LONGEST_TEXT_READ_FOR_ITS_SCOPES {
            return Err("This file is too long to look for its tests.");
        }
        let kept_at = index
            .kept_at
            .clone()
            .filter(|_| index.catalogue.is_some())
            .ok_or("The names of the project are still being read. Try again in a moment.")?;
        let settings = LanguageSettings::for_buffer(buffer.read(cx), cx);
        let indentation = match settings.hard_tabs {
            true => "\t".to_string(),
            false => " ".repeat(settings.tab_size.get() as usize),
        };
        let open = project
            .read(cx)
            .opened_buffers(cx)
            .into_iter()
            .filter(|one| one == buffer || one.read(cx).is_dirty() && is_of_the_worktree(one))
            .filter_map(|one| Some((path_of(&one, cx)?, one.read(cx).text())))
            .collect();
        Ok(Self {
            kept_at,
            root: index.root.clone(),
            worktree_id,
            language,
            path,
            at: at.to_offset(&snapshot),
            indentation,
            open,
        })
    }

    fn read(&self, path: &str) -> Option<String> {
        if let Some(text) = self.open.get(path) {
            return Some(text.clone());
        }
        let mut text = std::fs::read_to_string(self.root.join(path)).ok()?;
        LineEnding::normalize(&mut text);
        Some(text)
    }

    fn file(&self, path: &str) -> Option<ReadFile> {
        let text = self
            .read(path)
            .filter(|text| text.len() <= LONGEST_TEXT_READ_FOR_ITS_SCOPES)?;
        ReadFile::of(&self.language, text).log_err()
    }

    fn here(&self) -> Result<ReadFile> {
        self.file(&self.path)
            .with_context(|| format!("reading {}", self.path))
    }

    fn answer(&self) -> Result<Answer> {
        let store = Symbols::open_for_reading(&self.kept_at)?;
        let files = store.file_paths()?;
        let here = self.here()?;
        match is_a_test_file(&self.language, &self.path) || here.is_among_tests(self.at) {
            true => self.code_of(&here, &store, &files),
            false => self.tests_of(&here, &store, &files),
        }
    }

    fn place(&self, file: &ReadFile, path: &str, name: String, within: String, at: usize) -> Row {
        let before = file.text().get(..at).unwrap_or_default();
        let line = before.rfind('\n').map_or(0, |end| end + 1);
        Row::Place {
            name,
            within,
            path: path.to_string(),
            at: Point::new(before.matches('\n').count() as u32, (at - line) as u32),
        }
    }

    fn place_of_a_test(&self, file: &ReadFile, path: &str, test: Test) -> Row {
        // `mod tests` says nothing that the list does not say already.
        let within: Vec<String> = test
            .within
            .into_iter()
            .filter(|one| !matches!(one.as_str(), "tests" | "test"))
            .collect();
        self.place(file, path, test.name, within.join(" › "), test.at.start)
    }

    fn counterparts(&self, files: &[String]) -> Vec<String> {
        counterparts(&self.language, &self.path, files.iter().map(String::as_str))
            .into_iter()
            .map(str::to_string)
            .collect()
    }

    fn nearest(&self, files: impl IntoIterator<Item = String>) -> Vec<String> {
        let mut files: Vec<String> = files.into_iter().collect();
        files.sort_by_cached_key(|one| (Reverse(nearness(&self.path, one)), one.clone()));
        files.truncate(MOST_FILES);
        files
    }

    fn tests_of(&self, here: &ReadFile, store: &Symbols, files: &[String]) -> Result<Answer> {
        let has_its_own = self.language == "rust";
        let belonging = self.counterparts(files);
        let to_the_files = || belonging.iter().cloned().map(|path| Row::File { path });
        let Some(subject) = here.subject_at(self.at) else {
            let first = here.tests().into_iter().next().filter(|_| has_its_own);
            let rows: Vec<Row> = match first {
                Some(first) => vec![self.place_of_a_test(here, &self.path, first)],
                None => to_the_files().collect(),
            };
            return Ok(Answer {
                about: None,
                is_from_a_test: false,
                subject: None,
                is_plain: rows.len() == 1,
                rows,
            });
        };

        let mentioning = self.files_of_tests_with(store, &subject)?;
        let mentioning = self.nearest(
            mentioning
                .into_iter()
                .filter(|path| !belonging.contains(path) && *path != self.path),
        );
        let looked_in = has_its_own
            .then(|| self.path.clone())
            .into_iter()
            .chain(belonging.iter().cloned())
            .map(|path| (true, path))
            .chain(mentioning.into_iter().map(|path| (false, path)));
        let subjects = here.subjects();
        let mut found = Vec::new();
        for (belongs, path) in looked_in {
            let Some(file) = self.file(&path) else {
                continue;
            };
            for test in file.tests() {
                let used = file.names_in(test.whole.clone());
                let Some(mut tells) = test.tells(&used, &subject) else {
                    continue;
                };
                // `TestOpenAll` is not a test of `open` where there is an `openAll`.
                if let Tells::IsNamedAfterIt(words) = tells
                    && !subject.is_a_type
                    && subjects.iter().any(|other| {
                        matches!(
                            test.tells(&used, other),
                            Some(Tells::IsNamedAfterIt(more)) if more > words
                        )
                    })
                {
                    if !used.contains(subject.name.as_str()) {
                        continue;
                    }
                    tells = Tells::UsesIt;
                }
                found.push(Found {
                    tells,
                    belongs,
                    row: self.place_of_a_test(&file, &path, test),
                });
            }
        }
        let is_plain = is_plain(&mut found, |tells| {
            matches!(tells, Tells::IsNamedAfterIt(_))
        });
        let has_one_of_its_own = found
            .first()
            .is_some_and(|first| matches!(first.tells, Tells::IsNamedAfterIt(_)));
        let mut rows: Vec<Row> = found.into_iter().map(|one| one.row).collect();
        if rows.is_empty() {
            rows.extend(to_the_files());
        }
        if !is_plain
            && !has_one_of_its_own
            && let Some(test) = self.new_test(here, &subject, files)
        {
            rows.push(Row::Write {
                name: test.name,
                path: test.path,
                is_a_new_file: test.is_a_new_file,
            });
        }
        let is_plain =
            is_plain || rows.len() == 1 && !matches!(rows.first(), Some(Row::Write { .. }));
        Ok(Answer {
            about: Some(subject.written()),
            is_from_a_test: false,
            subject: Some(subject),
            rows,
            is_plain,
        })
    }

    /// The files of tests in which the subject is written, whatever it means there.
    fn files_of_tests_with(&self, store: &Symbols, subject: &Subject) -> Result<BTreeSet<String>> {
        let with = |name: &str| -> Result<BTreeSet<String>> {
            Ok(store
                .occurrences_named(&self.language, name)?
                .into_iter()
                .map(|(path, _)| path)
                .filter(|path| is_a_test_file(&self.language, path))
                .collect())
        };
        let mut found = with(&subject.name)?;
        if let Some(owner) = &subject.owner {
            // A method is one of many with its name, and the type says which.
            let with_the_owner = with(owner)?;
            let directory = directory_of(&self.path);
            found.retain(|path| {
                with_the_owner.contains(path)
                    || self.language == "go" && directory_of(path) == directory
            });
        }
        Ok(found)
    }

    fn new_test(&self, here: &ReadFile, subject: &Subject, files: &[String]) -> Option<NewTest> {
        self.new_test_with(here, subject, files, &|path| self.read(path))
    }

    fn new_test_with(
        &self,
        here: &ReadFile,
        subject: &Subject,
        files: &[String],
        read: &dyn Fn(&str) -> Option<String>,
    ) -> Option<NewTest> {
        let among = Among {
            root: &self.root,
            files,
            read,
        };
        let tested = Tested {
            path: &self.path,
            code: here,
            subject,
            indentation: &self.indentation,
        };
        new_test(&among, &tested)
    }

    /// The same test, for the text that its file has in the editor by now.
    fn written_into(&self, subject: &Subject, text: Option<(&str, String)>) -> Result<NewTest> {
        let store = Symbols::open_for_reading(&self.kept_at)?;
        let files = store.file_paths()?;
        let here = self.here()?;
        self.new_test_with(&here, subject, &files, &|path| match &text {
            Some((of, text)) if path == *of => Some(text.clone()),
            _ => self.read(path),
        })
        .with_context(|| format!("there is no place for a test of {}", subject.written()))
    }

    fn code_of(&self, here: &ReadFile, store: &Symbols, files: &[String]) -> Result<Answer> {
        let is_in_the_code = !is_a_test_file(&self.language, &self.path);
        let belonging = match is_in_the_code {
            true => vec![self.path.clone()],
            false => self.counterparts(files),
        };
        let to_the_files = || -> Vec<Row> {
            let files = belonging.iter().filter(|path| **path != self.path);
            files.cloned().map(|path| Row::File { path }).collect()
        };
        let test = here.test_at(self.at);
        let Some(test) = test else {
            let rows = to_the_files();
            return Ok(Answer {
                about: None,
                is_from_a_test: true,
                subject: None,
                is_plain: rows.len() == 1,
                rows,
            });
        };

        let used = here.names_in(test.whole.clone());
        let mut found = self.declared_for(&test, &used, true, &belonging);
        if found.is_empty() {
            let used = here.names_used_through_helpers(&test);
            found = self.declared_for(&test, &used, true, &belonging);
        }
        let is_named = found
            .iter()
            .any(|one| matches!(one.tells, Tells::IsNamedAfterIt(_)));
        if found.is_empty() || self.language == "go" && !is_named {
            let declaring = self.files_that_declare(store, &used, &belonging)?;
            found.extend(self.declared_for(&test, &used, false, &declaring));
        }
        let plainest = found.iter().map(|one| one.tells).max();
        let is_plain = is_plain(&mut found, |tells| {
            matches!(tells, Tells::IsNamedAfterIt(_)) && Some(tells) == plainest
        });
        let mut rows: Vec<Row> = found.into_iter().map(|one| one.row).collect();
        if rows.is_empty() {
            rows = to_the_files();
        }
        Ok(Answer {
            about: Some(test.name),
            is_from_a_test: true,
            subject: None,
            is_plain: is_plain || rows.len() == 1,
            rows,
        })
    }

    /// What some files declare that the test is about, each of it once.
    fn declared_for(
        &self,
        test: &Test,
        used: &HashSet<&str>,
        belongs: bool,
        files: &[String],
    ) -> Vec<Found> {
        let mut found = Vec::new();
        for path in files {
            let Some(file) = self.file(path) else {
                continue;
            };
            let mut seen = HashSet::new();
            for subject in file.subjects() {
                let Some(tells) = test.tells(used, &subject) else {
                    continue;
                };
                let is_only_called_alike = !belongs && !used.contains(subject.name.as_str());
                if is_only_called_alike || !seen.insert(subject.written()) {
                    continue;
                }
                let at = subject.at.start;
                let row = self.place(&file, path, subject.written(), String::new(), at);
                found.push(Found {
                    tells,
                    belongs,
                    row,
                });
            }
        }
        found
    }

    /// The files of code that declare what a test uses, where a name says which one: in Go
    /// those of the package, elsewhere the only one there is.
    fn files_that_declare(
        &self,
        store: &Symbols,
        used: &HashSet<&str>,
        known: &[String],
    ) -> Result<Vec<String>> {
        let directory = directory_of(&self.path);
        let mut found = BTreeSet::new();
        for name in used {
            let mut declaring: BTreeSet<String> = store
                .every_declaration(&self.language, name, MOST_DECLARATIONS)?
                .into_iter()
                .map(|declared| declared.path)
                .filter(|path| !is_a_test_file(&self.language, path))
                .collect();
            if self.language == "go" {
                declaring.retain(|path| directory_of(path) == directory);
            } else if declaring.len() > 1 {
                continue;
            }
            found.extend(declaring);
        }
        Ok(self.nearest(found.into_iter().filter(|path| !known.contains(path))))
    }

    fn project_path(&self, path: &str) -> Result<ProjectPath> {
        Ok(ProjectPath {
            worktree_id: self.worktree_id,
            path: RelPath::from_unix_str(path)?.into_arc(),
        })
    }
}

/// Puts the plainest first and tells whether there is one that needs no choosing.
fn is_plain(found: &mut [Found], is_the_one: impl Fn(Tells) -> bool) -> bool {
    found.sort_by_key(|one| (Reverse(one.tells), Reverse(one.belongs)));
    let certain = found.iter().filter(|one| is_the_one(one.tells)).count();
    certain == 1 || certain == 0 && found.len() == 1
}

impl Answer {
    fn why_there_is_nothing(&self) -> String {
        match (&self.about, self.is_from_a_test) {
            (Some(about), false) => format!("No tests of `{about}` were found."),
            (None, false) => "This file has no tests yet. Put the cursor on a function or a type \
                              to write one."
                .to_string(),
            (Some(about), true) => {
                format!("What `{about}` is about was not found in the project.")
            }
            (None, true) => {
                "The code that this file tests was not found in the project.".to_string()
            }
        }
    }
}

fn go_to_test(
    workspace: &mut Workspace,
    _: &GoToTest,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(editor) = workspace
        .active_item(cx)
        .and_then(|item| item.act_as::<Editor>(cx))
    else {
        return;
    };
    let under_the_cursor = editor.update(cx, |editor, cx| {
        let head = editor.selections.newest_anchor().head();
        editor.buffer().read(cx).text_anchor_for_position(head, cx)
    });
    let Some((buffer, at)) = under_the_cursor else {
        return;
    };
    let asked = match Asked::about(workspace.project(), &buffer, at, cx) {
        Ok(asked) => Arc::new(asked),
        Err(why_not) => return say(workspace, why_not.to_string(), cx),
    };
    let looking = cx.background_spawn({
        let asked = asked.clone();
        async move { asked.answer() }
    });
    cx.spawn_in(window, async move |workspace, cx| {
        let answer = looking.await?;
        workspace.update_in(cx, |workspace, window, cx| {
            let Some(first) = answer.rows.first().cloned() else {
                return say(workspace, answer.why_there_is_nothing(), cx);
            };
            match answer.is_plain {
                true => go(&asked, answer.subject, first, workspace, window, cx),
                false => TestPicker::open(asked, answer, workspace, window, cx),
            }
        })
    })
    .detach_and_prompt_err("Failed to look for tests", window, cx, |_, _, _| None);
}

fn say(workspace: &mut Workspace, message: String, cx: &mut Context<Workspace>) {
    workspace.show_toast(
        Toast::new(NotificationId::unique::<GoToTest>(), message).autohide(),
        cx,
    );
}

fn go(
    asked: &Arc<Asked>,
    subject: Option<Subject>,
    row: Row,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let (path, at) = match row {
        Row::Place { path, at, .. } => (path, Some(at)),
        Row::File { path } => (path, None),
        Row::Write {
            path,
            is_a_new_file,
            ..
        } => {
            let Some(subject) = subject else {
                return;
            };
            return match is_a_new_file {
                true => create(asked.clone(), subject, path, workspace, window, cx),
                false => add(asked.clone(), subject, path, workspace, window, cx),
            };
        }
    };
    let left = workspace.active_item(cx).map(|item| item.item_id());
    let opening = open(asked, &path, workspace, window, cx);
    cx.spawn_in(window, async move |workspace, cx| {
        let item = opening.await?;
        let Some(at) = at else {
            return anyhow::Ok(());
        };
        workspace.update_in(cx, |_, window, cx| {
            let Some(editor) = item.act_as::<Editor>(cx) else {
                return;
            };
            editor.update(cx, |editor, cx| match left == Some(item.item_id()) {
                true => editor.go_to_singleton_buffer_point(at, window, cx),
                // Leaving the other tab was noted already.
                false => editor.go_to_singleton_buffer_point_silently(at, window, cx),
            });
        })
    })
    .detach_and_prompt_err("Failed to open the file", window, cx, |_, _, _| None);
}

fn open(
    asked: &Asked,
    path: &str,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<Result<Box<dyn ItemHandle>>> {
    match asked.project_path(path) {
        Ok(path) => workspace.open_path(path, None, true, window, cx),
        Err(error) => Task::ready(Err(error)),
    }
}

/// Writes a test into a file that is there.
fn add(
    asked: Arc<Asked>,
    subject: Subject,
    path: String,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let opening = open(&asked, &path, workspace, window, cx);
    cx.spawn_in(window, async move |workspace, cx| {
        let item = opening.await?;
        let editor = workspace
            .update(cx, |_, cx| item.act_as::<Editor>(cx))?
            .context("the file is not open as text")?;
        let buffer = editor
            .read_with(cx, |editor, cx| editor.buffer().read(cx).as_singleton())
            .context("the file is not open alone")?;
        let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
        let text = snapshot.text();
        let test = cx
            .background_spawn(async move { asked.written_into(&subject, Some((&path, text))) })
            .await?;
        workspace.update_in(cx, |_, window, cx| {
            let written = Written::new(snapshot, test.changes, test.body);
            editor.update(cx, |editor, cx| {
                written.put_into(editor, &buffer, window, cx);
            });
        })
    })
    .detach_and_prompt_err("Failed to write the test", window, cx, |_, _, _| None);
}

/// Writes a test into a file that it begins.
fn create(
    asked: Arc<Asked>,
    subject: Subject,
    path: String,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let fs = project.read(cx).fs().clone();
    let worktree = project.read(cx).worktree_for_id(asked.worktree_id, cx);
    let writing = cx.background_spawn({
        let asked = asked.clone();
        async move { asked.written_into(&subject, None) }
    });
    cx.spawn_in(window, async move |workspace, cx| {
        let test = writing.await?;
        let worktree = worktree.context("the project is closed")?;
        anyhow::ensure!(test.is_a_new_file, "{path} is there already");
        let there = asked.root.join(&path);
        if let Some(directory) = there.parent() {
            fs.create_dir(directory).await?;
        }
        // Whoever wrote it meanwhile keeps what they wrote.
        fs.create_file(&there, CreateOptions::default())
            .await
            .with_context(|| format!("creating {path}"))?;
        let text: String = test.changes.into_iter().map(|change| change.text).collect();
        let relative = RelPath::from_unix_str(&path)?.into_arc();
        worktree
            .update(cx, |worktree, cx| {
                worktree.create_entry(relative, false, Some(text.into_bytes()), cx)
            })
            .await?;
        let opening = workspace.update_in(cx, |workspace, window, cx| {
            open(&asked, &path, workspace, window, cx)
        })?;
        let item = opening.await?;
        workspace.update_in(cx, |_, window, cx| {
            let Some(editor) = item.act_as::<Editor>(cx) else {
                return;
            };
            editor.update(cx, |editor, cx| {
                let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
                    return;
                };
                let snapshot = buffer.read(cx).snapshot();
                let (_, body) = test.body;
                let body = body.start.to_point(&snapshot)..body.end.to_point(&snapshot);
                editor.change_selections(SelectionEffects::default(), window, cx, |selections| {
                    selections.select_ranges([body]);
                });
            });
        })
    })
    .detach_and_prompt_err("Failed to write the test", window, cx, |_, _, _| None);
}

impl Row {
    fn path(&self) -> &str {
        match self {
            Self::Place { path, .. } | Self::File { path } | Self::Write { path, .. } => path,
        }
    }

    fn file(&self) -> &str {
        let path = self.path();
        path.rsplit('/').next().unwrap_or(path)
    }

    fn written(&self) -> String {
        match self {
            Self::Place { name, .. } => name.clone(),
            Self::File { .. } => format!("Open {}", self.file()),
            Self::Write {
                name,
                is_a_new_file: true,
                ..
            } => format!("Create {} with `{name}`", self.file()),
            Self::Write { name, .. } => format!("Write `{name}`"),
        }
    }

    fn icon(&self, is_from_a_test: bool) -> IconName {
        match self {
            Self::Place { .. } if is_from_a_test => IconName::Code,
            Self::Place { .. } => IconName::PlayOutlined,
            Self::File { .. } => IconName::File,
            Self::Write { .. } => IconName::Plus,
        }
    }

    fn words_of_the_button(&self, is_from_a_test: bool) -> &'static str {
        match self {
            Self::Place { .. } if is_from_a_test => "Go to Code",
            Self::Place { .. } => "Go to Test",
            Self::File { .. } => "Open File",
            Self::Write { .. } => "Write Test",
        }
    }
}

/// The tests of something, or what a test is about, to choose one from.
pub(crate) struct TestPicker {
    picker: Entity<Picker<TestPickerDelegate>>,
}

impl TestPicker {
    fn open(
        asked: Arc<Asked>,
        answer: Answer,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let workspace_handle = workspace.weak_handle();
        workspace.toggle_modal(window, cx, |window, cx| {
            let candidates = answer
                .rows
                .iter()
                .enumerate()
                .map(|(at, row)| StringMatchCandidate::new(at, &row.written()))
                .collect();
            let delegate = TestPickerDelegate {
                asked,
                answer,
                workspace: workspace_handle,
                modal: cx.weak_entity(),
                candidates: Arc::new(candidates),
                matches: Vec::new(),
                selected: 0,
                focus_handle: cx.focus_handle(),
            };
            let picker =
                cx.new(|cx| Picker::uniform_list(delegate, window, cx).show_scrollbar(true));
            let focus_handle = picker.focus_handle(cx);
            picker.update(cx, |picker, _| picker.delegate.focus_handle = focus_handle);
            Self { picker }
        });
    }
}

impl ModalView for TestPicker {}
impl EventEmitter<DismissEvent> for TestPicker {}

impl Focusable for TestPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for TestPicker {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("GoToTest")
            .w(rems(34.))
            .child(self.picker.clone())
    }
}

pub(crate) struct TestPickerDelegate {
    asked: Arc<Asked>,
    answer: Answer,
    workspace: WeakEntity<Workspace>,
    modal: WeakEntity<TestPicker>,
    candidates: Arc<Vec<StringMatchCandidate>>,
    matches: Vec<StringMatch>,
    selected: usize,
    focus_handle: FocusHandle,
}

impl TestPickerDelegate {
    fn row(&self, at: usize) -> Option<&Row> {
        self.answer.rows.get(self.matches.get(at)?.candidate_id)
    }
}

impl PickerDelegate for TestPickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "go to test"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        match (&self.answer.about, self.answer.is_from_a_test) {
            (Some(about), false) => format!("Tests of {about}…").into(),
            (Some(about), true) => format!("What {about} is about…").into(),
            (None, false) => "Tests of this file…".into(),
            (None, true) => "Code that this file tests…".into(),
        }
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected
    }

    fn set_selected_index(&mut self, at: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected = at;
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let candidates = self.candidates.clone();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |picker, cx| {
            let found = match_strings(
                candidates.clone(),
                query.trim(),
                false,
                true,
                candidates.len(),
                Arc::default(),
                executor,
            )
            .await;
            picker
                .update(cx, |picker, cx| {
                    picker.delegate.matches = found;
                    picker.delegate.selected = 0;
                    cx.notify();
                })
                .log_err();
        })
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(row) = self.row(self.selected).cloned() else {
            return;
        };
        let asked = self.asked.clone();
        let subject = self.answer.subject.clone();
        let workspace = self.workspace.clone();
        self.dismissed(window, cx);
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    go(&asked, subject, row, workspace, window, cx);
                })
                .log_err();
        });
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal
            .update(cx, |_, cx| cx.emit(DismissEvent))
            .log_err();
    }

    fn render_match(
        &self,
        at: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let row = self.row(at)?;
        let matched = self.matches.get(at)?;
        let (within, line) = match row {
            Row::Place { within, at, .. } => (within.clone(), Some(at.row + 1)),
            Row::File { .. } | Row::Write { .. } => (String::new(), None),
        };
        let place: SharedString = match line {
            Some(line) => format!("{}:{line}", row.file()).into(),
            None => match row {
                Row::Write {
                    is_a_new_file: false,
                    ..
                } => row.file().to_string().into(),
                _ => directory_of(row.path()).to_string().into(),
            },
        };
        Some(
            ListItem::new(("go-to-test", at))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(
                    Icon::new(row.icon(self.answer.is_from_a_test))
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .debug_selector(move || format!("GO-TO-TEST-{at}"))
                        .child(
                            HighlightedLabel::new(
                                matched.string.clone(),
                                matched.positions.clone(),
                            )
                            .truncate(),
                        )
                        .when(!within.is_empty(), |row| {
                            row.child(
                                Label::new(within)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            )
                        }),
                )
                .end_slot(
                    div()
                        .flex_none()
                        .debug_selector(move || format!("GO-TO-TEST-PLACE-{at}"))
                        .child(Label::new(place).size(LabelSize::Small).color(Color::Muted)),
                ),
        )
    }

    fn render_footer(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        let row = self.row(self.selected)?;
        let words = row.words_of_the_button(self.answer.is_from_a_test);
        Some(
            cyberpunk::dialog_footer()
                .child(
                    cyberpunk::dialog_footer_left().child(
                        Label::new(row.path().to_string())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate_start(),
                    ),
                )
                .child(cyberpunk::dialog_footer_spacer())
                .child(
                    Button::new("go-to-test-confirm", words)
                        .min_width(cyberpunk::DIALOG_ACTION_MIN_WIDTH)
                        .style(cyberpunk::Rank::Accent.style())
                        .key_binding(
                            KeyBinding::for_action_in(&menu::Confirm, &self.focus_handle, cx)
                                .size(rems_from_px(12_f32)),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::Confirm.boxed_clone(), cx);
                        }),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor::MultiBufferOffset;
    use editor::actions::Undo;
    use fs::{FakeFs, Fs as _};
    use gpui::{KeyBinding, TestAppContext, VisualTestContext};
    use settings::SettingsStore;
    use workspace::{MultiWorkspace, OpenOptions};

    struct Opened {
        held: tempfile::TempDir,
        fs: Arc<FakeFs>,
        workspace: Entity<Workspace>,
    }

    fn language(name: &str) -> Arc<language::Language> {
        let (_, grammar) = grammars::native_grammars()
            .into_iter()
            .find(|(listed, _)| *listed == name)
            .expect("a grammar the editor ships");
        ::languages::language(name, grammar)
    }

    /// A window on a project of `files`, with the one open that has the cursor, a `|`.
    async fn a_window_on(
        files: &[(&str, &str)],
        cx: &mut TestAppContext,
    ) -> (Opened, VisualTestContext) {
        cx.update(|cx| {
            // Once for a test, however many projects it goes through.
            if cx.has_global::<SettingsStore>() {
                return;
            }
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            super::init(cx);
            cx.bind_keys([
                KeyBinding::new("ctrl-t", GoToTest, Some("Editor")),
                KeyBinding::new("ctrl-z", Undo, Some("Editor")),
                KeyBinding::new("enter", menu::Confirm, Some("Picker")),
                KeyBinding::new("escape", menu::Cancel, Some("Picker")),
                KeyBinding::new("down", menu::SelectNext, Some("Picker")),
            ]);
        });
        let held = tempfile::tempdir().expect("a directory");
        let root = held.path().join("work");
        let mut opened = None;
        for (path, text) in files {
            if let Some(at) = text.find('|') {
                opened = Some((*path, at));
            }
            let there = root.join(path);
            let directory = there.parent().expect("a file is in a directory");
            std::fs::create_dir_all(directory).expect("its directory");
            std::fs::write(&there, text.replacen('|', "", 1)).expect("a file");
        }
        let (path, at) = opened.expect("a file with the cursor");
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree_from_real_fs(&root, &root).await;
        let project = Project::test(fs.clone(), [root.as_path()], cx).await;
        project.read_with(cx, |project, _| {
            for name in ["go", "java", "python", "rust", "typescript"] {
                project.languages().add(language(name));
            }
        });
        cx.update(|cx| {
            crate::ensure_index_at(project.clone(), held.path().join("symbol_index"), cx)
        });
        cx.run_until_parked();

        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |window, _| window.workspace().clone())
            .expect("the window is open");
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let editor = workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_abs_path(root.join(path), OpenOptions::default(), window, cx)
            })
            .await
            .expect("the file opens")
            .downcast::<Editor>()
            .expect("in an editor");
        editor.update_in(&mut cx, |editor, window, cx| {
            window.focus(&editor.focus_handle(cx), cx);
            let at = MultiBufferOffset(at);
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([at..at]);
            });
        });
        cx.run_until_parked();
        (
            Opened {
                held,
                fs,
                workspace,
            },
            cx,
        )
    }

    impl Opened {
        fn press(&self, keys: &str, cx: &mut VisualTestContext) {
            cx.simulate_keystrokes(keys);
            cx.run_until_parked();
        }

        fn editor(&self, cx: &mut VisualTestContext) -> Entity<Editor> {
            self.workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_item_as::<Editor>(cx)
                    .expect("an editor is active")
            })
        }

        /// The file that is active and the line of the cursor, with the cursor in it or the
        /// selection in `«»`.
        fn place(&self, cx: &mut VisualTestContext) -> (String, String) {
            self.editor(cx).update(cx, |editor, cx| {
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                let selected = editor
                    .selections
                    .newest::<MultiBufferOffset>(&editor.display_snapshot(cx))
                    .range();
                let text = snapshot.text();
                let line = text[..selected.start.0]
                    .rfind('\n')
                    .map_or(0, |end| end + 1);
                let mut written = text[line..].split('\n').next().unwrap_or("").to_string();
                let (start, end) = (selected.start.0 - line, selected.end.0 - line);
                match start == end {
                    true => written.insert(start, '|'),
                    false => {
                        written.insert(end, '»');
                        written.insert(start, '«');
                    }
                }
                let buffer = editor.buffer().read(cx).as_singleton().expect("one file");
                (path_of(&buffer, cx).expect("on the disk"), written)
            })
        }

        fn text(&self, cx: &mut VisualTestContext) -> String {
            self.editor(cx).read_with(cx, |editor, cx| editor.text(cx))
        }

        fn rows(&self, cx: &mut VisualTestContext) -> Option<Vec<String>> {
            self.workspace.read_with(cx, |workspace, cx| {
                let modal = workspace.active_modal::<TestPicker>(cx)?;
                let picker = modal.read(cx).picker.read(cx);
                let rows = picker.delegate.matches.iter();
                Some(rows.map(|one| one.string.to_string()).collect())
            })
        }

        fn has_said_something(&self, cx: &mut VisualTestContext) -> bool {
            self.workspace.read_with(cx, |workspace, _| {
                workspace
                    .notification_ids()
                    .contains(&NotificationId::unique::<GoToTest>())
            })
        }
    }

    fn place(path: &str, line: &str) -> (String, String) {
        (path.to_string(), line.to_string())
    }

    #[gpui::test]
    async fn a_test_and_its_code_lead_to_each_other(cx: &mut TestAppContext) {
        for (files, test, code) in [
            (
                &[
                    (
                        "till/till.go",
                        "package till\n\ntype Till struct{}\n\nfunc (t *Till) Len() int { return 0 }\n\n\
                         func (t *Till) Put() {\n\tpri|nt(1)\n}\n",
                    ),
                    (
                        "till/till_test.go",
                        "package till\n\nfunc TestTill_Len(t *testing.T) { new(Till).Len() }\n\n\
                         func TestTill_Put(t *testing.T) { new(Till).Put() }\n",
                    ),
                    ("go.mod", "module example.com/shop\n"),
                ][..],
                place(
                    "till/till_test.go",
                    "func |TestTill_Put(t *testing.T) { new(Till).Put() }",
                ),
                place("till/till.go", "func (t *Till) |Put() {"),
            ),
            (
                &[(
                    "src/till.rs",
                    "pub fn total() -> u32 { on|e() }\n\nfn one() -> u32 { 1 }\n\n#[cfg(test)]\n\
                     mod tests {\n    use super::*;\n\n    #[test]\n    fn it_adds_up() {\n        \
                     assert_eq!(total(), 1);\n    }\n}\n",
                )],
                place("src/till.rs", "    fn |it_adds_up() {"),
                place("src/till.rs", "pub fn |total() -> u32 { one() }"),
            ),
            (
                &[
                    (
                        "src/main/java/shop/Till.java",
                        "package shop;\n\npublic class Till {\n    void put() { len|(); }\n    \
                         int len() { return 1; }\n}\n",
                    ),
                    (
                        "src/test/java/shop/TillTest.java",
                        "package shop;\n\nclass TillTest {\n    @Test\n    void put() {\n        \
                         new Till().put();\n    }\n}\n",
                    ),
                ],
                place("src/test/java/shop/TillTest.java", "    void |put() {"),
                place("src/main/java/shop/Till.java", "    void |put() { len(); }"),
            ),
            (
                &[
                    ("shop/__init__.py", ""),
                    (
                        "shop/till.py",
                        "def total(prices):\n    return su|m(prices)\n",
                    ),
                    (
                        "tests/test_till.py",
                        "from shop.till import total\n\n\ndef test_total_of_nothing():\n    \
                         assert total([]) == 0\n",
                    ),
                ],
                place("tests/test_till.py", "def |test_total_of_nothing():"),
                place("shop/till.py", "def |total(prices):"),
            ),
            (
                &[
                    (
                        "src/till.ts",
                        "export class Till {\n  put() { return 1|; }\n  len() { return 1; }\n}\n",
                    ),
                    (
                        "src/till.test.ts",
                        "describe(\"Till\", () => {\n  it(\"put\", () => { new Till().put(); });\n  \
                         it(\"len\", () => { new Till().len(); });\n});\n",
                    ),
                ],
                place(
                    "src/till.test.ts",
                    "  it(\"|put\", () => { new Till().put(); });",
                ),
                place("src/till.ts", "  |put() { return 1; }"),
            ),
        ] {
            let (opened, mut cx) = a_window_on(files, cx).await;
            let cx = &mut cx;
            opened.press("ctrl-t", cx);
            assert_eq!(opened.rows(cx), None, "{test:?}");
            assert_eq!(opened.place(cx), test);
            opened.press("ctrl-t", cx);
            assert_eq!(opened.rows(cx), None, "{code:?}");
            assert_eq!(opened.place(cx), code);
        }
    }

    const TILL: (&str, &str) = (
        "till/till.go",
        "package till\n\nfunc open|() {}\n\nfunc openAll() { open() }\n",
    );
    const MANIFEST: (&str, &str) = ("go.mod", "module example.com/shop\n");

    #[gpui::test]
    async fn one_of_several_tests_is_chosen(cx: &mut TestAppContext) {
        let files = [
            TILL,
            MANIFEST,
            (
                "till/till_test.go",
                "package till\n\nfunc TestOpenAll(t *testing.T) { openAll() }\n\n\
                 func TestOpen(t *testing.T) { open() }\n\n\
                 func TestOpen_Twice(t *testing.T) { open(); open() }\n",
            ),
            (
                "till/shelf_test.go",
                "package till\n\nfunc TestShelf(t *testing.T) { open() }\n\n\
                 func TestOther(t *testing.T) {}\n",
            ),
        ];
        let (opened, mut cx) = a_window_on(&files, cx).await;
        let cx = &mut cx;
        opened.press("ctrl-t", cx);
        assert_eq!(
            opened.rows(cx).expect("a list"),
            ["TestOpen", "TestOpen_Twice", "TestShelf"]
        );
        opened.press("s h e l f enter", cx);
        assert_eq!(opened.rows(cx), None);
        assert_eq!(
            opened.place(cx),
            place(
                "till/shelf_test.go",
                "func |TestShelf(t *testing.T) { open() }"
            )
        );

        // It has no name in common with what it calls, and calls one thing.
        opened.press("ctrl-t", cx);
        assert_eq!(opened.place(cx), place("till/till.go", "func |open() {}"));
    }

    #[gpui::test]
    async fn a_test_is_written_in_a_new_file(cx: &mut TestAppContext) {
        let (opened, mut cx) = a_window_on(&[TILL, MANIFEST], cx).await;
        let cx = &mut cx;
        opened.press("ctrl-t", cx);
        assert_eq!(
            opened.rows(cx).expect("a list"),
            ["Create till_test.go with `TestOpen`"]
        );
        opened.press("escape", cx);
        assert_eq!(opened.rows(cx), None);
        let there = opened.held.path().join("work/till/till_test.go");
        assert!(!opened.fs.is_file(&there).await);

        opened.press("ctrl-t", cx);
        opened.press("enter", cx);
        assert_eq!(
            opened.place(cx),
            place("till/till_test.go", "\t«t.Fatal(\"not implemented\")»")
        );
        let written = "package till\n\nimport \"testing\"\n\n\
                       func TestOpen(t *testing.T) {\n\tt.Fatal(\"not implemented\")\n}\n";
        assert_eq!(opened.text(cx), written);
        assert_eq!(
            opened.fs.load(&there).await.expect("it is on the disk"),
            written
        );
    }

    #[gpui::test]
    async fn a_file_that_came_meanwhile_is_kept(cx: &mut TestAppContext) {
        let (opened, mut cx) = a_window_on(&[TILL, MANIFEST], cx).await;
        let cx = &mut cx;
        opened.press("ctrl-t", cx);
        assert_eq!(opened.rows(cx).expect("a list").len(), 1);
        let there = opened.held.path().join("work/till/till_test.go");
        let written = "package till\n\nfunc TestOther(t *testing.T) {}\n";
        opened
            .fs
            .insert_file(&there, written.as_bytes().to_vec())
            .await;
        opened.press("enter", cx);
        assert_eq!(
            opened.fs.load(&there).await.expect("it is on the disk"),
            written
        );
    }

    #[gpui::test]
    async fn a_test_is_written_beside_the_others(cx: &mut TestAppContext) {
        let tests = "package till\n\nimport \"testing\"\n\nfunc TestClose(t *testing.T) {}\n";
        let files = [TILL, MANIFEST, ("till/till_test.go", tests)];
        let (opened, mut cx) = a_window_on(&files, cx).await;
        let cx = &mut cx;
        opened.press("ctrl-t", cx);
        assert_eq!(
            opened.rows(cx).expect("a list"),
            ["Open till_test.go", "Write `TestOpen`"]
        );
        opened.press("down enter", cx);
        assert_eq!(
            opened.place(cx),
            place("till/till_test.go", "\t«t.Fatal(\"not implemented\")»")
        );
        assert_eq!(
            opened.text(cx),
            format!(
                "{tests}\nfunc TestOpen(t *testing.T) {{\n\tt.Fatal(\"not implemented\")\n}}\n"
            )
        );
        opened.press("ctrl-z", cx);
        assert_eq!(opened.text(cx), tests);
    }

    #[gpui::test]
    async fn what_is_not_known_is_told(cx: &mut TestAppContext) {
        for files in [
            &[("notes.md", "# Op|en\n")][..],
            &[("src/till.cc", "int op|en() { return 1; }\n")],
            &[
                (
                    "till/till_test.go",
                    "package till\n\nfunc TestTill(t *testing.T) { t.Lo|g() }\n",
                ),
                MANIFEST,
            ],
            &[("till/till.go", "package ti|ll\n"), MANIFEST],
        ] {
            let (opened, mut cx) = a_window_on(files, cx).await;
            let cx = &mut cx;
            let before = opened.place(cx);
            opened.press("ctrl-t", cx);
            assert!(opened.has_said_something(cx), "{files:?}");
            assert_eq!(opened.rows(cx), None, "{files:?}");
            assert_eq!(opened.place(cx), before);
        }
    }

    #[gpui::test]
    async fn the_list_is_painted_whole(cx: &mut TestAppContext) {
        let long = "TestOpen_WhenTheTillIsFullAndNobodyHasCountedWhatIsInItSinceTheMorning";
        let tests = format!(
            "package till\n\nfunc {long}(t *testing.T) {{ open() }}\n\n\
             func TestOpen(t *testing.T) {{ open() }}\n"
        );
        let files = [TILL, MANIFEST, ("till/till_test.go", tests.as_str())];
        let (opened, mut cx) = a_window_on(&files, cx).await;
        let cx = &mut cx;
        opened.press("ctrl-t", cx);
        assert_eq!(opened.rows(cx).expect("a list").len(), 2);
        for width in [1200., 620.] {
            cx.simulate_resize(gpui::size(px(width), px(700.)));
            cx.run_until_parked();
            let footer = cx.debug_bounds("DIALOG-FOOTER").expect("the footer");
            let path = cx.debug_bounds("DIALOG-FOOTER-LEFT").expect("the path");
            assert!(footer.left() >= px(0.) && footer.right() <= px(width));
            assert!(path.right() <= footer.left() + footer.size.width / 2. + px(1.));
            for selector in ["GO-TO-TEST-0", "GO-TO-TEST-1"] {
                let row = cx.debug_bounds(selector).expect("a row");
                let place = selector.replace("TEST-", "TEST-PLACE-");
                let place: &'static str = Box::leak(place.into_boxed_str());
                let place = cx.debug_bounds(place).expect("where it is");
                assert!(
                    footer.left() <= row.left() && row.right() <= place.left() + px(0.5),
                    "{selector} at {width}: {row:?} and {place:?}"
                );
                assert!(place.right() <= footer.right(), "{selector} at {width}");
                assert!(
                    place.size.width > px(60.),
                    "{selector} at {width}: {place:?}"
                );
            }
        }
    }
}
