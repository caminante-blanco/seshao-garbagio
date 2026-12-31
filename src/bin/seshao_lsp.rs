use serde_json::{Value, json};
use seshao_garbagio::eval::{Env, eval_document, load_upstream_env};
use seshao_garbagio::parser::parse_document;
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

struct BuiltinDoc {
    name: &'static str,
    signature: &'static str,
    doc: &'static str,
}

const BUILTINS: &[BuiltinDoc] = &[
    BuiltinDoc {
        name: "metadata",
        signature: "(metadata :-key val ...)",
        doc: "Document metadata key-value pairs. Built-ins: :-title, :-created-at.",
    },
    BuiltinDoc {
        name: "section",
        signature: "(section [:-id \"...\"] children...)",
        doc: "Structural grouping container with optional anchor ID.",
    },
    BuiltinDoc {
        name: "heading",
        signature: "(heading (+ level) content...)",
        doc: "Heading of level 1-6 (clamped to 1-3 in Gemini/Spartan).",
    },
    BuiltinDoc {
        name: "text",
        signature: "(text \"...\" | :newline | children...)",
        doc: "Explicit text run or newline constant.",
    },
    BuiltinDoc {
        name: "quote",
        signature: "(quote children...)",
        doc: "Block quotation.",
    },
    BuiltinDoc {
        name: "line",
        signature: "(line)",
        doc: "Horizontal rule.",
    },
    BuiltinDoc {
        name: "italic",
        signature: "(italic content...)",
        doc: "Emphasis / italic text wrapper.",
    },
    BuiltinDoc {
        name: "bold",
        signature: "(bold content...)",
        doc: "Strong / bold text wrapper.",
    },
    BuiltinDoc {
        name: "strikethrough",
        signature: "(strikethrough content...)",
        doc: "Deleted / struck text wrapper.",
    },
    BuiltinDoc {
        name: "literal",
        signature: "(literal content...)",
        doc: "Inline code / literal text.",
    },
    BuiltinDoc {
        name: "literal-block",
        signature: "(literal-block [:-lang \"...\"] content...)",
        doc: "Preformatted multi-line code block.",
    },
    BuiltinDoc {
        name: "foreground",
        signature: "(foreground (# hex) content...)",
        doc: "Foreground color wrapper for a subtree (unwrapped in non-color protocols). Top-level (* :foreground (# hex)) sets the page foreground.",
    },
    BuiltinDoc {
        name: "background",
        signature: "(background (# hex) content...)",
        doc: "Background color wrapper for a subtree (unwrapped in non-color protocols). Top-level (* :background (# hex)) sets the page background.",
    },
    BuiltinDoc {
        name: "font",
        signature: "(font \"family\" content...)",
        doc: "Font family wrapper for a subtree. Top-level (* :font \"family\") sets the document default font.",
    },
    BuiltinDoc {
        name: "font-size",
        signature: "(font-size (+ size) content...)",
        doc: "Font size wrapper for a subtree (emitted in rem for HTML; unwrapped elsewhere). Top-level (* :font-size (+ size)) sets the document base font size.",
    },
    BuiltinDoc {
        name: "ul",
        signature: "(ul item...)",
        doc: "Unordered list; each direct child is one item.",
    },
    BuiltinDoc {
        name: "ol",
        signature: "(ol item...)",
        doc: "Ordered list; each direct child is one item.",
    },
    BuiltinDoc {
        name: "table",
        signature: "(table (row ...) ...)",
        doc: "Table containing :row children.",
    },
    BuiltinDoc {
        name: "row",
        signature: "(row [:-header :true] (cell ...) ...)",
        doc: "Table row; optional :-header :true.",
    },
    BuiltinDoc {
        name: "cell",
        signature: "(cell content...)",
        doc: "Table cell.",
    },
    BuiltinDoc {
        name: "ref",
        signature: "(ref :-uri [...] | :-seshao [...] [:-with :name] [:-inline :true|:false] [children...])",
        doc: "Link/reference with arbitrary child content. :-seshao always renders (.seshao implied) and may pass :-with :wrapper; :-uri serves the literal file.",
    },
    BuiltinDoc {
        name: "image",
        signature: "(image :-uri \"...\" [:-text \"...\"] [:-inline :true|:false])",
        doc: "Image reference with optional alt text.",
    },
    BuiltinDoc {
        name: "note",
        signature: "(note content...)",
        doc: "Footnote / aside.",
    },
    BuiltinDoc {
        name: "custom-logic",
        signature: "(custom-logic :id [:-key val ...])",
        doc: "Inline extension placeholder resolved by server config.",
    },
    BuiltinDoc {
        name: "def",
        signature: "(def :name (:params... [:rest :args]) (pre-eval...) (body))",
        doc: "Canonical 4-element lexical macro definition. Outer-scope-until-done; non-eager arguments. Requires ':' on macro name and all params. Trailing `:rest :name` captures 0..N extra args as hygienic splicing thunks.",
    },
    BuiltinDoc {
        name: "*",
        signature: "(* :name) | (* :name value)",
        doc: "Dynamically scoped value slot (read with 1 arg, bind for deeper scope with 2 args). `:name` is a literal ':'-prefixed slot name in a separate namespace from macros/params.",
    },
    BuiltinDoc {
        name: "clear-namespace",
        signature: "(clear-namespace [:name ...])",
        doc: "Resets all user macro bindings (or only the named ':'-prefixed macro(s)) for deeper evaluation in the current scope. Does not clear dynamic `*` slots.",
    },
    BuiltinDoc {
        name: "+",
        signature: "(+ number)",
        doc: "Numeric value constructor.",
    },
    BuiltinDoc {
        name: "#",
        signature: "(# hex)",
        doc: "Color hex value constructor (without leading #).",
    },
    BuiltinDoc {
        name: "=",
        signature: "(= date)",
        doc: "Date/timestamp value constructor (ISO-8601 recommended).",
    },
];

