use crate::ast::{Document, Node, TableRow};
use crate::config::Config;
use crate::render::{
    fit_table_widths, has_uri_scheme, is_inline_custom_logic, plain_text_of, rewrite_seshao_ref,
    wrap_cell_lines, wrap_lines,
};

const MAX_WIDTH: usize = 70;

struct FingerCtx<'a> {
    cfg: &'a Config,
    protocol: &'a str,
    base_url: &'a str,
    out: String,
    cur_line: String,
    refs: Vec<(usize, String, String)>,
    notes: Vec<String>,
    skip_first_h1: Option<String>,
    has_output: bool,
}

fn wrap_marker(marker: char, text: &str) -> String {
    let lead_len = text.len() - text.trim_start().len();
    let trail_len = text.len() - text.trim_end().len();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return text.to_string();
    }
    let lead = &text[..lead_len];
    let trail = &text[text.len() - trail_len..];
    format!("{lead}{marker}{trimmed}{marker}{trail}")
}

fn absolutize_uri(base_url: &str, protocol: &str, uri: &str, item_type: Option<char>) -> String {
    if has_uri_scheme(uri) || uri.starts_with('#') {
        return uri.to_string();
    }
    let base = base_url.trim_end_matches('/');
    let rel = if uri.starts_with('/') {
        uri.to_string()
    } else {
        format!("/{uri}")
    };
    if protocol == "gopher" {
        let t = item_type.unwrap_or('0');
        format!("{base}/{t}{rel}")
    } else {
        format!("{base}{rel}")
    }
}

impl<'a> FingerCtx<'a> {
    fn ensure_blank_line(&mut self) {
        if self.has_output && !self.out.ends_with("\r\n\r\n") {
            if !self.out.ends_with("\r\n") {
                self.out.push_str("\r\n");
            }
            self.out.push_str("\r\n");
        }
    }

    fn push_line(&mut self, line: &str) {
        self.out.push_str(line);
        self.out.push_str("\r\n");
        self.has_output = true;
    }

    fn push_wrapped(&mut self, text: &str, first_prefix: &str, cont_prefix: &str) {
        let content_width = MAX_WIDTH.saturating_sub(first_prefix.chars().count()).max(20);
        for (idx, wrapped) in wrap_lines(text, content_width).iter().enumerate() {
            let prefix = if idx == 0 { first_prefix } else { cont_prefix };
            self.push_line(&format!("{prefix}{wrapped}"));
        }
    }

