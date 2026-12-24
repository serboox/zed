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

**Search**
- The window that searches everywhere also finds database tables, saved API requests, run
  configurations and settings. What begins with the typed text stands first.
- `Recent Places` lists where you were and what you edited last with the line of code, and
  leads back there, also after the tab was closed.

**Database Explorer**
- The menu of a row lists the tables that refer to it and opens their matching rows. A cell
  of a foreign key leads to the row it points at, in a tab of its own.
- Queries of a console can be saved under a name and stand under their connection. They
  offer the values they were last run with, but never keep passwords, tokens and secrets.
- Running a statement with `:name` parameters from a console no longer crashes the editor.
