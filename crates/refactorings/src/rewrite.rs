use std::ops::Range;

/// One replacement in the text of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub range: Range<usize>,
    pub text: String,
    /// Which parts of the new text to select, as ranges of it.
    pub selected: Vec<Range<usize>>,
    /// Whether the reader is looking at this one.
    pub is_looked_at: bool,
}

impl Edit {
    pub fn new(range: Range<usize>, text: impl Into<String>) -> Self {
        Self {
            range,
            text: text.into(),
            selected: Vec::new(),
            is_looked_at: false,
        }
    }
}

/// Puts a text together and keeps where the new name stands in it.
#[derive(Debug, Default)]
pub struct Written {
    text: String,
    names: Vec<Range<usize>>,
}

impl Written {
    pub fn text(mut self, text: &str) -> Self {
        self.text.push_str(text);
        self
    }

    pub fn name(mut self, name: &str) -> Self {
        let start = self.text.len();
        self.text.push_str(name);
        self.names.push(start..self.text.len());
        self
    }

    pub fn then(mut self, other: Self) -> Self {
        let shift = self.text.len();
        self.text.push_str(&other.text);
        self.names.extend(
            other
                .names
                .into_iter()
                .map(|name| name.start + shift..name.end + shift),
        );
        self
    }

    pub fn in_place_of(self, range: Range<usize>) -> Edit {
        Edit {
            range,
            text: self.text,
            selected: self.names,
            is_looked_at: false,
        }
    }
}

/// What a refactoring makes of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewrite {
    /// In order and apart from one another.
    pub edits: Vec<Edit>,
    /// What the reader has to know beyond what they see.
    pub told: Option<String>,
}

impl Rewrite {
    pub fn new(mut edits: Vec<Edit>, told: Option<String>) -> Result<Self, String> {
        edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
        let overlap = edits
            .windows(2)
            .any(|pair| matches!(pair, [one, next] if one.range.end > next.range.start));
        if overlap {
            return Err("The places to change overlap each other".to_string());
        }
        Ok(Self { edits, told })
    }

    /// The edits of the new text that bring back `text`, which this one was made for.
    pub fn way_back(&self, text: &str) -> Vec<(Range<usize>, String)> {
        let (mut added, mut removed) = (0, 0);
        self.edits
            .iter()
            .map(|edit| {
                let start = edit.range.start + added - removed;
                added += edit.text.len();
                removed += edit.range.len();
                let old = text.get(edit.range.clone()).unwrap_or_default();
                (start..start + edit.text.len(), old.to_string())
            })
            .collect()
    }

    /// What to select once the edits are made, as ranges of the new text. The one the reader
    /// is looking at comes last.
    pub fn selections(&self) -> Vec<Range<usize>> {
        let mut selections = Vec::new();
        let mut looked_at = None;
        let (mut added, mut removed) = (0, 0);
        for edit in &self.edits {
            let start = edit.range.start + added - removed;
            for part in &edit.selected {
                let selection = start + part.start..start + part.end;
                if edit.is_looked_at && looked_at.is_none() {
                    looked_at = Some(selection);
                } else {
                    selections.push(selection);
                }
            }
            added += edit.text.len();
            removed += edit.range.len();
        }
        selections.extend(looked_at);
        selections
    }
}
