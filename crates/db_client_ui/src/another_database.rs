use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::Arc;

use db_client::schema::QueryResult;
use db_client::{ConnectionId, DatabaseDriver, DatabaseInfo};
use gpui::{
    AnyElement, App, AppContext as _, Context, DismissEvent, Entity, Hsla, IntoElement as _,
    ParentElement as _, SharedString, Styled as _, Task, WeakEntity, Window,
};
use picker::{Picker, PickerDelegate};
use sqlparser::ast::{
    Expr, Ident, ObjectNamePart, Query, Visit as _, Visitor, visit_expressions, visit_relations,
};
use sqlparser::parser::Parser;
use sqlparser::tokenizer::Span;
use terminal_view::terminal_panel::TerminalPanel;
use ui::{ListItem, ListItemSpacing, prelude::*};
use workspace::{Pane, Workspace};

use crate::driver_icon::brand_icon;
use crate::panel::{connection_env_color, show_db_toast};
use crate::result_view::{ComparedSide, ResultView, open_comparison, shared_key};
use crate::sql_ast::dialect_for_driver;
use crate::sql_binder::{database_and_table, offset_for_location};
use crate::store::{ActiveConnection, DatabaseStore};

/// A database that can be asked the same.
#[derive(Debug, Clone, PartialEq)]
struct Place {
    connection_id: ConnectionId,
    connection: SharedString,
    driver: DatabaseDriver,
    database: String,
    color: Option<Hsla>,
}

/// Offers the databases that speak the language of a statement, runs it on the one that is
/// picked, and compares the two answers. The second one gets a tab of its own, where it can be
/// stopped and where it says what went wrong.
pub(crate) fn choose_another_database(
    view: &WeakEntity<ResultView>,
    window: &mut Window,
    cx: &mut App,
) {
    let (Some(view), Some(workspace)) = (view.upgrade(), Workspace::for_window(window, cx)) else {
        return;
    };
    let tell = |message: &str, cx: &mut App| {
        show_db_toast(&workspace.downgrade(), "db-another-database", message, cx);
    };
    let result = view.read(cx);
    let (Some(store), Some(connection_id)) = (result.database_store(), result.connection_id())
    else {
        return;
    };
    let Some(repeated) = result.statement_to_repeat(cx) else {
        tell(
            "Only the answer to a statement that changes nothing can be asked for once more.",
            cx,
        );
        return;
    };
    let connections = store.read(cx).connections();
    let Some(connection) = connections
        .iter()
        .find(|connection| connection.config.id == connection_id)
    else {
        return;
    };
    let database = database_asked(&repeated.sql, &repeated.database, connection);
    let places = places_like(&store, connection_id, &database, cx);
    if places.is_empty() {
        tell(
            "There is no other database that speaks the language of this statement.",
            cx,
        );
        return;
    }
    let view = view.downgrade();
    workspace.update(cx, |workspace, cx| {
        workspace.toggle_modal(window, cx, |window, cx| {
            let delegate = PlacesDelegate {
                matches: (0..places.len()).collect(),
                places,
                asked: database,
                view,
                selected: 0,
            };
            Picker::uniform_list(delegate, window, cx).show_scrollbar(true)
        });
    });
}

/// Every database but the one asked already, those of the same name on other servers first.
fn places_like(
    store: &Entity<DatabaseStore>,
    connection_id: ConnectionId,
    database: &str,
    cx: &App,
) -> Vec<Place> {
    let connections = store.read(cx).connections();
    let is_asked = |connection: &&ActiveConnection| connection.config.id == connection_id;
    let Some(asked) = connections.iter().find(is_asked) else {
        return Vec::new();
    };
    let driver = asked.config.driver;
    let mut places: Vec<Place> = connections
        .iter()
        .filter(|connection| speaks_the_same(driver, connection.config.driver))
        .flat_map(|connection| {
            let color = connection_env_color(&store.downgrade(), connection.config.id, cx);
            databases_of(connection, database)
                .into_iter()
                .map(move |database| Place {
                    connection_id: connection.config.id,
                    connection: connection.config.label.clone().into(),
                    driver: connection.config.driver,
                    database,
                    color,
                })
        })
        .filter(|place| place.connection_id != connection_id || place.database != database)
        .collect();
    places.sort_by_key(|place| {
        let is_of_the_same_name = place.database.eq_ignore_ascii_case(database);
        (!is_of_the_same_name, place.connection_id != connection_id)
    });
    places
}

