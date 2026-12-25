use crate::log_digest::{Advance, LogDigest, TerminalTail};
use crate::log_lens_view::{LogLensView, READ_AT_MOST_EVERY};
use crate::log_reader::{Level, LogLine};
use gpui::{
    AppContext as _, Bounds, Context, Entity, IntoElement, Modifiers, ParentElement as _,
    Point as GpuiPoint, Render, Size, Styled as _, TestAppContext, VisualTestContext, Window, div,
    px,
};
use project::Project;
use serde_json::json;
use std::path::Path;
use terminal::{
    ContentFromRow, Terminal, TerminalBounds, TerminalBuilder,
    terminal_settings::{AlternateScroll, CursorShape},
};
use util::path;
use util::paths::PathStyle;
use workspace::{AppState, MultiWorkspace, Workspace};

const ZAP_CONSOLE: &str = include_str!("../test_data/zap_console.log");
const ZAP_JSON: &str = include_str!("../test_data/zap_json.log");
const ZAP_CONSOLE_REPEATED: &str = include_str!("../test_data/zap_console_repeated.log");
const LOGFMT: &str = include_str!("../test_data/logfmt.log");
const RUST_TRACING: &str = include_str!("../test_data/rust_tracing.log");
const PYTHON_LOGGING: &str = include_str!("../test_data/python_logging.log");
const JVM_LOGBACK: &str = include_str!("../test_data/jvm_logback.log");
const UNRECOGNISED: &str = include_str!("../test_data/unrecognised.log");
const SENTINEL: &str = "2026-09-07T11:23:53.999+0300\tINFO\tmain/main.go:1\tListening\t{\"version\": \"dev\", \"name\": \"finbox_wrapper_api\", \"revision\": \"HEAD\"}\n";

fn digest_of(fixture: &str) -> LogDigest {
    let mut digest = LogDigest::default();
    digest.read(fixture.trim_end_matches('\n'));
    digest
}

#[test]
fn a_line_no_reader_claims_comes_out_byte_identical() {
    let source = UNRECOGNISED.trim_end_matches('\n');
    let digest = digest_of(UNRECOGNISED);
    let lines: Vec<&LogLine> = digest.lines().iter().collect();
    assert!(
        lines.iter().all(|line| matches!(line, LogLine::Raw(_))),
        "no reader may claim any of {lines:?}"
    );
    let rebuilt: Vec<String> = lines.iter().map(|line| line.source_text()).collect();
    assert_eq!(
        rebuilt.join("\n"),
        source,
        "the rows must rebuild the input byte for byte"
    );

    // Each of the three shapes the fixture exists to protect, checked on its
    // own so a failure names the shape that broke.
    let expected: Vec<&str> = source.split('\n').collect();
    assert_eq!(rebuilt.len(), expected.len());
    assert_eq!(rebuilt[0], "Building the workspace");
    assert!(
        rebuilt[1].contains('\u{1b}') && rebuilt[1].contains('\r'),
        "the ANSI escapes and the carriage returns must survive: {:?}",
        rebuilt[1]
    );
    assert_eq!(rebuilt[2], "  make: leaving directory");
    for (rebuilt, expected) in rebuilt.iter().zip(expected) {
        assert_eq!(rebuilt.as_bytes(), expected.as_bytes());
    }
}

#[test]
fn a_field_that_varies_is_not_folded() {
    let digest = digest_of(ZAP_CONSOLE_REPEATED);
    let folded: Vec<String> = digest
        .folded_fields()
        .into_iter()
        .map(|field| field.name)
        .collect();
    assert_eq!(folded, vec!["version", "name", "revision"]);
    assert!(
        !digest.is_folded("domain_id"),
        "domain_id takes 34 different values and cannot be folded"
    );
}

#[test]
fn a_field_folded_earlier_reappears_in_the_rows_once_a_later_line_disagrees() {
    let mut digest = LogDigest::default();
    digest.read(ZAP_CONSOLE.trim_end_matches('\n'));
    assert!(digest.is_folded("name"), "name agrees on both lines so far");

    digest.read(
        "2026-09-07T11:23:53.245+0300\tINFO\ttranslations/translations.go:252\tFetch all translation files\t{\"version\": \"dev\", \"name\": \"other_service\", \"revision\": \"HEAD\"}",
    );
    assert!(
        !digest.is_folded("name"),
        "a later line disagreed, so name belongs back in the rows"
    );
    let event = digest.event(2).expect("the third line was read");
    let unfolded: Vec<&str> = digest
        .unfolded_fields(event)
        .iter()
        .map(|field| field.name.as_str())
        .collect();
    assert!(unfolded.contains(&"name"), "got {unfolded:?}");
    assert!(
        digest.is_folded("version") && digest.is_folded("revision"),
        "the fields that still agree stay folded"
    );
}

