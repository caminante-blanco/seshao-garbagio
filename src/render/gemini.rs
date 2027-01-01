use crate::ast::{Document, Node};
use crate::config::Config;
use crate::render::{is_inline_custom_logic, plain_text_of, rewrite_dir_seshao, rewrite_seshao_ref};

struct GeminiCtx<'a> {
    cfg: &'a Config,
    protocol: &'a str,
    out: String,
    cur_line: String,
    refs: Vec<(usize, String, String)>,
    deferred_refs: Vec<(usize, String, String)>,
    inline_flush_refs: Vec<(usize, String, String)>,
    notes: Vec<String>,
}

impl<'a> GeminiCtx<'a> {
    fn flush_line(&mut self) {
        if !self.cur_line.is_empty() {
            let line = std::mem::take(&mut self.cur_line);
            self.out.push_str(&line);
            self.out.push('\n');
        }
        let inline = std::mem::take(&mut self.inline_flush_refs);
        for (n, uri, label) in inline {
            self.out.push_str(&format!("=> {uri} [{n}] {label}\n"));
        }
    }

    fn add_link(&mut self, uri: String, label: String, inline: Option<bool>) {
        let n = self.refs.len() + 1;
        let entry = (n, uri, label);
        self.refs.push(entry.clone());
        self.cur_line.push_str(&format!("[{n}]"));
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
                // Gemtext supports headings 1..=3.
                let prefix = "#".repeat((*level).clamp(1, 3) as usize);
                self.out
                    .push_str(&format!("{prefix} {}\n\n", plain_text_of(children)));
            }
            Node::Quote(children) => {
                self.flush_line();
                for line in plain_text_of(children).lines() {
                    self.out.push_str(&format!("> {line}\n"));
                }
            }
            Node::Line => {
                self.flush_line();
                self.out.push_str("---\n");
            }
            Node::Italic(ns)
            | Node::Bold(ns)
            | Node::Strikethrough(ns)
            | Node::Foreground { children: ns, .. }
            | Node::Background { children: ns, .. }
            | Node::Font { children: ns, .. }
            | Node::FontSize { children: ns, .. }
            | Node::Unknown { children: ns, .. } => self.render_nodes(ns),
            Node::Literal(ns) => {
                self.cur_line.push('`');
                self.render_nodes(ns);
                self.cur_line.push('`');
            }
            Node::LiteralBlock { lang, content } => {
                self.flush_line();
                let alt = lang.as_deref().unwrap_or("");
                self.out.push_str(&format!("```{alt}\n"));
                self.out.push_str(content);
                if !content.ends_with('\n') {
                    self.out.push('\n');
                }
                self.out.push_str("```\n");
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
                for (i, item) in items.iter().enumerate() {
                    self.cur_line.push_str(&format!("* {}. ", i + 1));
                    self.render_node(item);
                    self.flush_line();
                }
            }
            Node::Table(rows) => {
                self.flush_line();
                self.out.push_str("```table\n");
                for row in rows {
                    let line = row
                        .cells
                        .iter()
                        .map(|c| plain_text_of(c))
                        .collect::<Vec<_>>()
                        .join(" | ");
                    self.out.push_str(&line);
                    self.out.push('\n');
                }
                self.out.push_str("```\n");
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
                    self.cur_line.push_str(&label);
                }
                let rewritten = if *is_seshao {
                    rewrite_seshao_ref(&self.cfg.seshao_prefix, uri, with.as_deref())
                } else {
                    uri.clone()
                };
                self.add_link(rewritten, label, *inline);
            }
            Node::Image { uri, alt, inline } => {
                let label = if alt.is_empty() {
                    format!("Image: {uri}")
                } else {
                    format!("Image: {alt}")
                };
                self.cur_line.push_str(&format!("[{label}]"));
                self.add_link(uri.clone(), label, *inline);
            }
            Node::Note(children) => {
                let n = self.notes.len() + 1;
                self.notes.push(plain_text_of(children));
                self.cur_line.push_str(&format!("[^n{n}]"));
            }
            Node::CustomLogic { id, attrs } => {
                if let Some(text) = self.cfg.resolve_custom_logic(self.protocol, id) {
                    if is_inline_custom_logic(attrs) {
                        self.cur_line.push_str(text.trim());
                    } else {
                        self.flush_line();
                        self.out.push_str(text);
                        if !text.ends_with('\n') {
                            self.out.push('\n');
                        }
                    }
                } else if !is_inline_custom_logic(attrs) {
                    self.flush_line();
                }
            }
        }
    }
}

pub fn render_document(doc: &Document, cfg: &Config, protocol: &str) -> String {
    let mut ctx = GeminiCtx {
        cfg,
        protocol,
        out: String::new(),
        cur_line: String::new(),
        refs: Vec::new(),
        deferred_refs: Vec::new(),
        inline_flush_refs: Vec::new(),
        notes: Vec::new(),
    };

    if let Some(date) = doc.metadata.get("created-at") {
        ctx.out.push_str(&format!("Created: {}\n\n", date.as_str_lossy()));
    }

    ctx.render_nodes(&doc.body);
    ctx.flush_line();

    if !ctx.deferred_refs.is_empty() {
        ctx.out.push_str("\n## Links & Media\n");
        for (n, uri, label) in ctx.deferred_refs {
            ctx.out.push_str(&format!("=> {uri} [{n}] {label}\n"));
        }
    }

    if !ctx.notes.is_empty() {
        ctx.out.push_str("\n## Notes\n");
        for (i, note) in ctx.notes.iter().enumerate() {
            ctx.out.push_str(&format!("[^n{}] {note}\n", i + 1));
        }
    }

    ctx.out
}

pub fn render_directory(cfg: &Config, title: &str, entries: &[(String, String, bool)]) -> String {
    let mut out = format!("# {title}\n\n");
    for (name, href, is_dir) in entries {
        let link = rewrite_dir_seshao(&cfg.seshao_prefix, href);
        let label = if *is_dir {
            format!("{name}/")
        } else {
            name.clone()
        };
        out.push_str(&format!("=> {link} {label}\n"));
    }
    out
}
