use std::path::Path;

use editor::MultiBufferOffset;
use editor::code_context_menus::CodeContextMenu;
use gpui::{BorrowAppContext as _, Focusable as _, Modifiers, TestAppContext, VisualTestContext};
use project::Project;
use settings::SettingsStore;
use workspace::{MultiWorkspace, OpenOptions};

use super::*;

/// A file of a project open in the window of an editor, with the keys of the editor and with the
/// marked place selected.
async fn opened(
    path: &str,
    grammar: &str,
    marked: &str,
    cx: &mut TestAppContext,
) -> (Entity<Editor>, VisualTestContext) {
    let (text, selections) = unmarked(marked);
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        crate::init(cx);
        let keys = settings::KeymapFile::load_asset_allow_partial_failure(
            settings::DEFAULT_KEYMAP_PATH,
            cx,
        )
        .expect("the keymap is read");
        cx.bind_keys(keys);
    });
    let files = fs::FakeFs::new(cx.executor());
    files
        .insert_tree("/shop", serde_json::json!({ path: text }))
        .await;
    let project = Project::test(files, ["/shop".as_ref()], cx).await;
    let (_, parser) = grammars::native_grammars()
        .into_iter()
        .find(|(listed, _)| *listed == grammar)
        .expect("the grammar is there");
    project.read_with(cx, |project, _| {
        project
            .languages()
            .add(languages::language(grammar, parser));
    });
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = window
        .read_with(cx, |window, _| window.workspace().clone())
        .expect("the window is open");
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    let editor = workspace
        .update_in(&mut cx, |workspace, window, cx| {
            workspace.open_abs_path(
                Path::new("/shop").join(path),
                OpenOptions::default(),
                window,
                cx,
            )
        })
        .await
        .expect("the file opens")
        .downcast::<Editor>()
        .expect("in an editor");
    editor.update_in(&mut cx, |editor, window, cx| {
        // However slow the machine is, what is typed in one go is one step.
        editor.buffer().update(cx, |buffer, cx| {
            buffer.set_group_interval(std::time::Duration::from_secs(600), cx);
        });
        window.focus(&editor.focus_handle(cx), cx);
        editor.change_selections(Default::default(), window, cx, |chosen| {
            chosen.select_ranges(
                selections
                    .iter()
                    .map(|range| MultiBufferOffset(range.start)..MultiBufferOffset(range.end)),
            );
        });
    });
    cx.run_until_parked();
    (editor, cx)
}

