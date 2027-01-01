# `seshao-lang` Specification (Bare-Minimum v0.1)

This is the minimal contract implemented by `seshao-garbagio`. It captures the design decisions finalized for `seshao-lang` without prescribing backend-specific presentation logic.

## 1. Lexical Syntax

- **Delimiters:** `(` and `)`.
- **Comments:** `@` through the end of the line.
- **Strings:** `[...]`, multiline allowed, with balanced nesting (nested `[` `]` pairs such as `[vec![1, 2]]` require no escaping). Supported escapes: `\[`, `\]`, `\\`, `\n`, `\t`, `\r`. Whitespace inside strings is significant and explicit.
- **Keys:** `:-name` (prefix `:-`). Used for options and metadata entries. Keys always take a following value expression.
- **Explicit symbols:** `:name` (prefix `:`, not `:-`). Represents callable forms, built-in constants, macro/dynamic/rest names, or parameter references.
- **Bare atoms:** Any other contiguous token delimited by whitespace, `(`, `)`, `[`, `]`, or `@` (e.g., `heading`, `#`, `+`, `=`, `1`, `345456`, `2026-12-27`, `dark`). Outside head position, bare atoms are strictly literal data and never resolve parameters, dynamic slots, or macros.
- **Head-position rule:** Immediately after `(`, a bare atom is treated as `:atom`. This is the **only** place the `:` prefix is optional. Example: `(# 345456)` is equivalent to `(:# 345456)`, and `(param)` is equivalent to `(:param)`.
- **Grouping:** `(` followed by `(` is an ordered sequence of form expressions (e.g., `(ul ((text "a") (italic "b")))`).

## 2. Evaluation Model

Evaluation is static macro expansion with no control flow. It produces a core AST tree before any protocol backend renders it.

### `def` (canonical 4-element form)

```lisp
(def :name (:params...) (pre-eval...) (body))
```