#[test]
fn thirty_four_identical_messages_become_one_row_saying_34() {
    let digest = digest_of(ZAP_CONSOLE_REPEATED);
    assert_eq!(digest.lines().len(), 34);
    assert_eq!(digest.rows().len(), 1, "34 identical messages are one row");
    let row = &digest.rows()[0];
    assert_eq!(row.count(), 34);
    assert!(row.is_collapsed());
    assert_eq!(
        row.lines,
        (0..34).collect::<Vec<usize>>(),
        "the originals are all still reachable from the row"
    );
}

#[test]
fn the_differing_numeric_field_is_summarised_as_a_contiguous_range() {
    let digest = digest_of(ZAP_CONSOLE_REPEATED);
    let row = &digest.rows()[0];
    assert_eq!(digest.differences(row), vec!["domain_id 1–34".to_string()]);
}

#[test]
fn a_run_whose_values_do_not_form_a_range_is_summarised_as_a_value_count() {
    let mut digest = LogDigest::default();
    for domain in [3, 9, 40] {
        digest.read(&format!(
            "2026-09-07T11:23:53.244+0300\tINFO\ttranslations/translations.go:252\tFetch all translation files\t{{\"domain_id\": {domain}}}"
        ));
    }
    let row = &digest.rows()[0];
    assert_eq!(row.count(), 3);
    assert_eq!(
        digest.differences(row),
        vec!["domain_id 3 values".to_string()]
    );
}

