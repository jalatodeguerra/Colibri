(function_definition
  (visibility_modifier)? @context
  "fn" @context
  name: (_) @name) @item

(struct_definition
  (visibility_modifier)? @context
  ["struct" "class"] @context
  name: (_) @name) @item

(enum_definition
  (visibility_modifier)? @context
  "enum" @context
  name: (_) @name) @item

(enum_variant
  name: (_) @name) @item

(field_declaration
  (visibility_modifier)? @context
  name: (_) @name) @item

(interface_definition
  (visibility_modifier)? @context
  "interface" @context
  name: (_) @name) @item

(impl_definition
  "impl" @context
  interface: (_)? @name
  "for"? @context
  type: (_) @name) @item

(type_alias
  (visibility_modifier)? @context
  "type" @context
  name: (_) @name) @item

(const_declaration
  (visibility_modifier)? @context
  "const" @context
  pattern: (_) @name) @item

(source_file
  (let_declaration
    (visibility_modifier)? @context
    "let" @context
    pattern: (_) @name) @item)

(test_definition
  "test" @context
  name: (string_literal) @name) @item
