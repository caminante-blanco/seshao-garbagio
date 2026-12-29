use crate::ast::{Document, Node};
use crate::config::Config;
use crate::render::{plain_text_of, rewrite_dir_seshao, rewrite_seshao_ref, wrap_lines};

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
}

impl<'a> GopherCtx<'a> {
    fn info_line(&mut self, text: &str) {
        let safe = text.replace(['\t', '\r', '\n'], " ");
        self.out
            .push_str(&format!("i{safe}\t\t{}\t{}\r\n", self.host, self.port));
    }

    fn item_line(&mut self, item_type: char, label: &str, selector: &str) {
        let safe_label = label.replace(['\t', '\r', '\n'], " ");
        let safe_sel = selector.replace(['\t', '\r', '\n'], " ");
        self.out.push_str(&format!(
            "{item_type}{safe_label}\t{safe_sel}\t{}\t{}\r\n",
            self.host, self.port
        ));
    }

    fn emit_gopher_link(&mut self, link: &GopherLink) {
        self.item_line(
            link.item_type,
            &format!("[{}] {}", link.num, link.label),
            &link.selector,
        );
    }

    fn flush_line(&mut self) {
        if !self.cur_line.is_empty() {
            let line = std::mem::take(&mut self.cur_line);
            for wrapped in wrap_lines(&line, 70) {
                self.info_line(&wrapped);
            }
        }
        let inline = std::mem::take(&mut self.inline_flush_refs);
        for link in &inline {
            self.emit_gopher_link(link);
        }
    }

    fn add_link(&mut self, item_type: char, label: String, selector: String, inline: Option<bool>) {
        let num = self.refs.len() + 1;
        let entry = GopherLink {
            num,
            item_type,
            label,
            selector,
        };
        self.refs.push(entry.clone());
        self.cur_line.push_str(&format!("[{num}]"));
        if inline == Some(true) {
            self.inline_flush_refs.push(entry);
        } else {
            self.deferred_refs.push(entry);
        }
    }

    fn render_nodes(&mut self, nodes: &[Node]) {
        for node in nodes {
            self.render_node(node);
        }
    }

    fn render_node(&mut self, node: &Node) {
        match node {
            Node::Text(s) => {
                for (i, part) in s.split('\n').enumerate() {
                    if i > 0 {
                        self.flush_line();
                    }
                    self.cur_line.push_str(part);
                }
            }
            Node::Group(ns) | Node::Section { children: ns, .. } => self.render_nodes(ns),
            Node::Heading { level, children } => {
                self.flush_line();
                let prefix = "#".repeat((*level).clamp(1, 6) as usize);
                let text = plain_text_of(children);
                self.info_line(&format!("{prefix} {text}"));
                self.info_line("");
            }
            Node::Quote(children) => {
                self.flush_line();
                let text = plain_text_of(children);
                for line in wrap_lines(&text, 68) {
                    self.info_line(&format!("> {line}"));
                }
            }
            Node::Line => {
                self.flush_line();
                self.info_line(&"-".repeat(70));
            }
            // Styles unwrap cleanly on Gopher.
            Node::Italic(ns)
            | Node::Bold(ns)
            | Node::Strikethrough(ns)
            | Node::Color { children: ns, .. }
            | Node::Font { children: ns, .. }
            | Node::FontSize { children: ns, .. }
            | Node::Unknown { children: ns, .. } => self.render_nodes(ns),
            Node::Literal(ns) => {
                self.cur_line.push('`');
                self.render_nodes(ns);
                self.cur_line.push('`');
            }
            Node::LiteralBlock { content, .. } => {
                self.flush_line();
                for line in content.lines() {
                    self.info_line(&format!("  {line}"));
                }
            }
            Node::UnorderedList(items) => {
                self.flush_line();
                for item in items {
                    self.cur_line.push_str("* ");
                    self.render_node(item);
                    self.flush_line();
                }
            }
            Node::OrderedList(items) => {
                self.flush_line();
                for (idx, item) in items.iter().enumerate() {
                    self.cur_line.push_str(&format!("{}. ", idx + 1));
                    self.render_node(item);
                    self.flush_line();
                }
            }
            Node::Table(rows) => {
                self.flush_line();
                for row in rows {
                    let line = row
                        .cells
                        .iter()
                        .map(|c| plain_text_of(c))
                        .collect::<Vec<_>>()
                        .join(" | ");
                    self.info_line(&line);
                }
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
                if !label.is_empty() && !children.is_empty() {
                    self.cur_line.push_str(&label);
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
                } else if uri.contains("://") {
                    ('h', format!("URL:{uri}"))
                } else {
                    ('0', uri.clone())
                };
                self.add_link(item_type, label, selector, *inline);
            }
            Node::Image { uri, alt, inline } => {
                let label = if alt.is_empty() {
                    format!("Image: {uri}")
                } else {
                    format!("Image: {alt}")
                };
                self.cur_line.push_str(&format!("[{label}]"));
                let selector = if uri.contains("://") {
                    format!("URL:{uri}")
                } else {
                    uri.clone()
                };
                let item_type = if uri.contains("://") { 'h' } else { 'I' };
                self.add_link(item_type, label, selector, *inline);
            }
            Node::Note(children) => {
                let n = self.notes.len() + 1;
                self.notes.push(plain_text_of(children));
                self.cur_line.push_str(&format!("[^n{n}]"));
            }
            Node::CustomLogic { id, .. } => {
                self.flush_line();
                if let Some(text) = self.cfg.resolve_custom_logic("gopher", id) {
                    for line in text.lines() {
                        self.info_line(line);
                    }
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
    };

    if let Some(title) = doc.title() {
        ctx.info_line(&title);
        if let Some(date) = doc.metadata.get("created-at") {
            ctx.info_line(&format!("Created: {}", date.as_str_lossy()));
        }
        ctx.info_line(&"=".repeat(70));
    }
    ctx.item_line(
        '0',
        "View this page as plain text (.txt)",
        &to_txt_selector(&cfg.seshao_prefix, self_selector),
    );
    ctx.info_line("");

    ctx.render_nodes(&doc.body);
    ctx.flush_line();

    if !ctx.deferred_refs.is_empty() {
        ctx.info_line("");
        ctx.info_line("--- Links & Media ---");
        let links = std::mem::take(&mut ctx.deferred_refs);
        for link in &links {
            ctx.emit_gopher_link(link);
        }
    }

    if !ctx.notes.is_empty() {
        ctx.info_line("");
        ctx.info_line("--- Notes ---");
        let notes = std::mem::take(&mut ctx.notes);
        for (i, note) in notes.iter().enumerate() {
            for wrapped in wrap_lines(&format!("[^n{}] {}", i + 1, note), 70) {
                ctx.info_line(&wrapped);
            }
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
    out.push_str(&format!("iSESHAO Directory\t\t{host}\t{port}\r\n"));
    out.push_str(&format!("i----------------\t\t{host}\t{port}\r\n"));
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