#[test]
fn both_zap_formats_produce_the_same_level_caller_message_and_fields_from_the_same_event() {
    let console = digest_of(ZAP_CONSOLE);
    let json = digest_of(ZAP_JSON);
    let from_console = console.event(1).expect("the second console line was read");
    let from_json = json.event(0).expect("the json line was read");

    assert_eq!(from_console.level, Some(Level::Info));
    assert_eq!(from_json.level, from_console.level);
    assert_eq!(
        from_console.caller.as_deref(),
        Some("translations/translations.go:252")
    );
    assert_eq!(from_json.caller, from_console.caller);
    assert_eq!(from_console.message, "Fetch all translation files");
    assert_eq!(from_json.message, from_console.message);

    let names_and_values = |event: &crate::log_reader::LogEvent| {
        event
            .fields
            .iter()
            .map(|field| (field.name.clone(), field.value.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names_and_values(from_console),
        vec![
            ("version".to_string(), "dev".to_string()),
            ("name".to_string(), "finbox_wrapper_api".to_string()),
            ("revision".to_string(), "HEAD".to_string()),
            ("domain_id".to_string(), "73".to_string()),
        ]
    );
    assert_eq!(
        names_and_values(from_json),
        vec![
            ("version".to_string(), "dev".to_string()),
            ("name".to_string(), "finbox_wrapper_api".to_string()),
            ("revision".to_string(), "HEAD".to_string()),
            ("domain_id".to_string(), "10".to_string()),
        ]
    );
    assert!(
        from_json.time.is_some() && from_console.time.is_some(),
        "both encoders carry a timestamp"
    );
}

#[test]
fn a_python_traceback_stays_one_block() {
    let digest = digest_of(PYTHON_LOGGING);
    assert_eq!(
        digest.rows().len(),
        3,
        "three log lines, and the traceback is not one of them: {:?}",
        digest.lines()
    );
    let failing = digest.event(1).expect("the failing line was read");
    assert_eq!(failing.message, "Cache load failed");
    assert_eq!(
        failing.block,
        vec![
            "Traceback (most recent call last):",
            "  File \"/srv/app/translations.py\", line 252, in fetch_all",
            "    cache = load(path)",
            "  File \"/srv/app/cache.py\", line 55, in load",
            "    raise ValueError(\"truncated cache\")",
            "ValueError: truncated cache",
        ]
    );
    let after = digest
        .event(2)
        .expect("the line after the traceback was read");
    assert_eq!(after.message, "Fetch all translation files");
}

#[test]
fn a_jvm_stack_trace_stays_one_block() {
    let digest = digest_of(JVM_LOGBACK);
    assert_eq!(digest.rows().len(), 3);
    let failing = digest.event(1).expect("the failing line was read");
    assert_eq!(failing.message, "Cache load failed");
    assert_eq!(failing.block.len(), 5, "got {:?}", failing.block);
    assert_eq!(
        failing.block[0],
        "java.lang.IllegalStateException: truncated cache"
    );
    assert!(failing.block[3].starts_with("Caused by: java.io.EOFException"));
    assert_eq!(failing.caller.as_deref(), Some("com.example.Cache"));
    assert_eq!(failing.field("thread"), Some("pool-1-thread-3"));
}

#[test]
fn logfmt_rust_and_jvm_lines_each_yield_a_level_and_a_message() {
    let logfmt = digest_of(LOGFMT);
    assert_eq!(logfmt.rows().len(), 2);
    let first = logfmt.event(0).expect("the first logfmt line was read");
    assert_eq!(first.level, Some(Level::Info));
    assert_eq!(first.message, "Fetch all translation files");
    assert_eq!(
        first.caller.as_deref(),
        Some("translations/translations.go:252")
    );
    assert_eq!(first.field("domain_id"), Some("73"));

    let tracing = digest_of(RUST_TRACING);
    assert_eq!(tracing.rows().len(), 3);
    let plain = tracing.event(0).expect("the first tracing line was read");
    assert_eq!(plain.level, Some(Level::Info));
    assert_eq!(plain.message, "Fetch all translation files");
    assert_eq!(
        plain.caller.as_deref(),
        Some("finbox_wrapper_api::translations")
    );
    let bracketed = tracing.event(2).expect("the bracketed line was read");
    assert_eq!(bracketed.level, Some(Level::Warn));
    assert_eq!(
        bracketed.message,
        "Falling back to the bundled translations"
    );

    let jvm = digest_of(JVM_LOGBACK);
    let last = jvm.event(2).expect("the last jvm line was read");
    assert_eq!(last.level, Some(Level::Debug));
    assert_eq!(last.message, "Done");
    assert_eq!(last.time.as_deref(), Some("11:23:53.245"));
}

const ROWS_ABOVE_THE_SCREEN: usize = 512;

/// A terminal that holds `text`, one row for each line, on a screen of
/// `screen_rows`.
fn grid(text: &str, screen_rows: usize) -> impl FnMut(usize) -> ContentFromRow {
    let rows: Vec<String> = text.split('\n').map(str::to_string).collect();
    move |row| {
        let screen = rows.len().saturating_sub(screen_rows);
        let first_row = row.min(rows.len() - 1);
        let resume_row = screen.saturating_sub(ROWS_ABOVE_THE_SCREEN).max(first_row);
        ContentFromRow {
            text: rows[first_row..].join("\n"),
            first_row,
            resume_row,
            resume_offset: rows[first_row..resume_row]
                .iter()
                .map(|row| row.len() + 1)
                .sum(),
            screen_offset: rows[first_row..screen.max(first_row)]
                .iter()
                .map(|row| row.len() + 1)
                .sum(),
        }
    }
}

/// A full scrollback drops a row for each new one, so the place the last read
/// ended at can hold the very same lines although the program has gone on.
#[test]
fn output_that_repeats_itself_is_not_taken_for_output_that_has_stopped() {
    let before = format!("{}A\nB\nfirst", numbered(0..1_000));
    let after = format!("{}A\nB\nfirst\nA\nB\nsecond", numbered(3..1_000));
    let mut tail = TerminalTail::default();
    tail.advance(grid(&before, 3));
    let (advance, provisional) = tail.advance(grid(&after, 3));
    assert_eq!(advance, Advance::Appended("first\nA\nB".to_string()));
    assert_eq!(provisional, "second");
}

fn numbered(lines: std::ops::Range<usize>) -> String {
    lines.map(|line| format!("line {line}\n")).collect()
}

/// The scrollback is never copied again for a few lines at its bottom, whether
/// it is still growing or already dropping its oldest lines.
#[test]
fn a_read_starts_at_the_screen_and_not_at_the_top_of_the_scrollback() {
    let mut tail = TerminalTail::default();
    tail.advance(grid(&numbered(0..9_000), 40));

    let mut asked_for = Vec::new();
    let text = numbered(0..9_003);
    let mut grown = grid(&text, 40);
    let (advance, provisional) = tail.advance(|row| {
        asked_for.push(row);
        grown(row)
    });
    assert_eq!(
        advance,
        Advance::Appended("line 8999\nline 9000\nline 9001".to_string())
    );
    assert_eq!(provisional, "line 9002");
    assert_eq!(
        asked_for,
        vec![8_961 - ROWS_ABOVE_THE_SCREEN],
        "one read, from a little above the old screen"
    );

    asked_for.clear();
    let text = numbered(100..9_103);
    let mut scrolled = grid(&text, 40);
    let (advance, provisional) = tail.advance(|row| {
        asked_for.push(row);
        scrolled(row)
    });
    let Advance::Appended(text) = advance else {
        panic!("the lines already read are still there, got {advance:?}");
    };
    assert_eq!(text.lines().next(), Some("line 9002"));
    assert_eq!(text.lines().count(), 100);
    assert_eq!(provisional, "line 9102");
    assert!(
        asked_for.iter().all(|row| *row > 7_000),
        "no read may start near the top: {asked_for:?}"
    );
}

#[test]
fn a_terminal_without_a_scrollback_continues_from_what_is_left_on_its_screen() {
    let mut tail = TerminalTail::default();
    tail.advance(grid("one\ntwo\nthree\nfour\n", 5));
    let (advance, provisional) = tail.advance(grid("three\nfour\nfive\nsix\n", 5));
    assert_eq!(advance, Advance::Appended("four\nfive".to_string()));
    assert_eq!(provisional, "six");
}

/// `clear` leaves the text above in the scrollback and an empty screen below.
#[test]
fn the_unfinished_line_above_a_cleared_screen_is_not_lost() {
    let mut tail = TerminalTail::default();
    let cleared = format!("one\ntwo\nthree{}", "\n".repeat(10));
    let (_, provisional) = tail.advance(grid(&cleared, 5));
    assert_eq!(provisional, "three");
    let written = format!("{cleared}four\nfive");
    let (advance, provisional) = tail.advance(grid(&written, 5));
    let Advance::Appended(text) = advance else {
        panic!("the output continues, got {advance:?}");
    };
    assert_eq!(
        text.split_whitespace().collect::<Vec<_>>(),
        vec!["three", "four"]
    );
    assert_eq!(provisional, "five");
}

#[test]
fn only_the_new_tail_reaches_the_readers_when_output_grows() {
    let mut tail = TerminalTail::default();
    let first = "one\ntwo\nthree\n";
    let (advance, provisional) = tail.advance(grid(first, 3));
    assert_eq!(advance, Advance::Restarted("one\ntwo".to_string()));
    assert_eq!(provisional, "three");

    let (advance, provisional) = tail.advance(grid(first, 3));
    assert_eq!(advance, Advance::Unchanged);
    assert_eq!(provisional, "three");

    let grown = "one\ntwo\nthree\nfour\nfive\n\n\n";
    let (advance, provisional) = tail.advance(grid(grown, 3));
    assert_eq!(advance, Advance::Appended("three\nfour".to_string()));
    assert_eq!(
        provisional, "five",
        "the blank rows the grid pads with are not lines"
    );

    // A run of identical lines is the case a one-line anchor cannot tell apart,
    // so the tail must still find its place in it.
    let mut tail = TerminalTail::default();
    let same = "same\n".repeat(40);
    tail.advance(grid(&same, 10));
    let grown_run = format!("{same}last\n");
    let (advance, provisional) = tail.advance(grid(&grown_run, 10));
    assert_eq!(advance, Advance::Appended("same".to_string()));
    assert_eq!(provisional, "last");
}

#[test]
fn a_terminal_that_scrolled_its_anchor_away_is_read_again_from_scratch() {
    let mut tail = TerminalTail::default();
    tail.advance(grid("one\ntwo\nthree\n", 3));
    let (advance, _) = tail.advance(grid("wholly\ndifferent\noutput\n", 3));
    assert_eq!(
        advance,
        Advance::Restarted("wholly\ndifferent".to_string()),
        "text that does not continue what was read must be read again"
    );
}

/// Builds a workspace over a fake project, a display-only terminal holding
/// `output`, and a lens reading that terminal.
///
/// The lens is the root view of its own window: painted bounds only exist for
/// the window that was drawn, and a lens nested in a workspace pane is not
/// reached by a drawn test frame. Every click below therefore lands in the real
/// element tree the running app renders, in a window of its own.
async fn init_lens<'a>(
    cx: &'a mut TestAppContext,
    bounds: TerminalBounds,
    output: &str,
) -> (
    Entity<Terminal>,
    Entity<LogLensView>,
    Entity<Workspace>,
    &'a mut VisualTestContext,
) {
    let app_state = cx.update(AppState::test);
    let fs = app_state.fs.as_fake().clone();
    cx.update(|cx| {
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
    });
    fs.insert_tree(
        path!("/project"),
        json!({
            "translations": {
                "translations.go": "package translations\n".repeat(300),
            },
        }),
    )
    .await;
    let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;

    let terminal = cx.new(|cx| {
        TerminalBuilder::new_display_only_with_bounds(
            CursorShape::default(),
            AlternateScroll::On,
            None,
            0,
            cx.background_executor(),
            PathStyle::local(),
            bounds,
        )
        .subscribe(cx)
    });
    // A live stream always has a next line, and the last line of the grid is
    // where the cursor sits, so the lens holds it back until something follows
    // it. The tests are given that something.
    let bytes = format!("{output}{SENTINEL}")
        .replace('\n', "\r\n")
        .into_bytes();
    terminal.update(cx, |terminal, cx| {
        terminal.write_output(&bytes, cx);
    });

    let workspace = {
        let (multi_workspace, workspace_cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        multi_workspace.read_with(workspace_cx, |multi, _| multi.workspace().clone())
    };

    let (lens, cx) = cx.add_window_view({
        let terminal = terminal.clone();
        let workspace = workspace.downgrade();
        move |window, cx| LogLensView::new(terminal, workspace, "run".into(), window, cx)
    });
    cx.run_until_parked();
    let content = terminal.read_with(cx, |terminal, _| terminal.get_content());
    assert!(
        content.contains("Listening"),
        "the terminal must hold the output written to it: {content:?}"
    );
    draw(cx);
    (terminal, lens, workspace, cx)
}

/// A gpui test window never draws on its own, and painted bounds only exist
/// for the frame that was drawn.
fn draw(cx: &mut VisualTestContext) {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.run_until_parked();
}

fn wide_bounds() -> TerminalBounds {
    TerminalBounds::new(
        px(5.),
        px(5.),
        Bounds {
            origin: GpuiPoint::default(),
            size: Size {
                width: px(2500.),
                height: px(200.),
            },
        },
    )
}

#[gpui::test]
async fn the_three_fields_identical_on_every_line_are_folded_into_the_header_and_absent_from_the_rows(
    cx: &mut TestAppContext,
) {
    let (_terminal, lens, _workspace, cx) = init_lens(cx, wide_bounds(), ZAP_CONSOLE).await;
    assert_eq!(
        lens.read_with(cx, |lens, _| lens.digest().rows().len()),
        2,
        "both lines were read as their own row"
    );

    for folded in ["version", "name", "revision"] {
        assert!(
            cx.debug_bounds(match folded {
                "version" => "LOG_LENS_HEADER_FIELD-version",
                "name" => "LOG_LENS_HEADER_FIELD-name",
                _ => "LOG_LENS_HEADER_FIELD-revision",
            })
            .is_some(),
            "{folded} is the same on every line, so the header must show it once"
        );
    }
    for row_field in [
        "LOG_LENS_FIELD-0-0-version",
        "LOG_LENS_FIELD-0-0-name",
        "LOG_LENS_FIELD-0-0-revision",
        "LOG_LENS_FIELD-1-0-version",
        "LOG_LENS_FIELD-1-0-name",
        "LOG_LENS_FIELD-1-0-revision",
    ] {
        assert!(
            cx.debug_bounds(row_field).is_none(),
            "{row_field} was folded into the header and must not be painted on the row"
        );
    }
    assert!(
        cx.debug_bounds("LOG_LENS_FIELD-0-0-items").is_some(),
        "a field that is not on every line still belongs on its row"
    );
    assert!(
        cx.debug_bounds("LOG_LENS_FIELD-1-0-domain_id").is_some(),
        "a field that is not on every line still belongs on its row"
    );
}

#[gpui::test]
async fn a_collapsed_row_expands_back_to_thirty_four_originals(cx: &mut TestAppContext) {
    let (_terminal, lens, _workspace, cx) =
        init_lens(cx, wide_bounds(), ZAP_CONSOLE_REPEATED).await;
    assert!(
        cx.debug_bounds("LOG_LENS_COUNT-0").is_some(),
        "the collapsed row must paint its count"
    );
    assert!(
        cx.debug_bounds("LOG_LENS_DIFFERENCE-0-0").is_some(),
        "the collapsed row must paint what differed"
    );
    assert!(
        cx.debug_bounds("LOG_LENS_MESSAGE-0-33").is_none(),
        "the 34th original is not painted while the row is collapsed"
    );

    let expander = cx
        .debug_bounds("LOG_LENS_EXPAND-0")
        .expect("the collapsed row must offer a way to expand");
    cx.simulate_click(expander.center(), Modifiers::none());
    cx.run_until_parked();
    draw(cx);

    assert_eq!(
        lens.read_with(cx, |lens, _| lens.expanded_rows().len()),
        1,
        "the click expanded the row"
    );
    for nth in [0usize, 17, 33] {
        assert!(
            cx.debug_bounds(match nth {
                0 => "LOG_LENS_MESSAGE-0-0",
                17 => "LOG_LENS_MESSAGE-0-17",
                _ => "LOG_LENS_MESSAGE-0-33",
            })
            .is_some(),
            "original {nth} of 34 must be painted once the row is expanded"
        );
    }
    assert!(
        cx.debug_bounds("LOG_LENS_COUNT-0").is_none(),
        "an expanded row no longer stands for a count"
    );
    assert_eq!(
        lens.read_with(cx, |lens, _| lens.digest().rows()[0].count()),
        34,
        "the originals were never discarded"
    );
}

#[gpui::test]
async fn the_caller_opens_the_file_at_that_line(cx: &mut TestAppContext) {
    let (_terminal, _lens, workspace, cx) = init_lens(cx, wide_bounds(), ZAP_CONSOLE).await;
    let caller = cx
        .debug_bounds("LOG_LENS_CALLER-1-0")
        .expect("the row must paint its caller");
    cx.simulate_click(caller.center(), Modifiers::none());
    cx.run_until_parked();

    let opened = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item(cx)
            .and_then(|item| item.downcast::<editor::Editor>())
    });
    let opened = opened.expect("clicking the caller must open the file it names");
    let (path, row) = opened.update_in(cx, |editor, _, cx| {
        let path = editor
            .buffer()
            .read(cx)
            .as_singleton()
            .and_then(|buffer| buffer.read(cx).file().map(|file| file.path().to_string()));
        let row = editor
            .selections
            .newest::<language::Point>(&editor.display_snapshot(cx))
            .head()
            .row;
        (path, row)
    });
    assert_eq!(path.as_deref(), Some("translations/translations.go"));
    assert_eq!(row, 251, "line 252 is row 251 counted from zero");
}

