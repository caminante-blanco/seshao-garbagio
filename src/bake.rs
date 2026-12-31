use crate::ast::{Document, Node, Value};

/// Serialize an expanded `Document` into portable, self-contained `seshao-lang`
/// with zero dependency on upstream `.seshao` dotfiles or `def` macros.
pub fn bake_document(doc: &Document) -> String {
    let mut out = String::new();

    if !doc.metadata.is_empty() {
        out.push_str("(metadata");
        for (k, v) in &doc.metadata {
            out.push_str(&format!("\n  :-{k} {}", format_value(v)));
        }
        out.push_str(")\n\n");
    }

    if let Some(bg) = &doc.page_background {
        out.push_str(&format!("(* :background (# {bg}))\n"));
    }
    if let Some(fg) = &doc.page_foreground {
        out.push_str(&format!("(* :foreground (# {fg}))\n"));
    }
    if let Some(font) = &doc.page_font {
        out.push_str(&format!("(* :font [{}])\n", escape_bracket_str(font)));
    }
    if let Some(size) = &doc.page_font_size {
        out.push_str(&format!("(* :font-size (+ {size}))\n"));
    }
    if doc.page_background.is_some()
        || doc.page_foreground.is_some()
        || doc.page_font.is_some()
        || doc.page_font_size.is_some()
    {
        out.push('\n');
    }

    write_node_slice(&doc.body, &mut out, 0);
    out
}

fn is_inline_node(node: &Node) -> bool {
    matches!(
        node,
        Node::Text(_)
            | Node::Italic(_)
            | Node::Bold(_)
            | Node::Strikethrough(_)
            | Node::Literal(_)
            | Node::Foreground { .. }
            | Node::Background { .. }
            | Node::Font { .. }
            | Node::FontSize { .. }
            | Node::Ref { .. }
            | Node::Image { .. }
            | Node::Note(_)
    )
}

/// Group consecutive inline nodes on the same line (splitting after explicit newlines
/// inside `Node::Text`) to match natural authoring ergonomics.
fn write_node_slice(nodes: &[Node], out: &mut String, depth: usize) {
    let mut at_line_start = true;
    for node in nodes {
        if is_inline_node(node) {
            if at_line_start {
                indent(out, depth);
                at_line_start = false;
            } else {
                out.push(' ');
            }
            write_inline(node, out);
            if let Node::Text(s) = node
                && s.ends_with('\n')
            {
                out.push('\n');
                at_line_start = true;
            }
        } else {
            if !at_line_start {
                out.push('\n');
                at_line_start = true;
            }
            write_node(node, out, depth);
        }
    }
    if !at_line_start {
        out.push('\n');
    }
}

fn format_value(v: &Value) -> String {
    match v {
        Value::Str(s) => format!("[{}]", escape_bracket_str(s)),
        Value::Number(n) => format!("(+ {n})"),
        Value::Color(hex) => format!("(# {hex})"),
        Value::Date(d) => format!("(= {d})"),
        Value::Bool(true) => ":true".to_string(),
        Value::Bool(false) => ":false".to_string(),
        Value::Sym(s) => format!(":{s}"),
    }
}

/// Escape only backslashes and unbalanced `[` / `]` so matched pairs like `vec![1, 2]`
/// remain readable and unescaped inside `[...]`.
fn escape_bracket_str(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    // Mark which `[` and `]` form matched pairs.
    let mut matched = vec![false; chars.len()];
    let mut stack: Vec<usize> = Vec::new();
    for (i, &c) in chars.iter().enumerate() {
        if c == '[' {
            stack.push(i);
        } else if c == ']'
            && let Some(open) = stack.pop()
        {
            matched[open] = true;
            matched[i] = true;
        }
    }

    let mut out = String::with_capacity(s.len());
    for (i, &c) in chars.iter().enumerate() {
        match c {
            '\\' => out.push_str("\\\\"),
            '[' if !matched[i] => out.push_str("\\["),
            ']' if !matched[i] => out.push_str("\\]"),
            other => out.push(other),
        }
    }
    out
}

