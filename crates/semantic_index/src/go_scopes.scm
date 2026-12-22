; What Go binds inside a function, and where each binding can be seen.
; `crate::scopes` says what every capture means.

[
  (function_declaration)
  (method_declaration)
  (func_literal)
  (function_type)
  (method_elem)
  (block)
  (if_statement)
  (for_statement)
  (expression_switch_statement)
  (type_switch_statement)
  (expression_case)
  (type_case)
  (communication_case)
  (default_case)
] @local.scope

; A parameter and `x, err := f()` in the body right under it are one scope: the
; second assigns the parameter rather than hiding it.
(function_declaration body: (block) @local.part)
(method_declaration body: (block) @local.part)
(func_literal body: (block) @local.part)

(parameter_declaration name: (identifier) @local.binding)
(variadic_parameter_declaration name: (identifier) @local.binding)

; `x := x` reads the outer `x`, so a name is seen only past its statement.
(short_var_declaration
  left: (expression_list (identifier) @local.binding)) @local.after
(var_spec name: (identifier) @local.binding) @local.after
(const_spec name: (identifier) @local.binding) @local.after
(range_clause
  left: (expression_list (identifier) @local.binding)
  ":=") @local.after
(receive_statement
  left: (expression_list (identifier) @local.binding)
  ":=") @local.after
(type_switch_statement
  alias: (expression_list (identifier) @local.binding)
  value: (_) @local.after)

(type_spec name: (type_identifier) @local.binding.type)
(type_alias name: (type_identifier) @local.binding.type)

(function_declaration
  type_parameters: (type_parameter_list
    (type_parameter_declaration name: (identifier) @local.binding.type)))
(type_spec
  type_parameters: (type_parameter_list
    (type_parameter_declaration
      name: (identifier) @local.binding.type))) @local.within
(type_alias
  type_parameters: (type_parameter_list
    (type_parameter_declaration
      name: (identifier) @local.binding.type))) @local.within

; `func (s *Stack[T]) Push(value T)` names the parameter of its type anew.
(method_declaration
  receiver: (parameter_list
    (parameter_declaration
      type: (generic_type
        type_arguments: (type_arguments
          (type_elem (type_identifier) @local.binding.type))))))
(method_declaration
  receiver: (parameter_list
    (parameter_declaration
      type: (pointer_type
        (generic_type
          type_arguments: (type_arguments
            (type_elem (type_identifier) @local.binding.type)))))))

(identifier) @local.reference
(type_identifier) @local.reference

(qualified_type name: (type_identifier) @local.elsewhere)

; The key of a struct literal is a field and the key of a map literal is a
; value, and the grammar writes both alike. Only a literal that says `map` or
; `[]` itself is read as holding values.
(composite_literal
  type: [
    (type_identifier)
    (qualified_type)
    (generic_type)
    (struct_type)
  ]
  body: (literal_value
    (keyed_element
      key: (literal_element (identifier) @local.elsewhere))))
(literal_element
  (literal_value
    (keyed_element
      key: (literal_element (identifier) @local.elsewhere))))