    fn flush_paragraph(&mut self) {
        if self.cur_line.is_empty() {
            return;
        }
        let line = std::mem::take(&mut self.cur_line);
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            self.ensure_blank_line();
            self.push_wrapped(trimmed, "", "");
        }
    }

    fn add_ref(&mut self, uri: String, label: String) -> usize {
        let n = self.refs.len() + 1;
        self.refs.push((n, uri, label));
        n
    }

    fn render_nodes(&mut self, nodes: &[Node]) {
        for node in nodes {
            self.render_node(node);
        }
    }

    fn render_inline_str(&mut self, nodes: &[Node]) -> String {
        let mut s = String::new();
        self.collect_inline(nodes, &mut s);
        s
    }

    fn collect_inline(&mut self, nodes: &[Node], buf: &mut String) {
        for node in nodes {
            match node {
                Node::Text(t) => buf.push_str(t),
                Node::Group(ns)
                | Node::Section { children: ns, .. }
                | Node::Foreground { children: ns, .. }
                | Node::Background { children: ns, .. }
                | Node::Font { children: ns, .. }
                | Node::FontSize { children: ns, .. }
                | Node::Unknown { children: ns, .. } => self.collect_inline(ns, buf),
                Node::Italic(ns) => {
                    let mut inner = String::new();
                    self.collect_inline(ns, &mut inner);
                    buf.push_str(&wrap_marker('/', &inner));
                }
                Node::Bold(ns) => {
                    let mut inner = String::new();
                    self.collect_inline(ns, &mut inner);
                    buf.push_str(&wrap_marker('*', &inner));
                }
                Node::Strikethrough(ns) => {
                    let mut inner = String::new();
                    self.collect_inline(ns, &mut inner);
                    buf.push_str(&wrap_marker('~', &inner));
                }
                Node::Literal(ns) => {
                    let mut inner = String::new();
                    self.collect_inline(ns, &mut inner);
                    buf.push_str(&wrap_marker('`', &inner));
                }
                Node::Ref {
                    uri,
                    is_seshao,
                    with,
                    children,
                    ..
                } => {
                    let text = plain_text_of(children);
                    let label = if text.is_empty() { uri.clone() } else { text };
                    if !children.is_empty() {
                        buf.push_str(&label);
                    }
                    let rewritten = if *is_seshao {
                        let rel = rewrite_seshao_ref(&self.cfg.seshao_prefix, uri, with.as_deref());
                        let path_part = rel.split('?').next().unwrap_or("");
                        let t = if path_part.ends_with(".txt")
                            || path_part.ends_with(".seshao")
                            || path_part.ends_with(".html")
                            || path_part.ends_with(".gmi")
                        {
                            '0'
                        } else {
                            '1'
                        };
                        absolutize_uri(self.base_url, self.protocol, &rel, Some(t))
                    } else {
                        absolutize_uri(self.base_url, self.protocol, uri, Some('0'))
                    };
                    let n = self.add_ref(rewritten, label);
                    buf.push_str(&format!("[{n}]"));
                }
                Node::Image { uri, alt, .. } => {
                    let label = if alt.is_empty() {
                        format!("Image: {uri}")
                    } else {
                        format!("Image: {alt}")
                    };
                    let abs = absolutize_uri(self.base_url, self.protocol, uri, Some('I'));
                    let n = self.add_ref(abs, label.clone());
                    buf.push_str(&format!("[{label}][{n}]"));
                }
                Node::Note(ns) => {
                    let n = self.notes.len() + 1;
                    self.notes.push(plain_text_of(ns));
                    buf.push_str(&format!("[^n{n}]"));
                }
                Node::LiteralBlock { content, .. } => buf.push_str(content),
                Node::Heading { children: ns, .. }
                | Node::Quote(ns)
                | Node::UnorderedList(ns)
                | Node::OrderedList(ns) => self.collect_inline(ns, buf),
                Node::CustomLogic { id, attrs } => {
                    if is_inline_custom_logic(attrs)
                        && let Some(text) = self.cfg.resolve_custom_logic("finger", id)
                    {
                        buf.push_str(text.trim());
                    }
                }
                Node::Line | Node::Table(_) => {}
            }
        }
    }

    fn render_code_block(&mut self, lang: Option<&str>, content: &str) {
        self.flush_paragraph();
        self.ensure_blank_line();

        let inner_lines: Vec<&str> = content.lines().collect();
        let label = lang
            .filter(|l| !l.is_empty())
            .map(|l| format!("[ {l} ]"))
            .unwrap_or_default();

        let max_line = inner_lines
            .iter()
            .map(|l| l.chars().count())
            .max()
            .unwrap_or(0);
        // Keep a comfortable width (<= MAX_WIDTH - 4) while fitting code lines when possible.
        let min_inner = label.chars().count().saturating_add(4).max(36);
        let inner_width = max_line.max(min_inner).min(MAX_WIDTH.saturating_sub(6));
        let total_inner = inner_width + 2; // 1 space padding on each side

        // Top border: /--[ lang ]----------\
        let top = if label.is_empty() {
            format!("  /{}\\", "_".repeat(total_inner))
        } else {
            let dashes = total_inner.saturating_sub(label.chars().count() + 2);
            format!("  /__{label}{}\\", "_".repeat(dashes))
        };
        self.push_line(&top);

        for raw in inner_lines {
            let mut rest = raw;
            if rest.is_empty() {
                self.push_line(&format!("  | {} |", " ".repeat(inner_width)));
                continue;
            }
            while !rest.is_empty() {
                let take = rest
                    .char_indices()
                    .nth(inner_width)
                    .map(|(idx, _)| idx)
                    .unwrap_or(rest.len());
                let chunk = &rest[..take];
                let pad = inner_width.saturating_sub(chunk.chars().count());
                self.push_line(&format!("  | {chunk}{} |", " ".repeat(pad)));
                rest = &rest[take..];
            }
        }

        // Bottom border: \_________________/
        self.push_line(&format!("  \\{}/", "_".repeat(total_inner)));
    }

    fn render_table(&mut self, rows: &[TableRow]) {
        if rows.is_empty() {
            return;
        }
        self.flush_paragraph();
        self.ensure_blank_line();

        let num_cols = rows.iter().map(|r| r.cells.len()).max().unwrap_or(0);
        if num_cols == 0 {
            return;
        }

        let text_rows: Vec<(bool, Vec<String>)> = rows
            .iter()
            .map(|r| {
                let mut cells = Vec::with_capacity(num_cols);
                for i in 0..num_cols {
                    let s = r
                        .cells
                        .get(i)
                        .map(|c| plain_text_of(c))
                        .unwrap_or_default();
                    cells.push(s);
                }
                (r.header, cells)
            })
            .collect();

        let mut widths = vec![0usize; num_cols];
        for (_, cells) in &text_rows {
            for (i, cell) in cells.iter().enumerate() {
                widths[i] = widths[i].max(cell.chars().count());
            }
        }
        let widths = fit_table_widths(&widths, MAX_WIDTH);

        let make_border = |fill: char| -> String {
            let mut b = String::from("  +");
            for w in &widths {
                for _ in 0..(*w + 2) {
                    b.push(fill);
                }
                b.push('+');
            }
            b
        };

        self.push_line(&make_border('-'));
        for (is_header, cells) in &text_rows {
            let wrapped: Vec<Vec<String>> = cells
                .iter()
                .enumerate()
                .map(|(i, c)| wrap_cell_lines(c, widths[i]))
                .collect();
            let height = wrapped.iter().map(|w| w.len()).max().unwrap_or(1);
            for line_idx in 0..height {
                let mut line = String::from("  |");
                for (i, col_lines) in wrapped.iter().enumerate() {
                    let piece = col_lines.get(line_idx).map(String::as_str).unwrap_or("");
                    let pad = widths[i].saturating_sub(piece.chars().count());
                    line.push_str(&format!(" {piece}{} |", " ".repeat(pad)));
                }
                self.push_line(&line);
            }
            if *is_header {
                self.push_line(&make_border('='));
            }
        }
        self.push_line(&make_border('-'));
    }

    fn render_list(&mut self, items: &[Node], ordered: bool) {
        self.flush_paragraph();
        self.ensure_blank_line();
        for (idx, item) in items.iter().enumerate() {
            let marker = if ordered {
                format!("  {}. ", idx + 1)
            } else {
                "  * ".to_string()
            };
            let cont = " ".repeat(marker.chars().count());
            let text = self.render_inline_str(std::slice::from_ref(item));
            for (li, part) in text.split('\n').enumerate() {
                let pfx = if li == 0 {
                    marker.as_str()
                } else {
                    cont.as_str()
                };
                self.push_wrapped(part.trim(), pfx, &cont);
            }
        }
    }

    fn render_node(&mut self, node: &Node) {
        match node {
            Node::Text(s) => {
                for (i, part) in s.split('\n').enumerate() {
                    if i > 0 {
                        self.flush_paragraph();
                    }
                    self.cur_line.push_str(part);
                }
            }
            Node::Group(ns) => self.render_nodes(ns),
            Node::Section { children: ns, .. } => {
                self.flush_paragraph();
                self.ensure_blank_line();
                self.render_nodes(ns);
                self.flush_paragraph();
            }
            Node::Heading { level, children } => {
                self.flush_paragraph();
                let text = plain_text_of(children);
                if *level == 1
                    && let Some(banner_title) = self.skip_first_h1.take()
                    && banner_title.eq_ignore_ascii_case(text.trim())
                {
                    return;
                }
                self.skip_first_h1 = None;
                self.ensure_blank_line();
                match (*level).clamp(1, 6) {
                    1 => {
                        let wrapped = wrap_cell_lines(&text, MAX_WIDTH);
                        let rule_len = wrapped
                            .iter()
                            .map(|l| l.chars().count())
                            .max()
                            .unwrap_or(0)
                            .min(MAX_WIDTH);
                        for line in &wrapped {
                            self.push_line(line);
                        }
                        self.push_line(&"=".repeat(rule_len));
                    }
                    2 => {
                        let wrapped = wrap_cell_lines(&text, MAX_WIDTH);
                        let rule_len = wrapped
                            .iter()
                            .map(|l| l.chars().count())
                            .max()
                            .unwrap_or(0)
                            .min(MAX_WIDTH);
                        for line in &wrapped {
                            self.push_line(line);
                        }
                        self.push_line(&"-".repeat(rule_len));
                    }
                    _ => {
                        self.push_wrapped(&text, ":: ", "   ");
                    }
                }
                self.push_line("");
            }
            Node::Quote(children) => {
                self.flush_paragraph();
                self.ensure_blank_line();
                let text = self.render_inline_str(children);
                for line in text.split('\n') {
                    self.push_wrapped(line.trim(), "  | ", "  | ");
                }
            }
            Node::Line => {
                self.flush_paragraph();
                self.ensure_blank_line();
                self.push_line(&format!("  {}", "- ".repeat(33).trim_end()));
            }
            Node::Italic(ns) => {
                let text = self.render_inline_str(ns);
                self.cur_line.push_str(&wrap_marker('/', &text));
            }
            Node::Bold(ns) => {
                let text = self.render_inline_str(ns);
                self.cur_line.push_str(&wrap_marker('*', &text));
            }
            Node::Strikethrough(ns) => {
                let text = self.render_inline_str(ns);
                self.cur_line.push_str(&wrap_marker('~', &text));
            }
            Node::Literal(ns) => {
                let text = self.render_inline_str(ns);
                self.cur_line.push_str(&wrap_marker('`', &text));
            }
            Node::Foreground { children: ns, .. }
            | Node::Background { children: ns, .. }
            | Node::Font { children: ns, .. }
            | Node::FontSize { children: ns, .. }
            | Node::Unknown { children: ns, .. } => self.render_nodes(ns),
            Node::LiteralBlock { lang, content } => {
                self.render_code_block(lang.as_deref(), content);
            }
            Node::UnorderedList(items) => self.render_list(items, false),
            Node::OrderedList(items) => self.render_list(items, true),
            Node::Table(rows) => self.render_table(rows),
            Node::Ref {
                uri,
                is_seshao,
                with,
                children,
                ..
            } => {
                let text = plain_text_of(children);
                let label = if text.is_empty() { uri.clone() } else { text };
                if !children.is_empty() {
                    self.cur_line.push_str(&label);
                }
                let rewritten = if *is_seshao {
                    let rel = rewrite_seshao_ref(&self.cfg.seshao_prefix, uri, with.as_deref());
                    let path_part = rel.split('?').next().unwrap_or("");
                    let t = if path_part.ends_with(".txt")
                        || path_part.ends_with(".seshao")
                        || path_part.ends_with(".html")
                        || path_part.ends_with(".gmi")
                    {
                        '0'
                    } else {
                        '1'
                    };
                    absolutize_uri(self.base_url, self.protocol, &rel, Some(t))
                } else {
                    absolutize_uri(self.base_url, self.protocol, uri, Some('0'))
                };
                let n = self.add_ref(rewritten, label);
                self.cur_line.push_str(&format!("[{n}]"));
            }
            Node::Image { uri, alt, .. } => {
                let label = if alt.is_empty() {
                    format!("Image: {uri}")
                } else {
                    format!("Image: {alt}")
                };
                let abs = absolutize_uri(self.base_url, self.protocol, uri, Some('I'));
                let n = self.add_ref(abs, label.clone());
                self.cur_line.push_str(&format!("[{label}][{n}]"));
            }
            Node::Note(children) => {
                let n = self.notes.len() + 1;
                self.notes.push(plain_text_of(children));
                self.cur_line.push_str(&format!("[^n{n}]"));
            }
            Node::CustomLogic { id, attrs } => {
                if let Some(text) = self.cfg.resolve_custom_logic("finger", id) {
                    if is_inline_custom_logic(attrs) {
                        self.cur_line.push_str(text.trim());
                    } else {
                        self.flush_paragraph();
                        self.ensure_blank_line();
                        for line in text.lines() {
                            self.push_line(&format!("  | {line}"));
                        }
                    }
                } else if !is_inline_custom_logic(attrs) {
                    self.flush_paragraph();
                }
            }
        }
    }
}