/// The database whose tables a statement reads: the one that it names for all of them, or
/// that of its tab, or the own one of the connection.
fn database_asked(sql: &str, of_the_tab: &str, connection: &ActiveConnection) -> String {
    let known = connection.databases.as_deref().unwrap_or_default();
    let named = database_named(sql, connection.config.driver);
    // A name in front of a table may as well be a schema.
    let named = named.filter(|named| {
        let is_it = |database: &DatabaseInfo| database.name.eq_ignore_ascii_case(named);
        known.iter().any(is_it)
    });
    let own = || {
        let only_one = match known {
            [database] => Some(database.name.clone()),
            _ => None,
        };
        connection.config.database.clone().or(only_one)
    };
    let of_the_tab = Some(of_the_tab.to_string()).filter(|name| !name.is_empty());
    named.or(of_the_tab).or_else(own).unwrap_or_default()
}

/// What stands in front of the names of all tables of a statement, if it is the same.
fn database_named(sql: &str, driver: DatabaseDriver) -> Option<String> {
    let dialect = dialect_for_driver(driver)?;
    let statements = Parser::parse_sql(&*dialect, sql).ok()?;
    let mut parts = NamesOfParts::default();
    let _ = statements.visit(&mut parts);
    let mut named: Vec<Option<String>> = Vec::new();
    let _ = visit_relations(&statements, |table| {
        let (database, table) = database_and_table(table);
        if database.is_some() || !parts.0.contains(&table.to_lowercase()) {
            named.push(database);
        }
        ControlFlow::<()>::Continue(())
    });
    let first = named.first().cloned().flatten()?;
    let is_the_same = |name: &Option<String>| {
        name.as_ref()
            .is_some_and(|name| name.eq_ignore_ascii_case(&first))
    };
    named.iter().all(is_the_same).then_some(first)
}

/// What a statement calls its own parts, as in `WITH recent AS (…)`: no tables of a database.
#[derive(Default)]
struct NamesOfParts(HashSet<String>);

impl Visitor for NamesOfParts {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        let parts = query.with.iter().flat_map(|with| &with.cte_tables);
        self.0
            .extend(parts.map(|part| part.alias.name.value.to_lowercase()));
        ControlFlow::Continue(())
    }
}

/// The databases of a connection as far as they are known. One that was not opened yet is
/// asked for its own and for that of the same name.
fn databases_of(connection: &ActiveConnection, like: &str) -> Vec<String> {
    if let Some(databases) = &connection.databases {
        return databases
            .iter()
            .map(|database| database.name.clone())
            .collect();
    }
    let own = connection.config.database.clone();
    let mut names: Vec<String> = own.into_iter().chain([like.to_string()]).collect();
    names.dedup();
    names
}

fn speaks_the_same(one: DatabaseDriver, other: DatabaseDriver) -> bool {
    one == other
        || (one.is_mysql_family() && other.is_mysql_family())
        || (one.is_postgres_family() && other.is_postgres_family())
}

