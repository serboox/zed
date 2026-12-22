; What C++ binds inside a function, and where each binding can be seen.
; `crate::scopes` says what every capture means.

[
  (function_definition)
  (function_declarator)
  (abstract_function_declarator)
  (lambda_expression)
  (requires_expression)
  (compound_statement)
  (if_statement)
  (switch_statement)
  (while_statement)
  (for_statement)
  (for_range_loop)
  (catch_clause)
  (preproc_function_def)
] @local.scope

; The parameters of a prototype are its own. Those of a definition are seen in
; the body, through whatever the function returns.
(function_definition body: (compound_statement) @local.part)
(function_definition declarator: (function_declarator) @local.part)
(function_definition
  declarator: (pointer_declarator
    declarator: (function_declarator) @local.part))
(function_definition
  declarator: (pointer_declarator
    declarator: (pointer_declarator
      declarator: (function_declarator) @local.part)))
(function_definition
  declarator: (reference_declarator (function_declarator) @local.part))

(parameter_declaration declarator: (_) @local.binding)
(optional_parameter_declaration declarator: (_) @local.binding)
(variadic_parameter_declaration declarator: (_) @local.binding)
(preproc_params (identifier) @local.binding)

; `Widget made(size);` reads as a prototype and is nearly always a variable.
(declaration
  declarator: [
    (identifier)
    (init_declarator)
    (array_declarator)
    (reference_declarator)
    (parenthesized_declarator)
    (attributed_declarator)
    (structured_binding_declarator)
    (function_declarator)
  ] @local.binding)
(declaration
  declarator: (pointer_declarator
    declarator: [
      (identifier)
      (pointer_declarator)
      (array_declarator)
      (parenthesized_declarator)
    ]) @local.binding)
(for_range_loop
  declarator: (_) @local.binding
  right: (_) @local.after)
(lambda_capture_initializer
  left: (identifier) @local.binding) @local.after

(type_definition declarator: (_) @local.binding.type)
(alias_declaration name: (type_identifier) @local.binding.type)
(class_specifier
  name: (type_identifier) @local.binding.type
  body: (_))
(struct_specifier
  name: (type_identifier) @local.binding.type
  body: (_))
(union_specifier
  name: (type_identifier) @local.binding.type
  body: (_))
(enum_specifier
  name: (type_identifier) @local.binding.type
  body: (_))

(template_declaration
  parameters: (template_parameter_list
    [
      (type_parameter_declaration (type_identifier) @local.binding.type)
      (variadic_type_parameter_declaration
        (type_identifier) @local.binding.type)
      (optional_type_parameter_declaration
        name: (type_identifier) @local.binding.type)
      (parameter_declaration declarator: (_) @local.binding)
      (optional_parameter_declaration declarator: (_) @local.binding)
      (variadic_parameter_declaration declarator: (_) @local.binding)
    ])) @local.within
(lambda_expression
  template_parameters: (template_parameter_list
    (type_parameter_declaration (type_identifier) @local.binding.type)))

(identifier) @local.reference
(type_identifier) @local.reference
(namespace_identifier) @local.reference

(qualified_identifier name: (identifier) @local.elsewhere)
(qualified_identifier name: (type_identifier) @local.elsewhere)
(qualified_identifier
  name: (template_function name: (identifier) @local.elsewhere))
(attribute name: (identifier) @local.elsewhere)
