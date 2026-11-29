(function_definition
  body: (_
    "{"
    (_)* @function.inside
    "}")) @function.around

(closure_expression
  body: (_
    "{"
    (_)* @function.inside
    "}")) @function.around

(struct_definition
  body: (_
    "{"
    (_)* @class.inside
    "}")) @class.around

(enum_definition
  body: (_
    "{"
    (_)* @class.inside
    "}")) @class.around

(interface_definition
  body: (_
    "{"
    (_)* @class.inside
    "}")) @class.around

(impl_definition
  body: (_
    "{"
    (_)* @class.inside
    "}")) @class.around

[
  (line_comment)
  (doc_comment)
  (block_comment)
] @comment.around
