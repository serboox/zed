; Refer to https://github.com/nvim-treesitter/nvim-treesitter/blob/master/queries/go/injections.scm#L4C1-L16C41
((comment) @injection.content
  (#set! injection.language "comment"))

(call_expression
  (selector_expression) @_function
  (#any-of? @_function
    "regexp.Match" "regexp.MatchReader" "regexp.MatchString" "regexp.Compile" "regexp.CompilePOSIX"
    "regexp.MustCompile" "regexp.MustCompilePOSIX")
  (argument_list
    .
    [
      (raw_string_literal)
      (interpreted_string_literal)
    ] @injection.content
    (#set! injection.language "regex")))

; INJECT SQL
([
  (const_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (var_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (assignment_statement
    left: (expression_list)
    "="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (short_var_declaration
    left: (expression_list)
    ":="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (composite_literal
    body: (literal_value
      (keyed_element
        (comment) @_comment
        value: (literal_element
          [
            (interpreted_string_literal
              (interpreted_string_literal_content) @injection.content)
            (raw_string_literal
              (raw_string_literal_content) @injection.content)
          ]))))
  (expression_statement
    (call_expression
      (argument_list
        (comment) @_comment
        [
          (interpreted_string_literal
            (interpreted_string_literal_content) @injection.content)
          (raw_string_literal
            (raw_string_literal_content) @injection.content)
        ])))
]
  (#match? @_comment "^\\/\\*\\s*sql\\s*\\*\\/$")
  (#set! injection.language "sql"))

; INJECT JSON
([
  (const_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (var_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (assignment_statement
    left: (expression_list)
    "="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (short_var_declaration
    left: (expression_list)
    ":="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (composite_literal
    body: (literal_value
      (keyed_element
        (comment) @_comment
        value: (literal_element
          [
            (interpreted_string_literal
              (interpreted_string_literal_content) @injection.content)
            (raw_string_literal
              (raw_string_literal_content) @injection.content)
          ]))))
  (expression_statement
    (call_expression
      (argument_list
        (comment) @_comment
        [
          (interpreted_string_literal
            (interpreted_string_literal_content) @injection.content)
          (raw_string_literal
            (raw_string_literal_content) @injection.content)
        ])))
]
  (#match? @_comment "^\\/\\*\\s*json\\s*\\*\\/")
  ; /* json */ or /*json*/
  (#set! injection.language "json"))

; INJECT YAML
([
  (const_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (var_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (assignment_statement
    left: (expression_list)
    "="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (short_var_declaration
    left: (expression_list)
    ":="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (composite_literal
    body: (literal_value
      (keyed_element
        (comment) @_comment
        value: (literal_element
          [
            (interpreted_string_literal
              (interpreted_string_literal_content) @injection.content)
            (raw_string_literal
              (raw_string_literal_content) @injection.content)
          ]))))
  (expression_statement
    (call_expression
      (argument_list
        (comment) @_comment
        [
          (interpreted_string_literal
            (interpreted_string_literal_content) @injection.content)
          (raw_string_literal
            (raw_string_literal_content) @injection.content)
        ])))
]
  (#match? @_comment "^\\/\\*\\s*yaml\\s*\\*\\/")
  ; /* yaml */ or /*yaml*/
  (#set! injection.language "yaml"))

; INJECT XML
([
  (const_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (var_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (assignment_statement
    left: (expression_list)
    "="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (short_var_declaration
    left: (expression_list)
    ":="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (composite_literal
    body: (literal_value
      (keyed_element
        (comment) @_comment
        value: (literal_element
          [
            (interpreted_string_literal
              (interpreted_string_literal_content) @injection.content)
            (raw_string_literal
              (raw_string_literal_content) @injection.content)
          ]))))
  (expression_statement
    (call_expression
      (argument_list
        (comment) @_comment
        [
          (interpreted_string_literal
            (interpreted_string_literal_content) @injection.content)
          (raw_string_literal
            (raw_string_literal_content) @injection.content)
        ])))
]
  (#match? @_comment "^\\/\\*\\s*xml\\s*\\*\\/")
  ; /* xml */ or /*xml*/
  (#set! injection.language "xml"))

; INJECT HTML
([
  (const_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (var_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (assignment_statement
    left: (expression_list)
    "="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (short_var_declaration
    left: (expression_list)
    ":="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (composite_literal
    body: (literal_value
      (keyed_element
        (comment) @_comment
        value: (literal_element
          [
            (interpreted_string_literal
              (interpreted_string_literal_content) @injection.content)
            (raw_string_literal
              (raw_string_literal_content) @injection.content)
          ]))))
  (expression_statement
    (call_expression
      (argument_list
        (comment) @_comment
        [
          (interpreted_string_literal
            (interpreted_string_literal_content) @injection.content)
          (raw_string_literal
            (raw_string_literal_content) @injection.content)
        ])))
]
  (#match? @_comment "^\\/\\*\\s*html\\s*\\*\\/")
  ; /* html */ or /*html*/
  (#set! injection.language "html"))

; INJECT JS
([
  (const_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (var_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (assignment_statement
    left: (expression_list)
    "="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (short_var_declaration
    left: (expression_list)
    ":="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (composite_literal
    body: (literal_value
      (keyed_element
        (comment) @_comment
        value: (literal_element
          [
            (interpreted_string_literal
              (interpreted_string_literal_content) @injection.content)
            (raw_string_literal
              (raw_string_literal_content) @injection.content)
          ]))))
  (expression_statement
    (call_expression
      (argument_list
        (comment) @_comment
        [
          (interpreted_string_literal
            (interpreted_string_literal_content) @injection.content)
          (raw_string_literal
            (raw_string_literal_content) @injection.content)
        ])))
]
  (#match? @_comment "^\\/\\*\\s*js\\s*\\*\\/")
  ; /* js */ or /*js*/
  (#set! injection.language "javascript"))

; INJECT CSS
([
  (const_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (var_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (assignment_statement
    left: (expression_list)
    "="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (short_var_declaration
    left: (expression_list)
    ":="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (composite_literal
    body: (literal_value
      (keyed_element
        (comment) @_comment
        value: (literal_element
          [
            (interpreted_string_literal
              (interpreted_string_literal_content) @injection.content)
            (raw_string_literal
              (raw_string_literal_content) @injection.content)
          ]))))
  (expression_statement
    (call_expression
      (argument_list
        (comment) @_comment
        [
          (interpreted_string_literal
            (interpreted_string_literal_content) @injection.content)
          (raw_string_literal
            (raw_string_literal_content) @injection.content)
        ])))
]
  (#match? @_comment "^\\/\\*\\s*css\\s*\\*\\/")
  ; /* css */ or /*css*/
  (#set! injection.language "css"))

; INJECT LUA
([
  (const_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (var_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (assignment_statement
    left: (expression_list)
    "="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (short_var_declaration
    left: (expression_list)
    ":="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (composite_literal
    body: (literal_value
      (keyed_element
        (comment) @_comment
        value: (literal_element
          [
            (interpreted_string_literal
              (interpreted_string_literal_content) @injection.content)
            (raw_string_literal
              (raw_string_literal_content) @injection.content)
          ]))))
  (expression_statement
    (call_expression
      (argument_list
        (comment) @_comment
        [
          (interpreted_string_literal
            (interpreted_string_literal_content) @injection.content)
          (raw_string_literal
            (raw_string_literal_content) @injection.content)
        ])))
]
  (#match? @_comment "^\\/\\*\\s*lua\\s*\\*\\/")
  ; /* lua */ or /*lua*/
  (#set! injection.language "lua"))

; INJECT BASH
([
  (const_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (var_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (assignment_statement
    left: (expression_list)
    "="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (short_var_declaration
    left: (expression_list)
    ":="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (composite_literal
    body: (literal_value
      (keyed_element
        (comment) @_comment
        value: (literal_element
          [
            (interpreted_string_literal
              (interpreted_string_literal_content) @injection.content)
            (raw_string_literal
              (raw_string_literal_content) @injection.content)
          ]))))
  (expression_statement
    (call_expression
      (argument_list
        (comment) @_comment
        [
          (interpreted_string_literal
            (interpreted_string_literal_content) @injection.content)
          (raw_string_literal
            (raw_string_literal_content) @injection.content)
        ])))
]
  (#match? @_comment "^\\/\\*\\s*bash\\s*\\*\\/")
  ; /* bash */ or /*bash*/
  (#set! injection.language "bash"))

; INJECT CSV
([
  (const_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (var_spec
    name: (identifier)
    "="
    (comment) @_comment
    value: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (assignment_statement
    left: (expression_list)
    "="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (short_var_declaration
    left: (expression_list)
    ":="
    (comment) @_comment
    right: (expression_list
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  ((comment) @_comment
    value: (literal_element
      [
        (interpreted_string_literal
          (interpreted_string_literal_content) @injection.content)
        (raw_string_literal
          (raw_string_literal_content) @injection.content)
      ]))
  (argument_list
    (comment) @_comment
    [
      (interpreted_string_literal
        (interpreted_string_literal_content) @injection.content)
      (raw_string_literal
        (raw_string_literal_content) @injection.content)
    ])
]
  (#match? @_comment "^\\/\\*\\s*csv\\s*\\*\\/")
  ; /* csv */ or /*csv */
  (#set! injection.language "csv"))

; SQL that says so itself, with no comment beside it: a `-- name:` line or the
; beginning of a statement. What an escape or an interpolation cuts apart is read
; together. The same expression stands in the queries of every language with strings;
; `languages_in_strings` in the `languages` crate keeps them alike.
((interpreted_string_literal
  .
  (interpreted_string_literal_content) @_begins @injection.content
  .
  [
    (interpreted_string_literal_content) @injection.content
    (escape_sequence)
  ]*)
  (#match? @_begins "(?s-u)^\\s*(?:--\\s*name:\\s*\\w|(?:(?:--[^\\n]*\\n|/\\*.*?\\*/)\\s*)*(?:SELECT\\s|WITH\\s+(?:RECURSIVE\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\([^)]*\\)\\s*)?AS\\s|(?:INSERT|REPLACE)\\s+(?:OR\\s+\\w+\\s+)?(?:IGNORE\\s+)?INTO\\s|UPDATE\\s+(?:ONLY\\s+)?(?:$|[\\w.$]*[.`\"\\[]$|[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:AS\\s+)?\\w+\\s+)?SET\\s)|DELETE\\s+FROM\\s|MERGE\\s+INTO\\s|TRUNCATE\\s+TABLE\\s|EXPLAIN\\s+(?:\\(|(?:ANALYZE|VERBOSE|PLAN|SELECT|INSERT|UPDATE|DELETE|WITH)\\s)|(?:CREATE|ALTER|DROP)\\s+(?:(?:OR\\s+REPLACE|GLOBAL|LOCAL|TEMP|TEMPORARY|UNIQUE|UNLOGGED|EXTERNAL|MATERIALIZED)\\s+)*(?:TABLE|VIEW|INDEX|DATABASE|SCHEMA|SEQUENCE|FUNCTION|PROCEDURE|TRIGGER|TYPE|KEYSPACE|USER|ROLE|EXTENSION|POLICY|DICTIONARY)\\s|(?:GRANT|REVOKE)\\s+(?:ALL|SELECT|INSERT|UPDATE|DELETE|USAGE|EXECUTE)[\\s,]|select\\s+(?:\\*|distinct\\s|(?:count|sum|min|max|avg|exists|cast|now|version)\\s*\\(|\\d+\\s*(?:$|;|as\\s)|[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?(?:\\s*,\\s*[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?)*\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\)|,|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|join|left|right|inner|cross|full|order\\s+by|group\\s+by|having|limit|union)\\s))|insert\\s+(?:ignore\\s+)?into\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(\\s*[\\w.$`\"\\[\\]{}%:@-]+\\s*[,)]|values?\\s*\\(|select\\s)|update\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:as\\s+)?\\w+\\s+)?set\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*=|delete\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|using)\\s)|with\\s+(?:recursive\\s+)?\\w+\\s*(?:\\([^)]*\\)\\s*)?as\\s*\\(\\s*(?:select|insert|update|delete|with|values)\\s|create\\s+(?:or\\s+replace\\s+)?(?:temp(?:orary)?\\s+)?(?:materialized\\s+)?(?:table|view)\\s+(?:if\\s+not\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(|as\\s)|create\\s+(?:unique\\s+)?index\\s+(?:concurrently\\s+)?(?:if\\s+not\\s+exists\\s+)?(?:[\\w.$`\"\\[\\]{}%:@-]+\\s+)?on\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*[(\\s]|alter\\s+table\\s+(?:only\\s+)?(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:add|drop|alter|modify|change|rename|owner|enable|disable|set|engine|convert)\\s|drop\\s+(?:table|view|index|database|schema)\\s+(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|,|cascade|restrict)|truncate\\s+table\\s+[\\w.$`\"\\[\\]{}%:@-]+))")
  (#set! injection.language "sql"))

((raw_string_literal
  .
  (raw_string_literal_content) @_begins @injection.content
  (raw_string_literal_content)* @injection.content)
  (#match? @_begins "(?s-u)^\\s*(?:--\\s*name:\\s*\\w|(?:(?:--[^\\n]*\\n|/\\*.*?\\*/)\\s*)*(?:SELECT\\s|WITH\\s+(?:RECURSIVE\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\([^)]*\\)\\s*)?AS\\s|(?:INSERT|REPLACE)\\s+(?:OR\\s+\\w+\\s+)?(?:IGNORE\\s+)?INTO\\s|UPDATE\\s+(?:ONLY\\s+)?(?:$|[\\w.$]*[.`\"\\[]$|[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:AS\\s+)?\\w+\\s+)?SET\\s)|DELETE\\s+FROM\\s|MERGE\\s+INTO\\s|TRUNCATE\\s+TABLE\\s|EXPLAIN\\s+(?:\\(|(?:ANALYZE|VERBOSE|PLAN|SELECT|INSERT|UPDATE|DELETE|WITH)\\s)|(?:CREATE|ALTER|DROP)\\s+(?:(?:OR\\s+REPLACE|GLOBAL|LOCAL|TEMP|TEMPORARY|UNIQUE|UNLOGGED|EXTERNAL|MATERIALIZED)\\s+)*(?:TABLE|VIEW|INDEX|DATABASE|SCHEMA|SEQUENCE|FUNCTION|PROCEDURE|TRIGGER|TYPE|KEYSPACE|USER|ROLE|EXTENSION|POLICY|DICTIONARY)\\s|(?:GRANT|REVOKE)\\s+(?:ALL|SELECT|INSERT|UPDATE|DELETE|USAGE|EXECUTE)[\\s,]|select\\s+(?:\\*|distinct\\s|(?:count|sum|min|max|avg|exists|cast|now|version)\\s*\\(|\\d+\\s*(?:$|;|as\\s)|[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?(?:\\s*,\\s*[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?)*\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\)|,|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|join|left|right|inner|cross|full|order\\s+by|group\\s+by|having|limit|union)\\s))|insert\\s+(?:ignore\\s+)?into\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(\\s*[\\w.$`\"\\[\\]{}%:@-]+\\s*[,)]|values?\\s*\\(|select\\s)|update\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:as\\s+)?\\w+\\s+)?set\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*=|delete\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|using)\\s)|with\\s+(?:recursive\\s+)?\\w+\\s*(?:\\([^)]*\\)\\s*)?as\\s*\\(\\s*(?:select|insert|update|delete|with|values)\\s|create\\s+(?:or\\s+replace\\s+)?(?:temp(?:orary)?\\s+)?(?:materialized\\s+)?(?:table|view)\\s+(?:if\\s+not\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(|as\\s)|create\\s+(?:unique\\s+)?index\\s+(?:concurrently\\s+)?(?:if\\s+not\\s+exists\\s+)?(?:[\\w.$`\"\\[\\]{}%:@-]+\\s+)?on\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*[(\\s]|alter\\s+table\\s+(?:only\\s+)?(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:add|drop|alter|modify|change|rename|owner|enable|disable|set|engine|convert)\\s|drop\\s+(?:table|view|index|database|schema)\\s+(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|,|cascade|restrict)|truncate\\s+table\\s+[\\w.$`\"\\[\\]{}%:@-]+))")
  (#set! injection.language "sql"))

; JSON that is written as it is, so not where every quote is escaped.
((interpreted_string_literal
  .
  (interpreted_string_literal_content) @_begins @injection.content
  .
  [
    (interpreted_string_literal_content) @injection.content
    (escape_sequence)
  ]*)
  (#match? @_begins "(?s-u)^\\s*(?:\\[\\s*)?\\{\\s*\"[^\"\\n]+\"\\s*:")
  (#set! injection.language "json"))

((raw_string_literal
  .
  (raw_string_literal_content) @_begins @injection.content
  (raw_string_literal_content)* @injection.content)
  (#match? @_begins "(?s-u)^\\s*(?:\\[\\s*)?\\{\\s*\"[^\"\\n]+\"\\s*:")
  (#set! injection.language "json"))
