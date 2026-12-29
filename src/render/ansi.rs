use crate::ast::{Document, Node, TableRow};
use crate::config::Config;
use crate::render::{plain_text_of, rewrite_seshao_ref, wrap_lines};

const MAX_WIDTH: usize = 78;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SgrState {
    bold: bool,
    italic: bool,
    strike: bool,
    underline: bool,
    fg: Option<(u8, u8, u8)>,
    bg_code: bool,
}

impl SgrState {
    fn to_ansi(&self) -> String {
        let mut codes: Vec<String> = vec!["0".to_string()];
        if self.bold {
            codes.push("1".to_string());
        }
        if self.italic {
            codes.push("3".to_string());
        }
        if self.underline {
            codes.push("4".to_string());
        }
        if self.strike {
            codes.push("9".to_string());
        }
        if let Some((r, g, b)) = self.fg {
            codes.push(format!("38;2;{r};{g};{b}"));
        }
        if self.bg_code {
            codes.push("48;5;237".to_string());
        }
        format!("\x1b[{}m", codes.join(";"))
    }
}

fn parse_hex_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let h = hex.trim_start_matches('#');
    if h.len() == 6 {
        let r = u8::from_str_radix(&h[0..2], 16).ok()?;
        let g = u8::from_str_radix(&h[2..4], 16).ok()?;
        let b = u8::from_str_radix(&h[4..6], 16).ok()?;
        Some((r, g, b))
    } else if h.len() == 3 {
        let r = u8::from_str_radix(&h[0..1], 16).ok()? * 17;
        let g = u8::from_str_radix(&h[1..2], 16).ok()? * 17;
        let b = u8::from_str_radix(&h[2..3], 16).ok()? * 17;
        Some((r, g, b))
    } else {
        None
    }
}

/// Count display columns ignoring ANSI CSI escape sequences.
fn visible_len(s: &str) -> usize {
    let mut len = 0usize;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for ec in chars.by_ref() {
                if ('@'..='~').contains(&ec) {
                    break;
                }
            }
        } else {
            len += 1;
        }
    }
    len
}

pub struct AnsiPage {
    pub rendered: String,
    /// `(link_number, raw_target_path_or_url, is_internal_seshao)`
    pub links: Vec<(usize, String, bool)>,
}

struct AnsiCtx<'a> {
    cfg: &'a Config,
    base_url: &'a str,
    out: String,
    cur_line: String,
    sgr_stack: Vec<SgrState>,
    refs: Vec<(usize, String, String, bool)>,
    notes: Vec<String>,
    skip_first_h1: Option<String>,
    has_output: bool,
}

impl<'a> AnsiCtx<'a> {
    fn cur_sgr(&self) -> SgrState {
        self.sgr_stack.last().cloned().unwrap_or_default()
    }

