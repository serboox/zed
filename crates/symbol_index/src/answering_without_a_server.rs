#[cfg(test)]
mod tests {
    use editor::SemanticsProvider as _;
    use fs::FakeFs;
    use gpui::{Entity, TestAppContext};
    use language::Buffer;
    use project::Project;
    use settings::SettingsStore;
    use text::ToOffset as _;

    use crate::call_hierarchy;
    use crate::index_semantics::IndexFirst;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    /// A project that exists twice over at one path, the way this crate's own
    /// tests build one: the editor reads the in-memory filesystem every test
    /// here uses, and the index reads the real directory, because it walks the
    /// disk with the standard library rather than through the editor.
    async fn a_project(
        files: &[(&str, &str)],
        cx: &mut TestAppContext,
    ) -> (tempfile::TempDir, Entity<Project>) {
        let held = tempfile::tempdir().expect("a directory to put a project in");
        let mut tree = serde_json::Map::new();
        for (name, contents) in files {
            std::fs::write(held.path().join(name), contents).expect("a project file on disk");
            tree.insert(
                (*name).to_string(),
                serde_json::Value::String((*contents).to_string()),
            );
        }
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(held.path(), serde_json::Value::Object(tree))
            .await;
        let project = Project::test(fs, [held.path()], cx).await;
        (held, project)
    }

    const DECLARES: &str = "pub fn take_stock() -> u32 {\n    1\n}\n";
    const CALLS: &str = "pub fn main() {\n    let held = take_stock();\n}\n";

    /// The project, its index, and the buffer of the file that does the
    /// calling -- with the provider built over both, exactly as `init` builds
    /// it for every editor.
    async fn a_project_that_calls_what_another_file_declares(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Entity<Project>,
        Entity<Buffer>,
        IndexFirst,
    ) {
        init_test(cx);
        let (project_at, project) = a_project(&[("one.rs", DECLARES), ("two.rs", CALLS)], cx).await;

        let index_at = tempfile::tempdir().expect("a directory for the index's own files");
        let index = cx.update(|cx| {
            crate::ensure_index_at(project.clone(), index_at.path().join("symbol_index"), cx)
        });
        cx.run_until_parked();

        let calling = project
            .update(cx, |project, cx| {
                project.open_local_buffer(project_at.path().join("two.rs"), cx)
            })
            .await
            .expect("the calling file opens");
        let over = IndexFirst::over(&project, &index);
        (project_at, index_at, project, calling, over)
    }

    /// Where `name` is written in the buffer, as an anchor the provider takes.
    fn at_the_name(buffer: &Entity<Buffer>, name: &str, cx: &mut TestAppContext) -> text::Anchor {
        buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let text = snapshot.text();
            let at = text.find(name).expect("the name is in this buffer");
            snapshot.anchor_before(at + 1)
        })
    }

    /// What a location points at, as the reader would see it: which file, and
    /// which words.
    fn what_it_points_at(
        location: &language::Location,
        cx: &mut TestAppContext,
    ) -> (String, String) {
        location.buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let path = buffer
                .file()
                .expect("a location points into a file of the project")
                .path()
                .to_string();
            let range =
                location.range.start.to_offset(&snapshot)..location.range.end.to_offset(&snapshot);
            (path, snapshot.text_for_range(range).collect())
        })
    }

    #[gpui::test]
    async fn go_to_definition_lands_on_the_declaration_with_no_server(cx: &mut TestAppContext) {
        let (_project_at, _index_at, _project, calling, over) =
            a_project_that_calls_what_another_file_declares(cx).await;
        let position = at_the_name(&calling, "take_stock", cx);

        let answered = cx
            .update(|cx| {
                over.definitions(&calling, position, editor::GotoDefinitionKind::Symbol, cx)
            })
            .expect("the index takes the question")
            .await
            .expect("and answers it")
            .expect("with somewhere to go");

        assert_eq!(answered.len(), 1, "{answered:?}");
        let (path, words) = what_it_points_at(&answered[0].target, cx);
        assert_eq!(path, "one.rs", "the declaring file");
        assert_eq!(words, "take_stock", "the name itself, not its line");
    }

    #[gpui::test]
    async fn find_all_references_answers_from_the_index_with_no_server(cx: &mut TestAppContext) {
        let (_project_at, _index_at, _project, calling, over) =
            a_project_that_calls_what_another_file_declares(cx).await;
        let position = at_the_name(&calling, "take_stock", cx);

        let answered = cx
            .update(|cx| over.references(&calling, position, cx))
            .expect("the index takes the question")
            .await
            .expect("and answers it")
            .expect("with places");

        let places: Vec<(String, String)> = answered
            .iter()
            .map(|location| what_it_points_at(location, cx))
            .collect();
        assert!(
            places
                .iter()
                .any(|(path, words)| path == "two.rs" && words == "take_stock"),
            "the call is one of the places: {places:?}"
        );
        assert!(
            places.iter().all(|(_, words)| words == "take_stock"),
            "every place is the name and nothing else: {places:?}"
        );
    }

    #[gpui::test]
    async fn hovering_shows_the_line_that_declares_the_name(cx: &mut TestAppContext) {
        let (_project_at, _index_at, _project, calling, over) =
            a_project_that_calls_what_another_file_declares(cx).await;
        let position = at_the_name(&calling, "take_stock", cx);

        let answered = cx
            .update(|cx| over.hover(&calling, position, cx))
            .expect("the index takes the question")
            .await
            .expect("and answers it");

        let shown: Vec<String> = answered
            .iter()
            .flat_map(|hover| hover.contents.iter())
            .map(|block| block.text.clone())
            .collect();
        assert!(
            shown
                .iter()
                .any(|text| text == "pub fn take_stock() -> u32 {"),
            "the declaring line is quoted: {shown:?}"
        );
        assert!(
            shown.iter().any(|text| text.contains("one.rs")),
            "and where it lives is said: {shown:?}"
        );
    }

    const SHOP: &str = "\
pub fn take_stock() -> u32 {
    1
}

