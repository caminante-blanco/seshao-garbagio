/**
 * @file Tree-sitter grammar for seshao-lang
 * @license MIT
 */

/// <reference types="tree-sitter-cli/dsl" />
// @ts-check

module.exports = grammar({
  name: "seshao",

  extras: ($) => [/\s/, $.comment],

  rules: {
    source_file: ($) => repeat($._expr),

    _expr: ($) =>
      choice(
        $.form,
        $.group,
        $.string,
        $.key,
        $.symbol,
        $.atom,
      ),

    // `(head arg...)` where `head` is an implicit or explicit `:symbol`.
    form: ($) =>
      seq(
        "(",
        field("head", choice($.symbol, $.atom)),
        repeat($._expr),
        ")",
      ),

    // `()` or `((form1 ...) (form2 ...))` grouping sequence.
    group: ($) =>
      choice(
        seq("(", ")"),
        seq("(", repeat1(choice($.form, $.group)), ")"),
      ),

    comment: (_) => token(seq("@", /[^\r\n]*/)),

    // Balanced `[...]` string literal; nested `[` `]` pairs need no escaping.
    // Higher lexical precedence ensures `@` inside `[...]` is string text, not a comment.
    string: ($) =>
      seq(
        "[",
        repeat($._string_content),
        "]",
      ),

    _string_content: ($) =>
      choice(
        $.escape_sequence,
        $._nested_brackets,
        alias(token.immediate(prec(10, /[^\[\]\\]+/)), $.string_text),
      ),

    _nested_brackets: ($) =>
      seq(
        "[",
        repeat($._string_content),
        "]",
      ),

    escape_sequence: (_) => token.immediate(prec(10, /\\[\[\]\\ntr]/)),

    // Key-value option keys: `:-uri`, `:-title`, `:-created-at`, `:-inline`.
    key: (_) => token(/:-[^\s()\[\]@]+/),

    // Explicit symbols/constants: `:true`, `:newline`, `:_`, `:heading`, `:#`, `:+`, `:=`.
    symbol: (_) => token(/:[^-\s()\[\]@][^\s()\[\]@]*/),

    // Bare tokens (head names, constructor args like `1`, `345456`, `2026-12-27`, param names).
    atom: (_) => token(/[^\s()\[\]@:][^\s()\[\]@]*/),
  },
});