fn run_there_and_compare(
    left: &WeakEntity<ResultView>,
    database: &str,
    place: &Place,
    window: &mut Window,
    cx: &mut App,
) {
    let (Some(left), Some(workspace)) = (left.upgrade(), Workspace::for_window(window, cx)) else {
        return;
    };
    let asked = left.read(cx);
    // What is compared is what the reader sees now, whatever the tab shows later.
    let (Some(mut repeated), Some(asked)) =
        (asked.statement_to_repeat(cx), asked.compared_side(cx))
    else {
        return;
    };
    let rewritten = for_database(&repeated.sql, place.driver, database, &place.database);
    let Some(sql) = rewritten else {
        let message = format!(
            "The statement names the database {database} itself, so {} cannot be asked the same.",
            place.database
        );
        let workspace = workspace.downgrade();
        show_db_toast(&workspace, "db-another-database", &message, cx);
        return;
    };
    repeated.sql = sql;
    let title = match place.database.is_empty() {
        true => format!("{} — Results", place.connection),
        false => format!("{} · {} — Results", place.connection, place.database),
    };
    let right = cx.new(|cx| {
        ResultView::new(title, cx)
            .with_connection(place.connection_id)
            .with_env_color(place.color)
    });
    let pane =
        pane_of(&workspace, &left, cx).unwrap_or_else(|| workspace.read(cx).active_pane().clone());
    pane.update(cx, |pane, cx| {
        let shown = pane.active_item_index();
        pane.add_item(Box::new(right.clone()), false, false, None, window, cx);
        // What the reader looks at stays there until there is something to compare it with.
        pane.activate_item(shown, false, false, window, cx);
    });
    right.update(cx, |view, cx| {
        view.repeat(repeated, place.connection_id, place.database.clone(), cx)
    });
    let watching = window.observe(&right, cx, move |right, window, cx| {
        if right.read(cx).is_loading() {
            return;
        }
        // Dropped here, so what happens to the tab later opens nothing.
        let Some(_watching) = right.update(cx, |right, _| right.stop_waiting()) else {
            return;
        };
        match right.read(cx).compared_side(cx) {
            Some(answer) => compare(asked.clone(), answer, window, cx),
            // It shows why there is nothing to compare.
            None => activate(&right, window, cx),
        }
    });
    right.update(cx, |right, _| right.wait_for_the_answer(watching));
}

fn compare(left: ComparedSide, right: ComparedSide, window: &mut Window, cx: &mut App) {
    let known = shared_key(&left.key, &right.key);
    let (left_rows, right_rows) = (left.result.clone(), right.result.clone());
    let key = cx.background_spawn(async move {
        match known.is_empty() {
            true => key_in_both(&left_rows, &right_rows),
            false => known,
        }
    });
    window
        .spawn(cx, async move |cx| {
            let key = key.await;
            cx.update(|window, cx| open_comparison(left, right, key, window, cx))
                .ok();
        })
        .detach();
}

/// The statement for another database: where it names the one it was written for, the other
/// one is named instead, or it would read the same table twice. Nothing where it names that
/// database and is not understood.
fn for_database(sql: &str, driver: DatabaseDriver, from: &str, to: &str) -> Option<String> {
    if from.is_empty() || from.eq_ignore_ascii_case(to) || !names_the_database(sql, from) {
        return Some(sql.to_string());
    }
    let dialect = dialect_for_driver(driver)?;
    let statements = Parser::parse_sql(&*dialect, sql).ok()?;
    let mut names: Vec<Span> = Vec::new();
    let mut take = |parts: Vec<&Ident>, above: usize| {
        let database = parts.len().checked_sub(above).and_then(|at| parts.get(at));
        if let Some(database) = database.filter(|name| name.value.eq_ignore_ascii_case(from)) {
            names.push(database.span);
        }
        ControlFlow::<()>::Continue(())
    };
    let _ = visit_relations(&statements, |table| {
        let parts = table.0.iter().filter_map(ObjectNamePart::as_ident);
        take(parts.collect(), 2)
    });
    let _ = visit_expressions(&statements, |expression| match expression {
        // `shop.customers.id`
        Expr::CompoundIdentifier(parts) => take(parts.iter().collect(), 3),
        _ => ControlFlow::Continue(()),
    });
    let mut places = names
        .into_iter()
        .map(|span| {
            let start = offset_for_location(sql, span.start)?;
            Some(start..offset_for_location(sql, span.end)?)
        })
        .collect::<Option<Vec<_>>>()?;
    places.sort_by_key(|place| place.start);
    places.dedup();
    let name = driver.quote_identifier(to);
    let mut rewritten = sql.to_string();
    for place in places.into_iter().rev() {
        rewritten.replace_range(place, &name);
    }
    (!names_the_database(&rewritten, from)).then_some(rewritten)
}

/// Whether `shop.` stands somewhere, in quotes or without them.
fn names_the_database(sql: &str, database: &str) -> bool {
    let (sql, database) = (sql.to_lowercase(), database.to_lowercase());
    sql.match_indices(&database).any(|(at, name)| {
        let is_a_word = |letter: char| letter.is_alphanumeric() || letter == '_';
        let begins = !sql[..at].ends_with(|letter| is_a_word(letter) || letter == '.');
        let rest = sql[at + name.len()..].trim_start_matches(['`', '"', ']']);
        begins && rest.trim_start().starts_with('.')
    })
}

