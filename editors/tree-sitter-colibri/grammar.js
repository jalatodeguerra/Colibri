/// <reference types="tree-sitter-cli/dsl" />
// @ts-check

// Tree-sitter grammar for Colibri. The authoritative grammar is the hand-written parser in
// crates/colibri-syntax; this one is built to match it on every valid program.
//
// Line breaks end statements (the lexer's Go-style rule). The external scanner (src/scanner.c)
// produces `_newline` only where a statement can end, and not before a line that starts with
// `.method`, `or`, `&&`, `||` or `else`.

const PREC = {
  or_fallback: 1,
  oror: 2,
  andand: 3,
  compare: 4,
  is: 5,
  bitor: 6,
  bitxor: 7,
  bitand: 8,
  shift: 9,
  range: 10,
  add: 11,
  mul: 12,
  cast: 13,
  unary: 14,
  postfix: 15,
};

const KEYWORDS = [
  'fn', 'let', 'mut', 'var', 'const', 'type', 'return', 'if', 'else', 'for', 'in', 'while',
  'break', 'continue', 'match', 'struct', 'class', 'enum', 'interface', 'impl', 'import', 'pub',
  'as', 'is', 'self', 'own', 'borrow', 'weak', 'extern', 'unsafe', 'defer', 'test', 'go', 'some',
  'none', 'ok', 'err', 'or', 'and', 'not', 'true', 'false',
];

/** @param {RuleOrLiteral} rule */
const commaSep = (rule) => optional(commaSep1(rule));
/** @param {RuleOrLiteral} rule */
const commaSep1 = (rule) => seq(rule, repeat(seq(',', rule)), optional(','));

