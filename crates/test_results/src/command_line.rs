use task::SpawnInTerminal;

/// One word of a command line, as it is written there and as the program gets it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Word {
    pub(crate) written: String,
    pub(crate) read: String,
    end: usize,
}

impl Word {
    /// `gradlew` of `./gradlew`.
    pub(crate) fn program(&self) -> &str {
        self.read.rsplit(['/', '\\']).next().unwrap_or(&self.read)
    }
}

/// What was run in a terminal, parted into commands: `cd a && go test ./... | tee log` has
/// three of them.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CommandLine {
    line: String,
    commands: Vec<Vec<Word>>,
}

impl CommandLine {
    /// The terminal hands a task to the shell of the reader, so what is left of it is
    /// `zsh -i -c '<line>'`.
    pub(crate) fn of(task: &SpawnInTerminal) -> Option<Self> {
        let command = task.command.as_deref()?;
        let is_script = |arg: &String| arg.starts_with('-') && arg.ends_with('c');
        let is_a_shell = ["sh", "bash", "zsh", "fish", "dash", "ksh", "csh", "tcsh"]
            .contains(&command.rsplit('/').next().unwrap_or(command));
        let script = task.args.iter().position(is_script);
        let line = match script.filter(|_| is_a_shell) {
            Some(at) => task.args.get(at + 1)?.clone(),
            None => [&[command.to_string()], task.args.as_slice()]
                .concat()
                .join(" "),
        };
        Self::parse(line)
    }

    /// Nothing for a line that is not understood.
    pub(crate) fn parse(line: String) -> Option<Self> {
        let commands = commands_in(&line)?;
        Some(Self { line, commands })
    }

    pub(crate) fn commands(&self) -> impl DoubleEndedIterator<Item = &[Word]> {
        self.commands.iter().map(Vec::as_slice)
    }

    /// All that is written up to the end of a word, as `cd backend && RACE=1 go`.
    pub(crate) fn up_to(&self, word: &Word) -> &str {
        self.line.get(..word.end).unwrap_or_default().trim_start()
    }
}

