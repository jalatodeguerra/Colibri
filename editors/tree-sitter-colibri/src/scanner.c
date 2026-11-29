// External scanner for Colibri.
//
// It handles what a context-free grammar cannot say:
//   * statement-ending line breaks (the lexer's Go-style rule: a line break ends a statement
//     unless the next line starts with `.method`, `or`, `&&`, `||` or `else`),
//   * nested block comments,
//   * raw strings (`r"..."`, `r"""..."""`, `r#"..."#` with any number of `#`),
//   * lone quotes inside a `"""` string,
//   * a `..` that ends a range and is followed by `{` (`for i in 0.. { ... }`), which the
//     grammar cannot tell from a range ending in a map literal.
// The scanner keeps no state.

#include "tree_sitter/parser.h"

#include <stdbool.h>
#include <stdint.h>

enum TokenType {
  NEWLINE,
  BLOCK_COMMENT,
  RAW_STRING,
  STRING_TEXT,
  TRIPLE_STRING_TEXT,
  OPEN_RANGE,
  ERROR_SENTINEL,
};

void *tree_sitter_colibri_external_scanner_create(void) { return NULL; }
void tree_sitter_colibri_external_scanner_destroy(void *payload) { (void)payload; }
unsigned tree_sitter_colibri_external_scanner_serialize(void *payload, char *buffer) {
  (void)payload;
  (void)buffer;
  return 0;
}
void tree_sitter_colibri_external_scanner_deserialize(void *payload, const char *buffer,
                                                      unsigned length) {
  (void)payload;
  (void)buffer;
  (void)length;
}

static void advance(TSLexer *lexer) { lexer->advance(lexer, false); }
static void skip(TSLexer *lexer) { lexer->advance(lexer, true); }

