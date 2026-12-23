([
  (line_comment)
  (block_comment)
] @injection.content
  (#set! injection.language "comment"))

(macro_invocation
  macro: [
    (identifier) @_macro_name
    (scoped_identifier
      (identifier) @_macro_name .)
  ]
  (#not-any-of? @_macro_name "view" "html" "json")
  (token_tree) @injection.content
  (#set! injection.language "rust"))

; we need a better way for the leptos extension to declare that
; it wants to inject inside of rust, instead of modifying the rust
; injections to support leptos injections
(macro_invocation
  macro: [
    (identifier) @_macro_name
    (scoped_identifier
      (identifier) @_macro_name .)
  ]
  (#any-of? @_macro_name "view" "html")
  (token_tree) @injection.content
  (#set! injection.language "rstml"))

(macro_invocation
  macro: [
    (identifier) @_macro_name
    (scoped_identifier
      (identifier) @_macro_name .)
  ]
  (token_tree
    [
      (string_literal
        (string_content) @injection.content)
      (raw_string_literal
        (string_content) @injection.content)
    ])
  (#set! injection.language "sql")
  (#any-of? @_macro_name "sql"))

(macro_invocation
  macro: [
    (identifier) @_macro_name
    (scoped_identifier
      (identifier) @_macro_name .)
  ]
  (token_tree) @injection.content
  (#any-of? @_macro_name "sql")
  (#not-match? @injection.content "^[({\\[]\\s*(\"|r#*\")")
  (#set! injection.language "sql"))

; lazy_regex
(macro_invocation
  macro: [
    (identifier) @_macro_name
    (scoped_identifier
      (identifier) @_macro_name .)
  ]
  (token_tree
    [
      (string_literal
        (string_content) @injection.content)
      (raw_string_literal
        (string_content) @injection.content)
    ])
  (#set! injection.language "regex")
  (#any-of? @_macro_name "regex" "bytes_regex"))

(call_expression
  function: (scoped_identifier) @_fn_path
  arguments: (arguments
    [
      (string_literal
        (string_content) @injection.content)
      (raw_string_literal
        (string_content) @injection.content)
    ])
  (#match? @_fn_path ".*Regex(Builder)?::new")
  (#set! injection.language "regex"))

; SQL that says so itself, with no comment beside it: a `-- name:` line or the
; beginning of a statement. What an escape or an interpolation cuts apart is read
; together. The same expression stands in the queries of every language with strings;
; `languages_in_strings` in the `languages` crate keeps them alike.
((string_literal
  .
  (string_content) @_begins @injection.content
  .
  [
    (string_content) @injection.content
    (escape_sequence)
  ]*)
  (#match? @_begins "(?s-u)^\\s*(?:--\\s*name:\\s*\\w|(?:(?:--[^\\n]*\\n|/\\*.*?\\*/)\\s*)*(?:SELECT\\s|WITH\\s+(?:RECURSIVE\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\([^)]*\\)\\s*)?AS\\s|(?:INSERT|REPLACE)\\s+(?:OR\\s+\\w+\\s+)?(?:IGNORE\\s+)?INTO\\s|UPDATE\\s+(?:ONLY\\s+)?(?:$|[\\w.$]*[.`\"\\[]$|[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:AS\\s+)?\\w+\\s+)?SET\\s)|DELETE\\s+FROM\\s|MERGE\\s+INTO\\s|TRUNCATE\\s+TABLE\\s|EXPLAIN\\s+(?:\\(|(?:ANALYZE|VERBOSE|PLAN|SELECT|INSERT|UPDATE|DELETE|WITH)\\s)|(?:CREATE|ALTER|DROP)\\s+(?:(?:OR\\s+REPLACE|GLOBAL|LOCAL|TEMP|TEMPORARY|UNIQUE|UNLOGGED|EXTERNAL|MATERIALIZED)\\s+)*(?:TABLE|VIEW|INDEX|DATABASE|SCHEMA|SEQUENCE|FUNCTION|PROCEDURE|TRIGGER|TYPE|KEYSPACE|USER|ROLE|EXTENSION|POLICY|DICTIONARY)\\s|(?:GRANT|REVOKE)\\s+(?:ALL|SELECT|INSERT|UPDATE|DELETE|USAGE|EXECUTE)[\\s,]|select\\s+(?:\\*|distinct\\s|(?:count|sum|min|max|avg|exists|cast|now|version)\\s*\\(|\\d+\\s*(?:$|;|as\\s)|[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?(?:\\s*,\\s*[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?)*\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\)|,|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|join|left|right|inner|cross|full|order\\s+by|group\\s+by|having|limit|union)\\s))|insert\\s+(?:ignore\\s+)?into\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(\\s*[\\w.$`\"\\[\\]{}%:@-]+\\s*[,)]|values?\\s*\\(|select\\s)|update\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:as\\s+)?\\w+\\s+)?set\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*=|delete\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|using)\\s)|with\\s+(?:recursive\\s+)?\\w+\\s*(?:\\([^)]*\\)\\s*)?as\\s*\\(\\s*(?:select|insert|update|delete|with|values)\\s|create\\s+(?:or\\s+replace\\s+)?(?:temp(?:orary)?\\s+)?(?:materialized\\s+)?(?:table|view)\\s+(?:if\\s+not\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(|as\\s)|create\\s+(?:unique\\s+)?index\\s+(?:concurrently\\s+)?(?:if\\s+not\\s+exists\\s+)?(?:[\\w.$`\"\\[\\]{}%:@-]+\\s+)?on\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*[(\\s]|alter\\s+table\\s+(?:only\\s+)?(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:add|drop|alter|modify|change|rename|owner|enable|disable|set|engine|convert)\\s|drop\\s+(?:table|view|index|database|schema)\\s+(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|,|cascade|restrict)|truncate\\s+table\\s+[\\w.$`\"\\[\\]{}%:@-]+))")
  (#set! injection.language "sql"))

((raw_string_literal
  .
  (string_content) @_begins @injection.content
  (string_content)* @injection.content)
  (#match? @_begins "(?s-u)^\\s*(?:--\\s*name:\\s*\\w|(?:(?:--[^\\n]*\\n|/\\*.*?\\*/)\\s*)*(?:SELECT\\s|WITH\\s+(?:RECURSIVE\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\([^)]*\\)\\s*)?AS\\s|(?:INSERT|REPLACE)\\s+(?:OR\\s+\\w+\\s+)?(?:IGNORE\\s+)?INTO\\s|UPDATE\\s+(?:ONLY\\s+)?(?:$|[\\w.$]*[.`\"\\[]$|[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:AS\\s+)?\\w+\\s+)?SET\\s)|DELETE\\s+FROM\\s|MERGE\\s+INTO\\s|TRUNCATE\\s+TABLE\\s|EXPLAIN\\s+(?:\\(|(?:ANALYZE|VERBOSE|PLAN|SELECT|INSERT|UPDATE|DELETE|WITH)\\s)|(?:CREATE|ALTER|DROP)\\s+(?:(?:OR\\s+REPLACE|GLOBAL|LOCAL|TEMP|TEMPORARY|UNIQUE|UNLOGGED|EXTERNAL|MATERIALIZED)\\s+)*(?:TABLE|VIEW|INDEX|DATABASE|SCHEMA|SEQUENCE|FUNCTION|PROCEDURE|TRIGGER|TYPE|KEYSPACE|USER|ROLE|EXTENSION|POLICY|DICTIONARY)\\s|(?:GRANT|REVOKE)\\s+(?:ALL|SELECT|INSERT|UPDATE|DELETE|USAGE|EXECUTE)[\\s,]|select\\s+(?:\\*|distinct\\s|(?:count|sum|min|max|avg|exists|cast|now|version)\\s*\\(|\\d+\\s*(?:$|;|as\\s)|[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?(?:\\s*,\\s*[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?)*\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\)|,|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|join|left|right|inner|cross|full|order\\s+by|group\\s+by|having|limit|union)\\s))|insert\\s+(?:ignore\\s+)?into\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(\\s*[\\w.$`\"\\[\\]{}%:@-]+\\s*[,)]|values?\\s*\\(|select\\s)|update\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:as\\s+)?\\w+\\s+)?set\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*=|delete\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|using)\\s)|with\\s+(?:recursive\\s+)?\\w+\\s*(?:\\([^)]*\\)\\s*)?as\\s*\\(\\s*(?:select|insert|update|delete|with|values)\\s|create\\s+(?:or\\s+replace\\s+)?(?:temp(?:orary)?\\s+)?(?:materialized\\s+)?(?:table|view)\\s+(?:if\\s+not\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(|as\\s)|create\\s+(?:unique\\s+)?index\\s+(?:concurrently\\s+)?(?:if\\s+not\\s+exists\\s+)?(?:[\\w.$`\"\\[\\]{}%:@-]+\\s+)?on\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*[(\\s]|alter\\s+table\\s+(?:only\\s+)?(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:add|drop|alter|modify|change|rename|owner|enable|disable|set|engine|convert)\\s|drop\\s+(?:table|view|index|database|schema)\\s+(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|,|cascade|restrict)|truncate\\s+table\\s+[\\w.$`\"\\[\\]{}%:@-]+))")
  (#set! injection.language "sql"))

; JSON that is written as it is, so not where every quote is escaped.
((string_literal
  .
  (string_content) @_begins @injection.content
  .
  [
    (string_content) @injection.content
    (escape_sequence)
  ]*)
  (#match? @_begins "(?s-u)^\\s*(?:\\[\\s*)?\\{\\s*\"[^\"\\n]+\"\\s*:")
  (#set! injection.language "json"))

((raw_string_literal
  .
  (string_content) @_begins @injection.content
  (string_content)* @injection.content)
  (#match? @_begins "(?s-u)^\\s*(?:\\[\\s*)?\\{\\s*\"[^\"\\n]+\"\\s*:")
  (#set! injection.language "json"))
