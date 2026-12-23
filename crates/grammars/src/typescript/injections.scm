((comment) @injection.content
  (#set! injection.language "comment"))

(((comment) @_jsdoc_comment
  (#match? @_jsdoc_comment "(?s)^/[*][*][^*].*[*]/$")) @injection.content
  (#set! injection.language "jsdoc"))

(((comment) @_reference
  (#match? @_reference "^///\\s+<reference\\s+types=\"\\S+\"\\s*/>\\s*$")) @injection.content
  (#set! injection.language "html"))

((regex) @injection.content
  (#set! injection.language "regex"))

(call_expression
  function: (identifier) @_name
  (#eq? @_name "css")
  arguments: (template_string
    (string_fragment) @injection.content
    (#set! injection.language "css")))

(call_expression
  function: (identifier) @_name
  (#eq? @_name "css")
  arguments: (arguments
    (object
      (pair
        value: (template_string
          (string_fragment) @injection.content
          (#set! injection.language "css"))))))

(call_expression
  function: (member_expression
    object: (identifier) @_obj
    (#eq? @_obj "styled")
    property: (property_identifier))
  arguments: (template_string
    (string_fragment) @injection.content
    (#set! injection.language "css")))

(call_expression
  function: (call_expression
    function: (identifier) @_name
    (#eq? @_name "styled"))
  arguments: (template_string
    (string_fragment) @injection.content
    (#set! injection.language "css")))

(call_expression
  function: (identifier) @_name
  (#match? @_name "^(html|svg|mathml|raw)$")
  arguments: (template_string) @injection.content
  (#set! injection.language "html"))

(call_expression
  function: (identifier) @_name
  (#eq? @_name "js")
  arguments: (template_string
    (string_fragment) @injection.content
    (#set! injection.language "javascript")))

(call_expression
  function: (identifier) @_name
  (#eq? @_name "json")
  arguments: (template_string
    (string_fragment) @injection.content
    (#set! injection.language "json")))

(call_expression
  function: (identifier) @_name
  (#eq? @_name "sql")
  arguments: (template_string
    (string_fragment) @injection.content
    (#set! injection.language "sql")))

(call_expression
  function: (identifier) @_name
  (#eq? @_name "ts")
  arguments: (template_string
    (string_fragment) @injection.content
    (#set! injection.language "typescript")))

(call_expression
  function: (identifier) @_name
  (#match? @_name "^ya?ml$")
  arguments: (template_string
    (string_fragment) @injection.content
    (#set! injection.language "yaml")))

(call_expression
  function: (identifier) @_name
  (#match? @_name "^g(raph)?ql$")
  arguments: (template_string
    (string_fragment) @injection.content
    (#set! injection.language "graphql")))

(call_expression
  function: (identifier) @_name
  (#match? @_name "^g(raph)?ql$")
  arguments: (arguments
    (template_string
      (string_fragment) @injection.content
      (#set! injection.language "graphql"))))

(call_expression
  function: (identifier) @_name
  (#match? @_name "^iso$")
  arguments: (arguments
    (template_string
      (string_fragment) @injection.content
      (#set! injection.language "isograph"))))

; Angular Component template injection
(call_expression
  function: [
    (identifier) @_decorator
    (#eq? @_decorator "Component")
    (member_expression
      property: (property_identifier) @_decorator
      (#eq? @_decorator "Component"))
  ]
  arguments: (arguments
    (object
      (pair
        key: (property_identifier) @_prop
        (#eq? @_prop "template")
        value: [
          (string) @injection.content
          (template_string) @injection.content
          (template_string
            (string_fragment) @injection.content)
        ])))
  (#set! injection.language "angular"))

; Angular Component styles injection
(call_expression
  function: [
    (identifier) @_decorator
    (#eq? @_decorator "Component")
    (member_expression
      property: (property_identifier) @_decorator
      (#eq? @_decorator "Component"))
  ]
  arguments: (arguments
    (object
      (pair
        key: (property_identifier) @_prop
        (#eq? @_prop "styles")
        value: [
          (string) @injection.content
          (template_string) @injection.content
          (template_string
            (string_fragment) @injection.content)
          (array
            (string) @injection.content)
          (array
            (template_string) @injection.content)
          (array
            (template_string
              (string_fragment)) @injection.content)
        ])))
  (#set! injection.language "css"))

; Parse the contents of strings and tagged template
; literals with leading ECMAScript comments:
; '/* html */' or '/*html*/'
(((comment) @_ecma_comment
  [
    (string
      (string_fragment) @injection.content)
    (template_string
      (string_fragment) @injection.content)
  ])
  (#match? @_ecma_comment "^\\/\\*\\s*html\\s*\\*\\/")
  (#set! injection.language "html"))

; '/* sql */' or '/*sql*/'
(((comment) @_ecma_comment
  [
    (string
      (string_fragment) @injection.content)
    (template_string
      (string_fragment) @injection.content)
  ])
  (#match? @_ecma_comment "^\\/\\*\\s*sql\\s*\\*\\/")
  (#set! injection.language "sql"))

; '/* gql */' or '/*gql*/'
; '/* graphql */' or '/*graphql*/'
(((comment) @_ecma_comment
  [
    (string
      (string_fragment) @injection.content)
    (template_string
      (string_fragment) @injection.content)
  ])
  (#match? @_ecma_comment "^\\/\\*\\s*(gql|graphql)\\s*\\*\\/")
  (#set! injection.language "graphql"))

; '/* css */' or '/*css*/'
(((comment) @_ecma_comment
  [
    (string
      (string_fragment) @injection.content)
    (template_string
      (string_fragment) @injection.content)
  ])
  (#match? @_ecma_comment "^\\/\\*\\s*(css)\\s*\\*\\/")
  (#set! injection.language "css"))

; '/* glsl */' or '/*glsl*/'
(((comment) @_ecma_comment
  [
    (string
      (string_fragment) @injection.content)
    (template_string
      (string_fragment) @injection.content)
  ])
  (#match? @_ecma_comment "^\\/\\*\\s*glsl\\s*\\*\\/")
  (#set! injection.language "glsl"))

; '/* wgsl */' or '/*wgsl*/'
(((comment) @_ecma_comment
  [
    (string
      (string_fragment) @injection.content)
    (template_string
      (string_fragment) @injection.content)
  ])
  (#match? @_ecma_comment "^\\/\\*\\s*wgsl\\s*\\*\\/")
  (#set! injection.language "WGSL/WESL"))

; SQL that says so itself, with no comment beside it: a `-- name:` line or the
; beginning of a statement. What an escape or an interpolation cuts apart is read
; together. The same expression stands in the queries of every language with strings;
; `languages_in_strings` in the `languages` crate keeps them alike.
((string
  .
  (string_fragment) @_begins @injection.content
  .
  [
    (string_fragment) @injection.content
    (escape_sequence)
  ]*)
  (#match? @_begins "(?s-u)^\\s*(?:--\\s*name:\\s*\\w|(?:(?:--[^\\n]*\\n|/\\*.*?\\*/)\\s*)*(?:SELECT\\s|WITH\\s+(?:RECURSIVE\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\([^)]*\\)\\s*)?AS\\s|(?:INSERT|REPLACE)\\s+(?:OR\\s+\\w+\\s+)?(?:IGNORE\\s+)?INTO\\s|UPDATE\\s+(?:ONLY\\s+)?(?:$|[\\w.$]*[.`\"\\[]$|[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:AS\\s+)?\\w+\\s+)?SET\\s)|DELETE\\s+FROM\\s|MERGE\\s+INTO\\s|TRUNCATE\\s+TABLE\\s|EXPLAIN\\s+(?:\\(|(?:ANALYZE|VERBOSE|PLAN|SELECT|INSERT|UPDATE|DELETE|WITH)\\s)|(?:CREATE|ALTER|DROP)\\s+(?:(?:OR\\s+REPLACE|GLOBAL|LOCAL|TEMP|TEMPORARY|UNIQUE|UNLOGGED|EXTERNAL|MATERIALIZED)\\s+)*(?:TABLE|VIEW|INDEX|DATABASE|SCHEMA|SEQUENCE|FUNCTION|PROCEDURE|TRIGGER|TYPE|KEYSPACE|USER|ROLE|EXTENSION|POLICY|DICTIONARY)\\s|(?:GRANT|REVOKE)\\s+(?:ALL|SELECT|INSERT|UPDATE|DELETE|USAGE|EXECUTE)[\\s,]|select\\s+(?:\\*|distinct\\s|(?:count|sum|min|max|avg|exists|cast|now|version)\\s*\\(|\\d+\\s*(?:$|;|as\\s)|[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?(?:\\s*,\\s*[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?)*\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\)|,|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|join|left|right|inner|cross|full|order\\s+by|group\\s+by|having|limit|union)\\s))|insert\\s+(?:ignore\\s+)?into\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(\\s*[\\w.$`\"\\[\\]{}%:@-]+\\s*[,)]|values?\\s*\\(|select\\s)|update\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:as\\s+)?\\w+\\s+)?set\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*=|delete\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|using)\\s)|with\\s+(?:recursive\\s+)?\\w+\\s*(?:\\([^)]*\\)\\s*)?as\\s*\\(\\s*(?:select|insert|update|delete|with|values)\\s|create\\s+(?:or\\s+replace\\s+)?(?:temp(?:orary)?\\s+)?(?:materialized\\s+)?(?:table|view)\\s+(?:if\\s+not\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(|as\\s)|create\\s+(?:unique\\s+)?index\\s+(?:concurrently\\s+)?(?:if\\s+not\\s+exists\\s+)?(?:[\\w.$`\"\\[\\]{}%:@-]+\\s+)?on\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*[(\\s]|alter\\s+table\\s+(?:only\\s+)?(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:add|drop|alter|modify|change|rename|owner|enable|disable|set|engine|convert)\\s|drop\\s+(?:table|view|index|database|schema)\\s+(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|,|cascade|restrict)|truncate\\s+table\\s+[\\w.$`\"\\[\\]{}%:@-]+))")
  (#set! injection.language "sql"))

((template_string
  .
  (string_fragment) @_begins @injection.content
  .
  [
    (string_fragment) @injection.content
    (escape_sequence)
    (template_substitution)
  ]*)
  (#match? @_begins "(?s-u)^\\s*(?:--\\s*name:\\s*\\w|(?:(?:--[^\\n]*\\n|/\\*.*?\\*/)\\s*)*(?:SELECT\\s|WITH\\s+(?:RECURSIVE\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\([^)]*\\)\\s*)?AS\\s|(?:INSERT|REPLACE)\\s+(?:OR\\s+\\w+\\s+)?(?:IGNORE\\s+)?INTO\\s|UPDATE\\s+(?:ONLY\\s+)?(?:$|[\\w.$]*[.`\"\\[]$|[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:AS\\s+)?\\w+\\s+)?SET\\s)|DELETE\\s+FROM\\s|MERGE\\s+INTO\\s|TRUNCATE\\s+TABLE\\s|EXPLAIN\\s+(?:\\(|(?:ANALYZE|VERBOSE|PLAN|SELECT|INSERT|UPDATE|DELETE|WITH)\\s)|(?:CREATE|ALTER|DROP)\\s+(?:(?:OR\\s+REPLACE|GLOBAL|LOCAL|TEMP|TEMPORARY|UNIQUE|UNLOGGED|EXTERNAL|MATERIALIZED)\\s+)*(?:TABLE|VIEW|INDEX|DATABASE|SCHEMA|SEQUENCE|FUNCTION|PROCEDURE|TRIGGER|TYPE|KEYSPACE|USER|ROLE|EXTENSION|POLICY|DICTIONARY)\\s|(?:GRANT|REVOKE)\\s+(?:ALL|SELECT|INSERT|UPDATE|DELETE|USAGE|EXECUTE)[\\s,]|select\\s+(?:\\*|distinct\\s|(?:count|sum|min|max|avg|exists|cast|now|version)\\s*\\(|\\d+\\s*(?:$|;|as\\s)|[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?(?:\\s*,\\s*[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?)*\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\)|,|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|join|left|right|inner|cross|full|order\\s+by|group\\s+by|having|limit|union)\\s))|insert\\s+(?:ignore\\s+)?into\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(\\s*[\\w.$`\"\\[\\]{}%:@-]+\\s*[,)]|values?\\s*\\(|select\\s)|update\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:as\\s+)?\\w+\\s+)?set\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*=|delete\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|using)\\s)|with\\s+(?:recursive\\s+)?\\w+\\s*(?:\\([^)]*\\)\\s*)?as\\s*\\(\\s*(?:select|insert|update|delete|with|values)\\s|create\\s+(?:or\\s+replace\\s+)?(?:temp(?:orary)?\\s+)?(?:materialized\\s+)?(?:table|view)\\s+(?:if\\s+not\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(|as\\s)|create\\s+(?:unique\\s+)?index\\s+(?:concurrently\\s+)?(?:if\\s+not\\s+exists\\s+)?(?:[\\w.$`\"\\[\\]{}%:@-]+\\s+)?on\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*[(\\s]|alter\\s+table\\s+(?:only\\s+)?(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:add|drop|alter|modify|change|rename|owner|enable|disable|set|engine|convert)\\s|drop\\s+(?:table|view|index|database|schema)\\s+(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|,|cascade|restrict)|truncate\\s+table\\s+[\\w.$`\"\\[\\]{}%:@-]+))")
  (#set! injection.language "sql"))

; JSON that is written as it is, so not where every quote is escaped.
((string
  .
  (string_fragment) @_begins @injection.content
  .
  [
    (string_fragment) @injection.content
    (escape_sequence)
  ]*)
  (#match? @_begins "(?s-u)^\\s*(?:\\[\\s*)?\\{\\s*\"[^\"\\n]+\"\\s*:")
  (#set! injection.language "json"))

((template_string
  .
  (string_fragment) @_begins @injection.content
  .
  [
    (string_fragment) @injection.content
    (escape_sequence)
    (template_substitution)
  ]*)
  (#match? @_begins "(?s-u)^\\s*(?:\\[\\s*)?\\{\\s*\"[^\"\\n]+\"\\s*:")
  (#set! injection.language "json"))