pub fn render_document(doc: &Document, cfg: &Config, protocol: &str, base_url: &str) -> String {
    let title = doc.title();
    let mut ctx = FingerCtx {
        cfg,
        protocol,
        base_url,
        out: String::new(),
        cur_line: String::new(),
        refs: Vec::new(),
        notes: Vec::new(),
        skip_first_h1: title.clone(),
        has_output: false,
    };

    if let Some(t) = &title {
        let mut meta_parts = Vec::new();
        if let Some(author) = doc.metadata.get("author") {
            meta_parts.push(format!("By {}", author.as_str_lossy()));
        }
        if let Some(date) = doc.metadata.get("created-at") {
            meta_parts.push(date.as_str_lossy());
        }
        let inner = MAX_WIDTH - 4;
        ctx.push_line(&format!("/{}\\", "_".repeat(inner + 2)));
        for line in wrap_cell_lines(t, inner) {
            let pad_t = inner.saturating_sub(line.chars().count());
            ctx.push_line(&format!("| {line}{} |", " ".repeat(pad_t)));
        }
        if !meta_parts.is_empty() {
            let meta = meta_parts.join("  |  ");
            for line in wrap_cell_lines(&meta, inner) {
                let pad_m = inner.saturating_sub(line.chars().count());
                ctx.push_line(&format!("| {line}{} |", " ".repeat(pad_m)));
            }
        }
        ctx.push_line(&format!("\\{}/", "_".repeat(inner + 2)));
    }

    ctx.render_nodes(&doc.body);
    ctx.flush_paragraph();

    if !ctx.refs.is_empty() {
        ctx.ensure_blank_line();
        ctx.push_line("[ REFERENCES ]");
        ctx.push_line("--------------");
        let refs = std::mem::take(&mut ctx.refs);
        for (n, uri, label) in refs {
            let prefix = format!("  [{n}] ");
            let cont = " ".repeat(prefix.chars().count());
            ctx.push_wrapped(&format!("{label}: {uri}"), &prefix, &cont);
        }
    }

    if !ctx.notes.is_empty() {
        ctx.ensure_blank_line();
        ctx.push_line("[ NOTES ]");
        ctx.push_line("---------");
        let notes = std::mem::take(&mut ctx.notes);
        for (i, note) in notes.iter().enumerate() {
            let prefix = format!("  [^n{}] ", i + 1);
            let cont = " ".repeat(prefix.chars().count());
            ctx.push_wrapped(note, &prefix, &cont);
        }
    }

    if protocol == "finger" {
        sanitize_finger_ascii(&ctx.out)
    } else {
        strip_control_chars(&ctx.out)
    }
}