    fn apply_sgr(&mut self, buf: &mut String) {
        let s = self.cur_sgr();
        if s == SgrState::default() {
            buf.push_str("\x1b[0m");
        } else {
            buf.push_str(&s.to_ansi());
        }
    }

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
        self.out.push_str("\x1b[0m\r\n");
        self.has_output = true;
    }

    fn flush_paragraph(&mut self) {
        if self.cur_line.is_empty() {
            return;
        }
        let raw = std::mem::take(&mut self.cur_line);
        if raw.trim().is_empty() {
            return;
        }
        self.ensure_blank_line();
        for wrapped in wrap_ansi(&raw, MAX_WIDTH, "", "") {
            self.push_line(&wrapped);
        }
    }

    fn add_ref(&mut self, uri: String, label: String, is_internal: bool) -> usize {
        let n = self.refs.len() + 1;
        self.refs.push((n, uri, label, is_internal));
        n
    }

    fn render_nodes(&mut self, nodes: &[Node]) {
        for node in nodes {
            self.render_node(node);
        }
    }

    fn render_inline(&mut self, nodes: &[Node], buf: &mut String) {
        for node in nodes {
            match node {
                Node::Text(t) => buf.push_str(t),
                Node::Group(ns)
                | Node::Section { children: ns, .. }
                // ANSI terminals have no font-family or font-size controls: unwrap cleanly.
                | Node::Font { children: ns, .. }
                | Node::FontSize { children: ns, .. }
                | Node::Unknown { children: ns, .. } => self.render_inline(ns, buf),
                Node::Color { hex, children } => {
                    let mut next = self.cur_sgr();
                    if let Some(rgb) = parse_hex_rgb(hex) {
                        next.fg = Some(rgb);
                    }
                    self.sgr_stack.push(next);
                    self.apply_sgr(buf);
                    self.render_inline(children, buf);
                    self.sgr_stack.pop();
                    self.apply_sgr(buf);
                }
                Node::Bold(ns) => {
                    let mut next = self.cur_sgr();
                    next.bold = true;
                    self.sgr_stack.push(next);
                    self.apply_sgr(buf);
                    self.render_inline(ns, buf);
                    self.sgr_stack.pop();
                    self.apply_sgr(buf);
                }
                Node::Italic(ns) => {
                    let mut next = self.cur_sgr();
                    next.italic = true;
                    self.sgr_stack.push(next);
                    self.apply_sgr(buf);
                    self.render_inline(ns, buf);
                    self.sgr_stack.pop();
                    self.apply_sgr(buf);
                }
                Node::Strikethrough(ns) => {
                    let mut next = self.cur_sgr();
                    next.strike = true;
                    self.sgr_stack.push(next);
                    self.apply_sgr(buf);
                    self.render_inline(ns, buf);
                    self.sgr_stack.pop();
                    self.apply_sgr(buf);
                }
                Node::Literal(ns) => {
                    let mut next = self.cur_sgr();
                    next.bg_code = true;
                    self.sgr_stack.push(next);
                    self.apply_sgr(buf);
                    buf.push(' ');
                    self.render_inline(ns, buf);
                    buf.push(' ');
                    self.sgr_stack.pop();
                    self.apply_sgr(buf);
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
                    let (target, is_internal) = if *is_seshao {
                        (
                            rewrite_seshao_ref(&self.cfg.seshao_prefix, uri, with.as_deref()),
                            true,
                        )
                    } else if uri.contains("://") || uri.starts_with("mailto:") {
                        (uri.clone(), false)
                    } else {
                        let rel = if uri.starts_with('/') {
                            uri.clone()
                        } else {
                            format!("/{uri}")
                        };
                        (rel, true)
                    };
                    let n = self.add_ref(target, label.clone(), is_internal);
                    let mut next = self.cur_sgr();
                    next.underline = true;
                    self.sgr_stack.push(next);
                    self.apply_sgr(buf);
                    if children.is_empty() {
                        buf.push_str(&label);
                    } else {
                        self.render_inline(children, buf);
                    }
                    self.sgr_stack.pop();
                    self.apply_sgr(buf);
                    buf.push_str(&format!("\x1b[2m[{n}]\x1b[22m"));
                }
                Node::Image { uri, alt, .. } => {
                    let label = if alt.is_empty() {
                        format!("Image: {uri}")
                    } else {
                        format!("Image: {alt}")
                    };
                    let (target, is_internal) = if uri.contains("://") {
                        (uri.clone(), false)
                    } else {
                        (uri.clone(), true)
                    };
                    let n = self.add_ref(target, label.clone(), is_internal);
                    buf.push_str(&format!("\x1b[3m[{label}]\x1b[23m\x1b[2m[{n}]\x1b[22m"));
                }
                Node::Note(ns) => {
                    let n = self.notes.len() + 1;
                    self.notes.push(plain_text_of(ns));
                    buf.push_str(&format!("\x1b[2m[^{n}]\x1b[22m"));
                }
                Node::LiteralBlock { content, .. } => buf.push_str(content),
                Node::Heading { children: ns, .. }
                | Node::Quote(ns)
                | Node::UnorderedList(ns)
                | Node::OrderedList(ns) => self.render_inline(ns, buf),
                Node::Line | Node::Table(_) | Node::CustomLogic { .. } => {}
            }
        }
    }

    fn render_code_block(&mut self, lang: Option<&str>, content: &str) {
        self.flush_paragraph();
        self.ensure_blank_line();

        let lines: Vec<&str> = content.lines().collect();
        let label = lang
            .filter(|l| !l.is_empty())
            .map(|l| format!("[ {l} ]"))
            .unwrap_or_default();
        let max_len = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0);
        let min_inner = label.chars().count().saturating_add(4).max(36);
        let inner = max_len.max(min_inner).min(MAX_WIDTH.saturating_sub(6));
        let total = inner + 2;

        let top = if label.is_empty() {
            format!("  \x1b[2m╭{}╮\x1b[0m", "─".repeat(total))
        } else {
            let dashes = total.saturating_sub(label.chars().count() + 2);
            format!("  \x1b[2m╭──\x1b[0m\x1b[1m{label}\x1b[0m\x1b[2m{}╮\x1b[0m", "─".repeat(dashes))
        };
        self.push_line(&top);

        for raw in lines {
            let pad = inner.saturating_sub(raw.chars().count());
            self.push_line(&format!("  \x1b[2m│\x1b[0m {raw}{} \x1b[2m│\x1b[0m", " ".repeat(pad)));
        }
        self.push_line(&format!("  \x1b[2m╰{}╯\x1b[0m", "─".repeat(total)));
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
                let cells = (0..num_cols)
                    .map(|i| r.cells.get(i).map(|c| plain_text_of(c)).unwrap_or_default())
                    .collect();
                (r.header, cells)
            })
            .collect();
        let mut widths = vec![0usize; num_cols];
        for (_, cells) in &text_rows {
            for (i, c) in cells.iter().enumerate() {
                widths[i] = widths[i].max(c.chars().count());
            }
        }

        let border = |l: &str, m: &str, r: &str| {
            let mut s = format!("  \x1b[2m{l}");
            for (i, w) in widths.iter().enumerate() {
                if i > 0 {
                    s.push_str(m);
                }
                s.push_str(&"─".repeat(*w + 2));
            }
            s.push_str(r);
            s.push_str("\x1b[0m");
            s
        };

        self.push_line(&border("┌", "┬", "┐"));
        for (is_header, cells) in &text_rows {
            let mut line = String::from("  \x1b[2m│\x1b[0m");
            for (i, c) in cells.iter().enumerate() {
                let pad = widths[i].saturating_sub(c.chars().count());
                if *is_header {
                    line.push_str(&format!(" \x1b[1m{c}\x1b[0m{} \x1b[2m│\x1b[0m", " ".repeat(pad)));
                } else {
                    line.push_str(&format!(" {c}{} \x1b[2m│\x1b[0m", " ".repeat(pad)));
                }
            }
            self.push_line(&line);
            if *is_header {
                self.push_line(&border("├", "┼", "┤"));
            }
        }
        self.push_line(&border("└", "┴", "┘"));
    }

    fn render_list(&mut self, items: &[Node], ordered: bool) {
        self.flush_paragraph();
        self.ensure_blank_line();
        for (idx, item) in items.iter().enumerate() {
            let marker = if ordered {
                format!("  {}. ", idx + 1)
            } else {
                "  • ".to_string()
            };
            let cont = " ".repeat(marker.chars().count());
            let mut rendered = String::new();
            self.render_inline(std::slice::from_ref(item), &mut rendered);
            for (li, part) in rendered.split('\n').enumerate() {
                let pfx = if li == 0 {
                    marker.as_str()
                } else {
                    cont.as_str()
                };
                for wrapped in wrap_ansi(part.trim(), MAX_WIDTH, pfx, &cont) {
                    self.push_line(&wrapped);
                }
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
                let plain = plain_text_of(children);
                if *level == 1
                    && let Some(banner) = self.skip_first_h1.take()
                    && banner.eq_ignore_ascii_case(plain.trim())
                {
                    return;
                }
                self.skip_first_h1 = None;
                self.ensure_blank_line();

                let mut styled = String::new();
                let mut next = self.cur_sgr();
                next.bold = true;
                self.sgr_stack.push(next);
                self.apply_sgr(&mut styled);
                self.render_inline(children, &mut styled);
                self.sgr_stack.pop();
                styled.push_str("\x1b[0m");

                let len = visible_len(&styled).min(MAX_WIDTH);
                self.push_line(&styled);
                match (*level).clamp(1, 6) {
                    1 => self.push_line(&format!("\x1b[2m{}\x1b[0m", "═".repeat(len))),
                    2 => self.push_line(&format!("\x1b[2m{}\x1b[0m", "─".repeat(len))),
                    _ => {}
                }
                self.push_line("");
            }
            Node::Quote(children) => {
                self.flush_paragraph();
                self.ensure_blank_line();
                let mut rendered = String::new();
                let mut next = self.cur_sgr();
                next.italic = true;
                self.sgr_stack.push(next);
                self.apply_sgr(&mut rendered);
                self.render_inline(children, &mut rendered);
                self.sgr_stack.pop();
                rendered.push_str("\x1b[0m");
                for part in rendered.split('\n') {
                    for wrapped in wrap_ansi(part.trim(), MAX_WIDTH, "  \x1b[2m│\x1b[0m ", "  \x1b[2m│\x1b[0m ") {
                        self.push_line(&wrapped);
                    }
                }
            }
            Node::Line => {
                self.flush_paragraph();
                self.ensure_blank_line();
                self.push_line(&format!("  \x1b[2m{}\x1b[0m", "─".repeat(MAX_WIDTH.saturating_sub(4))));
            }
            Node::Color { .. }
            | Node::Bold(_)
            | Node::Italic(_)
            | Node::Strikethrough(_)
            | Node::Literal(_)
            | Node::Ref { .. }
            | Node::Image { .. }
            | Node::Note(_) => {
                let mut buf = String::new();
                self.render_inline(std::slice::from_ref(node), &mut buf);
                self.cur_line.push_str(&buf);
            }
            // Terminals have no font-family or font-size control: unwrap cleanly.
            Node::Font { children: ns, .. }
            | Node::FontSize { children: ns, .. }
            | Node::Unknown { children: ns, .. } => self.render_nodes(ns),
            Node::LiteralBlock { lang, content } => {
                self.render_code_block(lang.as_deref(), content);
            }
            Node::UnorderedList(items) => self.render_list(items, false),
            Node::OrderedList(items) => self.render_list(items, true),
            Node::Table(rows) => self.render_table(rows),
            Node::CustomLogic { id, .. } => {
                self.flush_paragraph();
                if let Some(text) = self.cfg.resolve_custom_logic("ansi", id)
                    .or_else(|| self.cfg.resolve_custom_logic("text", id))
                {
                    self.ensure_blank_line();
                    for line in text.lines() {
                        self.push_line(&format!("  \x1b[2m│\x1b[0m {line}"));
                    }
                }
            }
        }
    }
}