fn pane_of(
    workspace: &Entity<Workspace>,
    view: &Entity<ResultView>,
    cx: &App,
) -> Option<Entity<Pane>> {
    let workspace = workspace.read(cx);
    let docked = workspace.panel::<TerminalPanel>(cx);
    let docked = docked.map(|dock| dock.read(cx).panes().into_iter().cloned());
    docked
        .into_iter()
        .flatten()
        .chain(workspace.panes().iter().cloned())
        .find(|pane| pane.read(cx).index_for_item(view).is_some())
}

/// Shows why there is nothing to compare.
fn activate(view: &Entity<ResultView>, window: &mut Window, cx: &mut App) {
    let Some(workspace) = Workspace::for_window(window, cx) else {
        return;
    };
    if let Some(pane) = pane_of(&workspace, view, cx) {
        pane.update(cx, |pane, cx| {
            if let Some(index) = pane.index_for_item(view) {
                pane.activate_item(index, true, false, window, cx);
            }
        });
    }
}

/// The first column that tells the rows apart on both sides. The two answers are to the same
/// question, so what has the same value there is the same thing.
fn key_in_both(left: &QueryResult, right: &QueryResult) -> Vec<String> {
    let tells_apart = |result: &QueryResult, column: usize| {
        let mut seen = HashSet::new();
        result.rows.iter().all(|row| {
            let value = row.get(column).and_then(Option::as_deref);
            value.is_some_and(|value| seen.insert(value))
        })
    };
    let key = left.columns.iter().enumerate().find(|(at, name)| {
        let there = right
            .columns
            .iter()
            .position(|column| column.eq_ignore_ascii_case(name));
        there.is_some_and(|there| tells_apart(left, *at) && tells_apart(right, there))
    });
    key.map(|(_, name)| vec![name.clone()]).unwrap_or_default()
}

struct PlacesDelegate {
    places: Vec<Place>,
    /// The database that has given the answer on the screen.
    asked: String,
    matches: Vec<usize>,
    view: WeakEntity<ResultView>,
    selected: usize,
}