const CONSTANTS: &[(&str, &str)] = &[
    ("true", "Boolean true constant."),
    ("false", "Boolean false constant."),
    ("newline", "Newline constant equivalent to \"\\n\"."),
    ("_", "Wildcard / intentionally ignored parameter."),
    ("rest", "Trailing parameter binder in def params capturing 0..N remaining args as hygienic splicing thunks (e.g. (def :ref (:rest :args) () (ref :args)))."),
];

const COMMON_KEYS: &[(&str, &str)] = &[
    ("title", "Document title metadata key."),
    ("created-at", "Document creation date metadata key (use (= YYYY-MM-DD))."),
    ("author", "Author metadata key."),
    ("uri", "Literal resource URI for :ref or :image (never rewritten)."),
    ("seshao", "Internal SESHAO document path for :ref (rewritten per protocol)."),
    ("with", "Optional 1-argument def wrapper name to apply around a :-seshao target document."),
    ("inline", "Placement hint (:true or :false) for :ref or :image."),
    ("text", "Alt/fallback label text for :image or :ref."),
    ("alt", "Alternate label text for :image."),
    ("lang", "Language tag for :literal-block."),
    ("id", "Section anchor ID for :section."),
    ("header", "Marks a table :row as a header row (:true)."),
];

#[derive(Debug, Clone)]
struct DefLocation {
    name: String,
    params: Vec<String>,
    uri: String,
    line: u32,
    col: u32,
    end_col: u32,
}

#[derive(Debug, Clone)]
struct DynamicLocation {
    name: String,
    uri: String,
    line: u32,
    col: u32,
    end_col: u32,
}

#[derive(Debug, Clone)]
struct HeadingSymbol {
    text: String,
    line: u32,
    col: u32,
}

struct Server {
    root_dir: Option<PathBuf>,
    docs: HashMap<String, String>,
}

impl Server {
    fn new() -> Self {
        Self {
            root_dir: None,
            docs: HashMap::new(),
        }
    }

    fn content_root_for(&self, doc_path: &Path) -> PathBuf {
        if let Some(root) = &self.root_dir
            && doc_path.starts_with(root)
        {
            return root.clone();
        }
        // Fallback: walk up while a parent contains `.seshao`.
        let mut best = doc_path.parent().unwrap_or(doc_path).to_path_buf();
        let mut cur = best.clone();
        while let Some(parent) = cur.parent() {
            if parent.join(".seshao").is_file() {
                best = parent.to_path_buf();
            }
            cur = parent.to_path_buf();
        }
        best
    }

    fn compute_diagnostics(&self, uri: &str, text: &str) -> Vec<Value> {
        let mut diags = Vec::new();
        let exprs = match parse_document(text) {
            Ok(e) => e,
            Err(pe) => {
                let line = pe.line.saturating_sub(1) as u32;
                let col = pe.col.saturating_sub(1) as u32;
                diags.push(json!({
                    "range": {
                        "start": { "line": line, "character": col },
                        "end": { "line": line, "character": col + 1 }
                    },
                    "severity": 1,
                    "source": "seshao-lsp",
                    "message": pe.message
                }));
                return diags;
            }
        };

        let env = match uri_to_path(uri) {
            Some(path) => {
                let root = self.content_root_for(&path);
                load_upstream_env(&root, &path).unwrap_or_else(|_| Env::new())
            }
            None => Env::new(),
        };

        if let Err(ee) = eval_document(&exprs, env.clone()) {
            let spans = top_level_spans(text);
            let mut range = json!({
                "start": { "line": 0, "character": 0 },
                "end": { "line": 0, "character": 1 }
            });
            // Find the exact top-level form where evaluation first fails.
            for idx in 0..exprs.len() {
                if eval_document(&exprs[..=idx], env.clone()).is_err() {
                    if let Some(&(sl, sc, el, ec)) = spans.get(idx) {
                        range = json!({
                            "start": { "line": sl, "character": sc },
                            "end": { "line": el, "character": ec }
                        });
                    }
                    break;
                }
            }
            diags.push(json!({
                "range": range,
                "severity": 1,
                "source": "seshao-lsp",
                "message": ee.message
            }));
        }
        diags
    }

