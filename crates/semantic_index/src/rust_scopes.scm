; What Rust binds inside an item, and where each binding can be seen.
; `crate::scopes` says what every capture means. What a macro is given is only
; tokens to the grammar, and is read by `crate::scopes` itself.

[
  (function_item)
  (closure_expression)
  (block)
  (match_arm)
  (while_expression)
  (for_expression)
] @local.scope

; What a condition binds is not seen in the `else`.
(if_expression consequence: (block) @local.until) @local.scope

; An item sees nothing of what the function around it binds.
(block
  [
    (function_item)
    (impl_item)
    (trait_item)
    (mod_item)
  ] @local.wall)

(function_item body: (block) @local.part)

(parameters (parameter pattern: (_) @local.pattern))
(closure_expression parameters: (closure_parameters) @local.pattern)
(let_declaration pattern: (_) @local.pattern) @local.after
(let_condition pattern: (_) @local.pattern) @local.after
(match_arm pattern: (match_pattern) @local.pattern)
(for_expression
  pattern: (_) @local.pattern
  value: (_) @local.after)

(_
  type_parameters: (type_parameters
    (type_parameter name: (type_identifier) @local.binding.type))) @local.within
; `Shelf<SIZE>` reads as a type to the grammar.
(_
  type_parameters: (type_parameters
    (const_parameter name: (identifier) @local.binding.type))) @local.within

(_
  type_parameters: (type_parameters
    (lifetime_parameter name: (lifetime) @local.binding.label))) @local.within
(_ (for_lifetimes (lifetime) @local.binding.label)) @local.within
(for_expression (label) @local.binding.label) @local.within
(while_expression (label) @local.binding.label) @local.within
(loop_expression (label) @local.binding.label) @local.within
(block (label) @local.binding.label) @local.within
(lifetime) @local.reference.label
(label) @local.reference.label

(identifier) @local.reference
(type_identifier) @local.reference
(token_tree) @local.tokens

; Only a type is the start of a path.
(scoped_identifier path: (identifier) @local.reference.type)
(scoped_type_identifier path: (identifier) @local.reference.type)
(scoped_identifier name: (identifier) @local.elsewhere)
(scoped_type_identifier name: (type_identifier) @local.elsewhere)
(macro_invocation macro: (identifier) @local.elsewhere)
(macro_definition name: (identifier) @local.elsewhere)
(function_item name: (identifier) @local.elsewhere)
(function_signature_item name: (identifier) @local.elsewhere)
(const_item name: (identifier) @local.elsewhere)
(static_item name: (identifier) @local.elsewhere)
(mod_item name: (identifier) @local.elsewhere)
(enum_variant name: (identifier) @local.elsewhere)
(associated_type name: (type_identifier) @local.elsewhere)
(type_binding name: (type_identifier) @local.elsewhere)
(attribute (identifier) @local.elsewhere)
(extern_crate_declaration (identifier) @local.elsewhere)
(use_declaration argument: (identifier) @local.elsewhere)
(use_list (identifier) @local.elsewhere)
(use_as_clause (identifier) @local.elsewhere)
(scoped_use_list path: (identifier) @local.elsewhere)
(use_wildcard (identifier) @local.elsewhere)
