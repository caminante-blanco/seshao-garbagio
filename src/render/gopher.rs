use crate::ast::{Document, Node, TableRow};
use crate::config::Config;
use crate::render::{
    fit_table_widths, has_uri_scheme, is_inline_custom_logic, plain_text_of, rewrite_dir_seshao,
    rewrite_seshao_ref, wrap_cell_lines, wrap_lines,
};

const MAX_WIDTH: usize = 70;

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

#[derive(Clone)]
struct GopherLink {
    num: usize,
    item_type: char,
    label: String,
    selector: String,
}

struct GopherCtx<'a> {
    cfg: &'a Config,
    host: &'a str,
    port: u16,
    out: String,
    cur_line: String,
    refs: Vec<GopherLink>,
    deferred_refs: Vec<GopherLink>,
    inline_flush_refs: Vec<GopherLink>,
    notes: Vec<String>,
    skip_first_h1: Option<String>,
    has_output: bool,
    last_was_blank: bool,
}

impl<'a> GopherCtx<'a> {
    fn info_line(&mut self, text: &str) {
        let safe = text.replace(['\t', '\r', '\n'], " ");
        self.out
            .push_str(&format!("i{safe}\t\t{}\t{}\r\n", self.host, self.port));
        self.has_output = true;
        self.last_was_blank = safe.is_empty();
    }

    fn item_line(&mut self, item_type: char, label: &str, selector: &str) {
        let safe_label = label.replace(['\t', '\r', '\n'], " ");
        let safe_sel = selector.replace(['\t', '\r', '\n'], " ");
        self.out.push_str(&format!(
            "{item_type}{safe_label}\t{safe_sel}\t{}\t{}\r\n",
            self.host, self.port
        ));
        self.has_output = true;
        self.last_was_blank = false;
    }

    fn ensure_blank_line(&mut self) {
        if self.has_output && !self.last_was_blank {
            self.info_line("");
        }
    }

    fn push_wrapped(&mut self, text: &str, first_prefix: &str, cont_prefix: &str) {
        let content_width = MAX_WIDTH.saturating_sub(first_prefix.chars().count()).max(20);
        for (idx, wrapped) in wrap_lines(text, content_width).iter().enumerate() {
            let prefix = if idx == 0 { first_prefix } else { cont_prefix };
            self.info_line(&format!("{prefix}{wrapped}"));
        }
    }

    fn emit_gopher_link(&mut self, link: &GopherLink) {
        self.item_line(
            link.item_type,
            &format!("[{}] {}", link.num, link.label),
            &link.selector,
        );
    }

    fn flush_inline_refs(&mut self) {
        let inline = std::mem::take(&mut self.inline_flush_refs);
        for link in &inline {
            self.emit_gopher_link(link);
        }
    }

