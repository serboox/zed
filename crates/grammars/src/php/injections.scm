; SQL that says so itself, with no comment beside it: a `-- name:` line or the
; beginning of a statement. What an escape or an interpolation cuts apart is read
; together. The same expression stands in the queries of every language with strings;
; `languages_in_strings` in the `languages` crate keeps them alike.
((string
  .
  (string_content) @_begins @injection.content
  .
  [
    (string_content) @injection.content
    (escape_sequence)
  ]*)
  (#match? @_begins "(?s-u)^\\s*(?:--\\s*name:\\s*\\w|(?:(?:--[^\\n]*\\n|/\\*.*?\\*/)\\s*)*(?:SELECT\\s|WITH\\s+(?:RECURSIVE\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\([^)]*\\)\\s*)?AS\\s|(?:INSERT|REPLACE)\\s+(?:OR\\s+\\w+\\s+)?(?:IGNORE\\s+)?INTO\\s|UPDATE\\s+(?:ONLY\\s+)?(?:$|[\\w.$]*[.`\"\\[]$|[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:AS\\s+)?\\w+\\s+)?SET\\s)|DELETE\\s+FROM\\s|MERGE\\s+INTO\\s|TRUNCATE\\s+TABLE\\s|EXPLAIN\\s+(?:\\(|(?:ANALYZE|VERBOSE|PLAN|SELECT|INSERT|UPDATE|DELETE|WITH)\\s)|(?:CREATE|ALTER|DROP)\\s+(?:(?:OR\\s+REPLACE|GLOBAL|LOCAL|TEMP|TEMPORARY|UNIQUE|UNLOGGED|EXTERNAL|MATERIALIZED)\\s+)*(?:TABLE|VIEW|INDEX|DATABASE|SCHEMA|SEQUENCE|FUNCTION|PROCEDURE|TRIGGER|TYPE|KEYSPACE|USER|ROLE|EXTENSION|POLICY|DICTIONARY)\\s|(?:GRANT|REVOKE)\\s+(?:ALL|SELECT|INSERT|UPDATE|DELETE|USAGE|EXECUTE)[\\s,]|select\\s+(?:\\*|distinct\\s|(?:count|sum|min|max|avg|exists|cast|now|version)\\s*\\(|\\d+\\s*(?:$|;|as\\s)|[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?(?:\\s*,\\s*[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?)*\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\)|,|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|join|left|right|inner|cross|full|order\\s+by|group\\s+by|having|limit|union)\\s))|insert\\s+(?:ignore\\s+)?into\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(\\s*[\\w.$`\"\\[\\]{}%:@-]+\\s*[,)]|values?\\s*\\(|select\\s)|update\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:as\\s+)?\\w+\\s+)?set\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*=|delete\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|using)\\s)|with\\s+(?:recursive\\s+)?\\w+\\s*(?:\\([^)]*\\)\\s*)?as\\s*\\(\\s*(?:select|insert|update|delete|with|values)\\s|create\\s+(?:or\\s+replace\\s+)?(?:temp(?:orary)?\\s+)?(?:materialized\\s+)?(?:table|view)\\s+(?:if\\s+not\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(|as\\s)|create\\s+(?:unique\\s+)?index\\s+(?:concurrently\\s+)?(?:if\\s+not\\s+exists\\s+)?(?:[\\w.$`\"\\[\\]{}%:@-]+\\s+)?on\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*[(\\s]|alter\\s+table\\s+(?:only\\s+)?(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:add|drop|alter|modify|change|rename|owner|enable|disable|set|engine|convert)\\s|drop\\s+(?:table|view|index|database|schema)\\s+(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|,|cascade|restrict)|truncate\\s+table\\s+[\\w.$`\"\\[\\]{}%:@-]+))")
  (#set! injection.language "sql"))

((encapsed_string
  .
  (string_content) @_begins @injection.content
  .
  [
    (string_content) @injection.content
    (escape_sequence)
    (variable_name)
    (dynamic_variable_name)
    (member_access_expression)
    (nullsafe_member_access_expression)
    (subscript_expression)
    (member_call_expression)
    (scoped_call_expression)
    (scoped_property_access_expression)
    (function_call_expression)
    "{"
    "}"
  ]*)
  (#match? @_begins "(?s-u)^\\s*(?:--\\s*name:\\s*\\w|(?:(?:--[^\\n]*\\n|/\\*.*?\\*/)\\s*)*(?:SELECT\\s|WITH\\s+(?:RECURSIVE\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\([^)]*\\)\\s*)?AS\\s|(?:INSERT|REPLACE)\\s+(?:OR\\s+\\w+\\s+)?(?:IGNORE\\s+)?INTO\\s|UPDATE\\s+(?:ONLY\\s+)?(?:$|[\\w.$]*[.`\"\\[]$|[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:AS\\s+)?\\w+\\s+)?SET\\s)|DELETE\\s+FROM\\s|MERGE\\s+INTO\\s|TRUNCATE\\s+TABLE\\s|EXPLAIN\\s+(?:\\(|(?:ANALYZE|VERBOSE|PLAN|SELECT|INSERT|UPDATE|DELETE|WITH)\\s)|(?:CREATE|ALTER|DROP)\\s+(?:(?:OR\\s+REPLACE|GLOBAL|LOCAL|TEMP|TEMPORARY|UNIQUE|UNLOGGED|EXTERNAL|MATERIALIZED)\\s+)*(?:TABLE|VIEW|INDEX|DATABASE|SCHEMA|SEQUENCE|FUNCTION|PROCEDURE|TRIGGER|TYPE|KEYSPACE|USER|ROLE|EXTENSION|POLICY|DICTIONARY)\\s|(?:GRANT|REVOKE)\\s+(?:ALL|SELECT|INSERT|UPDATE|DELETE|USAGE|EXECUTE)[\\s,]|select\\s+(?:\\*|distinct\\s|(?:count|sum|min|max|avg|exists|cast|now|version)\\s*\\(|\\d+\\s*(?:$|;|as\\s)|[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?(?:\\s*,\\s*[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?)*\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\)|,|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|join|left|right|inner|cross|full|order\\s+by|group\\s+by|having|limit|union)\\s))|insert\\s+(?:ignore\\s+)?into\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(\\s*[\\w.$`\"\\[\\]{}%:@-]+\\s*[,)]|values?\\s*\\(|select\\s)|update\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:as\\s+)?\\w+\\s+)?set\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*=|delete\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|using)\\s)|with\\s+(?:recursive\\s+)?\\w+\\s*(?:\\([^)]*\\)\\s*)?as\\s*\\(\\s*(?:select|insert|update|delete|with|values)\\s|create\\s+(?:or\\s+replace\\s+)?(?:temp(?:orary)?\\s+)?(?:materialized\\s+)?(?:table|view)\\s+(?:if\\s+not\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(|as\\s)|create\\s+(?:unique\\s+)?index\\s+(?:concurrently\\s+)?(?:if\\s+not\\s+exists\\s+)?(?:[\\w.$`\"\\[\\]{}%:@-]+\\s+)?on\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*[(\\s]|alter\\s+table\\s+(?:only\\s+)?(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:add|drop|alter|modify|change|rename|owner|enable|disable|set|engine|convert)\\s|drop\\s+(?:table|view|index|database|schema)\\s+(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|,|cascade|restrict)|truncate\\s+table\\s+[\\w.$`\"\\[\\]{}%:@-]+))")
  (#set! injection.language "sql"))

((heredoc_body
  .
  (string_content) @_begins @injection.content
  .
  [
    (string_content) @injection.content
    (escape_sequence)
    (variable_name)
    (dynamic_variable_name)
    (member_access_expression)
    (nullsafe_member_access_expression)
    (subscript_expression)
    (member_call_expression)
    (scoped_call_expression)
    (scoped_property_access_expression)
    (function_call_expression)
    "{"
    "}"
  ]*)
  (#match? @_begins "(?s-u)^\\s*(?:--\\s*name:\\s*\\w|(?:(?:--[^\\n]*\\n|/\\*.*?\\*/)\\s*)*(?:SELECT\\s|WITH\\s+(?:RECURSIVE\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\([^)]*\\)\\s*)?AS\\s|(?:INSERT|REPLACE)\\s+(?:OR\\s+\\w+\\s+)?(?:IGNORE\\s+)?INTO\\s|UPDATE\\s+(?:ONLY\\s+)?(?:$|[\\w.$]*[.`\"\\[]$|[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:AS\\s+)?\\w+\\s+)?SET\\s)|DELETE\\s+FROM\\s|MERGE\\s+INTO\\s|TRUNCATE\\s+TABLE\\s|EXPLAIN\\s+(?:\\(|(?:ANALYZE|VERBOSE|PLAN|SELECT|INSERT|UPDATE|DELETE|WITH)\\s)|(?:CREATE|ALTER|DROP)\\s+(?:(?:OR\\s+REPLACE|GLOBAL|LOCAL|TEMP|TEMPORARY|UNIQUE|UNLOGGED|EXTERNAL|MATERIALIZED)\\s+)*(?:TABLE|VIEW|INDEX|DATABASE|SCHEMA|SEQUENCE|FUNCTION|PROCEDURE|TRIGGER|TYPE|KEYSPACE|USER|ROLE|EXTENSION|POLICY|DICTIONARY)\\s|(?:GRANT|REVOKE)\\s+(?:ALL|SELECT|INSERT|UPDATE|DELETE|USAGE|EXECUTE)[\\s,]|select\\s+(?:\\*|distinct\\s|(?:count|sum|min|max|avg|exists|cast|now|version)\\s*\\(|\\d+\\s*(?:$|;|as\\s)|[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?(?:\\s*,\\s*[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?)*\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\)|,|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|join|left|right|inner|cross|full|order\\s+by|group\\s+by|having|limit|union)\\s))|insert\\s+(?:ignore\\s+)?into\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(\\s*[\\w.$`\"\\[\\]{}%:@-]+\\s*[,)]|values?\\s*\\(|select\\s)|update\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:as\\s+)?\\w+\\s+)?set\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*=|delete\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|using)\\s)|with\\s+(?:recursive\\s+)?\\w+\\s*(?:\\([^)]*\\)\\s*)?as\\s*\\(\\s*(?:select|insert|update|delete|with|values)\\s|create\\s+(?:or\\s+replace\\s+)?(?:temp(?:orary)?\\s+)?(?:materialized\\s+)?(?:table|view)\\s+(?:if\\s+not\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(|as\\s)|create\\s+(?:unique\\s+)?index\\s+(?:concurrently\\s+)?(?:if\\s+not\\s+exists\\s+)?(?:[\\w.$`\"\\[\\]{}%:@-]+\\s+)?on\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*[(\\s]|alter\\s+table\\s+(?:only\\s+)?(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:add|drop|alter|modify|change|rename|owner|enable|disable|set|engine|convert)\\s|drop\\s+(?:table|view|index|database|schema)\\s+(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|,|cascade|restrict)|truncate\\s+table\\s+[\\w.$`\"\\[\\]{}%:@-]+))")
  (#set! injection.language "sql"))

((nowdoc_body
  .
  (nowdoc_string) @_begins @injection.content
  (nowdoc_string)* @injection.content)
  (#match? @_begins "(?s-u)^\\s*(?:--\\s*name:\\s*\\w|(?:(?:--[^\\n]*\\n|/\\*.*?\\*/)\\s*)*(?:SELECT\\s|WITH\\s+(?:RECURSIVE\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\([^)]*\\)\\s*)?AS\\s|(?:INSERT|REPLACE)\\s+(?:OR\\s+\\w+\\s+)?(?:IGNORE\\s+)?INTO\\s|UPDATE\\s+(?:ONLY\\s+)?(?:$|[\\w.$]*[.`\"\\[]$|[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:AS\\s+)?\\w+\\s+)?SET\\s)|DELETE\\s+FROM\\s|MERGE\\s+INTO\\s|TRUNCATE\\s+TABLE\\s|EXPLAIN\\s+(?:\\(|(?:ANALYZE|VERBOSE|PLAN|SELECT|INSERT|UPDATE|DELETE|WITH)\\s)|(?:CREATE|ALTER|DROP)\\s+(?:(?:OR\\s+REPLACE|GLOBAL|LOCAL|TEMP|TEMPORARY|UNIQUE|UNLOGGED|EXTERNAL|MATERIALIZED)\\s+)*(?:TABLE|VIEW|INDEX|DATABASE|SCHEMA|SEQUENCE|FUNCTION|PROCEDURE|TRIGGER|TYPE|KEYSPACE|USER|ROLE|EXTENSION|POLICY|DICTIONARY)\\s|(?:GRANT|REVOKE)\\s+(?:ALL|SELECT|INSERT|UPDATE|DELETE|USAGE|EXECUTE)[\\s,]|select\\s+(?:\\*|distinct\\s|(?:count|sum|min|max|avg|exists|cast|now|version)\\s*\\(|\\d+\\s*(?:$|;|as\\s)|[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?(?:\\s*,\\s*[\\w.$`\"\\[\\]{}%:@-]+(?:\\s*\\([^()]*\\))?(?:\\s+as\\s+\\w+)?)*\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\)|,|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|join|left|right|inner|cross|full|order\\s+by|group\\s+by|having|limit|union)\\s))|insert\\s+(?:ignore\\s+)?into\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(\\s*[\\w.$`\"\\[\\]{}%:@-]+\\s*[,)]|values?\\s*\\(|select\\s)|update\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:(?:as\\s+)?\\w+\\s+)?set\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*=|delete\\s+from\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|\\s(?:(?:as\\s+)?\\w+\\s+)?(?:where|using)\\s)|with\\s+(?:recursive\\s+)?\\w+\\s*(?:\\([^)]*\\)\\s*)?as\\s*\\(\\s*(?:select|insert|update|delete|with|values)\\s|create\\s+(?:or\\s+replace\\s+)?(?:temp(?:orary)?\\s+)?(?:materialized\\s+)?(?:table|view)\\s+(?:if\\s+not\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:\\(|as\\s)|create\\s+(?:unique\\s+)?index\\s+(?:concurrently\\s+)?(?:if\\s+not\\s+exists\\s+)?(?:[\\w.$`\"\\[\\]{}%:@-]+\\s+)?on\\s+[\\w.$`\"\\[\\]{}%:@-]+\\s*[(\\s]|alter\\s+table\\s+(?:only\\s+)?(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s+(?:add|drop|alter|modify|change|rename|owner|enable|disable|set|engine|convert)\\s|drop\\s+(?:table|view|index|database|schema)\\s+(?:if\\s+exists\\s+)?[\\w.$`\"\\[\\]{}%:@-]+\\s*(?:$|;|,|cascade|restrict)|truncate\\s+table\\s+[\\w.$`\"\\[\\]{}%:@-]+))")
  (#set! injection.language "sql"))

; JSON that is written as it is, so not where every quote is escaped.
((string
  .
  (string_content) @_begins @injection.content
  .
  [
    (string_content) @injection.content
    (escape_sequence)
  ]*)
  (#match? @_begins "(?s-u)^\\s*(?:\\[\\s*)?\\{\\s*\"[^\"\\n]+\"\\s*:")
  (#set! injection.language "json"))

((encapsed_string
  .
  (string_content) @_begins @injection.content
  .
  [
    (string_content) @injection.content
    (escape_sequence)
    (variable_name)
    (dynamic_variable_name)
    (member_access_expression)
    (nullsafe_member_access_expression)
    (subscript_expression)
    (member_call_expression)
    (scoped_call_expression)
    (scoped_property_access_expression)
    (function_call_expression)
    "{"
    "}"
  ]*)
  (#match? @_begins "(?s-u)^\\s*(?:\\[\\s*)?\\{\\s*\"[^\"\\n]+\"\\s*:")
  (#set! injection.language "json"))

((heredoc_body
  .
  (string_content) @_begins @injection.content
  .
  [
    (string_content) @injection.content
    (escape_sequence)
    (variable_name)
    (dynamic_variable_name)
    (member_access_expression)
    (nullsafe_member_access_expression)
    (subscript_expression)
    (member_call_expression)
    (scoped_call_expression)
    (scoped_property_access_expression)
    (function_call_expression)
    "{"
    "}"
  ]*)
  (#match? @_begins "(?s-u)^\\s*(?:\\[\\s*)?\\{\\s*\"[^\"\\n]+\"\\s*:")
  (#set! injection.language "json"))

((nowdoc_body
  .
  (nowdoc_string) @_begins @injection.content
  (nowdoc_string)* @injection.content)
  (#match? @_begins "(?s-u)^\\s*(?:\\[\\s*)?\\{\\s*\"[^\"\\n]+\"\\s*:")
  (#set! injection.language "json"))
