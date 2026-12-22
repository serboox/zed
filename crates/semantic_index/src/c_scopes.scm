; What C binds inside a function, and where each binding can be seen.
; `crate::scopes` says what every capture means.

[
  (function_definition)
  (function_declarator)
  (abstract_function_declarator)
  (compound_statement)
  (for_statement)
  (preproc_function_def)
] @local.scope

; The parameters of a prototype are its own. Those of a definition are seen in
; the body, through however many `*` the function returns.
(function_definition body: (compound_statement) @local.part)
(function_definition declarator: (function_declarator) @local.part)
(function_definition
  declarator: (pointer_declarator
    declarator: (function_declarator) @local.part))
(function_definition
  declarator: (pointer_declarator
    declarator: (pointer_declarator
      declarator: (function_declarator) @local.part)))

(parameter_declaration declarator: (_) @local.binding)
; `int sweep(depth) int depth; { ... }`
(parameter_list (identifier) @local.binding)
(preproc_params (identifier) @local.binding)

; Without the prototypes: `int helper(int);` in a body names the function that
; is defined elsewhere.
(declaration
  declarator: [
    (identifier)
    (init_declarator)
    (array_declarator)
    (parenthesized_declarator)
    (attributed_declarator)
  ] @local.binding)
(declaration
  declarator: (pointer_declarator
    declarator: [
      (identifier)
      (pointer_declarator)
      (array_declarator)
      (parenthesized_declarator)
    ]) @local.binding)
(declaration
  declarator: (function_declarator
    declarator: (parenthesized_declarator)) @local.binding)

(type_definition declarator: (_) @local.binding.type)
(struct_specifier
  name: (type_identifier) @local.binding.type
  body: (_))
(union_specifier
  name: (type_identifier) @local.binding.type
  body: (_))
(enum_specifier
  name: (type_identifier) @local.binding.type
  body: (_))

(identifier) @local.reference
(type_identifier) @local.reference

(attribute name: (identifier) @local.elsewhere)
