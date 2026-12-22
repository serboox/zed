#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use collections::HashSet;
    use editor::SemanticsProvider as _;
    use fs::{FakeFs, Fs as _};
    use gpui::{Entity, TestAppContext};
    use language::{Buffer, Capability};
    use project::Project;
    use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
    use semantic_index::dependencies::{
        Dependencies, GoSources, JavaSources, RustSources, Toolchains,
    };
    use settings::SettingsStore;
    use text::ToOffset as _;

    use crate::SymbolIndex;
    use crate::index_semantics::IndexFirst;

    struct Opened {
        held: tempfile::TempDir,
        project: Entity<Project>,
        index: Entity<SymbolIndex>,
        buffer: Entity<Buffer>,
        over: IndexFirst,
    }

    /// A project beside a Go toolchain, both on the disk the index reads and on
    /// the one the editor does.
    async fn a_project_beside_a_toolchain(
        files: &[(&str, &str)],
        opened: &str,
        cx: &mut TestAppContext,
    ) -> Opened {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            trusted_worktrees::init(Default::default(), cx);
        });
        let held = tempfile::tempdir().expect("a directory");
        let fs = FakeFs::new(cx.executor());
        for (name, contents) in files {
            let path = held.path().join(name);
            let directory = path.parent().expect("a file is in a directory");
            std::fs::create_dir_all(directory).expect("the file's directory");
            std::fs::write(&path, contents).expect("a file on disk");
            fs.create_dir(directory).await.expect("the same directory");
            fs.insert_file(&path, contents.as_bytes().to_vec()).await;
        }
        let root = held.path().join("project");
        let project = Project::test(fs, [root.as_path()], cx).await;
        let index = cx.update(|cx| {
            crate::ensure_index_at(project.clone(), held.path().join("symbol_index"), cx)
        });
        let toolchains = Toolchains::at(
            GoSources {
                root: Some(held.path().join("goroot")),
                module_cache: None,
            },
            RustSources::default(),
            JavaSources::default(),
            Vec::new(),
        );
        let dependencies = Dependencies::new(held.path().join("dependencies"), toolchains);
        index.update(cx, |index, _| {
            index.use_dependencies(Arc::new(dependencies));
        });
        cx.run_until_parked();

        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(root.join(opened), cx)
            })
            .await
            .expect("the file opens");
        let over = IndexFirst::over(&project, &index);
        Opened {
            held,
            project,
            index,
            buffer,
            over,
        }
    }

    impl Opened {
        fn trust(&self, cx: &mut TestAppContext) {
            let worktree_id = self
                .index
                .read_with(cx, |index, _| index.worktree_id())
                .expect("the project has a directory");
            let worktree_store = self
                .project
                .read_with(cx, |project, _| project.worktree_store());
            cx.update(|cx| {
                TrustedWorktrees::try_get_global(cx)
                    .expect("trust is kept")
                    .update(cx, |trusted_worktrees, cx| {
                        trusted_worktrees.trust(
                            &worktree_store,
                            HashSet::from_iter([PathTrust::Worktree(worktree_id)]),
                            cx,
                        );
                    });
            });
        }

        fn inside(&self, written: &str, name: &str, cx: &mut TestAppContext) -> text::Anchor {
            self.buffer.read_with(cx, |buffer, _| {
                let snapshot = buffer.snapshot();
                let at = snapshot.text().find(written).expect("written in the file");
                let name_at = written.rfind(name).expect("the name is in what is written");
                snapshot.anchor_before(at + name_at + 1)
            })
        }

        /// The file a go-to lands in relative to everything there is, the words
        /// it points at, and whether that file can be typed into.
        async fn landed(
            &self,
            written: &str,
            name: &str,
            cx: &mut TestAppContext,
        ) -> Option<(String, String, Capability)> {
            let position = self.inside(written, name, cx);
            let answered = cx.update(|cx| {
                self.over.definitions(
                    &self.buffer,
                    position,
                    editor::GotoDefinitionKind::Symbol,
                    cx,
                )
            })?;
            let found = answered.await.expect("an answer")?;
            let target = &found.first()?.target;
            Some(target.buffer.read_with(cx, |buffer, cx| {
                let snapshot = buffer.snapshot();
                let path: PathBuf = buffer
                    .file()
                    .and_then(|file| file.as_local())
                    .expect("a file of this disk")
                    .abs_path(cx);
                let path = path
                    .strip_prefix(self.held.path())
                    .expect("nothing of the machine's own")
                    .to_string_lossy()
                    .replace('\\', "/");
                let range =
                    target.range.start.to_offset(&snapshot)..target.range.end.to_offset(&snapshot);
                (
                    path,
                    snapshot.text_for_range(range).collect(),
                    buffer.capability(),
                )
            }))
        }
    }

    const HTTP: &str = "package http\n\ntype Response struct {\n\tStatus string\n}\n\n\
        // Get asks for a page.\nfunc Get(url string) (*Response, error) { return nil, nil }\n";

    const USES: &str = "package shop\n\nimport \"net/http\"\n\n\
        func open(held *http.Response) {\n\thttp.Get(\"near\")\n\t_ = held.Status\n\tGet()\n}\n";

    fn a_shop() -> Vec<(&'static str, &'static str)> {
        vec![
            ("goroot/src/net/http/client.go", HTTP),
            ("project/go.mod", "module example.com/shop\n"),
            ("project/uses.go", USES),
            ("project/other/get.go", "package other\n\nfunc Get() {}\n"),
        ]
    }

    #[gpui::test]
    async fn a_name_of_the_standard_library_opens_its_source_to_read(cx: &mut TestAppContext) {
        let opened = a_project_beside_a_toolchain(&a_shop(), "uses.go", cx).await;
        opened.trust(cx);
        let http = "goroot/src/net/http/client.go".to_string();
        for (written, name) in [
            ("http.Get", "Get"),
            ("http.Response", "Response"),
            ("held.Status", "Status"),
        ] {
            assert_eq!(
                opened.landed(written, name, cx).await,
                Some((http.clone(), name.to_string(), Capability::Read)),
                "{written}"
            );
        }
    }

    #[gpui::test]
    async fn nothing_outside_an_untrusted_project_is_read(cx: &mut TestAppContext) {
        let opened = a_project_beside_a_toolchain(&a_shop(), "uses.go", cx).await;
        assert_eq!(opened.landed("http.Get", "Get", cx).await, None);
        assert!(
            !opened.held.path().join("dependencies").exists(),
            "not even to be kept"
        );

        opened.trust(cx);
        assert!(opened.landed("http.Get", "Get", cx).await.is_some());
    }

    #[gpui::test]
    async fn a_card_and_a_signature_come_from_the_library_too(cx: &mut TestAppContext) {
        let opened = a_project_beside_a_toolchain(&a_shop(), "uses.go", cx).await;
        opened.trust(cx);
        let position = opened.inside("http.Get", "Get", cx);
        let card = cx
            .update(|cx| opened.over.hover(&opened.buffer, position, cx))
            .expect("the provider takes the question")
            .await
            .expect("and answers it");
        let blocks: Vec<&str> = card
            .iter()
            .flat_map(|hover| hover.contents.iter())
            .map(|block| block.text.as_str())
            .collect();
        assert!(
            blocks.contains(&"Get asks for a page."),
            "the comment above the function: {blocks:?}"
        );

        let inside_the_call = opened.buffer.read_with(cx, |buffer, _| {
            let snapshot = buffer.snapshot();
            let at = snapshot.text().find("\"near\"").expect("the argument");
            snapshot.anchor_before(at)
        });
        let help = cx
            .update(|cx| {
                opened
                    .over
                    .signature_help(&opened.buffer, inside_the_call, cx)
            })
            .expect("the provider takes the question")
            .await
            .expect("and answers it");
        assert_eq!(help.len(), 1);
    }

    #[gpui::test]
    async fn the_import_picks_one_of_two_java_classes(cx: &mut TestAppContext) {
        let opened = a_project_beside_a_toolchain(
            &[
                (
                    "project/src/near/Shelf.java",
                    "package near;\npublic class Shelf {}\n",
                ),
                (
                    "project/src/far/Shelf.java",
                    "package far;\npublic class Shelf {}\n",
                ),
                (
                    "project/src/shop/Uses.java",
                    "package shop;\nimport far.Shelf;\nclass Uses { Shelf held; }\n",
                ),
            ],
            "src/shop/Uses.java",
            cx,
        )
        .await;
        assert_eq!(
            opened.landed("Shelf held", "Shelf", cx).await,
            Some((
                "project/src/far/Shelf.java".to_string(),
                "Shelf".to_string(),
                Capability::ReadWrite
            )),
            "one certain answer, and a file of the project stays one to write"
        );
    }

    #[gpui::test]
    async fn a_header_picks_one_of_two_c_structs(cx: &mut TestAppContext) {
        let opened = a_project_beside_a_toolchain(
            &[
                ("project/near/shelf.h", "struct shelf { int size; };\n"),
                ("project/far/shelf.h", "struct shelf { long size; };\n"),
                ("project/far/all.h", "#include \"shelf.h\"\n"),
                (
                    "project/shop/uses.c",
                    "#include \"../far/all.h\"\nvoid f(struct shelf *held);\n",
                ),
            ],
            "shop/uses.c",
            cx,
        )
        .await;
        assert_eq!(
            opened
                .landed("struct shelf", "shelf", cx)
                .await
                .map(|(path, _, _)| path),
            Some("project/far/shelf.h".to_string())
        );
    }
}