#[gpui::test]
async fn a_line_the_terminal_wrapped_is_read_as_one_line(cx: &mut TestAppContext) {
    // The default bounds are a hundred columns, so every fixture line wraps
    // over several grid rows. `Terminal::get_content` rejoins them, because
    // alacritty only ends a row with a newline when it did not wrap.
    let (_terminal, lens, _workspace, cx) =
        init_lens(cx, TerminalBounds::default(), ZAP_CONSOLE).await;
    let (rows, message, fields) = lens.read_with(cx, |lens, _| {
        let digest = lens.digest();
        let event = digest.event(0).cloned();
        (
            digest.rows().len(),
            event.as_ref().map(|event| event.message.clone()),
            event.map(|event| event.fields.len()),
        )
    });
    assert_eq!(rows, 2, "two wrapped lines are still two rows");
    assert_eq!(message.as_deref(), Some("Cache loaded from file"));
    assert_eq!(fields, Some(5));
}

#[gpui::test]
async fn a_level_threshold_hides_the_lines_below_it(cx: &mut TestAppContext) {
    let (_terminal, lens, _workspace, cx) = init_lens(cx, wide_bounds(), ZAP_CONSOLE).await;
    assert!(cx.debug_bounds("LOG_LENS_MESSAGE-0-0").is_some());
    lens.update(cx, |lens, cx| {
        lens.set_threshold(Level::Info);
        cx.notify();
    });
    draw(cx);
    assert!(
        cx.debug_bounds("LOG_LENS_MESSAGE-0-0").is_none(),
        "the debug line is below the threshold"
    );
    assert!(
        cx.debug_bounds("LOG_LENS_MESSAGE-1-0").is_some(),
        "the info line is not"
    );
}

