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

**Database Explorer: eighteen more databases**
- TiDB, StarRocks, Apache Doris, SingleStore, TimescaleDB, YugabyteDB, Greenplum,
  QuestDB, Amazon Redshift, Valkey, Apache Kafka, Couchbase, SurrealDB, etcd,
  Databricks, Oracle, SAP HANA and DuckDB. Redshift, Databricks and SAP HANA have
  not been tried against a real server.
- Kafka is read only: `SELECT` over a topic with conditions on the key, the time,
  the partition and JSON fields, the settings of topics and the lag of consumer
  groups.
- DuckDB opens its own files and folders of Parquet, CSV and JSON as tables.
- A server saved as MySQL or PostgreSQL that is really one of these is recognised
  and handled as what it is.
- Queries are coloured and completed by the dialect of their database. The consoles
  of Redis, Neo4j and the search engines had no colours before, and a name in double
  quotes is no longer shown as a string in PostgreSQL.

**Database Explorer: other changes**
- A statement that changes a whole table asks first: `UPDATE` and `DELETE` without
  a condition, `TRUNCATE`, `DROP`, and their counterparts in MongoDB, Redis,
  Elasticsearch and Neo4j. `database_console.confirm_whole_table_changes` turns
  it off.
- Compare the rows of two open results, from any two connections, in the View
  menu of a result.
- The dialog of a new connection finds a database by name, and its list and form
  scroll separately.
- A table that a script creates is no longer underlined as unknown further down.
- PostgreSQL: rows can be edited by their primary key, views are listed, and a name
  without a schema is looked for in `public`.
- MySQL: a user without a password can connect.
- Redis: an argument in quotes keeps its spaces, and connections can use TLS.
- Copying the plan of an analyzed `UPDATE` or `DELETE` no longer runs the
  statement a second time.

**API client**
- A collections file that cannot be read is kept beside the new one instead of
  being overwritten.