    fn flush_paragraph(&mut self) {
        if !self.cur_line.is_empty() {
            let line = std::mem::take(&mut self.cur_line);
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                self.ensure_blank_line();
                self.push_wrapped(trimmed, "", "");
            }
        }
        self.flush_inline_refs();
    }

    fn add_link(&mut self, item_type: char, label: String, selector: String, inline: Option<bool>) -> usize {
        let num = self.refs.len() + 1;
        let entry = GopherLink {
            num,
            item_type,
            label,
            selector,
        };
        self.refs.push(entry.clone());
        if inline == Some(true) {
            self.inline_flush_refs.push(entry);
        } else {
            self.deferred_refs.push(entry);
        }
        num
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
                Node::Text(s) => buf.push_str(s),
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
                    inline,
                    children,
                } => {
                    let text = plain_text_of(children);
                    let label = if text.is_empty() { uri.clone() } else { text };
                    if !children.is_empty() {
                        buf.push_str(&label);
                    }
                    let (item_type, selector) = if *is_seshao {
                        let sel = rewrite_seshao_ref(&self.cfg.seshao_prefix, uri, with.as_deref());
                        let path_part = sel.split('?').next().unwrap_or("");
                        let t = if path_part.ends_with(".txt")
                            || path_part.ends_with(".seshao")
                            || path_part.ends_with(".html")
                            || path_part.ends_with(".gmi")
                        {
                            '0'
                        } else {
                            '1'
                        };
                        (t, sel)
                    } else if has_uri_scheme(uri) {
                        ('h', format!("URL:{uri}"))
                    } else {
                        ('0', uri.clone())
                    };
                    let n = self.add_link(item_type, label, selector, *inline);
                    buf.push_str(&format!("[{n}]"));
                }
                Node::Image { uri, alt, inline } => {
                    let label = if alt.is_empty() {
                        format!("Image: {uri}")
                    } else {
                        format!("Image: {alt}")
                    };
                    let is_ext = has_uri_scheme(uri);
                    let selector = if is_ext {
                        format!("URL:{uri}")
                    } else {
                        uri.clone()
                    };
                    let item_type = if is_ext { 'h' } else { 'I' };
                    let n = self.add_link(item_type, label.clone(), selector, *inline);
                    buf.push_str(&format!("[{label}][{n}]"));
                }
                Node::Note(children) => {
                    let n = self.notes.len() + 1;
                    self.notes.push(plain_text_of(children));
                    buf.push_str(&format!("[^n{n}]"));
                }
                Node::LiteralBlock { content, .. } => buf.push_str(content),
                Node::Heading { children: ns, .. }
                | Node::Quote(ns)
                | Node::UnorderedList(ns)
                | Node::OrderedList(ns) => self.collect_inline(ns, buf),
                Node::CustomLogic { id, attrs } => {
                    if is_inline_custom_logic(attrs)
                        && let Some(text) = self.cfg.resolve_custom_logic("gopher", id)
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
        let min_inner = label.chars().count().saturating_add(4).max(36);
        let inner_width = max_line.max(min_inner).min(MAX_WIDTH.saturating_sub(6));
        let total_inner = inner_width + 2;

        let top = if label.is_empty() {
            format!("  /{}\\", "_".repeat(total_inner))
        } else {
            let dashes = total_inner.saturating_sub(label.chars().count() + 2);
            format!("  /__{label}{}\\", "_".repeat(dashes))
        };
        self.info_line(&top);

        for raw in inner_lines {
            let mut rest = raw;
            if rest.is_empty() {
                self.info_line(&format!("  | {} |", " ".repeat(inner_width)));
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
                self.info_line(&format!("  | {chunk}{} |", " ".repeat(pad)));
                rest = &rest[take..];
            }
        }

        self.info_line(&format!("  \\{}/", "_".repeat(total_inner)));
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
                    .map(|i| {
                        r.cells
                            .get(i)
                            .map(|c| plain_text_of(c))
                            .unwrap_or_default()
                    })
                    .collect();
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

        self.info_line(&make_border('-'));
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
                self.info_line(&line);
            }
            if *is_header {
                self.info_line(&make_border('='));
            }
        }
        self.info_line(&make_border('-'));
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
            self.flush_inline_refs();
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
                            self.info_line(line);
                        }
                        self.info_line(&"=".repeat(rule_len));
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
                            self.info_line(line);
                        }
                        self.info_line(&"-".repeat(rule_len));
                    }
                    _ => {
                        self.push_wrapped(&text, ":: ", "   ");
                    }
                }
                self.info_line("");
            }
            Node::Quote(children) => {
                self.flush_paragraph();
                self.ensure_blank_line();
                let text = self.render_inline_str(children);
                for line in text.split('\n') {
                    self.push_wrapped(line.trim(), "  | ", "  | ");
                }
                self.flush_inline_refs();
            }
            Node::Line => {
                self.flush_paragraph();
                self.ensure_blank_line();
                self.info_line(&format!("  {}", "- ".repeat(33).trim_end()));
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
            // Styles without plain-text equivalents unwrap cleanly on Gopher.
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
            Node::Ref { .. } | Node::Image { .. } | Node::Note(_) => {
                let s = self.render_inline_str(std::slice::from_ref(node));
                self.cur_line.push_str(&s);
            }
            Node::CustomLogic { id, attrs } => {
                if let Some(text) = self.cfg.resolve_custom_logic("gopher", id) {
                    if is_inline_custom_logic(attrs) {
                        self.cur_line.push_str(text.trim());
                    } else {
                        self.flush_paragraph();
                        self.ensure_blank_line();
                        for line in text.lines() {
                            self.info_line(&format!("  | {line}"));
                        }
                    }
                } else if !is_inline_custom_logic(attrs) {
                    self.flush_paragraph();
                }
            }
        }
    }
}