    fn collect_defs_for(&self, uri: &str, text: &str) -> Vec<DefLocation> {
        let mut defs = Vec::new();
        if let Some(path) = uri_to_path(uri) {
            let root = self.content_root_for(&path);
            if let Some(parent) = path.parent()
                && let Ok(rel) = parent.strip_prefix(&root)
            {
                let mut cur = root.clone();
                let mut dirs = vec![root];
                for comp in rel.components() {
                    cur.push(comp);
                    dirs.push(cur.clone());
                }
                for dir in dirs {
                    let defs_path = dir.join(".seshao");
                    if defs_path.is_file() {
                        let defs_uri = path_to_uri(&defs_path);
                        if defs_uri != uri
                            && let Ok(src) = fs::read_to_string(&defs_path)
                        {
                            defs.extend(scan_defs(&defs_uri, &src));
                        }
                    }
                }
            }
        }
        defs.extend(scan_defs(uri, text));
        defs
    }

    fn collect_dynamics_for(&self, uri: &str, text: &str) -> Vec<DynamicLocation> {
        let mut dyns = Vec::new();
        if let Some(path) = uri_to_path(uri) {
            let root = self.content_root_for(&path);
            if let Some(parent) = path.parent()
                && let Ok(rel) = parent.strip_prefix(&root)
            {
                let mut cur = root.clone();
                let mut dirs = vec![root];
                for comp in rel.components() {
                    cur.push(comp);
                    dirs.push(cur.clone());
                }
                for dir in dirs {
                    let defs_path = dir.join(".seshao");
                    if defs_path.is_file() {
                        let defs_uri = path_to_uri(&defs_path);
                        if defs_uri != uri
                            && let Ok(src) = fs::read_to_string(&defs_path)
                        {
                            dyns.extend(scan_dynamics(&defs_uri, &src));
                        }
                    }
                }
            }
        }
        dyns.extend(scan_dynamics(uri, text));
        dyns
    }

    fn hover(&self, uri: &str, line: u32, character: u32) -> Value {
        let Some(text) = self.docs.get(uri) else {
            return Value::Null;
        };
        let Some(tok) = token_at(text, line, character) else {
            return Value::Null;
        };
        let clean = tok.strip_prefix(":-").or_else(|| tok.strip_prefix(':')).unwrap_or(&tok);

        if tok.starts_with(":-") {
            if let Some((_, desc)) = COMMON_KEYS.iter().find(|(k, _)| *k == clean) {
                return json!({
                    "contents": {
                        "kind": "markdown",
                        "value": format!("**`:-{clean}`** (key)\n\n{desc}")
                    }
                });
            }
            return json!({
                "contents": {
                    "kind": "markdown",
                    "value": format!("**`:-{clean}`** (custom key-value key)")
                }
            });
        }

        // Check user-defined macros first (closest/last wins).
        let defs = self.collect_defs_for(uri, text);
        if let Some(def) = defs.iter().rev().find(|d| d.name == clean) {
            let params = def.params.join(" ");
            let src = if def.uri == uri {
                "this file".to_string()
            } else {
                def.uri.clone()
            };
            return json!({
                "contents": {
                    "kind": "markdown",
                    "value": format!("```seshao\n(def :{} ({params}) ...)\n```\nDefined in `{src}`:{}.", def.name, def.line + 1)
                }
            });
        }

        if let Some(b) = BUILTINS.iter().find(|b| b.name == clean) {
            return json!({
                "contents": {
                    "kind": "markdown",
                    "value": format!("```seshao\n{}\n```\n{}", b.signature, b.doc)
                }
            });
        }
        let dyns = self.collect_dynamics_for(uri, text);
        if let Some(d) = dyns.iter().rev().find(|d| d.name == clean) {
            let src = if d.uri == uri {
                "this file".to_string()
            } else {
                d.uri.clone()
            };
            return json!({
                "contents": {
                    "kind": "markdown",
                    "value": format!("```seshao\n(* :{} ...)\n```\nDynamic slot bound in `{src}`:{}.", d.name, d.line + 1)
                }
            });
        }
        if let Some((c, desc)) = CONSTANTS.iter().find(|(c, _)| *c == clean) {
            return json!({
                "contents": {
                    "kind": "markdown",
                    "value": format!("**`:{c}`** (constant)\n\n{desc}")
                }
            });
        }
        Value::Null
    }