1. `params`: zero or more `:`-prefixed parameter names. `:_` marks an intentionally ignored parameter and cannot be referenced. A trailing `:rest :name` captures `0..N` remaining arguments as hygienic thunks that splice flat wherever `:name` is referenced (e.g., `(def :ref (:rest :args) () (foreground (# 8ec07c) (ref :args)))`).
2. `pre-eval`: a group of zero or more local definitions (`def`, `*`, or `clear-namespace`) evaluated in a child scope before `body`.
3. `body`: a single form expression (or grouped expression).
4. **Outer-scope-until-done (lexical macros):** `:name` is not visible inside its own definition. References to `:name` (and other macros) inside `body` resolve lexically from where `def` was defined, preventing self-recursion and mutual-recursion cycles while allowing nested shadowing/wrapping.
5. **Non-eager substitution:** Arguments passed to a user-defined form are not eagerly evaluated beforehand. When `:param` (or `(param)`) is expanded inside `body`, the argument AST is evaluated inside the active extended environment.
6. **Dynamic value slots (`*`):** `(* :name value)` binds a dynamically scoped value for deeper evaluation in the current scope; `(* :name)` reads it from the call-site scope (restored automatically when the scope exits). `:name` is a **literal** `:`-prefixed slot name in a namespace separate from macros and parameters (it is never evaluated as a macro or parameter). Because `*` holds values rather than macros, it cannot create recursion cycles. Top-level `(* :background (# hex))`, `(* :foreground (# hex))`, `(* :font [...])`, and `(* :font-size (+ size))` (in upstream `.seshao`, top-level document scope, or a `:-with` wrapper's `pre-eval`) set the document's page-level defaults; bindings in smaller scopes only affect those subtrees.
7. **`:clear-namespace`:** `(clear-namespace)` clears all user-defined macros for deeper evaluation in the current scope, restoring base built-ins. `(clear-namespace :name ...)` removes only the named `:`-prefixed user macro(s) in the current scope. Neither affects outer or sibling scopes, nor dynamic `*` slots.
8. **Upstream lookup:** Implementations load `.seshao` dotfiles from the configured content root down to the document's parent directory (closer directories override farther ones). Lookup never escapes the content root. Direct protocol requests for `.seshao` dotfiles are allowed and return the raw file text (other dotfiles such as `.git` or `.env` are not exposed).

## 3. Values & Constants

- `(+ <number>)` — numeric value constructor (recommended: base-10 integer or decimal).
- `(# <hex>)` — color value constructor (recommended: 6-digit RGB hex without `#`, e.g., `345456`).
- `(= <date>)` — date value constructor (recommended: ISO-8601 `YYYY-MM-DD` or RFC 3339 timestamp).
- `:true`, `:false` — boolean constants.
- `:newline` — line-break constant equivalent to `[\n]`.
- `:_` — wildcard / ignored parameter placeholder.

## 4. Core Implementation Surface

Built-in forms define parameter shapes only; rendering semantics belong to each protocol backend. Any backend that does not implement a core form **must unwrap it and render its children**. Unknown `:-key` options are preserved or ignored by backends.

| Form | Signature | Notes |
| --- | --- | --- |
| `:metadata` | `(metadata :-key val ...)` | Top-level document metadata key-value pairs. Arbitrary `:-key` entries allowed. Built-in keys: `:-title` (string), `:-created-at` (`=`). |
| `:section` | `(section [:-id "..."] children...)` | Structural grouping; optional anchor ID. |
| `:heading` | `(heading (+ level) content...)` | Heading level (`1`–`6` recommended). |
| `:text` | `(text "..." \| :newline \| children...)` | Explicit text run or newline constant. |
| `:quote` | `(quote children...)` | Block quotation. |
| `:line` | `(line)` | Horizontal rule. |
| `:italic` | `(italic content...)` | Emphasis (`:italic` is the only built-in spelling). |
| `:bold` | `(bold content...)` | Strong emphasis. |
| `:strikethrough` | `(strikethrough content...)` | Deleted/struck text. |
| `:literal` | `(literal content...)` | Inline preformatted/code text. |
| `:literal-block` | `(literal-block [:-lang "..."] content...)` | Multi-line preformatted/code block. |
| `:foreground` | `(foreground (# hex) content...)` | Foreground color wrapper for an element/subtree (unwrapped in non-color protocols). |
| `:background` | `(background (# hex) content...)` | Background color wrapper for an element/subtree (unwrapped in non-color protocols). |
| `:font` | `(font "family" content...)` | Font family wrapper. |
| `:font-size` | `(font-size (+ size) content...)` | Font size wrapper (emitted in `rem` for HTML; unwrapped in plain-text protocols). |
| `:ul` | `(ul item...)` | Unordered list; each direct child is one item. Multi-node items use `(...)` grouping. |
| `:ol` | `(ol item...)` | Ordered list; each direct child is one item. |
| `:table` | `(table row...)` | Table containing `:row` children. |
| `:row` | `(row [:-header :true] cell...)` | Table row; optional `:-header :true`. |
| `:cell` | `(cell content...)` | Table cell. |
| `:ref` | `(ref :-uri [...] \| :-seshao [...] [:-with :name] [:-inline :true\|:false] [children...])` | Link/reference. Specifying both `:-uri` and `:-seshao` is an error. `:-uri` strictly serves the literal file on disk (`404` / error if missing). `:-seshao` targets a virtual document route (mapped under a server-configured prefix such as `/s/`): extensionless (`/foo`) renders in the listener port's native format; `.html`, `.txt`, `.gmi`, and `.gopher` render in that explicit format; `.seshao` returns the literal source file; directories (`[/sub/]`) and unsupported extensions are errors. Optional `:-with :name` (valid only with `:-seshao`) encodes `?with=name` and wraps the destination document in the named 1-argument `def` from its `.seshao` scope. When a document is rendered under an active `:-with :name`, outgoing `:-seshao` links (excluding raw `.seshao` sources) that omit `:-with` inherit `?with=name` if the destination document defines that wrapper; an explicit `:-with` replaces it (single-slot mutual exclusion). Children are arbitrary. `:-inline` is a backend hint. |
| `:image` | `(image :-uri "..." [:-text "..."] [:-inline :true\|:false])` | Image reference with optional alt text (`:-text`). |
| `:note` | `(note content...)` | Footnote/aside. |
| `:custom-logic` | `(custom-logic :id [:-inline :true\|:false] [:-key val ...])` | Extension placeholder replaced by server configuration per protocol. Defaults to block output in HTML unless `:-inline :true` is specified. |
| `:def` | `(def :name (params) (pre-eval) (body))` | Defines a lexical macro form. |
| `:*` | `(* :name) \| (* :name val)` | Reads or dynamically binds a value slot. |
| `:clear-namespace` | `(clear-namespace [:name ...])` | Resets all user bindings (or only the named symbol(s)) for deeper evaluation in the current scope. |

Single-string convenience: a wrapper form with a single text argument may take `[...]` directly (e.g., `(italic [important])`).

## 5. Protocol Notes

- **HTML (HTTP):** `\n` inside text starts a new `<p>`. `:metadata` populates `<title>` and `<meta>` tags. `:-seshao` links are rewritten to HTTP paths; `:-uri` links are emitted verbatim. `:-inline` placement is backend-defined (links render inline in HTML).
- **Gemini / Spartan:** Line-oriented `text/gemini`. Headings clamped to levels 1–3; unsupported inline styles unwrap to plain text; `:ref` and `:image` emit `[n]` inline and `=> url label` lines (at EOF by default, or immediately after the block when `:-inline :true`).
- **Gopher:** RFC 1436 menu (`1`). Text wraps to 70 columns as `i` lines; `:ref` and `:image` emit `[n]` inline and clickable `1`/`h`/`I` menu items.
- **Finger:** Pure plain text. Styles unwrap; `:ref`, `:image`, and `:note` emit numbered entries at EOF.
