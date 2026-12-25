use terminal::ContentFromRow;

/// How far above its last place a line is looked for. A full scrollback drops an old row for
/// each new one.
const ROWS_DROPPED_AT_MOST: usize = 512;

/// Reads a terminal again and again. A program can only change what is on the screen, so what
/// is above it is handed out once, and the rest each time: a tool that shows how far it has
/// come draws its last lines anew.
#[derive(Default)]
pub(crate) struct Tail {
    place: Option<Place>,
}

struct Place {
    row: usize,
    /// The lines from `row` down to the screen, which tell whether it is still the same place.
    above_the_screen: String,
    unsettled: String,
}

impl Place {
    fn is_at_the_start_of(&self, text: &str) -> bool {
        if !self.above_the_screen.is_empty() {
            return text.starts_with(&self.above_the_screen);
        }
        // All there was is on the screen, and all of it may have been cleared. A whole line
        // at the top does not change otherwise.
        let first = self.unsettled.split_once('\n').map(|(first, _)| first);
        first.is_none_or(|first| text.lines().next() == Some(first))
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Lines {
    /// The terminal was cleared: nothing of what was handed out before is there any more.
    pub(crate) is_anew: bool,
    /// Whole lines that will not change, and that follow those handed out before.
    pub(crate) settled: String,
    /// The lines below them, which may be drawn anew. The last one is not finished yet.
    pub(crate) unsettled: String,
}

impl Tail {
    /// Nothing if all is as it was.
    pub(crate) fn read(
        &mut self,
        mut content_from_row: impl FnMut(usize) -> ContentFromRow,
    ) -> Option<Lines> {
        let place = self.place.take();
        let known = place.as_ref().and_then(|place| {
            let content = content_from_row(place.row);
            if content.first_row == place.row && place.is_at_the_start_of(&content.text) {
                return Some((content, 0));
            }
            let looked_from = place.row.saturating_sub(ROWS_DROPPED_AT_MOST);
            [looked_from, 0].into_iter().find_map(|row| {
                let content = content_from_row(row);
                let at = last_line_that_starts(&content.text, &place.above_the_screen)?;
                Some((content, at))
            })
        });
        let is_anew = known.is_none();
        let (content, from) = known.unwrap_or_else(|| (content_from_row(0), 0));
        let resume = content.resume_offset.max(from);
        let settled = content.text.get(from..resume).unwrap_or_default();
        let unsettled = content.text.get(resume..).unwrap_or_default().trim_end();
        let above_the_screen = content
            .text
            .get(content.resume_offset..content.screen_offset);
        let is_news = is_anew
            || !settled.is_empty()
            || place.is_none_or(|place| place.unsettled != unsettled);
        self.place = Some(Place {
            row: content.resume_row,
            above_the_screen: above_the_screen.unwrap_or_default().to_string(),
            unsettled: unsettled.to_string(),
        });
        is_news.then(|| Lines {
            is_anew,
            settled: settled.to_string(),
            unsettled: unsettled.to_string(),
        })
    }

    /// What was read last, for one that has ended with nothing more to say.
    pub(crate) fn unchanged(&self) -> Lines {
        Lines {
            unsettled: self
                .place
                .as_ref()
                .map(|place| place.unsettled.clone())
                .unwrap_or_default(),
            ..Lines::default()
        }
    }
}

/// The last place where a line begins and some whole lines stand.
fn last_line_that_starts(text: &str, lines: &str) -> Option<usize> {
    if lines.trim().is_empty() {
        return None;
    }
    let mut places = text.rmatch_indices(lines).map(|(at, _)| at);
    places.find(|at| *at == 0 || text[..*at].ends_with('\n'))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A terminal with so many rows on its screen, and with so many above it at most.
    struct Screen {
        rows: Vec<String>,
        height: usize,
        most_above: usize,
        read: usize,
    }

    impl Screen {
        fn new(height: usize, most_above: usize) -> Self {
            Self {
                rows: Vec::new(),
                height,
                most_above,
                read: 0,
            }
        }

        fn print(&mut self, lines: impl IntoIterator<Item = String>) {
            self.rows.extend(lines);
            let most = self.height + self.most_above;
            self.rows.drain(..self.rows.len().saturating_sub(most));
        }

        fn content(&mut self, row: usize) -> ContentFromRow {
            const ABOVE: usize = 512;
            let screen = self.rows.len().saturating_sub(self.height);
            let first_row = row.min(self.rows.len().saturating_sub(1));
            let resume_row = screen.saturating_sub(ABOVE).max(first_row);
            let screen_row = screen.max(resume_row);
            let until = |end: usize| -> usize {
                let rows = self.rows.iter().take(end).skip(first_row);
                rows.map(|row| row.len() + 1).sum()
            };
            let (resume_offset, screen_offset) = (until(resume_row), until(screen_row));
            self.read += self.rows.len() - first_row;
            ContentFromRow {
                text: self.rows[first_row..].join("\n"),
                first_row,
                resume_row,
                resume_offset,
                screen_offset,
            }
        }
    }

    fn numbered(lines: std::ops::Range<usize>) -> Vec<String> {
        lines.map(|line| format!("line {line}")).collect()
    }

    fn read(tail: &mut Tail, screen: &mut Screen) -> Option<Lines> {
        screen.read = 0;
        tail.read(|row| screen.content(row))
    }

    #[test]
    fn each_line_is_settled_once_and_the_rest_is_told_each_time() {
        for most_above in [100_000, 1_000] {
            let mut screen = Screen::new(30, most_above);
            let mut tail = Tail::default();
            let mut settled = String::new();
            let mut last = String::new();
            for step in 0..60 {
                screen.print(numbered(step * 70..(step + 1) * 70));
                let lines = read(&mut tail, &mut screen).expect("something was printed");
                assert_eq!(lines.is_anew, step == 0);
                settled.push_str(&lines.settled);
                last = lines.unsettled;
                assert_eq!(read(&mut tail, &mut screen), None, "and nothing since");
            }
            assert_eq!(settled + &last, numbered(0..4_200).join("\n"));
            assert!(
                screen.read < 2_000,
                "{} rows are read, however many there are",
                screen.read
            );
        }
    }

    #[test]
    fn what_is_drawn_anew_is_told_anew_and_costs_no_more() {
        let mut screen = Screen::new(30, 10_000);
        let mut tail = Tail::default();
        screen.print(numbered(0..9_000));
        read(&mut tail, &mut screen);
        for step in 0..20 {
            let end = screen.rows.len();
            screen.rows[end - 5] = format!("step {step}");
            let lines = read(&mut tail, &mut screen).expect("a line has changed");
            assert!(!lines.is_anew);
            assert_eq!(lines.settled, "");
            assert!(lines.unsettled.contains(&format!("step {step}\n")));
            assert!(screen.read < 600, "{} rows are read", screen.read);
        }
    }

    #[test]
    fn a_screen_that_is_filled_anew_is_told_from_one_that_goes_on() {
        let mut screen = Screen::new(30, 10_000);
        let mut tail = Tail::default();
        let is_anew = |tail: &mut Tail, screen: &mut Screen| {
            read(tail, screen).expect("something has changed").is_anew
        };
        screen.print(["$ ls".to_string()]);
        assert!(is_anew(&mut tail, &mut screen));
        screen.print(["till".to_string(), "$ ".to_string()]);
        assert!(!is_anew(&mut tail, &mut screen));
        screen.rows[1] = "shelf".to_string();
        assert!(!is_anew(&mut tail, &mut screen));
        screen.rows = ["till", "shelf", "$ "].map(str::to_string).to_vec();
        assert!(is_anew(&mut tail, &mut screen));
    }

    #[test]
    fn a_terminal_that_is_cleared_is_read_anew() {
        let mut screen = Screen::new(30, 10_000);
        let mut tail = Tail::default();
        screen.print(numbered(0..900));
        read(&mut tail, &mut screen);
        screen.rows.clear();
        screen.print(["$ ".to_string()]);
        assert_eq!(
            read(&mut tail, &mut screen),
            Some(Lines {
                is_anew: true,
                settled: String::new(),
                unsettled: "$".to_string(),
            })
        );
    }
}