impl PickerDelegate for PlacesDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "compare with another database"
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

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Run the same statement on another database, and compare…".into()
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.to_lowercase();
        let words: Vec<&str> = query.split_whitespace().collect();
        let is_meant = |place: &Place| {
            let text = format!("{} {}", place.connection, place.database).to_lowercase();
            words.iter().all(|word| text.contains(word))
        };
        let places = self.places.iter().enumerate();
        self.matches = places
            .filter(|(_, place)| is_meant(place))
            .map(|(at, _)| at)
            .collect();
        self.selected = 0;
        Task::ready(())
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let place = self.matches.get(self.selected).copied();
        let Some(place) = place.and_then(|at| self.places.get(at)).cloned() else {
            return;
        };
        let (view, asked) = (self.view.clone(), self.asked.clone());
        cx.emit(DismissEvent);
        window.defer(cx, move |window, cx| {
            run_there_and_compare(&view, &asked, &place, window, cx);
        });
    }

    fn dismissed(&mut self, _: &mut Window, _: &mut Context<Picker<Self>>) {}

    fn render_match(
        &self,
        at: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let place = self.places.get(*self.matches.get(at)?)?;
        let selector = format!("ANOTHER-DATABASE {} {}", place.connection, place.database);
        let color: Option<AnyElement> = place.color.map(|color| {
            div()
                .flex_none()
                .size_2()
                .rounded_full()
                .bg(color)
                .into_any_element()
        });
        Some(
            ListItem::new(at)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(brand_icon(place.driver, IconSize::Small))
                .child(
                    h_flex()
                        .debug_selector(move || selector)
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .children(color)
                        .child(Label::new(place.connection.clone()).truncate())
                        .child(
                            Label::new(place.database.clone())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(columns: &[&str], rows: &[&[Option<&str>]]) -> QueryResult {
        QueryResult {
            columns: columns.iter().map(|name| name.to_string()).collect(),
            rows: rows
                .iter()
                .map(|row| row.iter().map(|cell| cell.map(str::to_string)).collect())
                .collect(),
            rows_affected: 0,
            execution_time_ms: 0,
            timing: None,
            raw_documents: None,
        }
    }

    #[test]
    fn the_first_column_that_tells_the_rows_apart_is_the_key() {
        let left = result(
            &["kind", "id", "name"],
            &[
                &[Some("a"), Some("1"), Some("x")],
                &[Some("a"), Some("2"), Some("y")],
            ],
        );
        let right = result(
            &["ID", "kind", "name"],
            &[
                &[Some("1"), Some("a"), Some("x")],
                &[Some("3"), Some("b"), Some("z")],
            ],
        );
        assert_eq!(key_in_both(&left, &right), ["id"]);

        // What is unknown tells nothing apart, and neither does what stands there twice.
        let holes = result(
            &["id", "name"],
            &[&[None, Some("x")], &[Some("2"), Some("x")]],
        );
        assert_eq!(key_in_both(&left, &holes), Vec::<String>::new());
        let other = result(&["total"], &[&[Some("1")]]);
        assert_eq!(key_in_both(&left, &other), Vec::<String>::new());
    }

    #[test]
    fn a_statement_is_about_the_database_that_it_names() {
        let mut connection = ActiveConnection::new(db_client::ConnectionConfig {
            driver: DatabaseDriver::MySQL,
            database: Some("shop".to_string()),
            ..Default::default()
        });
        let asked = |connection: &ActiveConnection, sql: &str, tab: &str| {
            database_asked(sql, tab, connection)
        };
        let of_charts = "SELECT * FROM charts.a JOIN charts.b ON a.id = b.id";
        assert_eq!(asked(&connection, of_charts, ""), "shop", "it is not known");
        connection.databases = Some(
            ["shop", "charts"]
                .map(|name| DatabaseInfo {
                    name: name.to_string(),
                })
                .to_vec(),
        );
        assert_eq!(asked(&connection, of_charts, "shop"), "charts");
        let in_parts = "WITH x AS (SELECT * FROM charts.a) SELECT * FROM x";
        assert_eq!(asked(&connection, in_parts, "shop"), "charts");
        for sql in [
            "SELECT * FROM a",
            "SELECT * FROM charts.a JOIN b ON a.id = b.id",
            "SELECT * FROM charts.a JOIN shop.b ON a.id = b.id",
            "SELECT 1",
            "???",
        ] {
            assert_eq!(asked(&connection, sql, "tab"), "tab", "{sql}");
        }
        assert_eq!(asked(&connection, "SELECT * FROM a", ""), "shop");
    }

    #[test]
    fn the_name_of_the_database_is_replaced_and_nothing_else() {
        let mysql = |sql: &str, to: &str| for_database(sql, DatabaseDriver::MySQL, "shop", to);
        for (sql, expected) in [
            (
                "SELECT shop.names.id, 'shop.x' FROM shop.names JOIN other.t ON t.id = names.id",
                "SELECT `qa`.names.id, 'shop.x' FROM `qa`.names JOIN other.t ON t.id = names.id",
            ),
            (
                "SELECT *\nFROM `shop`.`names`\nWHERE id IN (SELECT id FROM SHOP.orders)",
                "SELECT *\nFROM `qa`.`names`\nWHERE id IN (SELECT id FROM `qa`.orders)",
            ),
            ("SELECT id FROM names", "SELECT id FROM names"),
            ("SELECT shop FROM names", "SELECT shop FROM names"),
        ] {
            let rewritten = mysql(sql, "qa");
            let is_about_a_string = sql.contains("'shop.x'");
            match is_about_a_string {
                // It may be a name in some way that is not seen here.
                true => assert_eq!(rewritten, None, "{sql}"),
                false => assert_eq!(rewritten.as_deref(), Some(expected), "{sql}"),
            }
        }
        // Another server may have a database of the same name.
        let same = "SELECT * FROM shop.names";
        assert_eq!(mysql(same, "shop").as_deref(), Some(same));
        assert_eq!(mysql("SHOW something IN shop.names ???", "qa"), None);
    }

    #[test]
    fn a_statement_is_understood_by_its_own_family() {
        use DatabaseDriver::*;
        assert!(speaks_the_same(MySQL, MariaDb));
        assert!(speaks_the_same(PostgreSQL, CockroachDb));
        assert!(speaks_the_same(ClickHouse, ClickHouse));
        assert!(!speaks_the_same(MySQL, PostgreSQL));
        assert!(!speaks_the_same(Redis, MongoDB));
    }
}