/// Strip ANSI CSI/OSC escape sequences and C0/DEL/C1 control chars (preserving \t, \n, \r).
pub fn strip_control_chars(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some(&'[') => {
                    chars.next();
                    for seq_c in chars.by_ref() {
                        if ('@'..='~').contains(&seq_c) {
                            break;
                        }
                    }
                }
                Some(&']') => {
                    chars.next();
                    let mut saw_esc = false;
                    for seq_c in chars.by_ref() {
                        if seq_c == '\x07' || seq_c == '\u{009c}' || (saw_esc && seq_c == '\\') {
                            break;
                        }
                        saw_esc = seq_c == '\x1b';
                    }
                }
                _ => {}
            }
            continue;
        }
        let cp = c as u32;
        if cp <= 0x08
            || cp == 0x0B
            || cp == 0x0C
            || (0x0E..=0x1F).contains(&cp)
            || (0x7F..=0x9F).contains(&cp)
        {
            continue;
        }
        out.push(c);
    }
    out
}

/// Sanitize text for RFC 1288 Finger (strict 7-bit printable ASCII plus \t, \r, \n) so classic
/// `finger` clients never display `M-` / `^` escape artifacts for UTF-8 punctuation.
pub fn sanitize_finger_ascii(s: &str) -> String {
    let clean = strip_control_chars(s);
    let mut out = String::with_capacity(clean.len());
    for c in clean.chars() {
        if c.is_ascii() {
            out.push(c);
            continue;
        }
        match c {
            '\u{00A0}' | '\u{2002}' | '\u{2003}' | '\u{2009}' => out.push(' '),
            '\u{2014}' => out.push_str("--"),
            '\u{2013}' | '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2212}' => out.push('-'),
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{2032}' => out.push('\''),
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{2033}' => out.push('"'),
            '\u{2026}' => out.push_str("..."),
            '\u{00B7}' | '\u{2027}' => out.push('-'),
            '\u{2022}' => out.push('*'),
            '\u{2192}' => out.push_str("->"),
            '\u{2190}' => out.push_str("<-"),
            '\u{2194}' => out.push_str("<->"),
            '\u{21D2}' => out.push_str("=>"),
            '\u{00D7}' => out.push('x'),
            '\u{00F7}' => out.push('/'),
            '\u{00B1}' => out.push_str("+/-"),
            '\u{00A9}' => out.push_str("(c)"),
            '\u{00AE}' => out.push_str("(R)"),
            '\u{2122}' => out.push_str("(TM)"),
            '\u{00B0}' => out.push_str("deg"),
            '\u{00BD}' => out.push_str("1/2"),
            '\u{00BC}' => out.push_str("1/4"),
            '\u{00BE}' => out.push_str("3/4"),
            '\u{21A9}' => out.push_str("<-"),
            _ => out.push('?'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_marker_moves_edge_whitespace_outside() {
        assert_eq!(wrap_marker('*', "Forms: "), "*Forms:* ");
        assert_eq!(wrap_marker('/', " hi "), " /hi/ ");
    }

    #[test]
    fn strip_control_chars_removes_ansi_and_c0() {
        assert_eq!(
            strip_control_chars("hi\x1b[31mred\x1b[0m\x1b]0;title\x07\x00\x07\x7f\u{0085}\t\r\n"),
            "hired\t\r\n"
        );
    }

    #[test]
    fn sanitize_finger_ascii_transliterates_punctuation_and_strips_controls() {
        let input = "Walker White \u{2014} \u{201C}hi\u{201D} \u{00B7} 2026\u{2026}\x1b[31m!\x1b[0m\u{00A0}ok\t\r\n";
        let out = sanitize_finger_ascii(input);
        assert_eq!(out, "Walker White -- \"hi\" - 2026...! ok\t\r\n");
        assert!(out.is_ascii());
    }

    #[test]
    fn absolutize_uri_formats_finger_and_gopher_links() {
        assert_eq!(
            absolutize_uri("finger://127.0.0.1:7979", "finger", "/coolbeanz", Some('1')),
            "finger://127.0.0.1:7979/coolbeanz"
        );
        assert_eq!(
            absolutize_uri("gopher://127.0.0.1:7070", "gopher", "/coolbeanz", Some('1')),
            "gopher://127.0.0.1:7070/1/coolbeanz"
        );
        assert_eq!(
            absolutize_uri(
                "finger://127.0.0.1:7979",
                "finger",
                "https://example.com/",
                Some('0')
            ),
            "https://example.com/"
        );
        assert_eq!(
            absolutize_uri(
                "finger://127.0.0.1:7979",
                "finger",
                "xmpp:walker@walkercwhite.com?message",
                Some('0')
            ),
            "xmpp:walker@walkercwhite.com?message"
        );
    }
}