fn commands_in(line: &str) -> Option<Vec<Vec<Word>>> {
    struct Reading<'a> {
        line: &'a str,
        commands: Vec<Vec<Word>>,
        /// Where the word began that is read now, and what the program gets of it.
        word: Option<(usize, String)>,
        /// The next word is the name of a file that the output goes to.
        is_redirected: bool,
    }

    impl Reading<'_> {
        fn add(&mut self, at: usize, letter: char) {
            self.word
                .get_or_insert_with(|| (at, String::new()))
                .1
                .push(letter);
        }

        fn end_the_word(&mut self, end: usize) {
            let Some((start, read)) = self.word.take() else {
                return;
            };
            if !std::mem::take(&mut self.is_redirected)
                && let Some(command) = self.commands.last_mut()
            {
                command.push(Word {
                    written: self.line[start..end].to_string(),
                    read,
                    end,
                });
            }
        }
    }

    let mut reading = Reading {
        line,
        commands: vec![Vec::new()],
        word: None,
        is_redirected: false,
    };
    let mut letters = line.char_indices().peekable();
    while let Some((at, letter)) = letters.next() {
        match letter {
            '\'' => {
                reading.word.get_or_insert_with(|| (at, String::new()));
                loop {
                    match letters.next()? {
                        (_, '\'') => break,
                        (_, letter) => reading.add(at, letter),
                    }
                }
            }
            '"' => {
                reading.word.get_or_insert_with(|| (at, String::new()));
                loop {
                    match letters.next()? {
                        (_, '"') => break,
                        (_, '`') => return None,
                        (_, '\\') => match letters.next()? {
                            (_, next @ ('"' | '\\' | '$' | '`')) => reading.add(at, next),
                            (_, next) => {
                                reading.add(at, '\\');
                                reading.add(at, next);
                            }
                        },
                        (_, letter) => reading.add(at, letter),
                    }
                }
            }
            '\\' => match letters.next()? {
                (_, '\n') => {}
                (_, letter) => reading.add(at, letter),
            },
            '`' => return None,
            '$' if letters.peek().is_some_and(|(_, next)| *next == '(') => return None,
            ' ' | '\t' => reading.end_the_word(at),
            '<' | '>' => {
                // The number of a stream, as in `2>&1`, is no argument either.
                let is_a_stream = reading
                    .word
                    .as_ref()
                    .is_some_and(|(_, read)| read.bytes().all(|letter| letter.is_ascii_digit()));
                if is_a_stream {
                    reading.word = None;
                }
                reading.end_the_word(at);
                reading.is_redirected = true;
                while letters
                    .next_if(|(_, next)| matches!(next, '<' | '>' | '&' | '|'))
                    .is_some()
                {}
            }
            '\n' | ';' | '|' | '&' | '(' | ')' => {
                reading.end_the_word(at);
                reading.is_redirected = false;
                reading.commands.push(Vec::new());
            }
            letter => reading.add(at, letter),
        }
    }
    reading.end_the_word(line.len());
    reading.commands.retain(|command| !command.is_empty());
    Some(reading.commands)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(line: &str) -> Option<Vec<Vec<String>>> {
        let line = CommandLine::parse(line.to_string())?;
        let words = |command: &[Word]| command.iter().map(|word| word.read.clone()).collect();
        Some(line.commands().map(words).collect())
    }

    #[test]
    fn a_line_is_parted_into_commands_and_words() {
        assert_eq!(
            read("cd backend && RACE=1 go test -run '^(A|B)$' \"./a b/...\" | tee log"),
            Some(vec![
                vec!["cd".to_string(), "backend".to_string()],
                ["RACE=1", "go", "test", "-run", "^(A|B)$", "./a b/..."]
                    .map(str::to_string)
                    .to_vec(),
                vec!["tee".to_string(), "log".to_string()],
            ])
        );
        assert_eq!(
            read(r#"go "test" "\\^A\$" \^B\$ "a\.b" '' > out.log 2>&1 ./till"#),
            Some(vec![
                ["go", "test", r"\^A$", "^B$", r"a\.b", "", "./till"]
                    .map(str::to_string)
                    .to_vec()
            ])
        );
        for line in [
            "go test 'a",
            "go test \"a",
            "go test $(list)",
            "go test `list`",
            "a \\",
        ] {
            assert_eq!(read(line), None, "{line}");
        }
    }

    #[test]
    fn a_word_is_kept_as_it_is_written() {
        let line = CommandLine::parse("cd a; $HOME/env go test -o \"$HOME/b c\"".to_string());
        let line = line.expect("a line");
        let command = line.commands().last().expect("the second one");
        assert_eq!(command[0].program(), "env");
        assert_eq!(command[4].written, "\"$HOME/b c\"");
        assert_eq!(command[4].read, "$HOME/b c");
        assert_eq!(line.up_to(&command[2]), "cd a; $HOME/env go test");
    }

    #[test]
    fn a_task_is_taken_out_of_the_shell_that_runs_it() {
        let words = |command: &str, args: &[&str]| {
            let line = CommandLine::of(&SpawnInTerminal {
                command: Some(command.to_string()),
                args: args.iter().map(|arg| arg.to_string()).collect(),
                ..SpawnInTerminal::default()
            });
            let line = line.expect("a line");
            let command = line.commands().next().expect("a command").to_vec();
            command
                .into_iter()
                .map(|word| word.read)
                .collect::<Vec<_>>()
        };
        let expected = ["go", "test", "-run", "^A$"];
        assert_eq!(
            words("/bin/zsh", &["-i", "-c", r"go test -run \^A\$"]),
            expected
        );
        assert_eq!(words("bash", &["-lc", "go test -run '^A$'"]), expected);
        assert_eq!(words("go", &["test", "-run", r"\^A\$"]), expected);
    }
}
