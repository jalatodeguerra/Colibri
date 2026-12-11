; Highlights for Colibri. Capture names follow Zed's theme keys; later patterns override
; earlier ones for the same node, so the general rules come first.

; ---- identifiers ----

(identifier) @variable
(self) @variable.special
(field_identifier) @property

((identifier) @constant
  (#match? @constant "^[A-Z][A-Z0-9_]*$"))

((identifier) @type
  (#match? @type "^[A-Z][a-z0-9]"))

; ---- types ----

(type_identifier) @type

((type_identifier) @type.builtin
  (#match? @type.builtin "^(int|i8|i16|i32|i64|u8|u16|u32|u64|float|f32|f64|bool|char|str|Bytes|Self)$"))

(type_parameter name: (type_identifier) @type)
(never_type) @type

; ---- declarations ----

(function_definition name: (identifier) @function)
(declaration_list (function_definition name: (identifier) @function.method))
(struct_definition name: (type_identifier) @type)
(enum_definition name: (type_identifier) @type)
(interface_definition name: (type_identifier) @type)
(type_alias name: (type_identifier) @type)
(enum_variant name: (identifier) @variant)
(variant_field name: (identifier) @property)
(field_declaration name: (identifier) @property)
(field_initializer name: (identifier) @property)
(field_pattern name: (identifier) @property)
(variant_field_pattern name: (identifier) @property)
(parameter name: (identifier) @variable.parameter)
(const_declaration pattern: (identifier) @constant)
(import_declaration path: (identifier) @namespace)
(import_declaration alias: (identifier) @namespace)
(import_name name: (identifier) @variable)
(import_name alias: (identifier) @variable)
(capture (identifier) @variable.parameter)

; ---- calls ----

(call_expression function: (identifier) @function)
(call_expression function: (field_expression field: (field_identifier) @function.method))
(call_expression function: (builtin_constructor) @function.builtin)

((call_expression function: (identifier) @function.builtin)
  (#match? @function.builtin "^(print|panic|assert|assert_eq|assert_ne|assert_ok|assert_err|assert_panics|assert_near|wait|wait_until|wait_real|wait_for|compare|error)$"))

((call_expression function: (identifier) @type)
  (#match? @type "^[A-Z]"))

(argument name: (identifier) @variable.parameter)

(dot_variant name: (identifier) @variant)
(pattern_path (identifier) @variant)
(variant_pattern path: (identifier) @variant)

; ---- literals ----

(integer_literal) @number
(float_literal) @number
(boolean_literal) @boolean
(none) @constant.builtin
(none_pattern) @constant.builtin
(string_literal) @string
(escaped_string_literal) @string
(string_content) @string
(raw_string_literal) @string
(char_literal) @string
(escape_sequence) @string.escape
(format_spec) @string.special
(interpolation) @embedded
(interpolation "{" @punctuation.special)
(interpolation "}" @punctuation.special)
(label) @label

; ---- comments ----

(line_comment) @comment
(block_comment) @comment
(doc_comment) @comment.doc

; ---- attributes ----

(attribute_item "@" @attribute)
(attribute_item name: (identifier) @attribute)

; ---- keywords ----

[
  "fn"
  "let"
  "mut"
  "const"
  "type"
  "struct"
  "class"
  "enum"
  "interface"
  "impl"
  "extern"
  "unsafe"
  "weak"
  "test"
  "use"
] @keyword

(visibility_modifier) @keyword

[
  "if"
  "else"
  "for"
  "in"
  "while"
  "match"
  "return"
  "break"
  "continue"
  "defer"
  "go"
] @keyword.control

"import" @keyword.import

[
  "as"
  "is"
  "or"
  "not"
] @keyword.operator

(wrapper_pattern constructor: _ @function.builtin)
(builtin_constructor) @function.builtin

; ---- operators and punctuation ----

[
  "+" "-" "*" "/" "%"
  "==" "!=" "<" "<=" ">" ">="
  "&&" "||" "!" "&" "|" "^" "~" "<<" ">>"
  "=" "+=" "-=" "*=" "/=" "%=" "&=" "|=" "^=" "<<=" ">>="
  ".." "..="
  "?" "->" "=>"
] @operator

["(" ")" "[" "]" "{" "}"] @punctuation.bracket
["," ";" ":" "."] @punctuation.delimiter
(wildcard_pattern) @variable.special