fn indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

fn write_inline(node: &Node, out: &mut String) {
    match node {
        Node::Text(s) => {
            out.push_str("(text [");
            out.push_str(&escape_bracket_str(s));
            out.push_str("])");
        }
        Node::Group(ns) => {
            out.push('(');
            for (i, n) in ns.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                write_inline(n, out);
            }
            out.push(')');
        }
        Node::Italic(ns) => write_inline_wrap("italic", ns, out),
        Node::Bold(ns) => write_inline_wrap("bold", ns, out),
        Node::Strikethrough(ns) => write_inline_wrap("strikethrough", ns, out),
        Node::Literal(ns) => write_inline_wrap("literal", ns, out),
        Node::Note(ns) => write_inline_wrap("note", ns, out),
        Node::Foreground { hex, children } => {
            out.push_str(&format!("(foreground (# {hex})"));
            for c in children {
                out.push(' ');
                write_inline(c, out);
            }
            out.push(')');
        }
        Node::Background { hex, children } => {
            out.push_str(&format!("(background (# {hex})"));
            for c in children {
                out.push(' ');
                write_inline(c, out);
            }
            out.push(')');
        }
        Node::Font { family, children } => {
            out.push_str(&format!("(font [{}]", escape_bracket_str(family)));
            for c in children {
                out.push(' ');
                write_inline(c, out);
            }
            out.push(')');
        }
        Node::FontSize { size, children } => {
            out.push_str(&format!("(font-size (+ {size})"));
            for c in children {
                out.push(' ');
                write_inline(c, out);
            }
            out.push(')');
        }
        Node::Ref {
            uri,
            is_seshao,
            with,
            inline,
            children,
        } => {
            let key = if *is_seshao { "seshao" } else { "uri" };
            out.push_str(&format!("(ref :-{key} [{}]", escape_bracket_str(uri)));
            if let Some(w) = with {
                out.push_str(&format!(" :-with :{w}"));
            }
            if let Some(b) = inline {
                out.push_str(if *b {
                    " :-inline :true"
                } else {
                    " :-inline :false"
                });
            }
            for c in children {
                out.push(' ');
                write_inline(c, out);
            }
            out.push(')');
        }
        Node::Image { uri, alt, inline } => {
            out.push_str(&format!("(image :-uri [{}]", escape_bracket_str(uri)));
            if !alt.is_empty() {
                out.push_str(&format!(" :-text [{}]", escape_bracket_str(alt)));
            }
            if let Some(b) = inline {
                out.push_str(if *b {
                    " :-inline :true"
                } else {
                    " :-inline :false"
                });
            }
            out.push(')');
        }
        Node::CustomLogic { id, attrs } => {
            out.push_str(&format!("(custom-logic :{id}"));
            for (k, v) in attrs {
                out.push_str(&format!(" :-{k} {}", format_value(v)));
            }
            out.push(')');
        }
        Node::Unknown { name, children } => {
            out.push_str(&format!("({name}"));
            for c in children {
                out.push(' ');
                write_inline(c, out);
            }
            out.push(')');
        }
        // Fallback if a block appears inside an inline position.
        other => {
            let mut tmp = String::new();
            write_node(other, &mut tmp, 0);
            out.push_str(tmp.trim_end());
        }
    }
}

fn write_inline_wrap(name: &str, children: &[Node], out: &mut String) {
    out.push('(');
    out.push_str(name);
    for c in children {
        out.push(' ');
        write_inline(c, out);
    }
    out.push(')');
}

