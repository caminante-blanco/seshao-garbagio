;;; seshao-ts-mode.el --- Tree-sitter major mode for seshao-lang -*- lexical-binding: t; -*-

;; Copyright (C) 2026
;; Version: 0.1.0
;; Package-Requires: ((emacs "29.1"))
;; Keywords: languages seshao

;;; Commentary:
;; Tree-sitter major mode and Eglot LSP integration for `seshao-lang' (.seshao).
;;
;; Setup example:
;;   (add-to-list 'load-path "/path/to/seshao-garbagio/emacs")
;;   (add-to-list 'treesit-extra-load-path "/path/to/seshao-garbagio/tree-sitter-seshao")
;;   (require 'seshao-ts-mode)

;;; Code:

(require 'treesit)

(defgroup seshao nil
  "Support for seshao-lang markup files."
  :group 'languages)

(defcustom seshao-indent-offset 2
  "Number of spaces for each indentation step in `seshao-ts-mode'."
  :type 'integer
  :safe 'integerp
  :group 'seshao)

(defcustom seshao-lsp-command '("seshao-lsp")
  "Command list used by Eglot to launch the seshao-lang LSP server."
  :type '(repeat string)
  :group 'seshao)

(defvar seshao-ts-mode--syntax-table
  (let ((table (make-syntax-table)))
    ;; `@' starts line comments
    (modify-syntax-entry ?@ "<" table)
    (modify-syntax-entry ?\n ">" table)
    ;; Parens and balanced `[...]' strings
    (modify-syntax-entry ?\( "()" table)
    (modify-syntax-entry ?\) ")(" table)
    (modify-syntax-entry ?\[ "(]" table)
    (modify-syntax-entry ?\] ")[" table)
    (modify-syntax-entry ?\" "." table)
    (modify-syntax-entry ?\\ "\\" table)
    ;; Symbol constituents matching seshao-lang tokens
    (dolist (ch '(?- ?_ ?: ?# ?+ ?= ?. ?/))
      (modify-syntax-entry ch "_" table))
    table)
  "Syntax table for `seshao-ts-mode'.")

(defvar seshao-ts-mode--keywords-re
  "^:?\\(def\\|clear-namespace\\|custom-logic\\)$")

(defvar seshao-ts-mode--font-lock-settings
  (treesit-font-lock-rules
   :language 'seshao
   :feature 'comment
   '((comment) @font-lock-comment-face)

   :language 'seshao
   :feature 'string
   '((escape_sequence) @font-lock-escape-face)

   :language 'seshao
   :feature 'bracket
   '(["(" ")"] @shadow
     (string "[" @shadow "]" @shadow))

   :language 'seshao
   :feature 'keyword
   `((form head: [(atom) (symbol)] @font-lock-keyword-face
           (:match ,seshao-ts-mode--keywords-re @font-lock-keyword-face)))

   :language 'seshao
   :feature 'function
   '((form head: [(atom) (symbol)] @shadow))

   :language 'seshao
   :feature 'property
   '((key) @shadow)

   :language 'seshao
   :feature 'constant
   '((symbol) @shadow))
  "Prose-first tree-sitter font-lock settings for `seshao-ts-mode'.")

(defun seshao-ts-mode--ppss-offset (_node _parent bol)
  "Return indentation offset from `syntax-ppss' when tree-sitter hits ERROR/no-node."
  (let* ((ppss (save-excursion (syntax-ppss bol)))
         (open (nth 1 ppss)))
    (cond
     ((null open) 0)
     ((eq (char-after open) ?\[) 0)
     ((save-excursion (goto-char bol) (looking-at-p ")")) 0)
     (t seshao-indent-offset))))

(defun seshao-ts-mode--ppss-indent-line-anchor (_node _parent bol)
  "Anchor matching the innermost open `(' column indentation, or column 0."
  (let* ((ppss (save-excursion (syntax-ppss bol)))
         (open (nth 1 ppss)))
    (cond
     ((null open) (line-beginning-position))
     ((eq (char-after open) ?\[) bol)
     (t (save-excursion
          (goto-char open)
          (back-to-indentation)
          (point))))))

(defvar seshao-ts-mode--indent-rules
  `((seshao
     (no-node seshao-ts-mode--ppss-indent-line-anchor seshao-ts-mode--ppss-offset)
     ((parent-is "ERROR") seshao-ts-mode--ppss-indent-line-anchor seshao-ts-mode--ppss-offset)
     ((parent-is "source_file") column-0 0)
     ((node-is ")") parent-bol 0)
     ((parent-is "form") parent-bol seshao-indent-offset)
     ((parent-is "group") parent-bol seshao-indent-offset)))
  "Tree-sitter indentation rules for `seshao-ts-mode' with `syntax-ppss' fallback.")

;;;###autoload
(define-derived-mode seshao-ts-mode prog-mode "Seshao"
  "Major mode for editing `seshao-lang' files, powered by tree-sitter."
  :syntax-table seshao-ts-mode--syntax-table
  (unless (treesit-ready-p 'seshao)
    (error "Tree-sitter grammar for `seshao' is not available.  Add tree-sitter-seshao to `treesit-extra-load-path'"))
  (treesit-parser-create 'seshao)
  (setq-local comment-start "@ ")
  (setq-local comment-end "")
  (setq-local comment-start-skip "@+ *")
  (setq-local treesit-font-lock-settings seshao-ts-mode--font-lock-settings)
  (setq-local treesit-font-lock-feature-list
              '((comment string)
                (keyword property constant)
                (function bracket)))
  (setq-local treesit-simple-indent-rules seshao-ts-mode--indent-rules)
  (setq-local treesit-defun-type-regexp "form")
  (setq-local indent-tabs-mode nil)
  (setq-local tab-width seshao-indent-offset)
  (electric-indent-local-mode 1)
  (electric-pair-local-mode 1)
  (when (fboundp 'visual-wrap-prefix-mode)
    (visual-wrap-prefix-mode 1))
  (treesit-major-mode-setup))

;;;###autoload
(add-to-list 'auto-mode-alist '("\\.seshao\\'" . seshao-ts-mode))

(with-eval-after-load 'eglot
  (add-to-list 'eglot-server-programs
               `(seshao-ts-mode . ,seshao-lsp-command)))

(provide 'seshao-ts-mode)
;;; seshao-ts-mode.el ends here