fn write_line(terminal: &Entity<Terminal>, text: &str, cx: &mut VisualTestContext) {
    terminal.update(cx, |terminal, cx| {
        terminal.write_output(format!("{text}\r\n").as_bytes(), cx);
        cx.notify();
    });
    cx.run_until_parked();
}

fn reads(lens: &Entity<LogLensView>, cx: &mut VisualTestContext) -> usize {
    lens.read_with(cx, |lens, _| lens.rows_read_from().len())
}

fn lines_shown(lens: &Entity<LogLensView>, cx: &mut VisualTestContext) -> usize {
    lens.read_with(cx, |lens, _| lens.digest().lines().len())
}

#[gpui::test]
async fn a_burst_of_output_is_read_once_per_pause(cx: &mut TestAppContext) {
    let (terminal, lens, _workspace, cx) = init_lens(cx, wide_bounds(), ZAP_CONSOLE).await;
    cx.executor().advance_clock(READ_AT_MOST_EVERY);
    cx.run_until_parked();
    let before = reads(&lens, cx);
    let shown_before = lines_shown(&lens, cx);

    for line in 0..50 {
        write_line(&terminal, &format!("burst {line}"), cx);
        draw(cx);
    }
    assert!(
        reads(&lens, cx) - before <= 1,
        "fifty wakeups inside one pause are one read"
    );

    cx.executor().advance_clock(READ_AT_MOST_EVERY);
    cx.run_until_parked();
    draw(cx);
    assert!(reads(&lens, cx) - before <= 2);
    assert_eq!(
        lines_shown(&lens, cx) - shown_before,
        50,
        "the end of the burst is read when the pause is over"
    );

    let long_output = numbered(0..2 * ROWS_ABOVE_THE_SCREEN).replace('\n', "\r\n");
    write_line(&terminal, &long_output, cx);
    draw(cx);
    cx.executor().advance_clock(READ_AT_MOST_EVERY);
    cx.run_until_parked();
    draw(cx);
    cx.executor().advance_clock(READ_AT_MOST_EVERY);
    cx.run_until_parked();
    write_line(&terminal, "one more", cx);
    draw(cx);
    let started_from = lens.read_with(cx, |lens, _| lens.rows_read_from().last().copied());
    assert!(
        started_from.is_some_and(|row| row > 0),
        "the rows far above the screen are not copied again, got {started_from:?}"
    );
}