    fn completion(&self, uri: &str) -> Value {
        let mut items = Vec::new();
        for b in BUILTINS {
            items.push(json!({
                "label": b.name,
                "kind": 3, // Function
                "detail": b.signature,
                "documentation": b.doc
            }));
        }
        for (c, desc) in CONSTANTS {
            items.push(json!({
                "label": format!(":{c}"),
                "kind": 21, // Constant
                "detail": "built-in constant",
                "documentation": desc
            }));
        }
        for (k, desc) in COMMON_KEYS {
            items.push(json!({
                "label": format!(":-{k}"),
                "kind": 10, // Property
                "detail": "key option",
                "documentation": desc
            }));
        }
        if let Some(text) = self.docs.get(uri) {
            let mut seen = std::collections::HashSet::new();
            for d in self.collect_defs_for(uri, text).into_iter().rev() {
                if seen.insert(d.name.clone()) {
                    let params = d.params.join(" ");
                    items.push(json!({
                        "label": d.name,
                        "kind": 3,
                        "detail": format!("macro ({params})"),
                        "documentation": format!("Defined in {}", d.uri)
                    }));
                }
            }
            let mut seen_dyn = std::collections::HashSet::new();
            for d in self.collect_dynamics_for(uri, text).into_iter().rev() {
                if seen_dyn.insert(d.name.clone()) {
                    items.push(json!({
                        "label": format!(":{}", d.name),
                        "kind": 6, // Variable
                        "detail": "dynamic slot (*)",
                        "documentation": format!("Bound in {}:{}", d.uri, d.line + 1)
                    }));
                }
            }
        }
        json!({ "isIncomplete": false, "items": items })
    }

    fn definition(&self, uri: &str, line: u32, character: u32) -> Value {
        let Some(text) = self.docs.get(uri) else {
            return Value::Null;
        };
        let Some(tok) = token_at(text, line, character) else {
            return Value::Null;
        };
        let clean = tok.strip_prefix(':').unwrap_or(&tok);
        let defs = self.collect_defs_for(uri, text);
        if let Some(def) = defs.iter().rev().find(|d| d.name == clean) {
            return json!({
                "uri": def.uri,
                "range": {
                    "start": { "line": def.line, "character": def.col },
                    "end": { "line": def.line, "character": def.end_col }
                }
            });
        }
        let dyns = self.collect_dynamics_for(uri, text);
        let Some(d) = dyns.iter().rev().find(|d| d.name == clean) else {
            return Value::Null;
        };
        json!({
            "uri": d.uri,
            "range": {
                "start": { "line": d.line, "character": d.col },
                "end": { "line": d.line, "character": d.end_col }
            }
        })
    }

    fn document_symbols(&self, uri: &str) -> Value {
        let Some(text) = self.docs.get(uri) else {
            return json!([]);
        };
        let mut syms = Vec::new();
        for d in scan_defs(uri, text) {
            syms.push(json!({
                "name": format!(":{}", d.name),
                "kind": 12, // Function
                "range": {
                    "start": { "line": d.line, "character": d.col },
                    "end": { "line": d.line, "character": d.end_col }
                },
                "selectionRange": {
                    "start": { "line": d.line, "character": d.col },
                    "end": { "line": d.line, "character": d.end_col }
                }
            }));
        }
        for h in scan_headings(text) {
            syms.push(json!({
                "name": h.text,
                "kind": 15, // String / heading
                "range": {
                    "start": { "line": h.line, "character": h.col },
                    "end": { "line": h.line, "character": h.col + 7 }
                },
                "selectionRange": {
                    "start": { "line": h.line, "character": h.col },
                    "end": { "line": h.line, "character": h.col + 7 }
                }
            }));
        }
        json!(syms)
    }
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let raw = uri.strip_prefix("file://")?;
    Some(PathBuf::from(seshao_garbagio::render::percent_decode(raw)))
}

fn path_to_uri(path: &Path) -> String {
    format!("file://{}", path.to_string_lossy())
}

fn token_at(text: &str, target_line: u32, target_col: u32) -> Option<String> {
    let line = text.lines().nth(target_line as usize)?;
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() {
        return None;
    }
    let idx = (target_col as usize).min(chars.len().saturating_sub(1));
    let is_delim = |c: char| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '@');
    if is_delim(chars[idx]) {
        return None;
    }
    let mut start = idx;
    while start > 0 && !is_delim(chars[start - 1]) {
        start -= 1;
    }
    let mut end = idx;
    while end < chars.len() && !is_delim(chars[end]) {
        end += 1;
    }
    Some(chars[start..end].iter().collect())
}

