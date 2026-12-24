## What changed since `fork-2026.12.24-05c0696`

**Writing code without a language server**
- The missing methods of an interface, an abstract class or a trait are written from the
  lightbulb in Java and Rust. In Go `Implement Interface…` offers the interfaces of the
  project and of its packages with the number of methods that are missing.
- A name that a file uses and does not import is imported from the lightbulb, in Go, Java,
  Python, Rust, TypeScript, JavaScript, C and C++. `Add Missing Imports` does it for the
  whole file and lists the names it leaves to you.
- Completing a C or C++ name brings its `#include`, and a TypeScript or JavaScript name
  its import.
- `Extract Variable`, `Inline Variable` and `Extract Function` work in the same
  languages. The new name is selected at all its places, so typing renames it. When the
  result could behave differently, the editor refuses and says why.
- A word behind a dot goes around the expression in front of it: `err.if`, `items.for`,
  `load().var`, `names.len`, in Go, Python, Java, Rust, TypeScript, JavaScript, C and C++.
  `tab` leads through the places to fill in.
- The signature that is shown while a call is written marks the parameter of the argument
  under the cursor, and is whole where its parameters stand on several lines.
- Imports and local variables that nothing uses are faded while you write, in Go, Java,
  Python, Rust, TypeScript, JavaScript, C and C++ (variables only). The lightbulb takes out
  one of them or all unused imports, and keeps the call where the value came from one. What
  a compiler or a linter has already reported is left to it.
- `Organize Imports` works without a language server: it adds what is missing, where there
  is one place it can come from, and takes out what is not used.
- `Go to Test or Tested Code` (`ctrl-alt-shift-t`) leads from a function, a method or a
  type to its tests, and from a test back to what it tests. Several tests are listed, those
  named after it first. Where there is none, it writes one in the file where the project
  would have it, with the imports and with the test library that the others use.

**Search**
- The window that searches everywhere also finds database tables, saved API requests, run
  configurations and settings. What begins with the typed text stands first.
- `Recent Places` lists where you were and what you edited last with the line of code, and
  leads back there, also after the tab was closed.

**Git**
- The search of the git graph can also look through the text that commits added and
  removed, so it finds where a line appeared and where it went. The files of a commit in
  which the text changed are marked. A search that is given up stops git at once.
- `View History of Selected Lines` in the menu of the editor lists the commits that changed
  those lines, also when they have moved since.

**When something goes wrong**
- What is known of a crash, or of a hang that did not end, is kept in a file in `reports`
  beside the log: the message, the place, the names of the last actions and the functions
  that were running (for a hang, on Linux only). What was typed is not among it, and nothing
  is sent anywhere. The next start tells of it once and opens the report.

**What the editor is busy with**
- The status bar names the work that takes more than a moment, and a click lists all of it
  with the time and how far it has got: `cargo check`, `go`, `ruff` and `oxlint` after a
  save, the first reading of a project, the reading of the tables of a database, exports,
  dumps and copies of tables. A check, an export, a dump and a copy can be stopped there.

**Start screen**
- Recent projects show their folder, the branch that is checked out and when they were
  last open.

**Database Explorer**
- The menu of a row lists the tables that refer to it and opens their matching rows. A cell
  of a foreign key leads to the row it points at, in a tab of its own.
- Queries of a console can be saved under a name and stand under their connection. They
  offer the values they were last run with, but never keep passwords, tokens and secrets.
- Running a statement with `:name` parameters from a console no longer crashes the editor.
- SQL in the strings of a program is checked by the schemas the Database Explorer knows: a
  table or a column that none of them has is underlined. What is put together from parts,
  or may be about a table that is not known, is left alone.
