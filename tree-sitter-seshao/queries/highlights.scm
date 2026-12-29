; Text-centric highlighting for seshao-lang (prose inside [...] is unstyled)

(comment) @comment

(escape_sequence) @string.escape

; Structural delimiters (keeps nested brackets inside code strings plain)
["(" ")"] @punctuation.bracket
(string "[" @punctuation.bracket "]" @punctuation.bracket)

; Special / keyword forms
(form
  head: [(atom) (symbol)] @keyword
  (#match? @keyword "^:?(def|clear-namespace|custom-logic)$"))

; All other form heads (implicit `:symbol` calls like heading, text, bold, ref, +, #, =, *)
(form
  head: [(atom) (symbol)] @function.call)

; Keyword-argument keys (:-title, :-uri, :-seshao, :-with, ...)
(key) @property

; Explicit symbols & constants (:true, :false, :newline, :_, :dark, :heading-color, ...)
(symbol) @constant