/// Mask balanced `[...]` string literal contents and `@` comments with spaces while keeping line/col offsets intact.
fn mask_strings_and_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut chars = src.chars().peekable();
    let mut str_depth: usize = 0;
    let mut in_comment = false;
    while let Some(c) = chars.next() {
        if in_comment {
            if c == '\n' {
                in_comment = false;
                out.push('\n');
            } else {
                out.push(' ');
            }
        } else if str_depth > 0 {
            if c == '\\' {
                out.push(' ');
                if let Some(esc) = chars.next() {
                    out.push(if esc == '\n' { '\n' } else { ' ' });
                }
            } else if c == '[' {
                str_depth += 1;
                out.push(' ');
            } else if c == ']' {
                str_depth -= 1;
                out.push(' ');
            } else {
                out.push(if c == '\n' { '\n' } else { ' ' });
            }
        } else if c == '@' {
            in_comment = true;
            out.push(' ');
        } else if c == '[' {
            str_depth = 1;
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out
}

fn scan_defs(uri: &str, src: &str) -> Vec<DefLocation> {
    let masked = mask_strings_and_comments(src);
    let mut defs = Vec::new();
    for (line_idx, (orig_line, line)) in src.lines().zip(masked.lines()).enumerate() {
        let mut search_from = 0;
        while let Some(pos) = line[search_from..].find("def") {
            let abs = search_from + pos;
            search_from = abs + "def".len();
            let before = line[..abs].trim_end();
            if !before.ends_with('(') {
                continue;
            }
            let after_tok = &line[search_from..];
            if !after_tok.starts_with(|c: char| c.is_whitespace()) {
                continue;
            }
            let rest = &line[search_from..];
            let trimmed_ws = rest.len() - rest.trim_start().len();
            let after_ws = &rest[trimmed_ws..];
            let name_len = after_ws
                .find(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '@'))
                .unwrap_or(after_ws.len());
            if name_len == 0 {
                continue;
            }
            let raw_name = &after_ws[..name_len];
            let clean_name = raw_name.strip_prefix(':').unwrap_or(raw_name).to_string();
            let col = (search_from + trimmed_ws) as u32;
            let end_col = col + name_len as u32;

            let mut params = Vec::new();
            let orig_after_name = &orig_line[end_col as usize..];
            let after_name = orig_after_name.trim_start();
            if let Some(in_paren) = after_name.strip_prefix('(')
                && let Some(close) = in_paren.find(')')
            {
                for p in in_paren[..close].split_whitespace() {
                    params.push(p.to_string());
                }
            }

            defs.push(DefLocation {
                name: clean_name,
                params,
                uri: uri.to_string(),
                line: line_idx as u32,
                col,
                end_col,
            });
        }
    }
    defs
}

fn scan_dynamics(uri: &str, src: &str) -> Vec<DynamicLocation> {
    let masked = mask_strings_and_comments(src);
    let mut out = Vec::new();
    for (line_idx, (orig_line, line)) in src.lines().zip(masked.lines()).enumerate() {
        let mut search_from = 0;
        while let Some(pos) = line[search_from..].find('*') {
            let abs = search_from + pos;
            search_from = abs + 1;
            let before = line[..abs].trim_end();
            if !before.ends_with('(') {
                continue;
            }
            let after_tok = &line[search_from..];
            if !after_tok.starts_with(|c: char| c.is_whitespace()) {
                continue;
            }
            let trimmed_ws = after_tok.len() - after_tok.trim_start().len();
            let after_ws = &after_tok[trimmed_ws..];
            if !after_ws.starts_with(':') || after_ws.starts_with(":-") {
                continue;
            }
            let name_len = after_ws
                .find(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '@'))
                .unwrap_or(after_ws.len());
            if name_len <= 1 {
                continue;
            }
            let col = (search_from + trimmed_ws) as u32;
            let end_col = col + name_len as u32;
            // Only record binding sites `(* :name value)`, not 1-arg reads `(* :name)`.
            let after_name = orig_line.get(end_col as usize..).unwrap_or("").trim_start();
            if after_name.is_empty() || after_name.starts_with(')') || after_name.starts_with('@') {
                continue;
            }
            let clean_name = after_ws[1..name_len].to_string();
            out.push(DynamicLocation {
                name: clean_name,
                uri: uri.to_string(),
                line: line_idx as u32,
                col,
                end_col,
            });
        }
    }
    out
}

/// Scan source spans `(start_line, start_col, end_line, end_col)` (0-based) for each
/// top-level expression so eval errors highlight the offending form instead of line 0.
fn top_level_spans(src: &str) -> Vec<(u32, u32, u32, u32)> {
    let mut spans = Vec::new();
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut line: u32 = 0;
    let mut col: u32 = 0;

    let advance = |i: &mut usize, line: &mut u32, col: &mut u32, c: char| {
        *i += 1;
        if c == '\n' {
            *line += 1;
            *col = 0;
        } else {
            *col += 1;
        }
    };

    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            advance(&mut i, &mut line, &mut col, c);
            continue;
        }
        if c == '@' {
            while i < chars.len() && chars[i] != '\n' {
                let ch = chars[i];
                advance(&mut i, &mut line, &mut col, ch);
            }
            continue;
        }
        let (sl, sc) = (line, col);
        if c == '(' {
            let mut paren_depth = 0usize;
            let mut bracket_depth = 0usize;
            while i < chars.len() {
                let ch = chars[i];
                if bracket_depth > 0 {
                    if ch == '\\' && i + 1 < chars.len() {
                        advance(&mut i, &mut line, &mut col, ch);
                        let esc = chars[i];
                        advance(&mut i, &mut line, &mut col, esc);
                        continue;
                    }
                    if ch == '[' {
                        bracket_depth += 1;
                    } else if ch == ']' {
                        bracket_depth -= 1;
                    }
                    advance(&mut i, &mut line, &mut col, ch);
                    continue;
                }
                if ch == '@' {
                    while i < chars.len() && chars[i] != '\n' {
                        let ch2 = chars[i];
                        advance(&mut i, &mut line, &mut col, ch2);
                    }
                    continue;
                }
                if ch == '[' {
                    bracket_depth = 1;
                } else if ch == '(' {
                    paren_depth += 1;
                } else if ch == ')' {
                    paren_depth = paren_depth.saturating_sub(1);
                    advance(&mut i, &mut line, &mut col, ch);
                    if paren_depth == 0 {
                        break;
                    }
                    continue;
                }
                advance(&mut i, &mut line, &mut col, ch);
            }
            spans.push((sl, sc, line, col));
        } else if c == '[' {
            let mut bracket_depth = 0usize;
            while i < chars.len() {
                let ch = chars[i];
                if ch == '\\' && i + 1 < chars.len() {
                    advance(&mut i, &mut line, &mut col, ch);
                    let esc = chars[i];
                    advance(&mut i, &mut line, &mut col, esc);
                    continue;
                }
                if ch == '[' {
                    bracket_depth += 1;
                } else if ch == ']' {
                    bracket_depth = bracket_depth.saturating_sub(1);
                    advance(&mut i, &mut line, &mut col, ch);
                    if bracket_depth == 0 {
                        break;
                    }
                    continue;
                }
                advance(&mut i, &mut line, &mut col, ch);
            }
            spans.push((sl, sc, line, col));
        } else {
            while i < chars.len()
                && !chars[i].is_whitespace()
                && !matches!(chars[i], '(' | ')' | '[' | ']' | '@')
            {
                let ch = chars[i];
                advance(&mut i, &mut line, &mut col, ch);
            }
            spans.push((sl, sc, line, col));
        }
    }
    spans
}

