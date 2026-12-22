## What changed since `fork-2026.12.22-8dc70ed`

**Faster, and easier on the processor and the disk**
- A project that has not changed opens without its index being built again: 0.2
  seconds instead of 52 in the editor's own source, with nothing written to disk.
  Each project builds its index once more after this update.
- Saving a file updates the index in a few hundredths of a second.
- A check after a save ends the one before it, together with everything it had
  started, and covers the changed package and what depends on it.
- Selecting and copying tens of thousands of result rows is immediate, and large
  results load without pauses.
- The API client saves after a pause in the typing instead of on every key.
- The log lens, run metrics, spelling checks, page previews and the branch filter
  of the git graph work only when they are looked at or needed.

**Python without a language server**
- Go to definition leads into the standard library and into the packages of the
  environment chosen for the project, and follows a branch switch.
- Where the type of a value is not known, the likely declarations come up as a
  list.
- Assignments of a module and of a class are in the outline.

**Database Explorer**
- A statement that changes a whole table asks first: `UPDATE` and `DELETE` without
  a condition, `TRUNCATE`, `DROP`, and their counterparts in MongoDB, Redis,
  Elasticsearch and Neo4j. `database_console.confirm_whole_table_changes` turns
  it off.
- Compare the rows of two open results, from any two connections, in the View
  menu of a result.
- Copying the plan of an analyzed `UPDATE` or `DELETE` no longer runs the
  statement a second time.

**API client**
- A collections file that cannot be read is kept beside the new one instead of
  being overwritten.