/// Simple ANSI-aware word wrapper (preserves escape sequences while measuring visible width).
fn wrap_ansi(text: &str, max_width: usize, first_prefix: &str, cont_prefix: &str) -> Vec<String> {
    let mut out = Vec::new();
    let pfx_w = visible_len(first_prefix);
    let cont_w = visible_len(cont_prefix);
    let mut cur = String::new();
    let mut cur_w = 0usize;
    let mut limit = max_width.saturating_sub(pfx_w).max(20);
    let mut is_first = true;

    for word in text.split(' ') {
        let w = visible_len(word);
        if cur.is_empty() {
            cur.push_str(word);
            cur_w = w;
        } else if cur_w + 1 + w <= limit {
            cur.push(' ');
            cur.push_str(word);
            cur_w += 1 + w;
        } else {
            let pfx = if is_first { first_prefix } else { cont_prefix };
            out.push(format!("{pfx}{cur}"));
            cur = word.to_string();
            cur_w = w;
            is_first = false;
            limit = max_width.saturating_sub(cont_w).max(20);
        }
    }
    if !cur.is_empty() {
        let pfx = if is_first { first_prefix } else { cont_prefix };
        out.push(format!("{pfx}{cur}"));
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

pub fn render_document(doc: &Document, cfg: &Config, base_url: &str) -> String {
    render_page(doc, cfg, base_url).rendered
}

pub fn render_page(doc: &Document, cfg: &Config, base_url: &str) -> AnsiPage {
    let title = doc.title();
    let mut ctx = AnsiCtx {
        cfg,
        base_url,
        out: String::new(),
        cur_line: String::new(),
        sgr_stack: Vec::new(),
        refs: Vec::new(),
        notes: Vec::new(),
        skip_first_h1: title.clone(),
        has_output: false,
    };

    if let Some(t) = &title {
        let mut meta = Vec::new();
        if let Some(a) = doc.metadata.get("author") {
            meta.push(format!("By {}", a.as_str_lossy()));
        }
        if let Some(d) = doc.metadata.get("created-at") {
            meta.push(d.as_str_lossy());
        }
        let inner = MAX_WIDTH - 4;
        ctx.push_line(&format!("\x1b[2m╭{}╮\x1b[0m", "─".repeat(inner + 2)));
        let pad_t = inner.saturating_sub(t.chars().count());
        ctx.push_line(&format!(
            "\x1b[2m│\x1b[0m \x1b[1m{t}\x1b[0m{} \x1b[2m│\x1b[0m",
            " ".repeat(pad_t)
        ));
        if !meta.is_empty() {
            let m = meta.join("  ·  ");
            let pad_m = inner.saturating_sub(m.chars().count());
            ctx.push_line(&format!(
                "\x1b[2m│\x1b[0m \x1b[2m{m}\x1b[0m{} \x1b[2m│\x1b[0m",
                " ".repeat(pad_m)
            ));
        }
        ctx.push_line(&format!("\x1b[2m╰{}╯\x1b[0m", "─".repeat(inner + 2)));
    }

    ctx.render_nodes(&doc.body);
    ctx.flush_paragraph();

    let mut links = Vec::new();
    if !ctx.refs.is_empty() {
        ctx.ensure_blank_line();
        ctx.push_line("\x1b[1mReferences\x1b[0m");
        ctx.push_line("\x1b[2m──────────\x1b[0m");
        let refs = std::mem::take(&mut ctx.refs);
        for (n, uri, label, is_internal) in refs {
            let display_uri = if is_internal {
                format!("{}{}", ctx.base_url.trim_end_matches('/'), uri)
            } else {
                uri.clone()
            };
            links.push((n, uri, is_internal));
            let pfx = format!("  \x1b[2m[{n}]\x1b[0m ");
            let cont = " ".repeat(visible_len(&pfx));
            for wrapped in wrap_lines(
                &format!("{label}: {display_uri}"),
                MAX_WIDTH.saturating_sub(visible_len(&pfx)).max(20),
            )
            .iter()
            .enumerate()
            {
                let p = if wrapped.0 == 0 { &pfx } else { &cont };
                ctx.push_line(&format!("{p}{}", wrapped.1));
            }
        }
    }

    if !ctx.notes.is_empty() {
        ctx.ensure_blank_line();
        ctx.push_line("\x1b[1mNotes\x1b[0m");
        ctx.push_line("\x1b[2m─────\x1b[0m");
        let notes = std::mem::take(&mut ctx.notes);
        for (i, note) in notes.iter().enumerate() {
            let pfx = format!("  \x1b[2m[^{}]\x1b[0m ", i + 1);
            let cont = " ".repeat(visible_len(&pfx));
            for (li, line) in wrap_lines(note, MAX_WIDTH.saturating_sub(visible_len(&pfx)).max(20))
                .iter()
                .enumerate()
            {
                let p = if li == 0 { &pfx } else { &cont };
                ctx.push_line(&format!("{p}{line}"));
            }
        }
    }

    AnsiPage {
        rendered: ctx.out,
        links,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_rgb_and_tracks_visible_len() {
        assert_eq!(parse_hex_rgb("83a598"), Some((0x83, 0xa5, 0x98)));
        assert_eq!(parse_hex_rgb("#fff"), Some((255, 255, 255)));
        assert_eq!(visible_len("\x1b[38;2;131;165;152mHello\x1b[0m"), 5);
    }
}
