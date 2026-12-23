#[cfg(test)]
mod tests {
    use fs::FakeFs;
    use gpui::{Entity, TestAppContext};
    use language::Buffer;
    use lsp::{CompletionContext, CompletionTriggerKind};
    use project::{CompletionIntent, Project};
    use settings::SettingsStore;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            crate::symbol_completions::init(cx);
        });
    }

    /// A project that exists twice over at one path, the way this crate's other
    /// tests build one: the editor reads the in-memory filesystem, and the
    /// index reads the real directory, because it walks the disk with the
    /// standard library rather than through the editor.
    async fn a_project(
        files: &[(&str, &str)],
        cx: &mut TestAppContext,
    ) -> (tempfile::TempDir, Entity<Project>) {
        let held = tempfile::tempdir().expect("a directory to put a project in");
        for (path, contents) in files {
            let at = held.path().join(path);
            if let Some(directory) = at.parent() {
                std::fs::create_dir_all(directory).expect("a directory for a project file");
            }
            std::fs::write(&at, contents).expect("a project file on disk");
        }
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree_from_real_fs(held.path(), held.path()).await;
        let project = Project::test(fs, [held.path()], cx).await;
        (held, project)
    }

    /// The project, its index built, and the buffer of the file being typed
    /// into -- with no language server anywhere.
    async fn writing_into(
        files: &[(&str, &str)],
        writing_in: &str,
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Entity<Project>,
        Entity<Buffer>,
    ) {
        init_test(cx);
        let (project_at, project) = a_project(files, cx).await;
        let index_at = tempfile::tempdir().expect("a directory for the index's own files");
        cx.update(|cx| {
            crate::ensure_index_at(project.clone(), index_at.path().join("symbol_index"), cx)
        });
        // The index builds in the background, and a test that reads it before
        // that finishes reads an empty one.
        cx.executor().run_until_parked();
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(project_at.path().join(writing_in), cx)
            })
            .await
            .expect("the file being typed into opens");
        (project_at, index_at, project, buffer)
    }

    /// Every name offered right after the last `typed` of the buffer.
    async fn offered_after(
        project: &Entity<Project>,
        buffer: &Entity<Buffer>,
        typed: &str,
        cx: &mut TestAppContext,
    ) -> Vec<String> {
        let at = buffer.read_with(cx, |buffer, _| {
            let text = buffer.text();
            text.rfind(typed)
                .map(|found| found + typed.len())
                .expect("what was typed is in the buffer")
        });
        let responses = project
            .update(cx, |project, cx| {
                project.completions(
                    buffer,
                    at,
                    CompletionContext {
                        trigger_kind: CompletionTriggerKind::INVOKED,
                        trigger_character: None,
                    },
                    cx,
                )
            })
            .await
            .expect("the project answers with no server running");
        let mut names: Vec<String> = responses
            .iter()
            .flat_map(|response| &response.completions)
            .map(|completion| completion.new_text.clone())
            .collect();
        names.sort();
        // The source is registered once per project of a test, and each of them
        // answers.
        names.dedup();
        names
    }

    #[gpui::test]
    async fn after_a_selector_only_the_members_of_the_known_type_are_offered(
        cx: &mut TestAppContext,
    ) {
        const SHELVES: &str = "\
pub struct Near { pub sweeps: u32 }
impl Near { pub fn sweep_near(&self) {} }
pub struct Far;
impl Far { pub fn sweep_far(&self) {} }
";
        for (typed, uses, expected) in [
            (
                "held.",
                "pub fn open_up(held: &Near) {\n    held.\n    let next = 1;\n}\n",
                vec!["sweep_near", "sweeps"],
            ),
            (
                "held.swe",
                "pub fn open_up(held: &Far) {\n    held.swe\n}\n",
                vec!["sweep_far"],
            ),
            (
                "held.swe",
                "pub fn open_up() {\n    let held = other();\n    held.swe\n}\n",
                vec!["sweep_far", "sweep_near", "sweeps"],
            ),
        ] {
            let (_project_at, _index_at, project, buffer) =
                writing_into(&[("shelf.rs", SHELVES), ("uses.rs", uses)], "uses.rs", cx).await;
            assert_eq!(
                offered_after(&project, &buffer, typed, cx).await,
                expected,
                "{uses}"
            );
        }
    }

    /// Accepts the completion that offers `name`, at the end of the last
    /// occurrence of `typed` in the buffer.
    ///
    /// The two halves happen in the order the editor does them in: the name
    /// replaces what was typed, and only then is the completion's own
    /// confirmation run.
    async fn accepting(
        project: &Entity<Project>,
        buffer: &Entity<Buffer>,
        typed: &str,
        name: &str,
        cx: &mut TestAppContext,
    ) {
        let at = buffer.read_with(cx, |buffer, _| {
            let text = buffer.text();
            text.rfind(typed)
                .map(|found| found + typed.len())
                .expect("what was typed is in the buffer")
        });
        let responses = project
            .update(cx, |project, cx| {
                project.completions(
                    buffer,
                    at,
                    CompletionContext {
                        trigger_kind: CompletionTriggerKind::INVOKED,
                        trigger_character: None,
                    },
                    cx,
                )
            })
            .await
            .expect("the project answers with no server running");
        let completion = responses
            .iter()
            .flat_map(|response| &response.completions)
            .find(|completion| completion.new_text == name)
            .cloned()
            .unwrap_or_else(|| panic!("the index offers {name}"));

        buffer.update(cx, |buffer, cx| {
            buffer.edit(
                [(
                    completion.replace_range.clone(),
                    completion.new_text.as_str(),
                )],
                None,
                cx,
            );
        });
        let window = cx.add_window(|_, _| gpui::Empty);
        window
            .update(cx, |_, window, cx| {
                if let Some(confirm) = completion.confirm.as_ref() {
                    confirm(CompletionIntent::Complete, window, cx);
                }
            })
            .expect("the window takes the confirmation");
        cx.executor().run_until_parked();
    }

    fn text_of(buffer: &Entity<Buffer>, cx: &mut TestAppContext) -> String {
        buffer.read_with(cx, |buffer, _| buffer.text())
    }

    const MANIFEST: &str = "[package]\nname = \"holding\"\n\n[lib]\npath = \"src/holding.rs\"\n";
    const DECLARES: &str = "pub fn take_stock() -> u32 {\n    1\n}\n";

    /// This workspace names a crate's library root after the crate rather than
    /// calling it `lib.rs`, so every one of these is written that way: a
    /// mapping that only works for `lib.rs` is wrong about this very
    /// repository.
    fn a_crate_with_a_named_library_root(
        writing: &'static str,
    ) -> Vec<(&'static str, &'static str)> {
        vec![
            ("crates/holding/Cargo.toml", MANIFEST),
            (
                "crates/holding/src/holding.rs",
                "pub mod window;\npub mod writing;\n",
            ),
            ("crates/holding/src/window.rs", DECLARES),
            ("crates/holding/src/writing.rs", writing),
        ]
    }

    #[gpui::test]
    async fn a_name_from_another_module_arrives_with_its_use_line(cx: &mut TestAppContext) {
        let files =
            a_crate_with_a_named_library_root("pub fn writes() {\n    let held = take_st;\n}\n");
        let (_project_at, _index_at, project, buffer) =
            writing_into(&files, "crates/holding/src/writing.rs", cx).await;

        accepting(&project, &buffer, "take_st", "take_stock", cx).await;

        assert_eq!(
            text_of(&buffer, cx),
            "use crate::window::take_stock;\n\npub fn writes() {\n    let held = take_stock;\n}\n",
            "the name lands and the line that makes it resolve comes with it"
        );
    }

    #[gpui::test]
    async fn a_name_already_imported_is_not_imported_a_second_time(cx: &mut TestAppContext) {
        let files = a_crate_with_a_named_library_root(
            "use crate::window::take_stock;\n\npub fn writes() {\n    let held = take_st;\n}\n",
        );
        let (_project_at, _index_at, project, buffer) =
            writing_into(&files, "crates/holding/src/writing.rs", cx).await;

        accepting(&project, &buffer, "take_st", "take_stock", cx).await;

        assert_eq!(
            text_of(&buffer, cx),
            "use crate::window::take_stock;\n\npub fn writes() {\n    let held = take_stock;\n}\n",
            "the import the file already had is the only one"
        );
    }

    #[gpui::test]
    async fn a_name_declared_in_this_very_file_needs_no_import(cx: &mut TestAppContext) {
        let files = a_crate_with_a_named_library_root(
            "pub fn take_stock() -> u32 {\n    2\n}\n\npub fn writes() {\n    let held = take_st;\n}\n",
        );
        let (_project_at, _index_at, project, buffer) =
            writing_into(&files, "crates/holding/src/writing.rs", cx).await;

        accepting(&project, &buffer, "take_st", "take_stock", cx).await;

        assert_eq!(
            text_of(&buffer, cx),
            "pub fn take_stock() -> u32 {\n    2\n}\n\npub fn writes() {\n    let held = take_stock;\n}\n",
            "a name the file declares itself is already in scope"
        );
    }

    #[gpui::test]
    async fn a_language_outside_the_two_gets_the_bare_name_it_always_did(cx: &mut TestAppContext) {
        let files = [
            (
                "one.go",
                "package main\n\nfunc TakeStock() int {\n\treturn 1\n}\n",
            ),
            (
                "two.go",
                "package main\n\nfunc writes() {\n\theld := TakeSt\n}\n",
            ),
        ];
        let (_project_at, _index_at, project, buffer) = writing_into(&files, "two.go", cx).await;

        accepting(&project, &buffer, "TakeSt", "TakeStock", cx).await;

        assert_eq!(
            text_of(&buffer, cx),
            "package main\n\nfunc writes() {\n\theld := TakeStock\n}\n",
            "the name and nothing else, which is what it has always been"
        );
    }

    #[gpui::test]
    async fn a_python_name_arrives_with_the_import_its_package_needs(cx: &mut TestAppContext) {
        let files = [
            ("pkg/__init__.py", ""),
            ("pkg/shapes.py", "def compute_area():\n    return 1\n"),
            ("main.py", "def run():\n    return compute_ar\n"),
        ];
        let (_project_at, _index_at, project, buffer) = writing_into(&files, "main.py", cx).await;

        accepting(&project, &buffer, "compute_ar", "compute_area", cx).await;

        assert_eq!(
            text_of(&buffer, cx),
            "from pkg.shapes import compute_area\n\ndef run():\n    return compute_area\n",
            "the package the file lives in is what the import names"
        );
    }

    #[gpui::test]
    async fn only_names_the_file_could_write_are_offered(cx: &mut TestAppContext) {
        let (_project_at, _index_at, project, buffer) = writing_into(
            &[
                ("one.rs", "pub fn take_stock_in_rust() {}\n"),
                ("two.go", "package shop\n\nfunc take_stock_in_go() {}\n"),
                ("writing.rs", "take_stock"),
            ],
            "writing.rs",
            cx,
        )
        .await;
        let responses = project
            .update(cx, |project, cx| {
                project.completions(
                    &buffer,
                    "take_stock".len(),
                    CompletionContext {
                        trigger_kind: CompletionTriggerKind::INVOKED,
                        trigger_character: None,
                    },
                    cx,
                )
            })
            .await
            .expect("the project answers with no server running");
        let offered: Vec<&str> = responses
            .iter()
            .flat_map(|response| &response.completions)
            .map(|completion| completion.new_text.as_str())
            .collect();
        assert_eq!(offered, ["take_stock_in_rust"]);
    }

    const A_GO_PROJECT: &[(&str, &str)] = &[
        ("go.mod", "module example.com/shop\n\ngo 1.24\n"),
        (
            "stock/stock.go",
            "package stock\n\ntype Shelf struct{ Width int }\n\nfunc NewShelf() *Shelf { return nil }\n\nfunc hidden() {}\n\nfunc (s *Shelf) Sweep() {}\n",
        ),
        (
            "stock/stock_test.go",
            "package stock\n\nfunc NewForTest() {}\n",
        ),
        (
            "deep/internal/kept/kept.go",
            "package kept\n\nfunc NewKept() {}\n",
        ),
    ];

    async fn a_go_file(
        written: &str,
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Entity<Project>,
        Entity<Buffer>,
    ) {
        let mut files = A_GO_PROJECT.to_vec();
        files.push(("till/till.go", written));
        writing_into(&files, "till/till.go", cx).await
    }

    #[gpui::test]
    async fn a_go_name_of_another_package_arrives_with_the_package_and_its_import(
        cx: &mut TestAppContext,
    ) {
        for (before, after) in [
            (
                "package till\n\nfunc open() {\n\tshelf := NewSh\n}\n",
                "package till\n\nimport \"example.com/shop/stock\"\n\nfunc open() {\n\tshelf := stock.NewShelf\n}\n",
            ),
            (
                "package till\n\nimport held \"example.com/shop/stock\"\n\nfunc open() {\n\tshelf := NewSh\n}\n",
                "package till\n\nimport held \"example.com/shop/stock\"\n\nfunc open() {\n\tshelf := held.NewShelf\n}\n",
            ),
            (
                "package till\n\nimport \"example.com/other/stock\"\n\nfunc open() {\n\tshelf := NewSh\n}\n",
                "package till\n\nimport \"example.com/other/stock\"\n\nfunc open() {\n\tshelf := NewShelf\n}\n",
            ),
            (
                "package till\n\nfunc NewSh\n",
                "package till\n\nfunc NewShelf\n",
            ),
            (
                "package till\n\nfunc (t *Till) NewSh\n",
                "package till\n\nfunc (t *Till) NewShelf\n",
            ),
            (
                "package till\n\nvar kept = Till{NewSh: 1}\n",
                "package till\n\nvar kept = Till{NewShelf: 1}\n",
            ),
        ] {
            let (_project_at, _index_at, project, buffer) = a_go_file(before, cx).await;
            accepting(&project, &buffer, "NewSh", "NewShelf", cx).await;
            assert_eq!(text_of(&buffer, cx), after, "{before}");
        }
    }

    #[gpui::test]
    async fn a_go_package_offers_what_it_lets_others_use_and_is_imported(cx: &mut TestAppContext) {
        for (imports, expected_imports) in [
            ("", "import \"example.com/shop/stock\"\n\n"),
            (
                "import \"example.com/shop/stock\"\n\n",
                "import \"example.com/shop/stock\"\n\n",
            ),
        ] {
            let written = format!("package till\n\n{imports}func open() {{\n\tstock.\n}}\n");
            let (_project_at, _index_at, project, buffer) = a_go_file(&written, cx).await;
            assert_eq!(
                offered_after(&project, &buffer, "\tstock.", cx).await,
                ["NewShelf", "Shelf"]
            );
            accepting(&project, &buffer, "\tstock.", "NewShelf", cx).await;
            assert_eq!(
                text_of(&buffer, cx),
                format!("package till\n\n{expected_imports}func open() {{\n\tstock.NewShelf\n}}\n")
            );
        }
    }

    #[gpui::test]
    async fn the_menu_opens_as_soon_as_a_member_is_selected(cx: &mut TestAppContext) {
        const WRITTEN: &str =
            "package till\n\n// Kept.\nfunc open() {\n\tstock.\n\tone := 1.\n\ttwo := \"a.\"\n}\n";
        let (_project_at, _index_at, _project, buffer) = a_go_file(WRITTEN, cx).await;
        let (_, grammar) = grammars::native_grammars()
            .into_iter()
            .find(|(name, _)| *name == "go")
            .expect("the grammar of Go");
        buffer.update(cx, |buffer, cx| {
            buffer.set_language(Some(languages::language("go", grammar)), cx)
        });
        cx.executor().run_until_parked();
        for (written, opens) in [
            ("\tstock.", true),
            ("// Kept.", false),
            ("one := 1.", false),
            ("\"a.", false),
            ("one :", false),
        ] {
            let at = WRITTEN.find(written).expect("it is written") + written.len();
            let (_, typed) = written.split_at(written.len() - 1);
            let asks = buffer.read_with(cx, |buffer, _| buffer.anchor_after(at));
            let asks =
                cx.update(|cx| project::is_in_process_completion_trigger(&buffer, asks, typed, cx));
            assert_eq!(asks, opens, "{written}");
        }
    }

    #[gpui::test]
    async fn a_go_package_keeps_the_name_it_is_written_by(cx: &mut TestAppContext) {
        const OF_ITS_OWN: &str = "package kept\n\nfunc NewKeeper() {}\n";
        // Its own package clause says `kept`, whatever its directory is called; another
        // file knows the stock by a name of its own.
        let others = [
            ("odd/directory/kept.go", OF_ITS_OWN),
            (
                "other/other.go",
                "package other\n\nimport st \"example.com/shop/stock\"\n\nvar one = st.NewShelf()\n",
            ),
        ];
        for (written, typed, name, after) in [
            (
                "package till\n\nfunc open() {\n\tkept.\n}\n",
                "\tkept.",
                "NewKeeper",
                "package till\n\nimport kept \"example.com/shop/odd/directory\"\n\nfunc open() {\n\tkept.NewKeeper\n}\n",
            ),
            (
                "package till\n\nimport \"example.com/shop/odd/directory\"\n\nfunc open() {\n\tkept.\n}\n",
                "\tkept.",
                "NewKeeper",
                "package till\n\nimport \"example.com/shop/odd/directory\"\n\nfunc open() {\n\tkept.NewKeeper\n}\n",
            ),
            (
                "package till\n\nfunc open() {\n\tst.\n}\n",
                "\tst.",
                "NewShelf",
                "package till\n\nimport st \"example.com/shop/stock\"\n\nfunc open() {\n\tst.NewShelf\n}\n",
            ),
        ] {
            let mut files = A_GO_PROJECT.to_vec();
            files.extend(others);
            files.push(("till/till.go", written));
            let (_project_at, _index_at, project, buffer) =
                writing_into(&files, "till/till.go", cx).await;
            accepting(&project, &buffer, typed, name, cx).await;
            assert_eq!(text_of(&buffer, cx), after, "{written}");
        }
    }

    #[gpui::test]
    async fn a_value_is_not_taken_for_a_package_of_the_same_name(cx: &mut TestAppContext) {
        const OF_THE_PACKAGE: (&str, &str) =
            ("till/state.go", "package till\n\nvar stock = other()\n");
        for (beside, written) in [
            (
                Some(OF_THE_PACKAGE),
                "package till\n\nfunc open() {\n\tstock.\n}\n",
            ),
            (
                None,
                "package till\n\nfunc shut(stock Unknown) {\n\tstock.\n}\n",
            ),
            (
                None,
                "package till\n\nfunc shut() {\n\tstock := other()\n\tstock.\n}\n",
            ),
        ] {
            let mut files = A_GO_PROJECT.to_vec();
            files.extend(beside);
            files.push(("till/till.go", written));
            let (_project_at, _index_at, project, buffer) =
                writing_into(&files, "till/till.go", cx).await;
            assert_eq!(
                offered_after(&project, &buffer, "\tstock.", cx).await,
                Vec::<String>::new(),
                "{written}"
            );
        }
    }

    #[gpui::test]
    async fn an_internal_go_package_is_not_offered_to_those_who_may_not_import_it(
        cx: &mut TestAppContext,
    ) {
        let (_project_at, _index_at, project, buffer) =
            a_go_file("package till\n\nfunc open() {\n\tkept.\n}\n", cx).await;
        assert_eq!(
            offered_after(&project, &buffer, "\tkept.", cx).await,
            Vec::<String>::new()
        );
    }

    #[gpui::test]
    async fn a_java_class_of_another_package_arrives_with_its_import(cx: &mut TestAppContext) {
        const SHELF: &str =
            "package shop.stock;\n\n/** Holds. */\n@Deprecated\npublic class WideShelf {}\n";
        for (before, after) in [
            (
                "package shop.till;\n\npublic class Till {\n    WideSh\n}\n",
                "package shop.till;\n\nimport shop.stock.WideShelf;\n\npublic class Till {\n    WideShelf\n}\n",
            ),
            (
                "package shop.till;\n\nimport java.util.List;\nimport shop.till.Drawer;\n\npublic class Till {\n    WideSh\n}\n",
                "package shop.till;\n\nimport java.util.List;\nimport shop.stock.WideShelf;\nimport shop.till.Drawer;\n\npublic class Till {\n    WideShelf\n}\n",
            ),
            (
                "package shop.till;\n\nimport shop.stock.*;\n\npublic class Till {\n    WideSh\n}\n",
                "package shop.till;\n\nimport shop.stock.*;\n\npublic class Till {\n    WideShelf\n}\n",
            ),
        ] {
            let files = [
                ("shop/stock/WideShelf.java", SHELF),
                ("shop/till/Till.java", before),
            ];
            let (_project_at, _index_at, project, buffer) =
                writing_into(&files, "shop/till/Till.java", cx).await;
            accepting(&project, &buffer, "WideSh", "WideShelf", cx).await;
            assert_eq!(text_of(&buffer, cx), after, "{before}");
        }
    }
}