/// What the reader sees: the text with everything that is selected.
fn shown(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> String {
    cx.run_until_parked();
    editor.update(cx, |editor, cx| {
        let snapshot = editor.display_snapshot(cx);
        let selections = editor
            .selections
            .all::<MultiBufferOffset>(&snapshot)
            .into_iter()
            .map(|selection| selection.start.0..selection.end.0)
            .collect::<Vec<_>>();
        marked(&editor.text(cx), &selections)
    })
}

const GO: &str = "package a\n\nfunc f(a, b int) {\n\tuse(a + bˇ)\n\tuse(a + b)\n}\n";

#[gpui::test]
async fn a_variable_is_extracted_renamed_and_taken_back(cx: &mut TestAppContext) {
    let (editor, mut cx) = opened("main.go", "go", GO, cx).await;
    let cx = &mut cx;
    cx.simulate_keystrokes("ctrl-alt-v");
    assert_eq!(
        shown(&editor, cx),
        "package a\n\nfunc f(a, b int) {\n\t«sum» := a + b\n\tuse(«sum»)\n\tuse(«sum»)\n}\n"
    );
    cx.simulate_input("both");
    assert_eq!(
        shown(&editor, cx),
        "package a\n\nfunc f(a, b int) {\n\tbothˇ := a + b\n\tuse(bothˇ)\n\tuse(bothˇ)\n}\n"
    );
    // One step for the name, one for the refactoring.
    cx.simulate_keystrokes("escape ctrl-z");
    let undone = shown(&editor, cx);
    assert_eq!(
        unmarked(&undone).0,
        "package a\n\nfunc f(a, b int) {\n\tsum := a + b\n\tuse(sum)\n\tuse(sum)\n}\n"
    );
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(shown(&editor, cx), GO);
}

#[gpui::test]
async fn the_same_key_again_takes_a_larger_expression(cx: &mut TestAppContext) {
    const LONGER: &str = "package a\n\nfunc f(user User) {\n\tuse(user.Agˇe * 2)\n}\n";
    let (editor, mut cx) = opened("main.go", "go", LONGER, cx).await;
    let cx = &mut cx;
    cx.simulate_keystrokes("ctrl-alt-v");
    assert_eq!(
        shown(&editor, cx),
        "package a\n\nfunc f(user User) {\n\t«age» := user.Age\n\tuse(«age» * 2)\n}\n"
    );
    cx.simulate_keystrokes("ctrl-alt-v");
    assert_eq!(
        shown(&editor, cx),
        "package a\n\nfunc f(user User) {\n\t«product» := user.Age * 2\n\tuse(«product»)\n}\n"
    );
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(shown(&editor, cx), LONGER);
}

#[gpui::test]
async fn a_variable_is_inlined_or_the_reader_is_told_why_not(cx: &mut TestAppContext) {
    const PYTHON: &str = "def f(a, b):\n    total = a + b\n    return totˇal * 2\n";
    let (editor, mut cx) = opened("main.py", "python", PYTHON, cx).await;
    let cx = &mut cx;
    cx.simulate_keystrokes("ctrl-alt-shift-v");
    assert_eq!(
        shown(&editor, cx),
        "def f(a, b):\n    return ˇ(a + b) * 2\n"
    );
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(shown(&editor, cx), PYTHON);

    // `b` is no variable with a value.
    editor.update_in(cx, |editor, window, cx| {
        editor.change_selections(Default::default(), window, cx, |selections| {
            selections.select_ranges([MultiBufferOffset(9)..MultiBufferOffset(9)]);
        });
    });
    cx.simulate_keystrokes("ctrl-alt-shift-v");
    let after = shown(&editor, cx);
    assert_eq!(unmarked(&after).0, unmarked(PYTHON).0);
    let workspace = editor
        .read_with(cx, |editor, _| editor.workspace())
        .expect("the editor is in a workspace");
    workspace.read_with(cx, |workspace, _| {
        assert_eq!(workspace.notification_ids().len(), 1);
    });
}

#[gpui::test]
async fn a_function_is_extracted_and_named(cx: &mut TestAppContext) {
    const TYPESCRIPT: &str =
        "function f(a: number, b: number) {\n  «const sum = a + b;»\n  return sum;\n}\n";
    let (editor, mut cx) = opened("main.ts", "typescript", TYPESCRIPT, cx).await;
    let cx = &mut cx;
    cx.simulate_keystrokes("ctrl-alt-m");
    assert_eq!(
        shown(&editor, cx),
        "function f(a: number, b: number) {\n  const sum = «extracted»(a, b);\n  return sum;\n}\n\nfunction «extracted»(a: number, b: number) {\n  const sum = a + b;\n  return sum;\n}\n"
    );
    cx.simulate_input("add");
    let named = shown(&editor, cx);
    assert_eq!(
        unmarked(&named).0,
        "function f(a: number, b: number) {\n  const sum = add(a, b);\n  return sum;\n}\n\nfunction add(a: number, b: number) {\n  const sum = a + b;\n  return sum;\n}\n"
    );
    cx.simulate_keystrokes("escape ctrl-z ctrl-z");
    let undone = shown(&editor, cx);
    assert_eq!(unmarked(&undone).0, unmarked(TYPESCRIPT).0);
}

#[gpui::test]
async fn the_menu_of_the_editor_has_them_under_one_entry(cx: &mut TestAppContext) {
    let (editor, mut cx) = opened("main.go", "go", GO, cx).await;
    let cx = &mut cx;
    cx.simulate_keystrokes("shift-f10");
    cx.run_until_parked();
    let entry = cx
        .debug_bounds("MENU_ITEM-Refactor")
        .expect("the menu has the entry");
    cx.simulate_mouse_move(entry.center(), None, Modifiers::default());
    cx.run_until_parked();
    cx.simulate_click(entry.center(), Modifiers::default());
    cx.run_until_parked();
    assert!(cx.debug_bounds("MENU_ITEM-Inline Variable").is_some());
    assert!(cx.debug_bounds("MENU_ITEM-Extract Function").is_some());
    let entry = cx
        .debug_bounds("MENU_ITEM-Extract Variable")
        .expect("the entry opens");
    cx.simulate_click(entry.center(), Modifiers::default());
    assert_eq!(
        shown(&editor, cx),
        "package a\n\nfunc f(a, b int) {\n\t«sum» := a + b\n\tuse(«sum»)\n\tuse(«sum»)\n}\n"
    );
}

#[gpui::test]
async fn the_code_actions_offer_what_can_be_done(cx: &mut TestAppContext) {
    const SELECTED: &str = "package a\n\nfunc f(a, b int) {\n\tuse(«a + b»)\n}\n";
    let (editor, mut cx) = opened("main.go", "go", SELECTED, cx).await;
    let cx = &mut cx;
    cx.executor()
        .advance_clock(editor::CODE_ACTIONS_DEBOUNCE_TIMEOUT * 2);
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-.");
    cx.run_until_parked();
    let offered = editor.read_with(cx, |editor, _| {
        let menu = editor.context_menu().borrow();
        let Some(CodeContextMenu::CodeActions(menu)) = menu.as_ref() else {
            panic!("the menu is open");
        };
        (0..)
            .map_while(|at| menu.actions.get(at))
            .map(|action| action.label())
            .collect::<Vec<_>>()
    });
    assert_eq!(offered, ["Extract Variable", "Extract Function"]);
    cx.simulate_keystrokes("down enter");
    assert_eq!(
        shown(&editor, cx),
        "package a\n\nfunc f(a, b int) {\n\tuse(«extracted»(a, b))\n}\n\nfunc «extracted»(a int, b int) int {\n\treturn a + b\n}\n"
    );
}

#[gpui::test]
async fn the_code_actions_leave_a_long_function_alone(cx: &mut TestAppContext) {
    let line = "\tdone()\n";
    let rest = line.repeat(LONGEST_FUNCTION_FOR_OFFERS / line.len());
    let text = format!("package a\n\nfunc f(a, b int) {{\n\tuse(«a + b»)\n{rest}}}\n");
    let (editor, mut cx) = opened("main.go", "go", &text, cx).await;
    let cx = &mut cx;
    cx.executor()
        .advance_clock(editor::CODE_ACTIONS_DEBOUNCE_TIMEOUT * 2);
    cx.run_until_parked();
    cx.simulate_keystrokes("ctrl-.");
    cx.run_until_parked();
    editor.read_with(cx, |editor, _| {
        assert!(editor.context_menu().borrow().is_none());
    });
}

#[gpui::test]
async fn a_word_behind_a_dot_is_chosen_from_the_menu(cx: &mut TestAppContext) {
    const BEFORE: &str = "package a\n\nfunc f() error {\n\terr := open()\n\tˇ\n}\n";
    let (editor, mut cx) = opened("main.go", "go", BEFORE, cx).await;
    let cx = &mut cx;
    cx.update(|_, cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.all_languages.defaults.hard_tabs = Some(true);
            });
        });
    });
    cx.simulate_input("err.i");
    cx.run_until_parked();
    cx.simulate_input("f");
    cx.run_until_parked();
    let listed = editor.read_with(cx, |editor, _| {
        let Some(CodeContextMenu::Completions(menu)) = &*editor.context_menu().borrow() else {
            return Vec::new();
        };
        let completions = menu.completions.borrow();
        menu.entries
            .borrow()
            .iter()
            .filter_map(|entry| completions.get(entry.as_match()?.candidate_id))
            .map(|completion| completion.label.text.clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(listed, ["if  if err != nil {…"]);
    // Whoever reads the menu before choosing ends the step of typing by that.
    editor.update(cx, |editor, cx| {
        editor
            .buffer()
            .update(cx, |buffer, cx| buffer.finalize_last_transaction(cx));
    });
    cx.simulate_keystrokes("enter");
    assert_eq!(
        shown(&editor, cx),
        "package a\n\nfunc f() error {\n\terr := open()\n\tif err != nil {\n\t\treturn ˇ\n\t}\n}\n"
    );
    cx.simulate_keystrokes("ctrl-z");
    assert_eq!(
        shown(&editor, cx),
        "package a\n\nfunc f() error {\n\terr := open()\n\terr.ifˇ\n}\n"
    );
}

#[gpui::test]
async fn a_place_of_a_template_is_filled_in(cx: &mut TestAppContext) {
    let before = "def f(items):\n    ˇ\n    return 1\n";
    let (editor, mut cx) = opened("main.py", "python", before, cx).await;
    let cx = &mut cx;
    cx.simulate_input("items.for");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    assert_eq!(
        shown(&editor, cx),
        "def f(items):\n    for «item» in items:\n        \n    return 1\n"
    );
    cx.simulate_input("one");
    cx.simulate_keystrokes("tab");
    cx.simulate_input("print(one)");
    assert_eq!(
        shown(&editor, cx),
        "def f(items):\n    for one in items:\n        print(one)ˇ\n    return 1\n"
    );
}
