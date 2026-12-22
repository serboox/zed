; What Java binds inside a method, and where each binding can be seen.
; `crate::scopes` says what every capture means.

[
  (method_declaration)
  (constructor_declaration)
  (compact_constructor_declaration)
  (lambda_expression)
  (block)
  (constructor_body)
  (switch_block)
  (switch_rule)
  (for_statement)
  (enhanced_for_statement)
  (catch_clause)
  (try_with_resources_statement)
] @local.scope

(method_declaration
  parameters: (formal_parameters
    (formal_parameter name: (identifier) @local.binding)))
(method_declaration
  parameters: (formal_parameters
    (spread_parameter
      (variable_declarator name: (identifier) @local.binding))))
(constructor_declaration
  parameters: (formal_parameters
    (formal_parameter name: (identifier) @local.binding)))
(constructor_declaration
  parameters: (formal_parameters
    (spread_parameter
      (variable_declarator name: (identifier) @local.binding))))

(lambda_expression parameters: (identifier) @local.binding)
(lambda_expression
  parameters: (inferred_parameters (identifier) @local.binding))
(lambda_expression
  parameters: (formal_parameters
    (formal_parameter name: (identifier) @local.binding)))
(lambda_expression
  parameters: (formal_parameters
    (spread_parameter
      (variable_declarator name: (identifier) @local.binding))))

(local_variable_declaration
  declarator: (variable_declarator name: (identifier) @local.binding))
(enhanced_for_statement
  name: (identifier) @local.binding
  value: (_) @local.after)
(catch_formal_parameter name: (identifier) @local.binding)
(resource name: (identifier) @local.binding)

; Two `instanceof Foo found` in one block are two variables, unlike everything
; else a block binds.
(instanceof_expression name: (identifier) @local.binding.anew)
(type_pattern (identifier) @local.binding.anew)
(record_pattern_component (identifier) @local.binding.anew)

(block (class_declaration name: (identifier) @local.binding.type))
(block (interface_declaration name: (identifier) @local.binding.type))
(block (enum_declaration name: (identifier) @local.binding.type))
(block (record_declaration name: (identifier) @local.binding.type))

(class_declaration
  type_parameters: (type_parameters
    (type_parameter (type_identifier) @local.binding.type))) @local.within
(interface_declaration
  type_parameters: (type_parameters
    (type_parameter (type_identifier) @local.binding.type))) @local.within
(record_declaration
  type_parameters: (type_parameters
    (type_parameter (type_identifier) @local.binding.type))) @local.within
(method_declaration
  type_parameters: (type_parameters
    (type_parameter (type_identifier) @local.binding.type))) @local.within
(constructor_declaration
  type_parameters: (type_parameters
    (type_parameter (type_identifier) @local.binding.type))) @local.within

; A field of an anonymous class hides a local of the method it is written in.
(class_body
  (field_declaration
    declarator: (variable_declarator
      name: (identifier) @local.member))) @local.within

(identifier) @local.reference
(type_identifier) @local.reference

(method_invocation name: (identifier) @local.elsewhere)
(method_reference "::" (identifier) @local.elsewhere)
(field_access field: (identifier) @local.elsewhere)
(scoped_identifier (identifier) @local.elsewhere)
(scoped_type_identifier "." (type_identifier) @local.elsewhere)
(method_declaration name: (identifier) @local.elsewhere)
(constructor_declaration name: (identifier) @local.elsewhere)
(enum_constant name: (identifier) @local.elsewhere)
(labeled_statement . (identifier) @local.elsewhere)
(break_statement (identifier) @local.elsewhere)
(continue_statement (identifier) @local.elsewhere)
(element_value_pair key: (identifier) @local.elsewhere)
(annotation name: (identifier) @local.elsewhere)
(marker_annotation name: (identifier) @local.elsewhere)
