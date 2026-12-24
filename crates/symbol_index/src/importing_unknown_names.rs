#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use collections::HashSet;
    use editor::actions::{ConfirmCodeAction, ConfirmCompletion, Paste, ToggleCodeActions, Undo};
    use editor::code_context_menus::CodeContextMenu;
    use editor::{Editor, MultiBufferOffset};
    use fs::FakeFs;
    use gpui::{
        ClipboardItem, Entity, Focusable as _, KeyBinding, TestAppContext, VisualTestContext,
    };
    use language::Buffer;
    use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
    use project::{CodeAction, Project};
    use semantic_index::dependencies::{
        Dependencies, GoSources, JavaSources, RustSources, Toolchains,
    };
    use settings::SettingsStore;
    use workspace::{MultiWorkspace, Workspace};
    use zed_actions::editor::AddMissingImports;

    use crate::SymbolIndex;

    /// The project and the file being written, on the disk that the index reads and on the
    /// one that the editor does.
    struct Opened {
        held: tempfile::TempDir,
        project: Entity<Project>,
        index: Entity<SymbolIndex>,
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            // Once for a test, however many projects it goes through.
            if cx.has_global::<SettingsStore>() {
                return;
            }
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::symbol_completions::init(cx);
            crate::missing_imports::init(cx);
        });
    }

    async fn a_project(
        files: &[(&str, &str)],
        path: &str,
        text: &str,
        cx: &mut TestAppContext,
    ) -> Opened {
        let held = tempfile::tempdir().expect("a directory to put a project in");
        let root = held.path().join("work");
        for (path, contents) in files.iter().copied().chain([(path, text)]) {
            let at = root.join(path);
            let directory = at.parent().expect("a file is in a directory");
            std::fs::create_dir_all(directory).expect("a directory for a project file");
            std::fs::write(&at, contents).expect("a project file on disk");
        }
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree_from_real_fs(&root, &root).await;
        let project = Project::test(fs, [root.as_path()], cx).await;
        let index = cx.update(|cx| {
            crate::ensure_index_at(project.clone(), held.path().join("symbol_index"), cx)
        });
        cx.run_until_parked();
        Opened {
            held,
            project,
            index,
        }
    }

    /// The text without the `|` that says where the cursor is, and that place.
    fn cursor_in(text: &str) -> (String, usize) {
        let at = text.find('|').expect("the cursor");
        (text.replacen('|', "", 1), at)
    }

    impl Opened {
        async fn buffer(&self, path: &str, cx: &mut TestAppContext) -> Entity<Buffer> {
            let path = self.held.path().join("work").join(path);
            self.project
                .update(cx, |project, cx| project.open_local_buffer(path, cx))
                .await
                .expect("the file opens")
        }

        async fn offered(
            &self,
            buffer: &Entity<Buffer>,
            at: usize,
            cx: &mut TestAppContext,
        ) -> Vec<CodeAction> {
            self.project
                .update(cx, |project, cx| {
                    project.code_actions(buffer, at..at, None, cx)
                })
                .await
                .expect("the project answers with no server running")
                .unwrap_or_default()
        }

        async fn apply(
            &self,
            buffer: &Entity<Buffer>,
            action: CodeAction,
            cx: &mut TestAppContext,
        ) {
            self.project
                .update(cx, |project, cx| {
                    project.apply_code_action(buffer.clone(), action, true, cx)
                })
                .await
                .expect("the import is added");
        }
    }

    /// Each row is a file with the cursor in it, the titles offered there and the file after
    /// the first of them is chosen.
    async fn check(
        files: &[(&str, &str)],
        rows: &[(&str, &str, &[&str], &str)],
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        for (path, text, titles, after) in rows {
            let (text, at) = cursor_in(text);
            let opened = a_project(files, path, &text, cx).await;
            let buffer = opened.buffer(path, cx).await;
            let offered = opened.offered(&buffer, at, cx).await;
            let told: Vec<&str> = offered.iter().map(|one| one.lsp_action.title()).collect();
            assert_eq!(told, *titles, "{text}");
            if let Some(first) = offered.first() {
                opened.apply(&buffer, first.clone(), cx).await;
                let written = buffer.read_with(cx, |buffer, _| buffer.text());
                assert_eq!(written, *after, "{text}");
            }
        }
    }

    const GO: &[(&str, &str)] = &[
        ("go.mod", "module example.com/shop\n\ngo 1.24\n"),
        (
            "stock/stock.go",
            "package stock\n\ntype Shelf struct{ Width int }\n\nfunc NewShelf() *Shelf { return nil }\n\nfunc hidden() {}\n",
        ),
        (
            "stock/stock_test.go",
            "package stock\n\nfunc NewForTest() {}\n",
        ),
        (
            "old/deep/stock/stock.go",
            "package stock\n\nfunc NewShelf() {}\n",
        ),
        (
            "deep/internal/kept/kept.go",
            "package kept\n\nfunc New() {}\n",
        ),
        ("odd/directory/named.go", "package named\n\nfunc New() {}\n"),
        (
            "one/one.go",
            "package one\n\nimport \"math/rand\"\n\nvar one = rand.Int()\n",
        ),
        (
            "two/two.go",
            "package two\n\nimport \"math/rand\"\n\nvar two = rand.Int()\n",
        ),
        (
            "three/three.go",
            "package three\n\nimport \"crypto/rand\"\n\nvar three = rand.Reader\n",
        ),
    ];

    #[gpui::test]
    async fn a_go_package_that_is_not_imported_is_offered(cx: &mut TestAppContext) {
        check(
            GO,
            &[
                (
                    "till/till.go",
                    "package till\n\nfunc open() {\n\tshelf := stock.New|Shelf()\n}\n",
                    &[
                        "Import `stock` from `example.com/shop/stock`",
                        "Import `stock` from `example.com/shop/old/deep/stock`",
                    ],
                    "package till\n\nimport \"example.com/shop/stock\"\n\nfunc open() {\n\tshelf := stock.NewShelf()\n}\n",
                ),
                (
                    "till/till.go",
                    "package till\n\nimport (\n\t\"fmt\"\n\t\"os\"\n)\n\nfunc open(shelf *st|ock.Shelf) { fmt.Println(os.Args) }\n",
                    &["Import `stock` from `example.com/shop/stock`"],
                    "package till\n\nimport (\n\t\"fmt\"\n\t\"os\"\n\n\t\"example.com/shop/stock\"\n)\n\nfunc open(shelf *stock.Shelf) { fmt.Println(os.Args) }\n",
                ),
                (
                    "till/till.go",
                    "package till\n\nvar one = nam|ed.New()\n",
                    &["Import `named` from `example.com/shop/odd/directory`"],
                    "package till\n\nimport named \"example.com/shop/odd/directory\"\n\nvar one = named.New()\n",
                ),
                (
                    "till/till.go",
                    "package till\n\nvar one = rand.In|t()\n",
                    &[
                        "Import `rand` from `math/rand`",
                        "Import `rand` from `crypto/rand`",
                    ],
                    "package till\n\nimport \"math/rand\"\n\nvar one = rand.Int()\n",
                ),
            ],
            cx,
        )
        .await;
    }

    #[gpui::test]
    async fn nothing_is_offered_for_a_go_name_that_is_known_or_cannot_be_had(
        cx: &mut TestAppContext,
    ) {
        for text in [
            // A test of the package, a name it keeps to itself, one it does not have, and a
            // package that is not for this one.
            "package till\n\nvar one = stock.NewFor|Test()\n",
            "package till\n\nvar one = stock.hid|den()\n",
            "package till\n\nvar one = stock.Noth|ing()\n",
            "package till\n\nvar one = kept.N|ew()\n",
            "package till\n\nimport st \"example.com/shop/stock\"\n\nvar one stock.She|lf\n",
            "package till\n\n// stock.New|Shelf\nvar one = 1\n",
            "package till\n\nvar one = \"stock.New|Shelf\"\n",
            "package till\n\nfunc open(stock Till) { stock.New|Shelf() }\n",
            "package till\n\nfunc open() { stock.New|Shelf() }\n\nvar stock Till\n",
            "package till\n\nfunc open(held Till) { held.Ne|w() }\n",
        ] {
            check(GO, &[("till/till.go", text, &[], "")], cx).await;
        }
        let beside = [
            GO,
            &[("till/state.go", "package till\n\nvar stock = other()\n")],
        ]
        .concat();
        let text = "package till\n\nvar one = stock.New|Shelf()\n";
        check(&beside, &[("till/till.go", text, &[], "")], cx).await;
    }

    const JAVA: &[(&str, &str)] = &[
        (
            "src/shop/stock/Shelf.java",
            "package shop.stock;\n\npublic class Shelf {\n    public static class Row {}\n}\n",
        ),
        (
            "src/shop/old/parts/Shelf.java",
            "package shop.old.parts;\n\npublic class Shelf {}\n",
        ),
        (
            "src/shop/stock/Hidden.java",
            "package shop.stock;\n\nclass Hidden {}\n",
        ),
        (
            "src/shop/till/Drawer.java",
            "package shop.till;\n\nimport java.util.List;\n\npublic class Drawer {\n    List<String> all;\n}\n",
        ),
    ];

    #[gpui::test]
    async fn a_java_class_that_is_not_imported_is_offered(cx: &mut TestAppContext) {
        const PATH: &str = "src/shop/till/Till.java";
        const BOTH: &[&str] = &[
            "Import `Shelf` from `shop.stock`",
            "Import `Shelf` from `shop.old.parts`",
        ];
        check(
            JAVA,
            &[
                (
                    PATH,
                    "package shop.till;\n\npublic class Till {\n    She|lf held;\n}\n",
                    BOTH,
                    "package shop.till;\n\nimport shop.stock.Shelf;\n\npublic class Till {\n    Shelf held;\n}\n",
                ),
                (
                    PATH,
                    "package shop.till;\n\nimport java.util.*;\n\npublic class Till {\n    Object held = Shelf.op|en();\n}\n",
                    BOTH,
                    "package shop.till;\n\nimport java.util.*;\nimport shop.stock.Shelf;\n\npublic class Till {\n    Object held = Shelf.open();\n}\n",
                ),
                (
                    PATH,
                    "package shop.till;\n\npublic class Till {\n    Li|st<Drawer> all;\n}\n",
                    &["Import `List` from `java.util`"],
                    "package shop.till;\n\nimport java.util.List;\n\npublic class Till {\n    List<Drawer> all;\n}\n",
                ),
            ],
            cx,
        )
        .await;
    }

    #[gpui::test]
    async fn nothing_is_offered_for_a_java_name_that_is_known_or_cannot_be_had(
        cx: &mut TestAppContext,
    ) {
        for text in [
            "package shop.till;\n\nclass Till {\n    Hid|den held;\n}\n",
            "package shop.till;\n\nclass Till {\n    Draw|er held;\n}\n",
            "package shop.till;\n\nclass Till {\n    Str|ing held;\n}\n",
            "package shop.till;\n\nimport shop.stock.*;\n\nclass Till {\n    She|lf held;\n}\n",
            "package shop.till;\n\nclass Till<Shelf> {\n    She|lf held;\n}\n",
            "package shop.till;\n\nclass Till {\n    void f(Drawer held) { held.She|lf(); }\n}\n",
            "package shop.till;\n\nclass Till {\n    R|ow held;\n}\n",
            "package shop.till;\n\n// She|lf\nclass Till {\n    String held = \"Shelf\";\n}\n",
            "package shop.till;\n\nclass Till {\n    She|lf held;\n    class Shelf {}\n}\n",
        ] {
            check(JAVA, &[("src/shop/till/Till.java", text, &[], "")], cx).await;
        }
    }

    const PYTHON: &[(&str, &str)] = &[
        ("shop/__init__.py", ""),
        ("shop/stock/__init__.py", ""),
        (
            "shop/stock/shelf.py",
            "class Shelf:\n    def sweep(self):\n        pass\n\n\ndef _hidden():\n    pass\n",
        ),
        ("shop/stock/test_shelf.py", "class ShelfTest:\n    pass\n"),
        (
            "shop/bins.py",
            "import numpy as np\n\nWIDE = 1\n\n\ndef area():\n    return np.zeros(WIDE)\n",
        ),
    ];

    #[gpui::test]
    async fn a_python_name_that_is_not_imported_is_offered(cx: &mut TestAppContext) {
        const PATH: &str = "shop/till.py";
        check(
            PYTHON,
            &[
                (
                    PATH,
                    "def open_up():\n    return She|lf()\n",
                    &["Import `Shelf` from `shop.stock.shelf`"],
                    "from shop.stock.shelf import Shelf\n\ndef open_up():\n    return Shelf()\n",
                ),
                (
                    PATH,
                    "from shop.bins import WIDE\n\nar|ea(WIDE)\n",
                    &["Import `area` from `shop.bins`"],
                    "from shop.bins import WIDE, area\n\narea(WIDE)\n",
                ),
                (
                    PATH,
                    "bins.ar|ea()\n",
                    &["Import `bins` from `shop`"],
                    "from shop import bins\n\nbins.area()\n",
                ),
                (
                    PATH,
                    "np.ze|ros(1)\n",
                    &["Import `numpy` as `np`"],
                    "import numpy as np\n\nnp.zeros(1)\n",
                ),
                (
                    PATH,
                    "json.du|mps(1)\n",
                    &["Import `json`"],
                    "import json\n\njson.dumps(1)\n",
                ),
            ],
            cx,
        )
        .await;
    }

    #[gpui::test]
    async fn nothing_is_offered_for_a_python_name_that_is_known_or_cannot_be_had(
        cx: &mut TestAppContext,
    ) {
        for text in [
            "_hid|den()\n",
            "Shelf|Test()\n",
            "swe|ep()\n",
            "bins.noth|ing()\n",
            "from shop.stock.shelf import Shelf as Held\n\nShe|lf(Held)\n",
            "from shop.stock.shelf import *\n\nShe|lf()\n",
            "def one():\n    return Shel|f()\n\n\ndef Shelf():\n    pass\n",
            "held = 1\nheld.She|lf()\n",
            "print(1, \"She|lf\")  # Shelf\n",
            "lam = lambda Shelf: She|lf\n",
        ] {
            check(PYTHON, &[("shop/till.py", text, &[], "")], cx).await;
        }
    }

    #[gpui::test]
    async fn a_python_name_is_taken_from_where_the_project_takes_it(cx: &mut TestAppContext) {
        let files = [
            ("shop/__init__.py", ""),
            ("shop/stock/__init__.py", "from .shelf import Shelf\n"),
            ("shop/stock/shelf.py", "class Shelf:\n    pass\n"),
            (
                "shop/bins.py",
                "from .stock import Shelf\n\nheld = Shelf()\n",
            ),
        ];
        check(
            &files,
            &[(
                "shop/till.py",
                "She|lf()\n",
                &["Import `Shelf` from `shop.stock`"],
                "from shop.stock import Shelf\n\nShelf()\n",
            )],
            cx,
        )
        .await;
    }

    const RUST: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[package]\nname = \"shop\"\n\n[dependencies]\nserde = \"1\"\n",
        ),
        ("src/lib.rs", "pub mod bins;\nmod stock;\npub mod till;\n"),
        (
            "src/stock.rs",
            "pub struct Shelf;\n\npub fn take_stock() {}\n\nfn hidden() {}\n\nimpl Shelf {\n    pub fn sweep(&self) {}\n}\n",
        ),
        (
            "src/bins.rs",
            "use serde::Serialize;\nuse std::collections::HashMap;\n\n#[derive(Serialize)]\npub struct Bin(HashMap<u8, u8>);\n",
        ),
    ];

    #[gpui::test]
    async fn a_rust_name_that_is_not_imported_is_offered(cx: &mut TestAppContext) {
        const PATH: &str = "src/till.rs";
        check(
            RUST,
            &[
                (
                    PATH,
                    "pub fn open() -> She|lf {\n    todo!()\n}\n",
                    &["Import `Shelf` from `crate::stock`"],
                    "use crate::stock::Shelf;\n\npub fn open() -> Shelf {\n    todo!()\n}\n",
                ),
                (
                    PATH,
                    "use crate::stock::{take_stock};\n\npub fn open() -> She|lf {\n    take_stock()\n}\n",
                    &["Import `Shelf` from `crate::stock`"],
                    "use crate::stock::{take_stock, Shelf};\n\npub fn open() -> Shelf {\n    take_stock()\n}\n",
                ),
                (
                    PATH,
                    "pub fn open() {\n    take_st|ock();\n}\n",
                    &["Import `take_stock` from `crate::stock`"],
                    "use crate::stock::take_stock;\n\npub fn open() {\n    take_stock();\n}\n",
                ),
                (
                    PATH,
                    "pub fn open() {\n    stock::take_st|ock();\n}\n",
                    &["Import `stock` from `crate`"],
                    "use crate::stock;\n\npub fn open() {\n    stock::take_stock();\n}\n",
                ),
                (
                    PATH,
                    "pub fn open() {\n    HashMap::n|ew();\n}\n",
                    &["Import `HashMap` from `std::collections`"],
                    "use std::collections::HashMap;\n\npub fn open() {\n    HashMap::new();\n}\n",
                ),
                (
                    PATH,
                    "pub struct Till;\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    fn a(till: Till) -> She|lf {}\n}\n",
                    &["Import `Shelf` from `crate::stock`"],
                    "pub struct Till;\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    use crate::stock::Shelf;\n\n    fn a(till: Till) -> Shelf {}\n}\n",
                ),
                (
                    PATH,
                    "#[derive(Clone, Seri|alize)]\npub struct Till;\n",
                    &["Import `Serialize` from `serde`"],
                    "use serde::Serialize;\n\n#[derive(Clone, Serialize)]\npub struct Till;\n",
                ),
            ],
            cx,
        )
        .await;
    }

    #[gpui::test]
    async fn nothing_is_offered_for_a_rust_name_that_is_known_or_cannot_be_had(
        cx: &mut TestAppContext,
    ) {
        for text in [
            "pub fn open() {\n    hid|den();\n}\n",
            "pub fn open(held: u8) {\n    held.swe|ep();\n}\n",
            "pub fn open() -> Opt|ion<u8> {\n    None\n}\n",
            "pub fn open<Shelf>(held: She|lf) {}\n",
            "use crate::stock::Shelf as Held;\n\npub fn open(held: Held) -> She|lf {}\n",
            "use crate::stock::*;\n\npub fn open() -> She|lf {}\n",
            "pub fn open() -> She|lf {}\n\npub struct Shelf;\n",
            "// She|lf\npub const HELD: &str = \"Shelf\";\n",
            "pub fn open() {\n    serde::to_str|ing();\n}\n",
        ] {
            check(RUST, &[("src/till.rs", text, &[], "")], cx).await;
        }
    }

    const SCRIPTS: &[(&str, &str)] = &[
        ("package.json", "{}\n"),
        (
            "src/stock/shelf.ts",
            "export class Shelf {}\n\nexport interface Size {\n  width: number;\n}\n\nclass Hidden {}\n",
        ),
        ("src/old/parts/shelf.ts", "export class Shelf {}\n"),
        (
            "src/view.tsx",
            "const View = () => null;\n\nexport default View;\n",
        ),
        (
            "src/more.ts",
            "import { useState } from \"react\";\n\nuseState(1);\n",
        ),
    ];

    #[gpui::test]
    async fn a_name_that_a_script_does_not_import_is_offered(cx: &mut TestAppContext) {
        const PATH: &str = "src/till/till.ts";
        check(
            SCRIPTS,
            &[
                (
                    PATH,
                    "const held = new She|lf();\n",
                    &[
                        "Import `Shelf` from `../stock/shelf`",
                        "Import `Shelf` from `../old/parts/shelf`",
                    ],
                    "import { Shelf } from \"../stock/shelf\";\n\nconst held = new Shelf();\n",
                ),
                (
                    PATH,
                    "import { Size } from '../stock/shelf'\n\nlet one: Size = new She|lf()\n",
                    &[
                        "Import `Shelf` from `../stock/shelf`",
                        "Import `Shelf` from `../old/parts/shelf`",
                    ],
                    "import { Size, Shelf } from '../stock/shelf'\n\nlet one: Size = new Shelf()\n",
                ),
                (
                    PATH,
                    "import axios from 'axios'\n\nlet one: Si|ze = axios\n",
                    &["Import `Size` from `../stock/shelf`"],
                    "import axios from 'axios'\nimport { Size } from '../stock/shelf'\n\nlet one: Size = axios\n",
                ),
                (
                    PATH,
                    "useSta|te(1);\n",
                    &["Import `useState` from `react`"],
                    "import { useState } from \"react\";\n\nuseState(1);\n",
                ),
                (
                    "src/till/till.tsx",
                    "export const Till = () => <Vi|ew />;\n",
                    &["Import `View` from `../view`"],
                    "import View from \"../view\";\n\nexport const Till = () => <View />;\n",
                ),
            ],
            cx,
        )
        .await;
    }

    #[gpui::test]
    async fn nothing_is_offered_for_a_name_of_a_script_that_is_known_or_cannot_be_had(
        cx: &mut TestAppContext,
    ) {
        for text in [
            "new Hid|den();\n",
            "new Si|ze();\n",
            "Prom|ise.resolve(1);\n",
            "held.She|lf();\nconst held = 1;\n",
            "const all = { She|lf: 1 };\n",
            "import { Shelf as Held } from \"../stock/shelf\";\n\nnew She|lf(Held);\n",
            "function open(Shelf: unknown) { return She|lf; }\n",
            "// She|lf\nconst held = \"Shelf\";\n",
        ] {
            // The older of the two would do as well for whoever has the other already.
            let files: Vec<_> = SCRIPTS
                .iter()
                .copied()
                .filter(|(path, _)| !path.contains("old"))
                .collect();
            check(&files, &[("src/till/till.ts", text, &[], "")], cx).await;
        }
    }

    const C: &[(&str, &str)] = &[
        (
            "src/stock/shelf.h",
            "#ifndef SHELF_H\n#define SHELF_H\nstruct shelf { int width; };\nint open_shelf(struct shelf *held);\n#define WIDE 3\n#endif\n",
        ),
        (
            "src/stock/shelf.c",
            "#include \"stock/shelf.h\"\n\nint open_shelf(struct shelf *held) { return held->width; }\nint kept_here(void) { return 1; }\n",
        ),
        (
            "src/bins/bins.c",
            "#include \"stock/shelf.h\"\n\nint bins(void) { return WIDE; }\n",
        ),
        (
            "include/shop/bin.hpp",
            "#pragma once\nnamespace shop {\nclass Bin {\n public:\n  void sweep();\n};\n}\n",
        ),
        (
            "src/bin.cpp",
            "#include <shop/bin.hpp>\n\nvoid shop::Bin::sweep() {}\n",
        ),
    ];

    #[gpui::test]
    async fn the_header_of_a_c_name_is_offered(cx: &mut TestAppContext) {
        const PATH: &str = "src/till/till.c";
        check(
            C,
            &[
                (
                    PATH,
                    "int till(void) { return open_sh|elf(0); }\n",
                    &["Import `open_shelf` from `stock/shelf.h`"],
                    "#include \"stock/shelf.h\"\n\nint till(void) { return open_shelf(0); }\n",
                ),
                (
                    PATH,
                    "#include <stdio.h>\n\nint till(void) { return WI|DE; }\n",
                    &["Import `WIDE` from `stock/shelf.h`"],
                    "#include <stdio.h>\n\n#include \"stock/shelf.h\"\n\nint till(void) { return WIDE; }\n",
                ),
                (
                    PATH,
                    "int till(struct she|lf *held) { return held->width; }\n",
                    &["Import `shelf` from `stock/shelf.h`"],
                    "#include \"stock/shelf.h\"\n\nint till(struct shelf *held) { return held->width; }\n",
                ),
                (
                    "src/till/till.cpp",
                    "#include <vector>\n\nvoid till() { shop::B|in bin; }\n",
                    &["Import `Bin` from `shop/bin.hpp`"],
                    "#include <shop/bin.hpp>\n#include <vector>\n\nvoid till() { shop::Bin bin; }\n",
                ),
                (
                    "src/till/till.cpp",
                    "using namespace shop;\n\nvoid till() { B|in bin; }\n",
                    &["Import `Bin` from `shop/bin.hpp`"],
                    "#include <shop/bin.hpp>\n\nusing namespace shop;\n\nvoid till() { Bin bin; }\n",
                ),
            ],
            cx,
        )
        .await;
    }

    #[gpui::test]
    async fn nothing_is_offered_for_a_c_name_that_is_known_or_cannot_be_had(
        cx: &mut TestAppContext,
    ) {
        for (path, text) in [
            // Only a `.c` declares it.
            (
                "src/till/till.c",
                "int till(void) { return kept_he|re(); }\n",
            ),
            (
                "src/till/till.c",
                "#include \"stock/shelf.h\"\n\nint till(void) { return open_sh|elf(0); }\n",
            ),
            (
                "src/till/till.c",
                "int till(struct other *held) { return held->wid|th; }\n",
            ),
            ("src/till/till.c", "/* open_sh|elf */\nint till;\n"),
            // Of a namespace that the file does not use.
            ("src/till/till.cpp", "void till() { B|in bin; }\n"),
            (
                "src/till/till.cpp",
                "void till(auto bin) { bin.swe|ep(); }\n",
            ),
        ] {
            check(C, &[(path, text, &[], "")], cx).await;
        }
    }

    #[gpui::test]
    async fn a_package_of_the_library_is_offered_to_a_trusted_project(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
        let (text, at) = cursor_in("package till\n\nfunc open() { http.G|et() }\n");
        let files = [("go.mod", "module example.com/shop\n")];
        let opened = a_project(&files, "till/till.go", &text, cx).await;
        let sources = opened.held.path().join("goroot/src/net/http");
        std::fs::create_dir_all(&sources).expect("the sources of the library");
        std::fs::write(sources.join("client.go"), "package http\n\nfunc Get() {}\n")
            .expect("a file of the library");
        let toolchains = Toolchains::at(
            GoSources {
                root: Some(opened.held.path().join("goroot")),
                module_cache: None,
            },
            RustSources::default(),
            JavaSources::default(),
            Vec::new(),
        );
        let dependencies = Dependencies::new(opened.held.path().join("dependencies"), toolchains);
        opened.index.update(cx, |index, _| {
            index.use_dependencies(Arc::new(dependencies));
        });

        let buffer = opened.buffer("till/till.go", cx).await;
        assert!(opened.offered(&buffer, at, cx).await.is_empty());

        let worktree_id = opened
            .index
            .read_with(cx, |index, _| index.worktree_id())
            .expect("the project has a directory");
        let worktree_store = opened
            .project
            .read_with(cx, |project, _| project.worktree_store());
        cx.update(|cx| {
            TrustedWorktrees::try_get_global(cx)
                .expect("trust is kept")
                .update(cx, |trusted_worktrees, cx| {
                    let trusted = HashSet::from_iter([PathTrust::Worktree(worktree_id)]);
                    trusted_worktrees.trust(&worktree_store, trusted, cx);
                });
        });
        let offered = opened.offered(&buffer, at, cx).await;
        let told: Vec<&str> = offered.iter().map(|one| one.lsp_action.title()).collect();
        assert_eq!(told, ["Import `http` from `net/http`"]);
    }

    #[gpui::test]
    async fn nothing_is_said_of_a_file_that_is_very_long(cx: &mut TestAppContext) {
        init_test(cx);
        let long = format!("{}Shelf()\n", "# kept\n".repeat(160 * 1024));
        let opened = a_project(PYTHON, "shop/till.py", &long, cx).await;
        let buffer = opened.buffer("shop/till.py", cx).await;
        assert!(opened.offered(&buffer, long.len() - 4, cx).await.is_empty());
    }

    struct Window {
        _held: tempfile::TempDir,
        workspace: Entity<Workspace>,
        editor: Entity<Editor>,
    }

    /// The file in an editor of a window, with the cursor at the `|`.
    async fn an_editor(
        files: &[(&str, &str)],
        path: &str,
        text: &str,
        cx: &mut TestAppContext,
    ) -> (Window, VisualTestContext) {
        init_test(cx);
        cx.update(|cx| {
            cx.bind_keys([
                KeyBinding::new("ctrl-.", ToggleCodeActions::default(), None),
                KeyBinding::new(
                    "enter",
                    ConfirmCodeAction::default(),
                    Some("Editor && showing_code_actions"),
                ),
                KeyBinding::new(
                    "enter",
                    ConfirmCompletion::default(),
                    Some("Editor && showing_completions"),
                ),
                KeyBinding::new("ctrl-v", Paste, None),
                KeyBinding::new("ctrl-z", Undo, None),
                KeyBinding::new("ctrl-i", AddMissingImports, None),
            ]);
        });
        let (text, at) = cursor_in(text);
        let Opened { held, project, .. } = a_project(files, path, &text, cx).await;
        project.read_with(cx, |project, _| {
            for name in ["c", "go", "python"] {
                let grammar = crate::the_import_line::grammar(name).expect("the grammar");
                project.languages().add(languages::language(name, grammar));
            }
        });
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |window, _| window.workspace().clone())
            .expect("the window is open");
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let abs_path = held.path().join("work").join(path);
        let editor = workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_abs_path(abs_path, Default::default(), window, cx)
            })
            .await
            .expect("the file opens")
            .downcast::<Editor>()
            .expect("in an editor");
        cx.run_until_parked();
        editor.update_in(&mut cx, |editor, window, cx| {
            window.focus(&editor.focus_handle(cx), cx);
            let at = MultiBufferOffset(at);
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([at..at]);
            });
        });
        // The actions of a place are looked for once the cursor has rested there.
        cx.executor()
            .advance_clock(editor::CODE_ACTIONS_DEBOUNCE_TIMEOUT);
        cx.run_until_parked();
        let window = Window {
            _held: held,
            workspace,
            editor,
        };
        (window, cx)
    }

    impl Window {
        fn text(&self, cx: &VisualTestContext) -> String {
            self.editor.read_with(cx, |editor, cx| editor.text(cx))
        }
    }

    #[gpui::test]
    async fn the_code_actions_of_a_name_import_it(cx: &mut TestAppContext) {
        let text = "package till\n\nfunc open() {\n\tstock.New|Shelf()\n}\n";
        let (window, mut cx) = an_editor(GO, "till/till.go", text, cx).await;
        let has_the_lightbulb = window.editor.read_with(&cx, |editor, _| {
            editor.has_available_code_actions_for_selection()
        });
        assert!(has_the_lightbulb);

        cx.simulate_keystrokes("ctrl-.");
        cx.run_until_parked();
        let shown: Vec<String> = window.editor.read_with(&cx, |editor, _| {
            match editor.context_menu().borrow().as_ref() {
                Some(CodeContextMenu::CodeActions(menu)) => (0..)
                    .map_while(|at| menu.actions.get(at))
                    .map(|item| item.label())
                    .collect(),
                _ => Vec::new(),
            }
        });
        assert_eq!(
            shown,
            [
                "Import `stock` from `example.com/shop/stock`",
                "Import `stock` from `example.com/shop/old/deep/stock`",
            ]
        );

        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(
            window.text(&cx),
            "package till\n\nimport \"example.com/shop/stock\"\n\nfunc open() {\n\tstock.NewShelf()\n}\n"
        );
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(
            window.text(&cx),
            "package till\n\nfunc open() {\n\tstock.NewShelf()\n}\n"
        );
    }

    #[gpui::test]
    async fn everything_that_pasted_code_lacks_is_imported_in_one_step(cx: &mut TestAppContext) {
        let files = [
            PYTHON,
            &[
                ("shop/one.py", "class Twin:\n    pass\n"),
                ("shop/two.py", "class Twin:\n    pass\n"),
            ],
        ]
        .concat();
        const BEFORE: &str = "from shop.bins import WIDE\n\nprint(WIDE)\n";
        let text = format!("{BEFORE}|");
        let (window, mut cx) = an_editor(&files, "shop/till.py", &text, cx).await;
        const PASTED: &str = "held = Shelf(area(), np.zeros(1), Twin(), Lost())\n";
        cx.write_to_clipboard(ClipboardItem::new_string(PASTED.to_string()));
        cx.simulate_keystrokes("ctrl-v");
        cx.simulate_keystrokes("ctrl-i");
        cx.run_until_parked();

        assert_eq!(
            window.text(&cx),
            format!(
                "import numpy as np\nfrom shop.bins import WIDE, area\nfrom shop.stock.shelf import Shelf\n\nprint(WIDE)\n{PASTED}"
            )
        );
        for line in [
            "Imported Shelf, area, np",
            "Left to choose with the code actions of the name: Twin (shop.one, shop.two)",
            "Nothing to import was found for Lost",
        ] {
            assert!(cx.debug_bounds(line).is_some(), "{line}");
        }

        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(window.text(&cx), format!("{BEFORE}{PASTED}"));
        cx.simulate_keystrokes("ctrl-z");
        assert_eq!(window.text(&cx), BEFORE);
    }

    #[gpui::test]
    async fn a_file_that_lacks_nothing_is_told_so_and_left_alone(cx: &mut TestAppContext) {
        let text = "from shop.bins import WIDE\n\nprint(WIDE)|\n";
        let (window, mut cx) = an_editor(PYTHON, "shop/till.py", text, cx).await;
        cx.simulate_keystrokes("ctrl-i");
        cx.run_until_parked();
        assert_eq!(window.text(&cx), text.replace('|', ""));
        assert!(
            cx.debug_bounds("Every name in this file is declared or imported")
                .is_some()
        );
        let shown = window
            .workspace
            .read_with(&cx, |workspace, _| workspace.notification_ids().len());
        assert_eq!(shown, 1);
    }

    #[gpui::test]
    async fn a_c_name_that_is_completed_brings_its_include(cx: &mut TestAppContext) {
        let text = "int till(void) {\n    return |\n}\n";
        let (window, mut cx) = an_editor(C, "src/till/till.c", text, cx).await;
        cx.simulate_input("open_sh");
        cx.run_until_parked();
        let is_shown = window
            .editor
            .read_with(&cx, |editor, _| editor.context_menu_visible());
        assert!(is_shown);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(
            window.text(&cx),
            "#include \"stock/shelf.h\"\n\nint till(void) {\n    return open_shelf\n}\n"
        );
    }
}