/// Stands in for a pane: a lens whose tab is not the active one is alive but
/// not part of what the window draws.
struct Tab {
    lens: Entity<LogLensView>,
    is_active: bool,
}

impl Render for Tab {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .children(self.is_active.then(|| self.lens.clone()))
    }
}

#[gpui::test]
async fn a_hidden_lens_reads_nothing_and_catches_up_when_shown(cx: &mut TestAppContext) {
    let (terminal, _, workspace, cx) = init_lens(cx, wide_bounds(), ZAP_CONSOLE).await;
    let (tab, cx) = cx.add_window_view({
        let terminal = terminal.clone();
        move |window, cx| Tab {
            lens: cx.new(|cx| {
                LogLensView::new(terminal, workspace.downgrade(), "tab".into(), window, cx)
            }),
            is_active: true,
        }
    });
    draw(cx);
    let lens = tab.read_with(cx, |tab, _| tab.lens.clone());
    let shown_before = lines_shown(&lens, cx);
    let before = reads(&lens, cx);
    assert!(before > 0, "a lens on screen has read the terminal");

    tab.update(cx, |tab, cx| {
        tab.is_active = false;
        cx.notify();
    });
    draw(cx);
    for line in 0..20 {
        write_line(&terminal, &format!("hidden {line}"), cx);
        cx.executor().advance_clock(READ_AT_MOST_EVERY);
        cx.run_until_parked();
    }
    assert_eq!(reads(&lens, cx), before, "nobody is looking");

    tab.update(cx, |tab, cx| {
        tab.is_active = true;
        cx.notify();
    });
    draw(cx);
    assert_eq!(reads(&lens, cx), before + 1);
    assert_eq!(lines_shown(&lens, cx) - shown_before, 20);
}
