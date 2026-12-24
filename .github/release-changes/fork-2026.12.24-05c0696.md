## What changed since `fork-2026.12.23-477fb15`

**Completion in code files**
- Files of a project are completed again: with the names of the project, the words of
  the file and what a language server says. The Database Explorer used to put the SQL
  completion of its consoles on every file that was opened.
- The menu opens right after a dot, `->` or `::` without a language server too. It
  waited for the first letter.
- An SQL file of a project shows the text of a table with a click and its columns
  under the pointer, as SQL in code and in a console does.
- After `FROM` the tables stand before the words of the language, in consoles too.
- The menu and the search everywhere say `constant`, `function` or `class` and no
  longer `const_spec`.

**Lighter over a long day**
- Memory that a pass over a project or a large result needed goes back to the system
  as soon as the editor is left for another window, or after ten minutes in it.
- A model server that cannot tell about its models is asked once, and one that does
  not answer is asked less and less often. It used to be every five seconds.
- The symbol indexes of projects not opened for 45 days are removed, and the logs
  beside the others no longer stay at a hundred megabytes.
- The log no longer fills with warnings about folders that were deleted.

**Earlier versions of files**
- `Local History` in the menu of the editor lists the earlier texts of a file: each
  save, each change by another program such as an agent in the terminal, and what was
  there before the first of them. A version can be compared with the file or brought
  back, as an edit that can be undone.
- `local history: show deleted` lists the files that are gone from the project and
  brings one back with the text it had last.
- Versions are kept for 30 days and in 500 MB at most, for the owner of the files
  alone. Private files such as `.env` and what git ignores are left out.

**Languages inside code**
- SQL and JSON in the strings of Go, Python, Java, Rust, C#, PHP, Ruby, JavaScript
  and TypeScript are coloured as what they are, without any comment beside them.
- So are the patterns given to `re` in Python and to `Pattern` in Java, and the
  commands in the `run` and `script` steps of CI files.
- SQL in the strings of a program is completed with the tables and columns of the
  databases the Database Explorer knows, connected or not. The schema that has the
  tables of the statement is the one that answers.
- A table or a column in that SQL leads to the text of the table with a click, and
  shows the columns with their types under the pointer. Consoles show them too.

**Go and Java without a language server**
- After the name of a Go package and a dot, everything the package offers is listed:
  packages of the project, of the standard library and those the project already
  uses. A package that is not imported yet is imported with the choice.
- A Go name of another package is completed together with the package in front of it
  and the import, which goes to its place in the block.
- A Java class of another package is completed together with its import.
- Each project builds its index once more after this update.

**Database Explorer**
- `CREATE`, `ALTER`, `DROP` and `RENAME` in a console refresh the tables in the tree
  and in the completion.
- An edited cell in ClickHouse is written on every kind of table that allows changes,
  and when other rows have the same key, the editor says how many and asks first.
- The menu of a table finds it in the code of the project, and copies the type of its
  row as a Go, Rust, Python, Java or TypeScript declaration. A tooltip no longer comes
  up over that menu.

**API client**
- The key of a JWT is kept in the system keychain and no longer in the file of the
  collections. A secret that is cleared, or whose request is deleted, is removed from
  the keychain.