fn write_node(node: &Node, out: &mut String, depth: usize) {
    match node {
        Node::Section { id, children } => {
            indent(out, depth);
            out.push_str("(section");
            if let Some(anchor) = id {
                out.push_str(&format!(" :-id [{}]", escape_bracket_str(anchor)));
            }
            out.push('\n');
            write_node_slice(children, out, depth + 1);
            indent(out, depth);
            out.push_str(")\n");
        }
        Node::Heading { level, children } => {
            indent(out, depth);
            out.push_str(&format!("(heading (+ {level})"));
            for c in children {
                out.push(' ');
                write_inline(c, out);
            }
            out.push_str(")\n");
        }
        Node::Quote(children) => {
            indent(out, depth);
            out.push_str("(quote");
            for c in children {
                out.push(' ');
                write_inline(c, out);
            }
            out.push_str(")\n");
        }
        Node::Line => {
            indent(out, depth);
            out.push_str("(line)\n");
        }
        Node::LiteralBlock { lang, content } => {
            indent(out, depth);
            out.push_str("(literal-block");
            if let Some(l) = lang {
                out.push_str(&format!(" :-lang [{}]", escape_bracket_str(l)));
            }
            out.push_str(&format!(" [{}])\n", escape_bracket_str(content)));
        }
        Node::UnorderedList(items) => {
            indent(out, depth);
            out.push_str("(ul\n");
            for item in items {
                indent(out, depth + 1);
                write_inline(item, out);
                out.push('\n');
            }
            indent(out, depth);
            out.push_str(")\n");
        }
        Node::OrderedList(items) => {
            indent(out, depth);
            out.push_str("(ol\n");
            for item in items {
                indent(out, depth + 1);
                write_inline(item, out);
                out.push('\n');
            }
            indent(out, depth);
            out.push_str(")\n");
        }
        Node::Table(rows) => {
            indent(out, depth);
            out.push_str("(table\n");
            for row in rows {
                indent(out, depth + 1);
                out.push_str("(row");
                if row.header {
                    out.push_str(" :-header :true");
                }
                for cell in &row.cells {
                    out.push_str(" (cell");
                    for c in cell {
                        out.push(' ');
                        write_inline(c, out);
                    }
                    out.push(')');
                }
                out.push_str(")\n");
            }
            indent(out, depth);
            out.push_str(")\n");
        }
        other => {
            indent(out, depth);
            write_inline(other, out);
            out.push('\n');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::{Env, eval_document_str};

    #[test]
    fn bake_round_trips_macros_and_nested_brackets_without_env() {
        let src = r#"
        (def :gruvbox (:input)
          ((def :heading (:level :body) ()
             (heading :level (foreground (# 458588) :body)))
           (def :italic (:body) ()
             (italic (foreground (# d79921) :body))))
          (input))

        (content
          (metadata :-title [Bake Test] :-created-at (= 2026-12-28))
          (gruvbox
            (
              (heading (+ 1) (text [Hello]))
              (text [Normal ])
              (italic [emphasized])
              (literal-block :-lang [rust] [let v = vec![1, 2, 3];])
              (ul
                ((text [Item ]) (bold [one]))
                (ref :-seshao [/coolbeanz] :-inline :true (text [link])))
              (table
                (row :-header :true (cell [A]) (cell [B]))
                (row (cell [1]) (cell [2])))
              (note [a footnote])
              (custom-logic :spotify-now-playing)
            )))
        "#;
        let orig = eval_document_str(src, Env::new()).unwrap();
        let baked = bake_document(&orig);
        assert!(!baked.contains("(def "));
        assert!(!baked.contains("gruvbox"));
        let reparsed = eval_document_str(&baked, Env::new()).unwrap();
        assert_eq!(orig, reparsed);
    }

    #[test]
    fn escape_bracket_str_handles_unbalanced_brackets() {
        assert_eq!(escape_bracket_str("vec![1, 2]"), "vec![1, 2]");
        assert_eq!(escape_bracket_str("oops ] here"), "oops \\] here");
        assert_eq!(escape_bracket_str("open [ only"), "open \\[ only");
    }
}
