use crate::ast::{Document, Node, TableRow};
use crate::config::Config;
use crate::render::{
    fit_table_widths, has_uri_scheme, is_inline_custom_logic, plain_text_of, rewrite_seshao_ref,
    wrap_cell_lines, wrap_lines,
};

const MAX_WIDTH: usize = 70;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SgrState {
    bold: bool,
    italic: bool,
    strike: bool,
    underline: bool,
    fg: Option<(u8, u8, u8)>,
    bg: Option<(u8, u8, u8)>,
    bg_code: bool,
}

fn is_light_rgb((r, g, b): (u8, u8, u8)) -> bool {
    (r as u32) * 299 + (g as u32) * 587 + (b as u32) * 114 > 128_000
}

fn shift_rgb((r, g, b): (u8, u8, u8), delta: i16) -> (u8, u8, u8) {
    let apply = |c: u8| -> u8 { (c as i16 + delta).clamp(0, 255) as u8 };
    (apply(r), apply(g), apply(b))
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
            if let Some(bg) = self.bg {
                let shifted = if is_light_rgb(bg) {
                    shift_rgb(bg, -24)
                } else {
                    shift_rgb(bg, 24)
                };
                codes.push(format!("48;2;{};{};{}", shifted.0, shifted.1, shifted.2));
            } else {
                codes.push("48;5;237".to_string());
            }
        } else if let Some((r, g, b)) = self.bg {
            codes.push(format!("48;2;{r};{g};{b}"));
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

/// Format OSC 11 / 10 sequences to set (or reset via 111 / 110) the terminal's page colors.
pub fn page_osc_colors(bg: Option<(u8, u8, u8)>, fg: Option<(u8, u8, u8)>) -> String {
    let mut out = String::new();
    match bg {
        Some((r, g, b)) => out.push_str(&format!("\x1b]11;#{r:02x}{g:02x}{b:02x}\x07")),
        None => out.push_str("\x1b]111\x07"),
    }
    match fg {
        Some((r, g, b)) => out.push_str(&format!("\x1b]10;#{r:02x}{g:02x}{b:02x}\x07")),
        None => out.push_str("\x1b]110\x07"),
    }
    out
}

/// Format SGR truecolor foreground escape for the page's default foreground color (if set).
pub fn page_base_fg(fg: Option<(u8, u8, u8)>) -> String {
    match fg {
        Some((r, g, b)) => format!("\x1b[38;2;{r};{g};{b}m"),
        None => String::new(),
    }
}

/// Format OSC 111 / 110 + SGR reset sequences to restore terminal defaults on exit.
pub fn reset_osc_colors() -> &'static str {
    "\x1b]111\x07\x1b]110\x07\x1b[0m"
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
    pub page_bg: Option<(u8, u8, u8)>,
    pub page_fg: Option<(u8, u8, u8)>,
}

struct AnsiCtx<'a> {
    cfg: &'a Config,
    base_url: &'a str,
    out: String,
    cur_line: String,
    page_bg: Option<(u8, u8, u8)>,
    base_sgr: SgrState,
    sgr_stack: Vec<SgrState>,
    refs: Vec<(usize, String, String, bool)>,
    deferred_refs: Vec<(usize, String, String, bool)>,
    inline_flush_refs: Vec<(usize, String, String, bool)>,
    notes: Vec<String>,
    skip_first_h1: Option<String>,
    has_output: bool,
    last_was_blank: bool,
}

impl<'a> AnsiCtx<'a> {
    fn cur_sgr(&self) -> SgrState {
        self.sgr_stack
            .last()
            .cloned()
            .unwrap_or_else(|| self.base_sgr.clone())
    }

    fn base_code(&self) -> String {
        self.base_sgr.to_ansi()
    }

    fn apply_sgr(&mut self, buf: &mut String) {
        buf.push_str(&self.cur_sgr().to_ansi());
    }

    fn ensure_blank_line(&mut self) {
        if self.has_output && !self.last_was_blank {
            self.push_line("");
        }
    }

    fn push_line(&mut self, line: &str) {
        self.out.push_str(line);
        self.out.push_str("\x1b[0m\r\n");
        self.has_output = true;
        self.last_was_blank = visible_len(line) == 0;
    }