module.exports = grammar({
  name: 'colibri',

  word: ($) => $.identifier,

  externals: ($) => [
    $._newline,
    $.block_comment,
    $.raw_string_literal,
    $._string_text,
    $._triple_string_text,
    $._open_range,
    $._error_sentinel,
  ],

  extras: ($) => [/\s/, $.line_comment, $.doc_comment, $.block_comment],

  supertypes: ($) => [$._expression, $._type, $._pattern, $._statement],

  inline: ($) => [$._sep],

  conflicts: ($) => [
    // `fn(a)` is a closure in an expression and a function type in an index: `x[fn(int) -> int]`.
    [$.parameters, $.function_type],
    [$.parameter, $._type_path],
    // `(a, b)` is a tuple value, or a tuple type in an index: `Map[str, (int, str)]`.
    [$.tuple_type, $.tuple_expression],
    [$._literal_pattern, $._range_bound],
    // `name {` starts a struct literal, or a block (`if x { ... }`): both are tried.
    [$._expression_without_map, $.struct_expression],
    // `x[T]`: an index with an expression, or with a type.
    [$._type_path, $._expression_without_map],
  ],

  rules: {
    source_file: ($) => repeat(choice($._statement, $._sep)),

    _sep: ($) => choice(';', $._newline),

    // ---- comments ----

    line_comment: (_) => token(seq('//', /[^\n]*/)),
    doc_comment: (_) => token(choice(seq('///', /[^/\n][^\n]*/), '///')),

    // ---- statements and items ----

    _statement: ($) =>
      choice(
        $.attribute_item,
        $._item,
        $.let_declaration,
        $.return_statement,
        $.break_statement,
        $.continue_statement,
        $.defer_statement,
        $.for_statement,
        $.while_statement,
        $.while_let_statement,
        $.labeled_loop,
        $.block,
        $.assignment_statement,
        $.expression_statement,
      ),

    _item: ($) =>
      choice(
        $.function_definition,
        $.struct_definition,
        $.enum_definition,
        $.interface_definition,
        $.impl_definition,
        $.type_alias,
        $.import_declaration,
        $.extern_block,
        $.test_definition,
        $.const_declaration,
      ),

    expression_statement: ($) => $._expression,

    attribute_item: ($) =>
      prec.right(seq('@', field('name', $.identifier), optional(field('arguments', $.arguments)))),

    visibility_modifier: (_) => 'pub',

    function_definition: ($) =>
      prec.right(seq(
        optional($.visibility_modifier),
        'fn',
        field('name', $.identifier),
        optional(field('type_parameters', $.type_parameters)),
        field('parameters', $.parameters),
        optional(seq('->', field('return_type', $._type))),
        optional(field('body', choice($.block, $.expression_body))),
      )),

    expression_body: ($) => seq('=>', $._expression),

    parameters: ($) => seq('(', commaSep(choice($.self_parameter, $.parameter)), ')'),

    self_parameter: (_) => seq(optional('mut'), 'self'),

    parameter: ($) =>
      seq(
        optional('mut'),
        field('name', $.identifier),
        optional(seq(':', field('type', $._type))),
        optional(seq('=', field('default', $._expression))),
      ),

    type_parameters: ($) => seq('[', commaSep($.type_parameter), ']'),

    type_parameter: ($) =>
      seq(
        field('name', alias($.identifier, $.type_identifier)),
        optional(seq(':', field('bounds', $.trait_bounds))),
        optional(seq('=', field('default', $._type))),
      ),

    trait_bounds: ($) => seq($._type, repeat(seq('+', $._type))),

    struct_definition: ($) =>
      seq(
        optional($.visibility_modifier),
        choice('struct', 'class'),
        field('name', alias($.identifier, $.type_identifier)),
        optional(field('type_parameters', $.type_parameters)),
        field('body', $.field_declaration_list),
      ),

    field_declaration_list: ($) =>
      seq('{', repeat(choice($.field_declaration, $.attribute_item, $._sep, ',')), '}'),

    field_declaration: ($) =>
      seq(
        optional($.visibility_modifier),
        field('name', $._field_ident),
        ':',
        field('type', $._type),
        optional(seq('=', field('default', $._expression))),
      ),

    enum_definition: ($) =>
      seq(
        optional($.visibility_modifier),
        'enum',
        field('name', alias($.identifier, $.type_identifier)),
        optional(field('type_parameters', $.type_parameters)),
        field('body', $.enum_variant_list),
      ),

    enum_variant_list: ($) => seq('{', repeat(choice($.enum_variant, $._sep, ',')), '}'),

    enum_variant: ($) =>
      seq(
        field('name', $.identifier),
        optional(field('payload', $.variant_payload)),
      ),

    variant_payload: ($) =>
      seq('(', commaSep(choice($.variant_field, $._type)), ')'),

    variant_field: ($) => seq(field('name', $._field_ident), ':', field('type', $._type)),

    interface_definition: ($) =>
      seq(
        optional($.visibility_modifier),
        'interface',
        field('name', alias($.identifier, $.type_identifier)),
        optional(field('type_parameters', $.type_parameters)),
        field('body', $.declaration_list),
      ),

    impl_definition: ($) =>
      seq(
        'impl',
        optional(field('type_parameters', $.type_parameters)),
        choice(
          seq(field('interface', $._type), 'for', field('type', $._type)),
          field('type', $._type),
        ),
        field('body', $.declaration_list),
      ),

    declaration_list: ($) =>
      seq('{', repeat(choice($.function_definition, $.attribute_item, $._sep, ',')), '}'),

    type_alias: ($) =>
      seq(
        optional($.visibility_modifier),
        'type',
        field('name', alias($.identifier, $.type_identifier)),
        optional(field('type_parameters', $.type_parameters)),
        '=',
        field('type', $._type),
      ),

    import_declaration: ($) =>
      prec.right(
        seq(
          optional($.visibility_modifier),
          'import',
          field('path', $.identifier),
          repeat(seq('.', field('path', $.identifier))),
          optional(choice(seq('as', field('alias', $.identifier)), seq('.', $.import_list))),
        ),
      ),

    import_list: ($) => seq('{', repeat(choice($.import_name, $._sep, ',')), '}'),

    import_name: ($) =>
      seq(
        field('name', choice($.identifier, $.self)),
        optional(seq('as', field('alias', $.identifier))),
      ),

    extern_block: ($) =>
      seq('extern', field('abi', $.string_literal), field('body', $.declaration_list)),

    test_definition: ($) => seq('test', field('name', $.string_literal), field('body', $.block)),

    const_declaration: ($) =>
      seq(
        optional($.visibility_modifier),
        'const',
        field('pattern', $._pattern),
        optional(seq(':', field('type', $._type))),
        '=',
        field('value', $._expression),
      ),

    let_declaration: ($) =>
      seq(
        optional($.visibility_modifier),
        'let',
        optional('mut'),
        field('pattern', $._pattern),
        optional(seq(':', field('type', $._type))),
        '=',
        field('value', $._expression),
      ),

    return_statement: ($) => prec.right(seq('return', optional($._expression))),

    break_statement: ($) =>
      prec.right(seq('break', optional($.label), optional($._expression))),

    continue_statement: ($) => prec.right(seq('continue', optional($.label))),

    defer_statement: ($) => seq('defer', choice($.block, $.assignment_statement, $._expression)),

    label: (_) => /'[\p{L}_][\p{L}\p{N}_]*/,

    labeled_loop: ($) =>
      seq(field('label', $.label), ':', choice($.for_statement, $.while_statement, $.while_let_statement)),

    for_statement: ($) =>
      seq(
        'for',
        optional('mut'),
        field('pattern', $._pattern),
        'in',
        field('iterable', $._expression),
        field('body', $.block),
      ),

    while_statement: ($) =>
      seq('while', field('condition', $._expression), field('body', $.block)),

    while_let_statement: ($) =>
      seq(
        'while',
        'let',
        field('pattern', $._pattern),
        '=',
        field('value', $._expression),
        field('body', $.block),
      ),

    assignment_statement: ($) =>
      seq(
        field('left', $._expression),
        field('operator', choice('=', '+=', '-=', '*=', '/=', '%=', '&=', '|=', '^=', '<<=', '>>=')),
        field('right', $._expression),
      ),

    block: ($) => seq('{', repeat(choice($._statement, $._sep)), '}'),

    // ---- types ----

    _type: ($) =>
      choice(
        $._type_path,
        $.generic_type,
        $.optional_type,
        $.weak_type,
        $.never_type,
        $.tuple_type,
        $.array_type,
        $.function_type,
      ),

    _type_path: ($) => choice(alias($.identifier, $.type_identifier), $.scoped_type_identifier),

    scoped_type_identifier: ($) =>
      prec.left(
        PREC.postfix + 1,
        seq(
          field('path', choice($.identifier, alias($.scoped_type_identifier, $.scoped_identifier))),
          '.',
          field('name', alias($.identifier, $.type_identifier)),
        ),
      ),

    generic_type: ($) =>
      prec.left(
        PREC.postfix + 1,
        seq(field('type', $._type_path), field('type_arguments', $.type_arguments)),
      ),

    type_arguments: ($) => seq('[', commaSep($._type), ']'),

    optional_type: ($) => prec.left(PREC.postfix + 1, seq($._type, '?')),

    weak_type: ($) => seq('weak', $._type),

    never_type: (_) => '!',

    tuple_type: ($) => seq('(', commaSep($._type), ')'),

    array_type: ($) => seq('[', field('element', $._type), ';', field('length', $._expression), ']'),

    function_type: ($) =>
      prec.right(
        seq('fn', '(', commaSep($._type), ')', optional(seq('->', field('return_type', $._type)))),
      ),

    // ---- patterns ----

    _pattern: ($) =>
      choice(
        $.wildcard_pattern,
        $.none_pattern,
        $.wrapper_pattern,
        $._literal_pattern,
        $.range_pattern,
        $.tuple_pattern,
        $.identifier,
        $.variant_pattern,
        $.struct_pattern,
        $.or_pattern,
        $.binding_pattern,
      ),

    wildcard_pattern: (_) => '_',
    none_pattern: (_) => 'none',

    wrapper_pattern: ($) =>
      seq(field('constructor', choice('some', 'ok', 'err')), '(', $._pattern, optional(','), ')'),

    _literal_pattern: ($) =>
      choice(
        $.integer_literal,
        $.float_literal,
        $.string_literal,
        $.raw_string_literal,
        $.char_literal,
        $.boolean_literal,
        $.negative_literal,
      ),

    negative_literal: ($) => seq('-', choice($.integer_literal, $.float_literal)),

    _range_bound: ($) =>
      choice($.integer_literal, $.float_literal, $.char_literal, $.string_literal, $.negative_literal),

    range_pattern: ($) =>
      choice(
        seq($._range_bound, choice('..', '..='), optional($._range_bound)),
        seq(choice('..', '..='), $._range_bound),
      ),

    tuple_pattern: ($) => seq('(', commaSep($._pattern), ')'),

    pattern_path: ($) =>
      choice(
        seq('.', $.identifier),
        seq($.identifier, repeat1(seq('.', $.identifier))),
      ),

    variant_pattern: ($) =>
      choice(
        seq(
          field('path', choice($.identifier, $.pattern_path)),
          '(',
          commaSep(choice($.variant_field_pattern, $.rest_pattern, $._pattern)),
          ')',
        ),
        field('path', $.pattern_path),
      ),

    variant_field_pattern: ($) =>
      seq(field('name', $._field_ident), ':', field('pattern', $._pattern)),

    struct_pattern: ($) =>
      seq(
        field('path', choice($.identifier, $.pattern_path)),
        '{',
        repeat(choice($.field_pattern, $.rest_pattern, $._sep, ',')),
        '}',
      ),

    field_pattern: ($) =>
      seq(field('name', $._field_ident), optional(seq(':', field('pattern', $._pattern)))),

    rest_pattern: (_) => '..',

    or_pattern: ($) => prec.left(1, seq($._pattern, '|', $._pattern)),

    binding_pattern: ($) => prec.left(0, seq($._pattern, 'as', field('name', $.identifier))),

    // ---- expressions ----

    _expression: ($) => choice($._expression_without_map, $.map_expression),

    // The end of a range cannot be a map literal: `for i in 0.. { ... }` is an open range and
    // a loop body.
    _expression_without_map: ($) =>
      choice(
        $.binary_expression,
        $.or_expression,
        $.unary_expression,
        $.cast_expression,
        $.range_expression,
        $.go_expression,
        $.try_expression,
        $.call_expression,
        $.index_expression,
        $.field_expression,
        $.struct_expression,
        $.closure_expression,
        $.if_expression,
        $.if_let_expression,
        $.match_expression,
        $.unsafe_block,
        $.parenthesized_expression,
        $.tuple_expression,
        $.list_expression,
        $.dot_variant,
        $.integer_literal,
        $.float_literal,
        $.string_literal,
        $.escaped_string_literal,
        $.raw_string_literal,
        $.char_literal,
        $.boolean_literal,
        $.none,
        $.self,
        $.builtin_constructor,
        $.identifier,
      ),

    // `\"k\"`: a string with escaped quotes, which only appears inside an interpolation hole
    // (`"x {f(\"k\")}"`); the lexer of the compiler reads it as `"k"`.
    escaped_string_literal: (_) =>
      token(seq('\\"', repeat(choice(/[^\\\n]/, /\\[^"\n]/)), '\\"')),

    self: (_) => 'self',
    none: (_) => 'none',
    builtin_constructor: (_) => choice('some', 'ok', 'err'),

    boolean_literal: (_) => choice('true', 'false'),

    integer_literal: (_) =>
      token(
        choice(
          /0[xX][0-9a-fA-F_]+/,
          /0[bB][01_]+/,
          /0[oO][0-7_]+/,
          /[0-9][0-9_]*/,
        ),
      ),

    float_literal: (_) =>
      token(
        choice(
          /[0-9][0-9_]*\.[0-9][0-9_]*([eE][+-]?[0-9_]+)?/,
          /[0-9][0-9_]*[eE][+-]?[0-9_]+/,
        ),
      ),

    char_literal: ($) =>
      seq(
        "'",
        choice(token.immediate(prec(1, /[^'\\\n]/)), $.escape_sequence),
        token.immediate("'"),
      ),

    binary_expression: ($) => {
      /** @type {[number, string][]} */
      const table = [
        [PREC.oror, '||'],
        [PREC.andand, '&&'],
        [PREC.compare, '=='],
        [PREC.compare, '!='],
        [PREC.compare, '<'],
        [PREC.compare, '<='],
        [PREC.compare, '>'],
        [PREC.compare, '>='],
        [PREC.is, 'is'],
        [PREC.bitor, '|'],
        [PREC.bitxor, '^'],
        [PREC.bitand, '&'],
        [PREC.shift, '<<'],
        [PREC.shift, '>>'],
        [PREC.add, '+'],
        [PREC.add, '-'],
        [PREC.mul, '*'],
        [PREC.mul, '/'],
        [PREC.mul, '%'],
      ];
      return choice(
        ...table.map(([precedence, operator]) =>
          prec.left(
            precedence,
            seq(
              field('left', $._expression),
              // @ts-ignore
              field('operator', operator),
              field('right', $._expression),
            ),
          ),
        ),
      );
    },

    or_expression: ($) =>
      prec.left(
        PREC.or_fallback,
        seq(
          field('value', $._expression),
          'or',
          choice(
            field('fallback', $._expression),
            field('handler', $.block),
            field('handler', $._or_jump),
            seq(
              '|',
              field('binding', choice($.identifier, $.wildcard_pattern)),
              choice(
                seq(
                  '|',
                  choice(
                    field('handler', $.block),
                    field('handler', $._or_jump),
                    seq('=>', field('handler', $._expression)),
                  ),
                ),
                seq('|=', '>', field('handler', $._expression)),
              ),
            ),
          ),
        ),
      ),

    // `or return x`, `or break`, `or continue`: one statement as the handler.
    _or_jump: ($) => choice($.return_statement, $.break_statement, $.continue_statement),

    unary_expression: ($) =>
      prec(PREC.unary, seq(field('operator', choice('-', '!', '~', 'not')), field('operand', $._expression))),

    cast_expression: ($) =>
      prec.left(PREC.cast, seq(field('value', $._expression), 'as', field('type', $._type))),

    range_expression: ($) =>
      choice(
        prec.right(
          PREC.range,
          seq($._expression, choice('..', '..='), optional($._expression_without_map)),
        ),
        prec.right(PREC.range, seq(choice('..', '..='), optional($._expression_without_map))),
        prec.right(PREC.range, seq($._expression, alias($._open_range, '..'))),
        prec.right(PREC.range, alias($._open_range, '..')),
      ),

    go_expression: ($) => prec(PREC.unary, seq('go', $._expression)),

    try_expression: ($) => prec(PREC.postfix, seq($._expression, '?')),

    call_expression: ($) =>
      prec(PREC.postfix, seq(field('function', $._expression), field('arguments', $.arguments))),

    arguments: ($) => seq('(', commaSep($.argument), ')'),

    argument: ($) =>
      choice(
        seq(field('name', $._field_ident), ':', field('value', $._expression)),
        field('value', $._expression),
      ),

    index_expression: ($) =>
      prec(
        PREC.postfix,
        seq(field('value', $._expression), '[', commaSep(choice($._expression, $._index_type)), ']'),
      ),

    _index_type: ($) =>
      choice($.weak_type, $.array_type, $.function_type, $.never_type),

    field_expression: ($) =>
      prec(
        PREC.postfix,
        seq(
          field('value', $._expression),
          '.',
          field('field', $._field_name),
        ),
      ),

    _field_name: ($) =>
      choice(
        alias($.identifier, $.field_identifier),
        alias(choice(...KEYWORDS), $.field_identifier),
        $.integer_literal,
      ),

    struct_expression: ($) =>
      seq(
        field('name', choice($.identifier, $.field_expression, $.index_expression)),
        field('body', $.field_initializer_list),
      ),

    field_initializer_list: ($) =>
      seq(
        '{',
        repeat(choice($.field_initializer, $._sep, ',')),
        optional(seq($.base_initializer, repeat(choice($._sep, ',')))),
        '}',
      ),

    field_initializer: ($) =>
      seq(field('name', $._field_ident), optional(seq(':', field('value', $._expression)))),

    base_initializer: ($) => seq('..', $._expression),

    closure_expression: ($) =>
      prec.right(
        seq(
          'fn',
          field('parameters', $.parameters),
          optional(seq('->', field('return_type', $._type))),
          optional($.capture_list),
          field('body', choice($.block, $.expression_body)),
        ),
      ),

    capture_list: ($) => seq('use', '(', commaSep($.capture), ')'),

    capture: ($) => seq(optional('weak'), choice($.identifier, $.self)),

    if_expression: ($) =>
      prec.right(
        seq(
          'if',
          field('condition', $._expression),
          field('consequence', $.block),
          optional(field('alternative', $.else_clause)),
        ),
      ),

    if_let_expression: ($) =>
      prec.right(
        seq(
          'if',
          'let',
          field('pattern', $._pattern),
          '=',
          field('value', $._expression),
          field('consequence', $.block),
          optional(field('alternative', $.else_clause)),
        ),
      ),

    else_clause: ($) => seq('else', choice($.block, $.if_expression, $.if_let_expression)),

    match_expression: ($) =>
      seq('match', field('value', $._expression), field('body', $.match_block)),

    match_block: ($) => seq('{', repeat(choice($.match_arm, $._sep, ',')), '}'),

    match_arm: ($) =>
      seq(
        field('pattern', $._pattern),
        optional(seq('if', field('guard', $._expression))),
        '=>',
        field(
          'body',
          choice(
            $.block,
            $.return_statement,
            $.break_statement,
            $.continue_statement,
            $.assignment_statement,
            $._expression,
          ),
        ),
      ),

    unsafe_block: ($) => seq('unsafe', $.block),

    parenthesized_expression: ($) => seq('(', $._expression, ')'),

    tuple_expression: ($) =>
      seq('(', optional(seq($._expression, ',', commaSep($._expression))), ')'),

    list_expression: ($) => seq('[', commaSep($._expression), ']'),

    map_expression: ($) =>
      choice(
        seq('{', ':', '}'),
        seq('{', $.map_entry, repeat(choice($.map_entry, $._sep, ',')), '}'),
      ),

    map_entry: ($) => seq(field('key', $._expression), ':', field('value', $._expression)),

    dot_variant: ($) =>
      prec.right(seq('.', field('name', $.identifier), optional(field('arguments', $.arguments)))),

    // ---- strings ----

    string_literal: ($) =>
      choice(
        seq(
          '"',
          repeat(
            choice(alias($._string_text, $.string_content), $.escape_sequence, $.interpolation),
          ),
          token.immediate('"'),
        ),
        seq(
          '"""',
          repeat(
            choice(
              alias($._triple_string_text, $.string_content),
              $.escape_sequence,
              $.interpolation,
            ),
          ),
          token.immediate('"""'),
        ),
      ),

    escape_sequence: (_) =>
      token.immediate(choice(/\\(u\{[0-9a-fA-F]+\}|[^u])/, '{{', '}}')),

    interpolation: ($) =>
      seq(
        token.immediate('{'),
        $._expression,
        optional(seq(':', alias(token.immediate(/[^}\n]+/), $.format_spec))),
        '}',
      ),

    _field_ident: ($) =>
      choice($.identifier, alias(choice('ok', 'err', 'some', 'none'), $.identifier)),

    identifier: (_) => /[\p{L}_][\p{L}\p{N}_]*/,
  },
});
