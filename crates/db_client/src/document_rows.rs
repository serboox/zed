use std::collections::HashMap;

use anyhow::Result;
use serde_json::{Map, Value};

use crate::provider::RowSink;

/// Holds the fields of streamed documents that the first page did not have.
pub(crate) const OTHER_FIELDS_COLUMN: &str = "_other_fields";

pub(crate) type Fields = Vec<(String, Value)>;

/// Builds a table from rows that do not all have the same fields. The columns
/// keep the order in which their names were first seen.
#[derive(Default)]
pub(crate) struct TableBuilder {
    pub(crate) columns: Vec<String>,
    pub(crate) positions: HashMap<String, usize>,
    pub(crate) rows: Vec<Vec<Option<String>>>,
}

impl TableBuilder {
    pub(crate) fn position(&mut self, name: &str) -> usize {
        if let Some(position) = self.positions.get(name) {
            return *position;
        }
        let position = self.columns.len();
        self.columns.push(name.to_string());
        self.positions.insert(name.to_string(), position);
        position
    }

    pub(crate) fn push(&mut self, fields: Fields) {
        let mut row: Vec<Option<String>> = vec![None; self.columns.len()];
        for (name, value) in fields {
            let position = self.position(&name);
            if position >= row.len() {
                row.resize(position + 1, None);
            }
            if let Some(cell) = row.get_mut(position)
                && cell.is_none()
            {
                *cell = cell_text(value);
            }
        }
        self.rows.push(row);
    }

    pub(crate) fn finish(mut self) -> (Vec<String>, Vec<Vec<Option<String>>>) {
        for row in &mut self.rows {
            row.resize(self.columns.len(), None);
        }
        (self.columns, self.rows)
    }
}

#[derive(Default)]
pub(crate) struct CollectedRows {
    pub(crate) columns: Vec<String>,
    pub(crate) rows: Vec<Vec<Option<String>>>,
}

impl RowSink for CollectedRows {
    fn write_columns(&mut self, columns: &[String]) -> Result<()> {
        self.columns = columns.to_vec();
        Ok(())
    }

    fn write_row(&mut self, row: &[Option<String>]) -> Result<()> {
        self.rows.push(row.to_vec());
        Ok(())
    }
}

pub(crate) fn cell_text(value: Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text),
        other => Some(other.to_string()),
    }
}

/// Lays a later document out in the columns the first page settled; whatever has
/// no column of its own goes to the last one, so that nothing is lost.
pub(crate) fn row_in_known_columns(
    fields: Fields,
    positions: &HashMap<String, usize>,
) -> Vec<Option<String>> {
    let mut row: Vec<Option<String>> = vec![None; positions.len()];
    let mut others = Map::new();
    for (name, value) in fields {
        match positions.get(&name).and_then(|place| row.get_mut(*place)) {
            Some(cell) if cell.is_none() => *cell = cell_text(value),
            Some(_) => {}
            None if value.is_null() => {}
            None => {
                others.insert(name, value);
            }
        }
    }
    if !others.is_empty()
        && let Some(cell) = positions
            .get(OTHER_FIELDS_COLUMN)
            .and_then(|place| row.get_mut(*place))
    {
        *cell = Some(Value::Object(others).to_string());
    }
    row
}

/// Streams documents page by page in the columns that the first page settles.
#[derive(Default)]
pub(crate) struct DocumentStream {
    /// Columns that come first and are there even when no document has them.
    first_columns: Vec<String>,
    positions: Option<HashMap<String, usize>>,
    pub(crate) written: u64,
}

impl DocumentStream {
    pub(crate) fn new(first_columns: Vec<String>) -> Self {
        Self {
            first_columns,
            ..Self::default()
        }
    }

    pub(crate) fn write_page(
        &mut self,
        documents: Vec<Fields>,
        is_last: bool,
        sink: &mut dyn RowSink,
    ) -> Result<()> {
        if let Some(positions) = &self.positions {
            for document in documents {
                sink.write_row(&row_in_known_columns(document, positions))?;
                self.written += 1;
            }
            return Ok(());
        }
        let mut table = TableBuilder::default();
        for name in &self.first_columns {
            table.position(name);
        }
        for document in documents {
            table.push(document);
        }
        if !is_last {
            table.position(OTHER_FIELDS_COLUMN);
        }
        self.positions = Some(table.positions.clone());
        let (columns, rows) = table.finish();
        sink.write_columns(&columns)?;
        for row in &rows {
            sink.write_row(row)?;
            self.written += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fields(pairs: &[(&str, Value)]) -> Fields {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.clone()))
            .collect()
    }

    #[test]
    fn a_later_page_keeps_the_columns_of_the_first() {
        let mut stream = DocumentStream::new(vec!["id".to_string()]);
        let mut sink = CollectedRows::default();
        stream
            .write_page(
                vec![
                    fields(&[("name", json!("a")), ("id", json!(1))]),
                    fields(&[("id", json!(2)), ("size", json!([1, 2]))]),
                ],
                false,
                &mut sink,
            )
            .expect("the first page is written");
        stream
            .write_page(
                vec![fields(&[
                    ("id", json!(3)),
                    ("late", json!(true)),
                    ("empty", Value::Null),
                ])],
                true,
                &mut sink,
            )
            .expect("the second page is written");
        assert_eq!(sink.columns, ["id", "name", "size", OTHER_FIELDS_COLUMN]);
        let cells = |row: usize| -> Vec<Option<&str>> {
            sink.rows[row].iter().map(Option::as_deref).collect()
        };
        assert_eq!(cells(0), [Some("1"), Some("a"), None, None]);
        assert_eq!(cells(1), [Some("2"), None, Some("[1,2]"), None]);
        assert_eq!(cells(2), [Some("3"), None, None, Some("{\"late\":true}")]);
        assert_eq!(stream.written, 3);
    }

    #[test]
    fn a_single_page_has_no_column_for_what_comes_later() {
        let mut stream = DocumentStream::new(vec!["id".to_string()]);
        let mut sink = CollectedRows::default();
        stream
            .write_page(Vec::new(), true, &mut sink)
            .expect("an empty page is written");
        assert_eq!(sink.columns, ["id"]);
        assert!(sink.rows.is_empty());
    }
}