pub fn to_txt_selector(prefix: &str, selector: &str) -> String {
    let pfx = prefix.trim_end_matches('/');
    let (raw_path, query) = match selector.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (selector, None),
    };
    let stem = if raw_path == "/" || raw_path.is_empty() {
        format!("{pfx}/index")
    } else if let Some(rest) = raw_path.strip_prefix(&format!("{pfx}/")) {
        let base = rest
            .strip_suffix(".gopher")
            .or_else(|| rest.strip_suffix(".html"))
            .or_else(|| rest.strip_suffix(".gmi"))
            .or_else(|| rest.strip_suffix(".txt"))
            .unwrap_or(rest);
        let base = if base.is_empty() { "index" } else { base };
        format!("{pfx}/{base}")
    } else {
        format!("{pfx}{}", if raw_path.starts_with('/') { raw_path } else { "/index" })
    };
    match query {
        Some(q) if !q.is_empty() => format!("{stem}.txt?{q}"),
        _ => format!("{stem}.txt"),
    }
}

pub fn render_document(
    doc: &Document,
    cfg: &Config,
    host: &str,
    port: u16,
    self_selector: &str,
) -> String {
    let title = doc.title();
    let mut ctx = GopherCtx {
        cfg,
        host,
        port,
        out: String::new(),
        cur_line: String::new(),
        refs: Vec::new(),
        deferred_refs: Vec::new(),
        inline_flush_refs: Vec::new(),
        notes: Vec::new(),
        skip_first_h1: title.clone(),
        has_output: false,
        last_was_blank: false,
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
        ctx.info_line(&format!("/{}\\", "_".repeat(inner + 2)));
        for line in wrap_cell_lines(t, inner) {
            let pad_t = inner.saturating_sub(line.chars().count());
            ctx.info_line(&format!("| {line}{} |", " ".repeat(pad_t)));
        }
        if !meta_parts.is_empty() {
            let meta = meta_parts.join("  |  ");
            for line in wrap_cell_lines(&meta, inner) {
                let pad_m = inner.saturating_sub(line.chars().count());
                ctx.info_line(&format!("| {line}{} |", " ".repeat(pad_m)));
            }
        }
        ctx.info_line(&format!("\\{}/", "_".repeat(inner + 2)));
    }

    ctx.item_line(
        '0',
        "View this page as plain text (.txt)",
        &to_txt_selector(&cfg.seshao_prefix, self_selector),
    );
    ctx.info_line("");

    ctx.render_nodes(&doc.body);
    ctx.flush_paragraph();

    if !ctx.deferred_refs.is_empty() {
        ctx.ensure_blank_line();
        ctx.info_line("[ REFERENCES ]");
        ctx.info_line("--------------");
        let links = std::mem::take(&mut ctx.deferred_refs);
        for link in &links {
            ctx.emit_gopher_link(link);
        }
    }

    if !ctx.notes.is_empty() {
        ctx.ensure_blank_line();
        ctx.info_line("[ NOTES ]");
        ctx.info_line("---------");
        let notes = std::mem::take(&mut ctx.notes);
        for (i, note) in notes.iter().enumerate() {
            let prefix = format!("  [^n{}] ", i + 1);
            let cont = " ".repeat(prefix.chars().count());
            ctx.push_wrapped(note, &prefix, &cont);
        }
    }

    ctx.out.push_str(".\r\n");
    ctx.out
}