pub fn hand_over() {}
";

    /// One file that calls what another declares, three ways over: from a
    /// method nested in an `impl`, from a free function, and from outside
    /// every declaration in the file.
    const STORE: &str = "\
pub struct Shelf;

impl Shelf {
    pub fn restock(&self) {
        take_stock();
    }
}

pub fn open_up() {
    take_stock();
    hand_over();
    let held = LIMIT;
}

seed!(take_stock);
use crate::shop::take_stock as counted_again;

pub const LIMIT: u32 = 10;
";

    /// A project with no language server anywhere near it -- none is
    /// registered, none is started -- and its index built over the real
    /// directory the files are in.
    async fn a_project_with_no_server(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Entity<Project>,
        Entity<crate::SymbolIndex>,
    ) {
        init_test(cx);
        let (project_at, project) = a_project(&[("shop.rs", SHOP), ("store.rs", STORE)], cx).await;
        let index_at = tempfile::tempdir().expect("a directory for the index's own files");
        let index = cx.update(|cx| {
            crate::ensure_index_at(project.clone(), index_at.path().join("symbol_index"), cx)
        });
        // The index is built in the background, and reading it before the
        // build has finished reads an empty one.
        cx.run_until_parked();
        (project_at, index_at, project, index)
    }

    /// What a caller or callee is, as a reader would name it.
    fn named(found: &[call_hierarchy::Called]) -> Vec<(String, String)> {
        found
            .iter()
            .map(|one| (one.name.clone(), one.kind.clone()))
            .collect()
    }

    #[gpui::test]
    async fn incoming_calls_name_the_calling_function_with_no_server(cx: &mut TestAppContext) {
        let (_project_at, _index_at, _project, index) = a_project_with_no_server(cx).await;

        let callers = cx
            .update(|cx| call_hierarchy::incoming(&index, "rust", "take_stock", cx))
            .expect("the index takes the question")
            .await;
        let named = named(&callers);

        assert!(
            named.contains(&("open_up".to_string(), "function_item".to_string())),
            "the free function that calls it: {named:?}"
        );
        // The declaration the call is written inside, not the `impl` block
        // that declaration is written inside.
        assert!(
            named.contains(&("restock".to_string(), "function_item".to_string())),
            "the method that calls it, and not the impl block: {named:?}"
        );
        assert!(
            !named.iter().any(|(_, kind)| kind == "impl_item"),
            "the impl block is not the caller: {named:?}"
        );
        // What a starting line alone cannot get right: the names written after
        // `open_up` are not written inside it, and the function is named once.
        assert!(
            callers.iter().any(|one| one.at_file_scope()),
            "a call outside every declaration is said to be exactly that: {named:?}"
        );
        assert_eq!(
            named.iter().filter(|(name, _)| name == "open_up").count(),
            1,
            "{named:?}"
        );
    }

    #[gpui::test]
    async fn outgoing_calls_name_what_the_function_calls_with_no_server(cx: &mut TestAppContext) {
        let (_project_at, _index_at, _project, index) = a_project_with_no_server(cx).await;

        let called = cx
            .update(|cx| call_hierarchy::outgoing(&index, "rust", "open_up", cx))
            .expect("the index takes the question")
            .await;
        let named = named(&called);

        assert!(
            named.contains(&("take_stock".to_string(), "function_item".to_string())),
            "{named:?}"
        );
        assert!(
            named.contains(&("hand_over".to_string(), "function_item".to_string())),
            "{named:?}"
        );
        // A name read as a value is not a call, and the call written inside the
        // method above is not this function's.
        assert!(
            !named.iter().any(|(name, _)| name == "LIMIT"),
            "a constant read is not a call: {named:?}"
        );
        assert_eq!(named.len(), 2, "{named:?}");
    }

    /// The other half of the same question: what the method calls is the
    /// method's own, and nothing the file's other functions call.
    #[gpui::test]
    async fn outgoing_calls_are_bounded_by_the_declaration_they_were_asked_about(
        cx: &mut TestAppContext,
    ) {
        let (_project_at, _index_at, _project, index) = a_project_with_no_server(cx).await;

        let called = cx
            .update(|cx| call_hierarchy::outgoing(&index, "rust", "take_stock", cx))
            .expect("the index takes the question")
            .await;
        assert!(
            called.is_empty(),
            "the declaration calls nothing: {:?}",
            named(&called)
        );
    }

    /// The root of the tree: the declaration the cursor is on.
    #[gpui::test]
    async fn the_declaration_under_the_cursor_roots_the_tree(cx: &mut TestAppContext) {
        let (project_at, _index_at, project, index) = a_project_with_no_server(cx).await;
        let calling = project
            .update(cx, |project, cx| {
                project.open_local_buffer(project_at.path().join("store.rs"), cx)
            })
            .await
            .expect("the calling file opens");
        let position = calling.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let at = snapshot
                .text()
                .find("open_up")
                .expect("the name is in this buffer");
            snapshot.offset_to_point_utf16(at + 1)
        });

        let root = cx
            .update(|cx| call_hierarchy::declaration_under(&index, &calling, position, cx))
            .expect("the index knows where this name is declared");
        assert_eq!(root.name, "open_up");
        assert_eq!(root.kind, "function_item");
        assert!(!root.at_file_scope());
    }

    const SHELVES: &str = "\
pub struct Shelf;