// Letters and digits outside ASCII all count as identifier characters.
static bool is_ident_char(int32_t c) {
  return c == '_' || (c >= '0' && c <= '9') || (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
         c >= 128;
}

// Skips the rest of a nested block comment; the opening `/*` is already consumed.
// Returns false if the comment is not closed. `has_newline` is set if it spans lines.
static bool finish_block_comment(TSLexer *lexer, bool consume, bool *has_newline) {
  unsigned depth = 1;
  while (depth > 0) {
    if (lexer->eof(lexer)) return false;
    int32_t c = lexer->lookahead;
    if (c == '/') {
      consume ? advance(lexer) : skip(lexer);
      if (lexer->lookahead == '*') {
        consume ? advance(lexer) : skip(lexer);
        depth++;
      }
    } else if (c == '*') {
      consume ? advance(lexer) : skip(lexer);
      if (lexer->lookahead == '/') {
        consume ? advance(lexer) : skip(lexer);
        depth--;
      }
    } else {
      if (c == '\n' && has_newline) *has_newline = true;
      consume ? advance(lexer) : skip(lexer);
    }
  }
  return true;
}

// At the first significant character of the line after a line break: does this line continue
// the statement of the previous one?
static bool next_line_continues(TSLexer *lexer) {
  switch (lexer->lookahead) {
    case '.': {
      advance(lexer);
      int32_t c = lexer->lookahead;
      // `..` and `..=` start a range; `.Name` starts a variant shorthand (a new match arm).
      if (c == '.') return false;
      if (c >= 'A' && c <= 'Z') return false;
      return true;
    }
    case '&':
      advance(lexer);
      return lexer->lookahead == '&';
    case '|':
      advance(lexer);
      return lexer->lookahead == '|';
    case 'o':
      advance(lexer);
      if (lexer->lookahead != 'r') return false;
      advance(lexer);
      return !is_ident_char(lexer->lookahead);
    case 'e': {
      const char *rest = "lse";
      advance(lexer);
      for (; *rest; rest++) {
        if (lexer->lookahead != *rest) return false;
        advance(lexer);
      }
      return !is_ident_char(lexer->lookahead);
    }
    default:
      return false;
  }
}

// At a line break (already consumed up to and including `\n`, token end marked): decides
// whether the next line continues the statement.
static bool newline_ends_statement(TSLexer *lexer) {
  // Look past blank lines and comments at the next line. Nothing here is part of the token.
  for (;;) {
    int32_t c = lexer->lookahead;
    if (c == ' ' || c == '\t' || c == '\r' || c == '\n' || c == '\f') {
      skip(lexer);
    } else if (c == '/') {
      advance(lexer);
      if (lexer->lookahead == '/') {
        while (!lexer->eof(lexer) && lexer->lookahead != '\n') advance(lexer);
      } else if (lexer->lookahead == '*') {
        advance(lexer);
        if (!finish_block_comment(lexer, true, NULL)) return true;
      } else {
        return true;
      }
    } else {
      break;
    }
  }
  return !next_line_continues(lexer);
}

// At `r`: `r"..."`, `r"""..."""` or `r##"..."##`.
static bool scan_raw_string(TSLexer *lexer) {
  advance(lexer);  // r
  unsigned hashes = 0;
  while (lexer->lookahead == '#') {
    hashes++;
    advance(lexer);
  }
  if (lexer->lookahead != '"') return false;
  advance(lexer);
  if (hashes > 0) {
    for (;;) {
      if (lexer->eof(lexer)) return false;
      if (lexer->lookahead == '"') {
        advance(lexer);
        unsigned seen = 0;
        while (seen < hashes && lexer->lookahead == '#') {
          seen++;
          advance(lexer);
        }
        if (seen == hashes) break;
      } else {
        advance(lexer);
      }
    }
  } else {
    // `r""` is empty, `r"""` opens a multi-line string.
    unsigned quotes = 1;
    while (quotes < 3 && lexer->lookahead == '"') {
      quotes++;
      advance(lexer);
    }
    if (quotes == 1) {
      for (;;) {
        if (lexer->eof(lexer) || lexer->lookahead == '\n') return false;
        if (lexer->lookahead == '"') {
          advance(lexer);
          break;
        }
        advance(lexer);
      }
    } else if (quotes == 3) {
      unsigned run = 0;
      for (;;) {
        if (lexer->eof(lexer)) return false;
        if (lexer->lookahead == '"') {
          run++;
          advance(lexer);
          if (run == 3) break;
        } else {
          run = 0;
          advance(lexer);
        }
      }
    }
  }
  lexer->mark_end(lexer);
  lexer->result_symbol = RAW_STRING;
  return true;
}

// The text of a string up to an escape, a hole, the closing quote or (for a single-line
// string) the end of the line. In a `"""` string, one or two quotes are text.
static bool scan_string_text(TSLexer *lexer, bool triple) {
  bool has_text = false;
  for (;;) {
    if (lexer->eof(lexer)) break;
    int32_t c = lexer->lookahead;
    if (c == '\\' || c == '{' || c == '}') break;
    if (c == '\n' && !triple) break;
    if (c == '"') {
      if (!triple) break;
      lexer->mark_end(lexer);
      unsigned quotes = 0;
      while (lexer->lookahead == '"' && quotes < 3) {
        quotes++;
        advance(lexer);
      }
      if (quotes >= 3) {
        lexer->result_symbol = TRIPLE_STRING_TEXT;
        return has_text;
      }
      has_text = true;
      continue;
    }
    advance(lexer);
    has_text = true;
  }
  lexer->mark_end(lexer);
  lexer->result_symbol = triple ? TRIPLE_STRING_TEXT : STRING_TEXT;
  return has_text;
}

bool tree_sitter_colibri_external_scanner_scan(void *payload, TSLexer *lexer,
                                               const bool *valid_symbols) {
  (void)payload;
  if (valid_symbols[ERROR_SENTINEL]) return false;

  // Inside a string the text is the scanner's, whitespace and `//` included.
  if (valid_symbols[STRING_TEXT]) return scan_string_text(lexer, false);
  if (valid_symbols[TRIPLE_STRING_TEXT]) return scan_string_text(lexer, true);

  for (;;) {
    int32_t c = lexer->lookahead;
    if (c == ' ' || c == '\t' || c == '\r' || c == '\f') {
      skip(lexer);
    } else if (c == '\n') {
      if (!valid_symbols[NEWLINE]) {
        skip(lexer);
        continue;
      }
      advance(lexer);
      lexer->mark_end(lexer);
      lexer->result_symbol = NEWLINE;
      return newline_ends_statement(lexer);
    } else if (c == '/') {
      // A line comment is left to the grammar (it is an extra); the line break after it is
      // found by the next call.
      lexer->mark_end(lexer);
      advance(lexer);
      if (lexer->lookahead == '*') {
        advance(lexer);
        if (!finish_block_comment(lexer, true, NULL)) return false;
        lexer->mark_end(lexer);
        lexer->result_symbol = BLOCK_COMMENT;
        return true;
      }
      return false;
    } else if (c == '.' && valid_symbols[OPEN_RANGE]) {
      advance(lexer);
      if (lexer->lookahead != '.') return false;
      advance(lexer);
      if (lexer->lookahead == '=' || lexer->lookahead == '.') return false;
      lexer->mark_end(lexer);
      while (lexer->lookahead == ' ' || lexer->lookahead == '\t') advance(lexer);
      if (lexer->lookahead != '{') return false;
      lexer->result_symbol = OPEN_RANGE;
      return true;
    } else if (c == 'r' && valid_symbols[RAW_STRING]) {
      return scan_raw_string(lexer);
    } else {
      return false;
    }
  }
}