    fn flush_paragraph(&mut self) {
        if !self.cur_line.is_empty() {
            let raw = std::mem::take(&mut self.cur_line);
            if !raw.trim().is_empty() {
                self.ensure_blank_line();
                for wrapped in wrap_ansi(&raw, MAX_WIDTH, "", "") {
                    self.push_line(&wrapped);
                }
            }
        }
        let inline = std::mem::take(&mut self.inline_flush_refs);
        if !inline.is_empty() {
            let base = self.base_code();
            for (n, uri, _label, is_internal) in inline {
                let display_uri = if is_internal {
                    format!("{}{}", self.base_url.trim_end_matches('/'), uri)
                } else {
                    uri
                };
                let pfx = format!("  {base}[{n}]{base} ");
                let cont = " ".repeat(visible_len(&pfx));
                for (li, line) in wrap_lines(
                    &display_uri,
                    MAX_WIDTH.saturating_sub(visible_len(&pfx)).max(20),
                )
                .iter()
                .enumerate()
                {
                    let p = if li == 0 { &pfx } else { &cont };
                    self.push_line(&format!("{p}{base}{line}"));
                }
            }
        }
    }

    fn add_ref(
        &mut self,
        uri: String,
        label: String,
        is_internal: bool,
        inline: Option<bool>,
    ) -> usize {
        let n = self.refs.len() + 1;
        let entry = (n, uri, label, is_internal);
        self.refs.push(entry.clone());
        if inline == Some(true) {
            self.inline_flush_refs.push(entry);
        } else {
            self.deferred_refs.push(entry);
        }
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
                Node::Foreground { hex, children } => {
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
                Node::Background { hex, children } => {
                    let mut next = self.cur_sgr();
                    if let Some(rgb) = parse_hex_rgb(hex) {
                        next.bg = Some(rgb);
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
                    if next.bg.is_none() {
                        next.bg = self.page_bg;
                    }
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
                    inline,
                    children,
                } => {
                    let text = plain_text_of(children);
                    let label = if text.is_empty() { uri.clone() } else { text };
                    let (target, is_internal) = if *is_seshao {
                        (
                            rewrite_seshao_ref(&self.cfg.seshao_prefix, uri, with.as_deref()),
                            true,
                        )
                    } else if has_uri_scheme(uri) {
                        (uri.clone(), false)
                    } else {
                        let rel = if uri.starts_with('/') {
                            uri.clone()
                        } else {
                            format!("/{uri}")
                        };
                        (rel, true)
                    };
                    let n = self.add_ref(target, label.clone(), is_internal, *inline);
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
                    buf.push_str(&format!("[{n}]"));
                }
                Node::Image { uri, alt, inline } => {
                    let label = if alt.is_empty() {
                        format!("Image: {uri}")
                    } else {
                        format!("Image: {alt}")
                    };
                    let (target, is_internal) = if has_uri_scheme(uri) {
                        (uri.clone(), false)
                    } else {
                        (uri.clone(), true)
                    };
                    let n = self.add_ref(target, label.clone(), is_internal, *inline);
                    buf.push_str(&format!("\x1b[3m[{label}]\x1b[23m[{n}]"));
                }
                Node::Note(ns) => {
                    let n = self.notes.len() + 1;
                    self.notes.push(plain_text_of(ns));
                    buf.push_str(&format!("[^{n}]"));
                }
                Node::LiteralBlock { content, .. } => buf.push_str(content),
                Node::Heading { children: ns, .. }
                | Node::Quote(ns)
                | Node::UnorderedList(ns)
                | Node::OrderedList(ns) => self.render_inline(ns, buf),
                Node::CustomLogic { id, attrs } => {
                    if is_inline_custom_logic(attrs)
                        && let Some(text) = self
                            .cfg
                            .resolve_custom_logic("ansi", id)
                            .or_else(|| self.cfg.resolve_custom_logic("text", id))
                    {
                        self.apply_sgr(buf);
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

        let base = self.base_code();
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
            format!("  {base}╭{}╮{base}", "─".repeat(total))
        } else {
            let dashes = total.saturating_sub(label.chars().count() + 2);
            format!(
                "  {base}╭──{base}\x1b[1m{label}{base}{}╮{base}",
                "─".repeat(dashes)
            )
        };
        self.push_line(&top);

        for raw in lines {
            let mut rest = raw;
            if rest.is_empty() {
                self.push_line(&format!(
                    "  {base}│{base} {} {base}│{base}",
                    " ".repeat(inner)
                ));
                continue;
            }
            while !rest.is_empty() {
                let take = rest
                    .char_indices()
                    .nth(inner)
                    .map(|(idx, _)| idx)
                    .unwrap_or(rest.len());
                let chunk = &rest[..take];
                let pad = inner.saturating_sub(chunk.chars().count());
                self.push_line(&format!(
                    "  {base}│{base} {chunk}{} {base}│{base}",
                    " ".repeat(pad)
                ));
                rest = &rest[take..];
            }
        }
        self.push_line(&format!("  {base}╰{}╯{base}", "─".repeat(total)));
    }

    fn render_table(&mut self, rows: &[TableRow]) {
        if rows.is_empty() {
            return;
        }
        self.flush_paragraph();
        self.ensure_blank_line();

        let base = self.base_code();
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
        let widths = fit_table_widths(&widths, MAX_WIDTH);

        let border = |l: &str, m: &str, r: &str| {
            let mut s = format!("  {base}{l}");
            for (i, w) in widths.iter().enumerate() {
                if i > 0 {
                    s.push_str(m);
                }
                s.push_str(&"─".repeat(*w + 2));
            }
            s.push_str(r);
            s.push_str(&base);
            s
        };

        self.push_line(&border("┌", "┬", "┐"));
        for (is_header, cells) in &text_rows {
            let wrapped: Vec<Vec<String>> = cells
                .iter()
                .enumerate()
                .map(|(i, c)| wrap_cell_lines(c, widths[i]))
                .collect();
            let height = wrapped.iter().map(|w| w.len()).max().unwrap_or(1);
            for line_idx in 0..height {
                let mut line = format!("  {base}│{base}");
                for (i, col_lines) in wrapped.iter().enumerate() {
                    let piece = col_lines.get(line_idx).map(String::as_str).unwrap_or("");
                    let pad = widths[i].saturating_sub(piece.chars().count());
                    if *is_header {
                        line.push_str(&format!(" {base}\x1b[1m{piece}{base}{} {base}│{base}", " ".repeat(pad)));
                    } else {
                        line.push_str(&format!(" {piece}{} {base}│{base}", " ".repeat(pad)));
                    }
                }
                self.push_line(&line);
            }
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

                let base = self.base_code();
                let mut styled = String::new();
                let mut next = self.cur_sgr();
                next.bold = true;
                self.sgr_stack.push(next);
                self.apply_sgr(&mut styled);
                self.render_inline(children, &mut styled);
                self.sgr_stack.pop();
                styled.push_str(&base);

                let wrapped = wrap_ansi(&styled, MAX_WIDTH, "", "");
                let len = wrapped
                    .iter()
                    .map(|l| visible_len(l))
                    .max()
                    .unwrap_or(0)
                    .min(MAX_WIDTH);
                for line in &wrapped {
                    self.push_line(line);
                }
                match (*level).clamp(1, 6) {
                    1 => self.push_line(&format!("{base}{}{base}", "═".repeat(len))),
                    2 => self.push_line(&format!("{base}{}{base}", "─".repeat(len))),
                    _ => {}
                }
                self.push_line("");
            }
            Node::Quote(children) => {
                self.flush_paragraph();
                self.ensure_blank_line();
                let base = self.base_code();
                let mut rendered = String::new();
                let mut next = self.cur_sgr();
                next.italic = true;
                self.sgr_stack.push(next);
                self.apply_sgr(&mut rendered);
                self.render_inline(children, &mut rendered);
                self.sgr_stack.pop();
                rendered.push_str(&base);
                let gutter = format!("  {base}│{base} ");
                for part in rendered.split('\n') {
                    for wrapped in wrap_ansi(part.trim(), MAX_WIDTH, &gutter, &gutter) {
                        self.push_line(&wrapped);
                    }
                }
            }
            Node::Line => {
                self.flush_paragraph();
                self.ensure_blank_line();
                let base = self.base_code();
                self.push_line(&format!(
                    "  {base}{}{base}",
                    "─".repeat(MAX_WIDTH.saturating_sub(4))
                ));
            }
            Node::Foreground { .. }
            | Node::Background { .. }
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
            Node::CustomLogic { id, attrs } => {
                if let Some(text) = self
                    .cfg
                    .resolve_custom_logic("ansi", id)
                    .or_else(|| self.cfg.resolve_custom_logic("text", id))
                {
                    if is_inline_custom_logic(attrs) {
                        let mut line = std::mem::take(&mut self.cur_line);
                        self.apply_sgr(&mut line);
                        line.push_str(text.trim());
                        self.cur_line = line;
                    } else {
                        self.flush_paragraph();
                        let base = self.base_code();
                        self.ensure_blank_line();
                        for line in text.lines() {
                            self.push_line(&format!("  {base}│{base} {line}"));
                        }
                    }
                } else if !is_inline_custom_logic(attrs) {
                    self.flush_paragraph();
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
    let page_bg = doc.page_background.as_deref().and_then(parse_hex_rgb);
    let page_fg = doc.page_foreground.as_deref().and_then(parse_hex_rgb);
    // Apply page foreground via SGR as well as OSC 10 so window dressing (boxes,
    // rules, gutters, headers) respects `(* :foreground ...)` even in terminals that ignore OSC.
    let base_sgr = SgrState {
        fg: page_fg,
        ..SgrState::default()
    };

    let mut ctx = AnsiCtx {
        cfg,
        base_url,
        out: String::new(),
        cur_line: String::new(),
        page_bg,
        base_sgr,
        sgr_stack: Vec::new(),
        refs: Vec::new(),
        deferred_refs: Vec::new(),
        inline_flush_refs: Vec::new(),
        notes: Vec::new(),
        skip_first_h1: title.clone(),
        has_output: false,
        last_was_blank: false,
    };

    if let Some(t) = &title {
        let base = ctx.base_code();
        let mut meta = Vec::new();
        if let Some(a) = doc.metadata.get("author") {
            meta.push(format!("By {}", a.as_str_lossy()));
        }
        if let Some(d) = doc.metadata.get("created-at") {
            meta.push(d.as_str_lossy());
        }
        let inner = MAX_WIDTH - 4;
        ctx.push_line(&format!("{base}╭{}╮{base}", "─".repeat(inner + 2)));
        for line in wrap_cell_lines(t, inner) {
            let pad_t = inner.saturating_sub(line.chars().count());
            ctx.push_line(&format!(
                "{base}│{base} \x1b[1m{line}{base}{} {base}│{base}",
                " ".repeat(pad_t)
            ));
        }
        if !meta.is_empty() {
            let m = meta.join("  ·  ");
            for line in wrap_cell_lines(&m, inner) {
                let pad_m = inner.saturating_sub(line.chars().count());
                ctx.push_line(&format!(
                    "{base}│{base} {line}{base}{} {base}│{base}",
                    " ".repeat(pad_m)
                ));
            }
        }
        ctx.push_line(&format!("{base}╰{}╯{base}", "─".repeat(inner + 2)));
    }

    ctx.render_nodes(&doc.body);
    ctx.flush_paragraph();

    let links: Vec<(usize, String, bool)> = ctx
        .refs
        .iter()
        .map(|(n, uri, _, is_internal)| (*n, uri.clone(), *is_internal))
        .collect();
    let base = ctx.base_code();
    if !ctx.deferred_refs.is_empty() {
        ctx.ensure_blank_line();
        ctx.push_line(&format!("{base}\x1b[1mReferences{base}"));
        ctx.push_line(&format!("{base}──────────{base}"));
        let refs = std::mem::take(&mut ctx.deferred_refs);
        for (n, uri, label, is_internal) in refs {
            let display_uri = if is_internal {
                format!("{}{}", ctx.base_url.trim_end_matches('/'), uri)
            } else {
                uri.clone()
            };
            let pfx = format!("  {base}[{n}]{base} ");
            let cont = " ".repeat(visible_len(&pfx));
            for wrapped in wrap_lines(
                &format!("{label}: {display_uri}"),
                MAX_WIDTH.saturating_sub(visible_len(&pfx)).max(20),
            )
            .iter()
            .enumerate()
            {
                let p = if wrapped.0 == 0 { &pfx } else { &cont };
                ctx.push_line(&format!("{p}{base}{}", wrapped.1));
            }
        }
    }

    if !ctx.notes.is_empty() {
        ctx.ensure_blank_line();
        ctx.push_line(&format!("{base}\x1b[1mNotes{base}"));
        ctx.push_line(&format!("{base}─────{base}"));
        let notes = std::mem::take(&mut ctx.notes);
        for (i, note) in notes.iter().enumerate() {
            let pfx = format!("  {base}[^{}]{base} ", i + 1);
            let cont = " ".repeat(visible_len(&pfx));
            for (li, line) in wrap_lines(note, MAX_WIDTH.saturating_sub(visible_len(&pfx)).max(20))
                .iter()
                .enumerate()
            {
                let p = if li == 0 { &pfx } else { &cont };
                ctx.push_line(&format!("{p}{base}{line}"));
            }
        }
    }

    AnsiPage {
        rendered: ctx.out,
        links,
        page_bg,
        page_fg,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CustomLogicConfig;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[test]
    fn parses_hex_rgb_and_tracks_visible_len() {
        assert_eq!(parse_hex_rgb("83a598"), Some((0x83, 0xa5, 0x98)));
        assert_eq!(parse_hex_rgb("#fff"), Some((255, 255, 255)));
        assert_eq!(visible_len("\x1b[38;2;131;165;152mHello\x1b[0m"), 5);
    }

    #[test]
    fn exposes_page_colors_for_osc_11_without_sgr_el() {
        let doc = Document {
            metadata: BTreeMap::new(),
            page_background: Some("fbf1c7".to_string()),
            page_foreground: Some("3c3836".to_string()),
            page_font: None,
            page_font_size: None,
            body: vec![
                Node::Text("Hello ".to_string()),
                Node::Literal(vec![Node::Text("code".to_string())]),
            ],
        };
        let cfg = Config {
            content_root: PathBuf::from("."),
            http_socket: None,
            https_socket: None,
            gopher_socket: None,
            finger_socket: None,
            spartan_socket: None,
            gemini_socket: None,
            telnet_socket: None,
            ssh_socket: None,
            https_cert: None,
            https_key: None,
            gemini_cert: None,
            gemini_key: None,
            ssh_host_key: None,
            acme_webroot: None,
            site_title: "Test".to_string(),
            site_author: None,
            public_host: None,
            seshao_prefix: "/s".to_string(),
            max_connections: 100,
            max_http_connections: 100,
            max_other_connections: 100,
            max_ssh_connections: 100,
            custom_logic: CustomLogicConfig::default(),
        };
        let page = render_page(&doc, &cfg, "tcp://127.0.0.1:2323");
        assert_eq!(page.page_bg, Some((0xfb, 0xf1, 0xc7)));
        assert_eq!(page.page_fg, Some((0x3c, 0x38, 0x36)));
        assert_eq!(
            page_osc_colors(page.page_bg, page.page_fg),
            "\x1b]11;#fbf1c7\x07\x1b]10;#3c3836\x07"
        );
        assert_eq!(page_osc_colors(None, None), "\x1b]111\x07\x1b]110\x07");
        // No per-line SGR page background fill or EL escape.
        assert!(!page.rendered.contains("48;2;251;241;199"));
        assert!(!page.rendered.contains("\x1b[K"));
        // Inline code on light page bg still uses a subtly darkened tint, not dark-gray 48;5;237.
        assert!(!page.rendered.contains("48;5;237"));
    }

    #[test]
    fn inline_ref_prints_inline_and_window_dressing_uses_page_foreground() {
        let src = r#"
(metadata :-title [Demo])
(* :background (# 000000))
(* :foreground (# fabd2f))
(ref :-seshao [/index] :-inline :true [Go])
"#;
        let doc = crate::eval::eval_document_str(src, crate::eval::Env::new()).unwrap();
        let cfg = Config {
            content_root: std::path::PathBuf::from("."),
            http_socket: None,
            https_socket: None,
            gopher_socket: None,
            finger_socket: None,
            spartan_socket: None,
            gemini_socket: None,
            telnet_socket: None,
            ssh_socket: None,
            https_cert: None,
            https_key: None,
            gemini_cert: None,
            gemini_key: None,
            ssh_host_key: None,
            acme_webroot: None,
            site_title: "Test".to_string(),
            site_author: None,
            public_host: None,
            seshao_prefix: "/s".to_string(),
            max_connections: 100,
            max_http_connections: 100,
            max_other_connections: 100,
            max_ssh_connections: 100,
            custom_logic: CustomLogicConfig::default(),
        };
        let page = render_page(&doc, &cfg, "ssh://127.0.0.1:2222");
        assert!(page.rendered.contains("ssh://127.0.0.1:2222/s/index"));
        assert!(!page.rendered.contains("Go: ssh://"));
        assert!(!page.rendered.contains("References"));
        assert_eq!(page.links.len(), 1);
        // Box border uses page foreground truecolor SGR (#fabd2f = 250;189;47).
        assert!(page.rendered.contains("38;2;250;189;47m╭"));
    }
}