pub fn take_stock() -> u32 {
    1
}
";

    const USES: &str = "\
pub fn open_up() {
    let shelf = Shelf;
    let held = take_stock();
}
";

    /// A project whose second file names both a type and a function that its
    /// first file declares, with the provider built over its index.
    async fn a_project_that_names_a_type_and_a_function(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Entity<Project>,
        Entity<Buffer>,
        IndexFirst,
    ) {
        init_test(cx);
        let (project_at, project) = a_project(&[("one.rs", SHELVES), ("two.rs", USES)], cx).await;
        let index_at = tempfile::tempdir().expect("a directory for the index's own files");
        let index = cx.update(|cx| {
            crate::ensure_index_at(project.clone(), index_at.path().join("symbol_index"), cx)
        });
        // The index is built in the background, and reading it before the
        // build has finished reads an empty one.
        cx.run_until_parked();

        let using = project
            .update(cx, |project, cx| {
                project.open_local_buffer(project_at.path().join("two.rs"), cx)
            })
            .await
            .expect("the file that names them opens");
        let over = IndexFirst::over(&project, &index);
        (project_at, index_at, project, using, over)
    }

    /// Where a go-to of `kind` lands, as the reader would see it, or nothing
    /// where the question was answered with nowhere to go.
    async fn where_a_goto_lands(
        over: &IndexFirst,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        kind: editor::GotoDefinitionKind,
        cx: &mut TestAppContext,
    ) -> Option<(String, String)> {
        let answered = cx
            .update(|cx| over.definitions(buffer, position, kind, cx))
            .expect("the provider always hands the question on")
            .await
            .expect("and it answers");
        let found = answered?;
        let first = found.first()?;
        Some(what_it_points_at(&first.target, cx))
    }

    #[gpui::test]
    async fn each_go_to_kind_either_lands_where_the_index_says_or_says_it_cannot(
        cx: &mut TestAppContext,
    ) {
        let (_project_at, _index_at, _project, using, over) =
            a_project_that_names_a_type_and_a_function(cx).await;
        let at_the_type = at_the_name(&using, "Shelf", cx);
        let at_the_function = at_the_name(&using, "take_stock", cx);

        // A declaration is the very thing the index records, so the key lands.
        assert_eq!(
            where_a_goto_lands(
                &over,
                &using,
                at_the_function,
                editor::GotoDefinitionKind::Declaration,
                cx
            )
            .await,
            Some(("one.rs".to_string(), "take_stock".to_string())),
            "go to declaration lands on the declaring line"
        );

        // A type definition is reachable from the type's own name.
        assert_eq!(
            where_a_goto_lands(
                &over,
                &using,
                at_the_type,
                editor::GotoDefinitionKind::Type,
                cx
            )
            .await,
            Some(("one.rs".to_string(), "Shelf".to_string())),
            "go to type definition lands on the type's declaration"
        );

        // And from nothing else: what type a function's result has needs
        // inference, so the reader is told rather than sent somewhere wrong.
        assert_eq!(
            where_a_goto_lands(
                &over,
                &using,
                at_the_function,
                editor::GotoDefinitionKind::Type,
                cx
            )
            .await,
            None,
            "no type is claimed for the name of a function"
        );
        let said = cx
            .update(|cx| {
                over.why_a_goto_finds_nothing(
                    editor::GotoDefinitionKind::Type,
                    &using,
                    at_the_function,
                    cx,
                )
            })
            .expect("the reader is told why");
        assert!(
            said.contains("type") && said.contains("language server"),
            "{said}"
        );

        // Nothing is built on a plain struct.
        assert_eq!(
            where_a_goto_lands(
                &over,
                &using,
                at_the_type,
                editor::GotoDefinitionKind::Implementation,
                cx
            )
            .await,
            None,
            "no implementation is claimed, even for a type the index knows"
        );
        let said = cx
            .update(|cx| {
                over.why_a_goto_finds_nothing(
                    editor::GotoDefinitionKind::Implementation,
                    &using,
                    at_the_type,
                    cx,
                )
            })
            .expect("the reader is told why");
        assert!(
            said.contains("implement") && said.contains("language server"),
            "{said}"
        );
    }

    /// The words a range covers in the buffer it points into.
    fn words_in(
        buffer: &Entity<Buffer>,
        range: std::ops::Range<text::Anchor>,
        cx: &mut TestAppContext,
    ) -> String {
        buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let from = range.start.to_offset(&snapshot);
            let to = range.end.to_offset(&snapshot);
            snapshot.text_for_range(from..to).collect()
        })
    }

    #[gpui::test]
    async fn holding_cmd_over_a_name_underlines_it_and_nothing_the_index_declines(
        cx: &mut TestAppContext,
    ) {
        let (_project_at, _index_at, _project, using, over) =
            a_project_that_names_a_type_and_a_function(cx).await;

        let at_the_function = at_the_name(&using, "take_stock", cx);
        let underlined = cx
            .update(|cx| over.link_candidate_range(&using, at_the_function, cx))
            .expect("a name the index can open reads as navigable");
        assert_eq!(
            words_in(&using, underlined, cx),
            "take_stock",
            "the whole name and nothing around it"
        );

        // A word nothing declares: nothing is underlined, so nothing reads as
        // navigable where clicking it would not move the reader.
        let at_a_keyword = at_the_name(&using, "let", cx);
        assert!(
            cx.update(|cx| over.link_candidate_range(&using, at_a_keyword, cx))
                .is_none(),
            "a word the index has no declaration for is not underlined"
        );
    }

    #[gpui::test]
    async fn a_name_the_project_declares_twice_offers_both_and_acts_on_neither(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let twice = "pub fn hand_over() {}\n";
        let (project_at, project) = a_project(
            &[
                ("one.rs", twice),
                ("two.rs", twice),
                ("three.rs", "pub fn open_up() {\n    hand_over();\n}\n"),
            ],
            cx,
        )
        .await;
        let index_at = tempfile::tempdir().expect("a directory for the index's own files");
        let index = cx.update(|cx| {
            crate::ensure_index_at(project.clone(), index_at.path().join("symbol_index"), cx)
        });
        cx.run_until_parked();
        let calling = project
            .update(cx, |project, cx| {
                project.open_local_buffer(project_at.path().join("three.rs"), cx)
            })
            .await
            .expect("the calling file opens");
        let over = IndexFirst::over(&project, &index);
        let position = at_the_name(&calling, "hand_over", cx);

        assert!(
            cx.update(|cx| over.link_candidate_range(&calling, position, cx))
                .is_some(),
            "a name with something to show for it is underlined"
        );
        assert_eq!(
            every_place_a_goto_offers(&over, &calling, position, cx).await,
            vec![
                ("one.rs".to_string(), 0, "hand_over".to_string()),
                ("two.rs".to_string(), 0, "hand_over".to_string()),
            ]
        );

        assert!(
            shows_no_card(&over, &calling, position, cx).await,
            "a card quotes one declaration, and one of the two would be a guess"
        );
        assert!(
            cx.update(|cx| over.references(&calling, position, cx))
                .is_none(),
            "nor are the uses of one told from those of the other"
        );
        let inside_the_call = calling.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let at = snapshot.text().find("over(").expect("the call");
            snapshot.anchor_before(at + "over(".len())
        });
        assert!(
            cx.update(|cx| over.signature_help(&calling, inside_the_call, cx))
                .is_none(),
            "nor is a signature picked"
        );
    }

    async fn shows_no_card(
        over: &IndexFirst,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut TestAppContext,
    ) -> bool {
        match cx.update(|cx| over.hover(buffer, position, cx)) {
            Some(asked) => asked.await.is_none_or(|cards| cards.is_empty()),
            None => true,
        }
    }

    /// Every place a go-to-definition answers with, in the order given.
    async fn every_place_a_goto_offers(
        over: &IndexFirst,
        buffer: &Entity<Buffer>,
        position: text::Anchor,
        cx: &mut TestAppContext,
    ) -> Vec<(String, u32, String)> {
        let answered = cx
            .update(|cx| over.definitions(buffer, position, editor::GotoDefinitionKind::Symbol, cx))
            .expect("the provider always hands the question on")
            .await
            .expect("and it answers")
            .unwrap_or_default();
        answered
            .iter()
            .map(|link| row_and_words_of(&link.target, cx))
            .collect()
    }

    /// Nothing says what type `held` has, and a member's name alone never says
    /// whose it is.
    #[gpui::test]
    async fn a_method_several_types_declare_offers_them_nearest_first(cx: &mut TestAppContext) {
        let far = "pub struct Far;\nimpl Far {\n    pub fn sweep(&self) {}\n}\n";
        let (_project_at, _index_at, _project, using, over) = a_project_open_at(
            &[
                ("a_far.rs", far),
                (
                    "uses.rs",
                    "pub fn open_up() {\n    let held = near();\n    held.sweep();\n}\n\
                     pub struct Near;\nimpl Near {\n    pub fn sweep(&self) {}\n}\n",
                ),
            ],
            "uses.rs",
            cx,
        )
        .await;
        let position = at_the_name(&using, "sweep", cx);
        assert_eq!(
            every_place_a_goto_offers(&over, &using, position, cx).await,
            vec![
                ("uses.rs".to_string(), 6, "sweep".to_string()),
                ("a_far.rs".to_string(), 2, "sweep".to_string()),
            ]
        );
    }

    #[gpui::test]
    async fn a_method_on_an_unknown_value_is_not_the_one_function_called_that(
        cx: &mut TestAppContext,
    ) {
        let (_project_at, _index_at, _project, using, over) = a_project_open_at(
            &[
                ("one.rs", "pub fn repeat() {}\n"),
                (
                    "uses.rs",
                    "pub fn open_up() {\n    held().repeat(3);\n    repeat();\n}\n",
                ),
            ],
            "uses.rs",
            cx,
        )
        .await;
        let position = at_the_name(&using, "repeat(3)", cx);
        assert!(
            every_place_a_goto_offers(&over, &using, position, cx)
                .await
                .is_empty()
        );
        assert!(shows_no_card(&over, &using, position, cx).await);
        let position = at_the_name(&using, "repeat();", cx);
        assert_eq!(
            every_place_a_goto_offers(&over, &using, position, cx).await,
            vec![("one.rs".to_string(), 0, "repeat".to_string())]
        );
    }

    #[gpui::test]
    async fn what_makes_a_java_value_leads_to_its_constructor_and_its_type_to_the_class(
        cx: &mut TestAppContext,
    ) {
        let (_project_at, _index_at, _project, using, over) = a_project_open_at(
            &[
                (
                    "Shelf.java",
                    "class Shelf {\n    Shelf() {}\n    Shelf(int deep) {}\n    \
                     Shelf(String name) {}\n}\n",
                ),
                (
                    "Uses.java",
                    "class Uses {\n    Shelf one = new Shelf();\n    \
                     Object two = new Shelf(2);\n}\n",
                ),
            ],
            "Uses.java",
            cx,
        )
        .await;
        let shelf = |row: u32| ("Shelf.java".to_string(), row, "Shelf".to_string());
        for (written, expected) in [
            ("Shelf one", vec![shelf(0)]),
            ("Shelf()", vec![shelf(1)]),
            ("Shelf(2)", vec![shelf(2), shelf(3)]),
        ] {
            let position = at_the_name(&using, written, cx);
            assert_eq!(
                every_place_a_goto_offers(&over, &using, position, cx).await,
                expected,
                "{written}"
            );
        }
        let position = at_the_name(&using, "Shelf()", cx);
        assert_eq!(
            where_a_goto_lands(
                &over,
                &using,
                position,
                editor::GotoDefinitionKind::Type,
                cx
            )
            .await,
            Some(("Shelf.java".to_string(), "Shelf".to_string())),
            "the type of what is made is the class"
        );
    }

    #[gpui::test]
    async fn a_rust_module_leads_to_the_start_of_its_file(cx: &mut TestAppContext) {
        let (_project_at, _index_at, _project, using, over) = a_project_open_at(
            &[
                (
                    "Cargo.toml",
                    "[package]\nname = \"shop\"\n\n[lib]\npath = \"lib.rs\"\n",
                ),
                ("lib.rs", "mod shelf;\n"),
                ("shelf.rs", "// The shelf is here.\npub fn sweep() {}\n"),
            ],
            "lib.rs",
            cx,
        )
        .await;
        let position = at_the_name(&using, "shelf", cx);
        assert_eq!(
            every_place_a_goto_offers(&over, &using, position, cx).await,
            vec![("shelf.rs".to_string(), 0, String::new())]
        );
    }

    const TWO_SHELVES: &str = "\
pub trait Sweeps { fn sweep(&self, deep: u8); }
pub struct Near;
impl Sweeps for Near {
    fn sweep(&self, deep: u8) {}
}
pub struct Far;
impl Far {
    pub fn sweep(&self) {}
    pub fn dust(&self) {}
}
";

    #[gpui::test]
    async fn a_member_is_the_one_of_the_type_its_receiver_is_declared_with(
        cx: &mut TestAppContext,
    ) {
        let (_project_at, _index_at, _project, using, over) = a_project_open_at(
            &[
                ("shelf.rs", TWO_SHELVES),
                (
                    "uses.rs",
                    "pub fn open_up(held: &Near) {\n    held.sweep(1);\n    held.dust();\n}\n",
                ),
            ],
            "uses.rs",
            cx,
        )
        .await;
        let position = at_the_name(&using, "sweep", cx);
        assert_eq!(
            every_place_a_goto_offers(&over, &using, position, cx).await,
            vec![("shelf.rs".to_string(), 3, "sweep".to_string())]
        );
        assert!(
            !shows_no_card(&over, &using, position, cx).await,
            "one declaration is meant, so it is quoted"
        );
        let inside_the_call = using.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let at = snapshot.text().find("sweep(").expect("the call");
            snapshot.anchor_before(at + "sweep(".len())
        });
        assert!(
            cx.update(|cx| over.signature_help(&using, inside_the_call, cx))
                .expect("the index takes the question")
                .await
                .is_some()
        );

        let position = at_the_name(&using, "dust", cx);
        assert!(
            cx.update(|cx| over.link_candidate_range(&using, position, cx))
                .is_none(),
            "the one `dust` of the project is a method of the other type"
        );
    }

    #[gpui::test]
    async fn the_parameter_of_the_argument_that_is_written_is_marked(cx: &mut TestAppContext) {
        let (_project_at, _index_at, _project, using, over) = a_project_open_at(
            &[
                (
                    "shelf.rs",
                    "pub fn hand_over(\n    book: \u{26}str, // a title (or more\n\n    \
                     to: (u8, u8),\n) {\n}\n",
                ),
                (
                    "uses.rs",
                    "pub fn open_up() {\n    hand_over(\"a, b\", (1, 2));\n}\n",
                ),
            ],
            "uses.rs",
            cx,
        )
        .await;
        for (behind, marked) in [
            ("hand_over(", "book: &str"),
            ("\"a, b\"", "book: &str"),
            ("\"a, b\", (1, ", "to: (u8, u8)"),
        ] {
            let inside_the_call = using.read_with(cx, |buffer, _| {
                let snapshot = buffer.snapshot();
                let at = snapshot.text().find(behind).expect("the call");
                snapshot.anchor_before(at + behind.len())
            });
            let help = cx
                .update(|cx| over.signature_help(&using, inside_the_call, cx))
                .expect("the index takes the question")
                .await
                .expect("and it answers");
            let signature = &help[0].signatures[0];
            assert_eq!(
                signature.label.as_ref(),
                "pub fn hand_over(book: &str, to: (u8, u8)) {"
            );
            let found: Vec<&str> = signature
                .highlights
                .iter()
                .map(|(range, _)| &signature.label[range.clone()])
                .collect();
            assert_eq!(found, [marked], "behind {behind}");
        }
    }

    #[gpui::test]
    async fn the_references_of_a_member_leave_out_those_on_another_type(cx: &mut TestAppContext) {
        for (last_line, expected) in [
            (
                "fn three(held: &Near) { held.sweep(3); }\n",
                Some(vec![0, 2]),
            ),
            // One place that does not say whose member it writes is enough:
            // the name is declared more than once.
            ("fn three() { held().sweep(3); }\n", None),
        ] {
            let uses = format!(
                "fn one(held: &Near) {{ held.sweep(1); }}\n\
                 fn two(held: &Far) {{ held.sweep(); }}\n\
                 {last_line}"
            );
            let (_project_at, _index_at, _project, using, over) = a_project_open_at(
                &[("shelf.rs", TWO_SHELVES), ("uses.rs", &uses)],
                "uses.rs",
                cx,
            )
            .await;
            let position = at_the_name(&using, "sweep", cx);
            let answered = cx
                .update(|cx| over.references(&using, position, cx))
                .expect("the index takes the question")
                .await
                .expect("and does not fail");
            let rows: Option<Vec<u32>> = answered.map(|places| {
                places
                    .iter()
                    .map(|location| row_and_words_of(location, cx).1)
                    .collect()
            });
            assert_eq!(rows, expected, "{last_line}");
        }
    }

    #[gpui::test]
    async fn an_implementation_is_found_below_the_annotation_it_starts_with(
        cx: &mut TestAppContext,
    ) {
        let (_project_at, _index_at, _project, declaring, over) = a_project_open_at(
            &[
                ("Sweeps.java", "interface Sweeps {\n    void sweep();\n}\n"),
                (
                    "Near.java",
                    "class Near implements Sweeps {\n    @Override\n    public void sweep() {}\n}\n",
                ),
                (
                    "Far.java",
                    "class Far implements Sweeps {\n    @Override\n    public void sweep() {}\n}\n",
                ),
            ],
            "Sweeps.java",
            cx,
        )
        .await;
        let position = at_the_name(&declaring, "sweep", cx);
        let answered = cx
            .update(|cx| {
                over.definitions(
                    &declaring,
                    position,
                    editor::GotoDefinitionKind::Implementation,
                    cx,
                )
            })
            .expect("the provider always hands the question on")
            .await
            .expect("and it answers")
            .unwrap_or_default();
        let landed: Vec<_> = answered
            .iter()
            .map(|link| row_and_words_of(&link.target, cx))
            .collect();
        assert_eq!(
            landed,
            vec![
                ("Far.java".to_string(), 2, "sweep".to_string()),
                ("Near.java".to_string(), 2, "sweep".to_string()),
            ]
        );
    }

    #[gpui::test]
    async fn go_to_implementation_leads_from_a_trait_to_its_types_and_methods(
        cx: &mut TestAppContext,
    ) {
        let (_project_at, _index_at, _project, declaring, over) =
            a_project_open_at(&[("shelf.rs", TWO_SHELVES)], "shelf.rs", cx).await;
        for (name, expected) in [
            (
                "Sweeps",
                Some(("shelf.rs".to_string(), 1, "Near".to_string())),
            ),
            (
                "sweep",
                Some(("shelf.rs".to_string(), 3, "sweep".to_string())),
            ),
            ("Far", None),
        ] {
            let position = at_the_name(&declaring, name, cx);
            let answered = cx
                .update(|cx| {
                    over.definitions(
                        &declaring,
                        position,
                        editor::GotoDefinitionKind::Implementation,
                        cx,
                    )
                })
                .expect("the provider always hands the question on")
                .await
                .expect("and it answers")
                .unwrap_or_default();
            let landed: Vec<_> = answered
                .iter()
                .map(|link| row_and_words_of(&link.target, cx))
                .collect();
            assert_eq!(landed, Vec::from_iter(expected), "{name}");
        }
    }

    /// What the store no longer holds by the time the background gets to it is
    /// not in the answer, which it would be had the foreground asked.
    #[gpui::test]
    async fn implementations_are_looked_for_away_from_the_foreground(cx: &mut TestAppContext) {
        let (_project_at, index_at, _project, declaring, over) = a_project_open_at(
            &[
                ("Sweeps.java", "interface Sweeps {}\n"),
                ("Near.java", "class Near implements Sweeps {}\n"),
            ],
            "Sweeps.java",
            cx,
        )
        .await;
        let position = at_the_name(&declaring, "Sweeps", cx);
        let ask = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                over.definitions(
                    &declaring,
                    position,
                    editor::GotoDefinitionKind::Implementation,
                    cx,
                )
            })
            .expect("the provider always hands the question on")
        };
        let found = ask(cx).await.expect("an answer").unwrap_or_default();
        assert_eq!(found.len(), 1, "{found:?}");

        let answer = ask(cx);
        let store = std::fs::read_dir(index_at.path().join("symbol_index"))
            .expect("the directory of the index")
            .filter_map(|entry| Some(entry.ok()?.path()))
            .find(|path| path.extension().is_some_and(|extension| extension == "db"))
            .expect("the store");
        semantic_index::symbols::Symbols::open(&store)
            .expect("the store opens")
            .forget("Near.java")
            .expect("forgetting the file");
        assert_eq!(
            answer.await.expect("an answer").unwrap_or_default().len(),
            0
        );
    }

    /// One project per language, each with the only declaration of `client` in
    /// one file and a local of that name in the other. The first `client` of
    /// the second file is the binding, the last is a use of it.
    #[gpui::test]
    async fn a_local_leads_to_its_binding_and_not_to_the_one_thing_the_project_calls_that(
        cx: &mut TestAppContext,
    ) {
        for (declares, uses) in [
            (
                ("one.go", "package shop\n\nvar client = 1\n"),
                (
                    "two.go",
                    "package shop\n\nfunc open(client int) int {\n\treturn client\n}\n",
                ),
            ),
            (
                ("one.c", "int client(void) { return 1; }\n"),
                (
                    "two.c",
                    "int open_up(int client) {\n    return client;\n}\n",
                ),
            ),
            (
                ("one.cpp", "int client = 1;\n"),
                (
                    "two.cpp",
                    "int open_up() {\n    auto client = 2;\n    return client;\n}\n",
                ),
            ),
            (
                ("one.rs", "pub fn client() {}\n"),
                (
                    "two.rs",
                    "pub fn open_up(client: u8) -> u8 {\n    client\n}\n",
                ),
            ),
            (
                ("One.java", "class One {\n    int client;\n}\n"),
                (
                    "Two.java",
                    "class Two {\n    int open(int client) {\n        return client;\n    }\n}\n",
                ),
            ),
        ] {
            let (_project_at, _index_at, _project, using, over) =
                a_project_open_at(&[declares, uses], uses.0, cx).await;
            let (binding, used) = using.read_with(cx, |buffer, _| {
                let snapshot = buffer.snapshot();
                let text = snapshot.text();
                let first = text.find("client").expect("the binding");
                let last = text.rfind("client").expect("the use");
                (
                    (snapshot.offset_to_point(first).row, first),
                    (
                        snapshot.offset_to_point(last).row,
                        snapshot.anchor_before(last + 1),
                    ),
                )
            });
            let here = |row: u32| (uses.0.to_string(), row, "client".to_string());

            assert_eq!(
                every_place_a_goto_offers(&over, &using, used.1, cx).await,
                vec![here(binding.0)],
                "{}",
                uses.0
            );
            let answered = cx
                .update(|cx| over.references(&using, used.1, cx))
                .expect("a local is answered about")
                .await
                .expect("and answered")
                .expect("with places");
            let places: Vec<_> = answered
                .iter()
                .map(|location| row_and_words_of(location, cx))
                .collect();
            assert_eq!(places, vec![here(binding.0), here(used.0)], "{}", uses.0);
            let highlighted = cx
                .update(|cx| over.document_highlights(&using, used.1, cx))
                .expect("a local is underlined")
                .await
                .expect("and answered");
            assert_eq!(highlighted.len(), 2, "{}", uses.0);
            assert!(
                shows_no_card(&over, &using, used.1, cx).await,
                "{}: a card about the project's `client` is a card about something else",
                uses.0
            );
        }
    }

    /// The buffer is what the reader sees, saved or not.
    #[gpui::test]
    async fn a_local_that_has_not_been_saved_yet_is_answered_about(cx: &mut TestAppContext) {
        let (_project_at, _index_at, _project, using, over) =
            a_project_open_at(&[("one.go", "package shop\n")], "one.go", cx).await;
        let before = at_the_name(&using, "shop", cx);
        assert!(
            every_place_a_goto_offers(&over, &using, before, cx)
                .await
                .is_empty()
        );
        using.update(cx, |buffer, cx| {
            let end = buffer.len();
            buffer.edit(
                [(end..end, "\nfunc open(held int) int { return held }\n")],
                None,
                cx,
            );
        });
        let used = using.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let at = snapshot.text().rfind("held").expect("the use");
            snapshot.anchor_before(at + 1)
        });
        assert_eq!(
            every_place_a_goto_offers(&over, &using, used, cx).await,
            vec![("one.go".to_string(), 2, "held".to_string())]
        );
    }

    /// Where a place points, down to the row, so that a position given for a
    /// file nobody edited can be checked and not just its file name.
    fn row_and_words_of(
        location: &language::Location,
        cx: &mut TestAppContext,
    ) -> (String, u32, String) {
        location.buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let path = buffer
                .file()
                .expect("a location points into a file of the project")
                .path()
                .to_string();
            let from = location.range.start.to_offset(&snapshot);
            let to = location.range.end.to_offset(&snapshot);
            (
                path,
                snapshot.offset_to_point(from).row,
                snapshot.text_for_range(from..to).collect(),
            )
        })
    }

    #[gpui::test]
    async fn references_still_answer_with_an_unsaved_edit_and_leave_out_only_that_file(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let (project_at, project) = a_project(
            &[("one.rs", DECLARES), ("two.rs", CALLS), ("three.rs", CALLS)],
            cx,
        )
        .await;
        let index_at = tempfile::tempdir().expect("a directory for the index's own files");
        let index = cx.update(|cx| {
            crate::ensure_index_at(project.clone(), index_at.path().join("symbol_index"), cx)
        });
        cx.run_until_parked();
        let calling = project
            .update(cx, |project, cx| {
                project.open_local_buffer(project_at.path().join("two.rs"), cx)
            })
            .await
            .expect("the calling file opens");
        let over = IndexFirst::over(&project, &index);

        // One keystroke, which moves every row of this file below it and none
        // of any other file's.
        calling.update(cx, |buffer, cx| {
            buffer.edit(
                [(0..0, "// a line the file on disk does not have\n")],
                None,
                cx,
            );
        });
        cx.run_until_parked();
        assert!(
            calling.read_with(cx, |buffer, _| buffer.is_dirty()),
            "the file is being edited"
        );

        let position = at_the_name(&calling, "take_stock", cx);
        let answered = cx
            .update(|cx| over.references(&calling, position, cx))
            .expect("the index takes the question")
            .await
            .expect("and answers it")
            .expect("with places, rather than collapsing to nothing");

        let places: Vec<(String, u32, String)> = answered
            .iter()
            .map(|location| row_and_words_of(location, cx))
            .collect();
        assert!(
            places.iter().all(|(path, _, _)| path != "two.rs"),
            "the file being edited is left out rather than pointed at wrongly: {places:?}"
        );
        assert!(
            places.contains(&("three.rs".to_string(), 1, "take_stock".to_string())),
            "the call in a file nobody edited is there, on its own row: {places:?}"
        );
        assert!(
            places.iter().all(|(_, _, words)| words == "take_stock"),
            "every place given is the name itself, so no position is stale: {places:?}"
        );
    }

    /// The buffer of `opened` in a project of these files, with the provider
    /// built over the project's index.
    async fn a_project_open_at(
        files: &[(&str, &str)],
        opened: &str,
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        Entity<Project>,
        Entity<Buffer>,
        IndexFirst,
    ) {
        init_test(cx);
        let (project_at, project) = a_project(files, cx).await;
        let index_at = tempfile::tempdir().expect("a directory for the index's own files");
        let index = cx.update(|cx| {
            crate::ensure_index_at(project.clone(), index_at.path().join("symbol_index"), cx)
        });
        cx.run_until_parked();
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(project_at.path().join(opened), cx)
            })
            .await
            .expect("the file opens");
        let over = IndexFirst::over(&project, &index);
        (project_at, index_at, project, buffer, over)
    }

    #[gpui::test]
    async fn go_to_definition_lands_on_the_body_and_not_on_the_prototype(cx: &mut TestAppContext) {
        let (_project_at, _index_at, _project, using, over) = a_project_open_at(
            &[
                ("shelf.h", "int take_stock(void);\n"),
                ("shelf.c", "int take_stock(void) { return 1; }\n"),
                ("uses.c", "int open_up(void) { return take_stock(); }\n"),
            ],
            "uses.c",
            cx,
        )
        .await;
        let position = at_the_name(&using, "take_stock", cx);
        assert_eq!(
            where_a_goto_lands(
                &over,
                &using,
                position,
                editor::GotoDefinitionKind::Symbol,
                cx
            )
            .await,
            Some(("shelf.c".to_string(), "take_stock".to_string()))
        );
    }

    #[gpui::test]
    async fn a_name_only_another_language_declares_leads_nowhere(cx: &mut TestAppContext) {
        let (_project_at, _index_at, _project, using, over) = a_project_open_at(
            &[
                ("one.rs", DECLARES),
                (
                    "two.go",
                    "package shop\n\nfunc openUp() {\n\ttake_stock()\n}\n",
                ),
            ],
            "two.go",
            cx,
        )
        .await;
        let position = at_the_name(&using, "take_stock", cx);
        assert!(
            cx.update(|cx| over.link_candidate_range(&using, position, cx))
                .is_none(),
            "the Rust function is not what a Go file calls"
        );
    }
}