fn scan_headings(src: &str) -> Vec<HeadingSymbol> {
    let mut out = Vec::new();
    for (line_idx, line) in src.lines().enumerate() {
        if let Some(pos) = line.find("(heading") {
            let rest = &line[pos + "(heading".len()..];
            if let Some(b1) = rest.find('[')
                && let Some(b2) = rest[b1 + 1..].find(']')
            {
                out.push(HeadingSymbol {
                    text: rest[b1 + 1..b1 + 1 + b2].to_string(),
                    line: line_idx as u32,
                    col: (pos + 1) as u32,
                });
            }
        }
    }
    out
}

fn read_message<R: BufRead + Read>(reader: &mut R) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some(v) = trimmed.strip_prefix("Content-Length:") {
            content_length = v.trim().parse::<usize>().ok();
        }
    }
    let Some(len) = content_length else {
        return Ok(None);
    };
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let msg: Value = serde_json::from_slice(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(msg))
}

fn write_message<W: Write>(writer: &mut W, msg: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(msg)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

/// Source-preserving S-expression formatter for `seshao-lang`.
///
/// Preserves:
/// - Natural inline runs such as `(text [a ]) (italic [b])` on one line.
/// - Multiline `[...]` string contents verbatim (including nested brackets).
/// - `@` line comments and trailing comments.
/// - Normalizes leading indentation by paren depth, single spaces between tokens
///   outside strings, and trims trailing whitespace / excess blank lines.
fn format_seshao(src: &str, tab_size: usize, insert_spaces: bool) -> String {
    let unit = if insert_spaces {
        " ".repeat(tab_size.max(1))
    } else {
        "\t".to_string()
    };

    let mut out = String::with_capacity(src.len() + 16);
    let mut chars = src.chars().peekable();
    let mut depth: usize = 0;
    let mut str_depth: usize = 0;
    let mut at_bol = true;
    let mut pending_space = false;
    let mut prev_char: Option<char> = None;
    let mut consecutive_blank_lines: usize = 0;

    let emit_indent = |buf: &mut String, d: usize, u: &str| {
        for _ in 0..d {
            buf.push_str(u);
        }
    };

    while let Some(c) = chars.next() {
        // Inside a balanced `[...]` string: preserve contents verbatim.
        if str_depth > 0 {
            match c {
                '\\' => {
                    out.push('\\');
                    if let Some(esc) = chars.next() {
                        out.push(esc);
                        prev_char = Some(esc);
                    }
                }
                '[' => {
                    str_depth += 1;
                    out.push('[');
                    prev_char = Some('[');
                }
                ']' => {
                    str_depth -= 1;
                    out.push(']');
                    prev_char = Some(']');
                }
                other => {
                    out.push(other);
                    prev_char = Some(other);
                }
            }
            at_bol = c == '\n';
            pending_space = false;
            continue;
        }

        // Line comment (`@` through end of line): keep intact.
        if c == '@' {
            if at_bol {
                emit_indent(&mut out, depth, &unit);
                at_bol = false;
            } else if pending_space {
                out.push(' ');
            }
            pending_space = false;
            out.push('@');
            while let Some(&nc) = chars.peek() {
                if nc == '\n' {
                    break;
                }
                out.push(chars.next().unwrap());
            }
            // Trim trailing spaces on comment line.
            while out.ends_with([' ', '\t', '\r']) {
                out.pop();
            }
            consecutive_blank_lines = 0;
            prev_char = Some('@');
            continue;
        }

        match c {
            '\r' => {}
            '\n' => {
                // Trim trailing spaces before newline.
                while out.ends_with([' ', '\t']) {
                    out.pop();
                }
                if at_bol {
                    consecutive_blank_lines += 1;
                    if consecutive_blank_lines <= 1 && !out.is_empty() {
                        out.push('\n');
                    }
                } else {
                    out.push('\n');
                    consecutive_blank_lines = 0;
                }
                at_bol = true;
                pending_space = false;
                prev_char = Some('\n');
            }
            ' ' | '\t' => {
                if !at_bol && prev_char != Some('(') {
                    pending_space = true;
                }
            }
            '(' => {
                consecutive_blank_lines = 0;
                if at_bol {
                    emit_indent(&mut out, depth, &unit);
                    at_bol = false;
                } else if pending_space {
                    out.push(' ');
                }
                pending_space = false;
                out.push('(');
                depth += 1;
                prev_char = Some('(');
            }
            ')' => {
                consecutive_blank_lines = 0;
                depth = depth.saturating_sub(1);
                if at_bol {
                    emit_indent(&mut out, depth, &unit);
                    at_bol = false;
                }
                pending_space = false;
                out.push(')');
                prev_char = Some(')');
            }
            '[' => {
                consecutive_blank_lines = 0;
                if at_bol {
                    emit_indent(&mut out, depth, &unit);
                    at_bol = false;
                } else if pending_space {
                    out.push(' ');
                }
                pending_space = false;
                out.push('[');
                str_depth = 1;
                prev_char = Some('[');
            }
            other => {
                consecutive_blank_lines = 0;
                if at_bol {
                    emit_indent(&mut out, depth, &unit);
                    at_bol = false;
                } else if pending_space {
                    out.push(' ');
                }
                pending_space = false;
                out.push(other);
                prev_char = Some(other);
            }
        }
    }

    while out.ends_with([' ', '\t', '\r', '\n']) {
        out.pop();
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatter_preserves_inline_runs_and_multiline_strings() {
        let input = "\
(content
(metadata :-title   [Demo] )
(text [hello ]) (italic [world])
(italic
[line 1
    indented line 2
vec![1, 2]])
  @ trailing comment
(heading (+ 1)   (text [Hi]))
)";
        let expected = "\
(content
  (metadata :-title [Demo])
  (text [hello ]) (italic [world])
  (italic
    [line 1
    indented line 2
vec![1, 2]])
  @ trailing comment
  (heading (+ 1) (text [Hi]))
)
";
        assert_eq!(format_seshao(input, 2, true), expected);
    }

    #[test]
    fn formatter_is_idempotent() {
        let src = "(content\n  (text [a ]) (italic [b])\n  (ul\n    (text [item])))\n";
        let once = format_seshao(src, 2, true);
        let twice = format_seshao(&once, 2, true);
        assert_eq!(once, twice);
    }

    #[test]
    fn eval_diagnostics_highlight_offending_top_level_form() {
        let src = "\
(* :dark-background-color (# 000000))
(* :dark-foreground-color (# fabd2f))

(* :font [\"Monaspace Xenon\", ui-monospace, monospace])

(def :dark-mode (:input)
  (* :background (:dark-background-color)))
";
        let state = Server::new();
        let diags = state.compute_diagnostics("file:///tmp/test.seshao", src);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0]["range"]["start"]["line"], 5);
        assert_eq!(diags[0]["range"]["start"]["character"], 0);
        assert_eq!(diags[0]["range"]["end"]["line"], 6);
    }

    #[test]
    fn dynamic_slots_support_completion_hover_and_definition() {
        let src = "\
(* :dark-background-color (# 000000))
(* :dark-foreground-color (# fabd2f))
(* :foreground (* :dark-foreground-color))
";
        let mut state = Server::new();
        let uri = "file:///tmp/dyn_test.seshao";
        state.docs.insert(uri.to_string(), src.to_string());

        let comp = state.completion(uri);
        let items = comp["items"].as_array().unwrap();
        assert!(items.iter().any(|it| it["label"] == ":dark-foreground-color"));
        assert!(items.iter().any(|it| it["label"] == ":dark-background-color"));

        let hover = state.hover(uri, 2, 22);
        assert!(hover["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("(* :dark-foreground-color ...)"));

        let def = state.definition(uri, 2, 22);
        assert_eq!(def["range"]["start"]["line"], 1);
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    let mut server = Server::new();
    let mut shutdown_requested = false;

    while let Some(msg) = read_message(&mut reader)? {
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let id = msg.get("id").cloned();

        match method {
            "initialize" => {
                if let Some(root_uri) = msg
                    .pointer("/params/rootUri")
                    .and_then(Value::as_str)
                {
                    server.root_dir = uri_to_path(root_uri);
                } else if let Some(root_path) = msg
                    .pointer("/params/rootPath")
                    .and_then(Value::as_str)
                {
                    server.root_dir = Some(PathBuf::from(root_path));
                }

                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "capabilities": {
                            "textDocumentSync": {
                                "openClose": true,
                                "change": 1,
                                "save": true
                            },
                            "hoverProvider": true,
                            "completionProvider": {
                                "triggerCharacters": [":", "-", "("]
                            },
                            "definitionProvider": true,
                            "documentSymbolProvider": true,
                            "documentFormattingProvider": true
                        },
                        "serverInfo": {
                            "name": "seshao-lsp",
                            "version": "0.1.0"
                        }
                    }
                });
                write_message(&mut writer, &resp)?;
            }
            "initialized" => {}
            "shutdown" => {
                shutdown_requested = true;
                let resp = json!({ "jsonrpc": "2.0", "id": id, "result": null });
                write_message(&mut writer, &resp)?;
            }
            "exit" => {
                std::process::exit(if shutdown_requested { 0 } else { 1 });
            }
            "textDocument/didOpen" => {
                if let (Some(uri), Some(text)) = (
                    msg.pointer("/params/textDocument/uri").and_then(Value::as_str),
                    msg.pointer("/params/textDocument/text").and_then(Value::as_str),
                ) {
                    server.docs.insert(uri.to_string(), text.to_string());
                    let diags = server.compute_diagnostics(uri, text);
                    write_message(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "textDocument/publishDiagnostics",
                            "params": { "uri": uri, "diagnostics": diags }
                        }),
                    )?;
                }
            }
            "textDocument/didChange" => {
                if let (Some(uri), Some(text)) = (
                    msg.pointer("/params/textDocument/uri").and_then(Value::as_str),
                    msg.pointer("/params/contentChanges/0/text").and_then(Value::as_str),
                ) {
                    server.docs.insert(uri.to_string(), text.to_string());
                    let diags = server.compute_diagnostics(uri, text);
                    write_message(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "textDocument/publishDiagnostics",
                            "params": { "uri": uri, "diagnostics": diags }
                        }),
                    )?;
                }
            }
            "textDocument/didSave" => {
                if let Some(uri) = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    && uri.ends_with("/.seshao")
                    && let Some(dot_dir) = uri_to_path(uri).and_then(|p| p.parent().map(|d| d.to_path_buf()))
                {
                    let targets: Vec<(String, String)> = server
                        .docs
                        .iter()
                        .filter(|(other_uri, _)| {
                            *other_uri != uri
                                && uri_to_path(other_uri)
                                    .is_some_and(|p| p.starts_with(&dot_dir))
                        })
                        .map(|(u, t)| (u.clone(), t.clone()))
                        .collect();
                    for (other_uri, other_text) in targets {
                        let diags = server.compute_diagnostics(&other_uri, &other_text);
                        write_message(
                            &mut writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "textDocument/publishDiagnostics",
                                "params": { "uri": other_uri, "diagnostics": diags }
                            }),
                        )?;
                    }
                }
            }
            "textDocument/didClose" => {
                if let Some(uri) = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                {
                    server.docs.remove(uri);
                }
            }
            "textDocument/hover" => {
                let uri = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let line = msg
                    .pointer("/params/position/line")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let ch = msg
                    .pointer("/params/position/character")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let result = server.hover(uri, line, ch);
                write_message(
                    &mut writer,
                    &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                )?;
            }
            "textDocument/completion" => {
                let uri = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let result = server.completion(uri);
                write_message(
                    &mut writer,
                    &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                )?;
            }
            "textDocument/definition" => {
                let uri = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let line = msg
                    .pointer("/params/position/line")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let ch = msg
                    .pointer("/params/position/character")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let result = server.definition(uri, line, ch);
                write_message(
                    &mut writer,
                    &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                )?;
            }
            "textDocument/documentSymbol" => {
                let uri = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let result = server.document_symbols(uri);
                write_message(
                    &mut writer,
                    &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                )?;
            }
            "textDocument/formatting" => {
                let uri = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let tab_size = msg
                    .pointer("/params/options/tabSize")
                    .and_then(Value::as_u64)
                    .unwrap_or(2) as usize;
                let insert_spaces = msg
                    .pointer("/params/options/insertSpaces")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let result = match server.docs.get(uri) {
                    Some(text) => {
                        let formatted = format_seshao(text, tab_size, insert_spaces);
                        if formatted == *text {
                            json!([])
                        } else {
                            let line_count = text.lines().count() as u32;
                            let last_len = text
                                .lines()
                                .last()
                                .map(|l| l.encode_utf16().count() as u32)
                                .unwrap_or(0);
                            let end_line = if text.ends_with('\n') {
                                line_count
                            } else {
                                line_count.saturating_sub(1)
                            };
                            let end_char = if text.ends_with('\n') { 0 } else { last_len };
                            json!([{
                                "range": {
                                    "start": { "line": 0, "character": 0 },
                                    "end": { "line": end_line, "character": end_char }
                                },
                                "newText": formatted
                            }])
                        }
                    }
                    None => json!([]),
                };
                write_message(
                    &mut writer,
                    &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                )?;
            }
            _ => {
                if let Some(id) = id {
                    write_message(
                        &mut writer,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": null }),
                    )?;
                }
            }
        }
    }

    Ok(())
}
