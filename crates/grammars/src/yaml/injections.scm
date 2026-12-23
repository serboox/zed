((comment) @injection.content
  (#set! injection.language "comment"))

; GitHub actions: JavaScript for workflow scripting (inline and block)
(block_mapping
  (block_mapping_pair
    key: (flow_node) @_uses
    (#eq? @_uses "uses")
    value: (flow_node) @_actions_ghs
    (#match? @_actions_ghs "^actions/github-script"))
  (block_mapping_pair
    key: (flow_node) @_with
    (#eq? @_with "with")
    value: (block_node
      (block_mapping
        (block_mapping_pair
          key: (flow_node) @_run
          (#eq? @_run "script")
          value: [
            (flow_node
              (plain_scalar
                (string_scalar) @injection.content))
            (block_node
              (block_scalar) @injection.content)
          ]
          (#set! injection.language "javascript"))))))

; The steps of a workflow that are given to a shell.
((block_mapping_pair
  key: (flow_node) @_key
  value: [
    (flow_node
      (plain_scalar
        (string_scalar) @injection.content))
    (block_node
      (block_scalar) @injection.content)
  ])
  (#eq? @_key "run")
  (#set! injection.language "bash"))

((block_mapping_pair
  key: (flow_node) @_key
  value: (block_node
    (block_sequence
      (block_sequence_item
        [
          (flow_node
            (plain_scalar
              (string_scalar) @injection.content))
          (block_node
            (block_scalar) @injection.content)
        ]))))
  (#any-of? @_key "script" "before_script" "after_script")
  (#set! injection.language "bash"))