pub fn render_directory(
    cfg: &Config,
    entries: &[(String, String, bool)],
    host: &str,
    port: u16,
) -> String {
    let mut out = String::new();
    let title = cfg.site_title.replace(['\t', '\r', '\n'], " ");
    let rule = "-".repeat(title.chars().count().max(3));
    out.push_str(&format!("i{title}\t\t{host}\t{port}\r\n"));
    out.push_str(&format!("i{rule}\t\t{host}\t{port}\r\n"));
    for (name, href, is_dir) in entries {
        if *is_dir {
            out.push_str(&format!("1{name}\t{href}\t{host}\t{port}\r\n"));
        } else if href.ends_with(".seshao") {
            let sel = rewrite_dir_seshao(&cfg.seshao_prefix, href);
            out.push_str(&format!("1{name}\t{sel}\t{host}\t{port}\r\n"));
        } else if href.ends_with(".png") || href.ends_with(".jpg") || href.ends_with(".gif") {
            out.push_str(&format!("I{name}\t{href}\t{host}\t{port}\r\n"));
        } else {
            out.push_str(&format!("0{name}\t{href}\t{host}\t{port}\r\n"));
        }
    }
    out.push_str(".\r\n");
    out
}

pub fn render_error(msg: &str, host: &str, port: u16) -> String {
    format!("3{msg}\t\t{host}\t{port}\r\n.\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::Value;
    use crate::config::CustomLogicConfig;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[test]
    fn renders_boxes_tables_markers_and_skips_duplicate_h1() {
        let mut metadata = BTreeMap::new();
        metadata.insert("title".to_string(), Value::Str("Demo".to_string()));
        let doc = Document {
            metadata,
            page_background: None,
            page_foreground: None,
            page_font: None,
            page_font_size: None,
            body: vec![
                Node::Heading {
                    level: 1,
                    children: vec![Node::Text("Demo".to_string())],
                },
                Node::Text("Check ".to_string()),
                Node::Bold(vec![Node::Text("bold ".to_string())]),
                Node::Italic(vec![Node::Text("ital".to_string())]),
                Node::Text(".".to_string()),
                Node::LiteralBlock {
                    lang: Some("rust".to_string()),
                    content: "let x = 1;".to_string(),
                },
                Node::Table(vec![
                    TableRow {
                        header: true,
                        cells: vec![
                            vec![Node::Text("A".to_string())],
                            vec![Node::Text("BB".to_string())],
                        ],
                    },
                    TableRow {
                        header: false,
                        cells: vec![
                            vec![Node::Text("11".to_string())],
                            vec![Node::Text("2".to_string())],
                        ],
                    },
                ]),
                Node::Ref {
                    uri: "/coolbeanz".to_string(),
                    is_seshao: true,
                    with: None,
                    inline: Some(true),
                    children: vec![Node::Text("Cool".to_string())],
                },
                Node::Ref {
                    uri: "https://example.com".to_string(),
                    is_seshao: false,
                    with: None,
                    inline: None,
                    children: vec![Node::Text("Ext".to_string())],
                },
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
        let out = render_document(&doc, &cfg, "127.0.0.1", 7070, "/s/index");
        assert!(out.contains("i| Demo "));
        assert!(!out.contains("iDemo\t"));
        assert!(out.contains("0View this page as plain text (.txt)\t/s/index.txt\t"));
        assert!(out.contains("*bold* /ital/."));
        assert!(out.contains("i  /__[ rust ]"));
        assert!(out.contains("i  +====+====+"));
        assert!(out.contains("1[1] Cool\t/s/coolbeanz\t"));
        assert!(out.contains("i[ REFERENCES ]"));
        assert!(out.contains("h[2] Ext\tURL:https://example.com\t"));
        assert!(out.ends_with(".\r\n"));
    }
}
