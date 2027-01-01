use crate::ast::{Document, Node};
use crate::config::Config;
use crate::render::{rewrite_dir_seshao, rewrite_seshao_ref};

struct HtmlCtx<'a> {
    cfg: &'a Config,
    notes: Vec<Vec<Node>>,
    in_para: bool,
}

impl<'a> HtmlCtx<'a> {
    fn open_p(&mut self, out: &mut String) {
        if !self.in_para {
            out.push_str("<p>");
            self.in_para = true;
        }
    }

    fn close_p(&mut self, out: &mut String) {
        if self.in_para {
            out.push_str("</p>\n");
            self.in_para = false;
        }
    }

    fn render_nodes(&mut self, nodes: &[Node], out: &mut String, allow_para: bool) {
        for node in nodes {
            self.render_node(node, out, allow_para);
        }
    }

    fn render_node(&mut self, node: &Node, out: &mut String, allow_para: bool) {
        match node {
            Node::Text(s) => {
                if !allow_para {
                    for (idx, part) in s.split('\n').enumerate() {
                        if idx > 0 {
                            out.push_str("<br>");
                        }
                        out.push_str(&escape_html(part));
                    }
                    return;
                }
                let parts: Vec<&str> = s.split('\n').collect();
                for (idx, part) in parts.iter().enumerate() {
                    if idx > 0 {
                        self.close_p(out);
                    }
                    if !part.is_empty() {
                        self.open_p(out);
                        out.push_str(&escape_html(part));
                    }
                }
            }
            Node::Group(ns) => self.render_nodes(ns, out, allow_para),
            Node::Section { id, children } => {
                self.close_p(out);
                if let Some(anchor) = id {
                    out.push_str(&format!("<section id=\"{}\">\n", escape_attr(anchor)));
                } else {
                    out.push_str("<section>\n");
                }
                self.render_nodes(children, out, true);
                self.close_p(out);
                out.push_str("</section>\n");
            }
            Node::Heading { level, children } => {
                self.close_p(out);
                let tag = format!("h{}", (*level).clamp(1, 6));
                out.push_str(&format!("<{tag}>"));
                self.render_nodes(children, out, false);
                out.push_str(&format!("</{tag}>\n"));
            }
            Node::Quote(children) => {
                self.close_p(out);
                out.push_str("<blockquote>\n");
                self.render_nodes(children, out, true);
                self.close_p(out);
                out.push_str("</blockquote>\n");
            }
            Node::Line => {
                self.close_p(out);
                out.push_str("<hr>\n");
            }
            Node::Italic(children) => {
                if allow_para {
                    self.open_p(out);
                }
                out.push_str("<em>");
                self.render_nodes(children, out, false);
                out.push_str("</em>");
            }
            Node::Bold(children) => {
                if allow_para {
                    self.open_p(out);
                }
                out.push_str("<strong>");
                self.render_nodes(children, out, false);
                out.push_str("</strong>");
            }
            Node::Strikethrough(children) => {
                if allow_para {
                    self.open_p(out);
                }
                out.push_str("<del>");
                self.render_nodes(children, out, false);
                out.push_str("</del>");
            }
            Node::Literal(children) => {
                if allow_para {
                    self.open_p(out);
                }
                out.push_str("<code>");
                self.render_nodes(children, out, false);
                out.push_str("</code>");
            }
            Node::LiteralBlock { lang, content } => {
                self.close_p(out);
                match lang {
                    Some(l) if !l.is_empty() => {
                        out.push_str(&format!(
                            "<pre><code class=\"language-{}\">{}</code></pre>\n",
                            escape_attr(l),
                            escape_html(content)
                        ));
                    }
                    _ => {
                        out.push_str(&format!("<pre><code>{}</code></pre>\n", escape_html(content)));
                    }
                }
            }
            Node::Foreground { hex, children } => {
                let is_block = has_block_child(children);
                let style = if is_valid_hex_color(hex) {
                    format!(" style=\"color: #{hex}\"")
                } else {
                    String::new()
                };
                if is_block {
                    self.close_p(out);
                    out.push_str(&format!("<div{style}>\n"));
                    self.render_nodes(children, out, allow_para);
                    self.close_p(out);
                    out.push_str("</div>\n");
                } else {
                    if allow_para {
                        self.open_p(out);
                    }
                    out.push_str(&format!("<span{style}>"));
                    self.render_nodes(children, out, false);
                    out.push_str("</span>");
                }
            }
            Node::Background { hex, children } => {
                let is_block = has_block_child(children);
                let style = if is_valid_hex_color(hex) {
                    format!(" style=\"background-color: #{hex}\"")
                } else {
                    String::new()
                };
                if is_block {
                    self.close_p(out);
                    out.push_str(&format!("<div{style}>\n"));
                    self.render_nodes(children, out, allow_para);
                    self.close_p(out);
                    out.push_str("</div>\n");
                } else {
                    if allow_para {
                        self.open_p(out);
                    }
                    out.push_str(&format!("<span{style}>"));
                    self.render_nodes(children, out, false);
                    out.push_str("</span>");
                }
            }
            Node::Font { family, children } => {
                let is_block = has_block_child(children);
                let style = if is_safe_css_font(family) {
                    format!(" style=\"font-family: {}\"", escape_attr(family))
                } else {
                    String::new()
                };
                if is_block {
                    self.close_p(out);
                    out.push_str(&format!("<div{style}>\n"));
                    self.render_nodes(children, out, allow_para);
                    self.close_p(out);
                    out.push_str("</div>\n");
                } else {
                    if allow_para {
                        self.open_p(out);
                    }
                    out.push_str(&format!("<span{style}>"));
                    self.render_nodes(children, out, false);
                    out.push_str("</span>");
                }
            }
            Node::FontSize { size, children } => {
                let is_block = has_block_child(children);
                let style = if is_valid_css_number(size) {
                    format!(" style=\"font-size: {size}rem\"")
                } else {
                    String::new()
                };
                if is_block {
                    self.close_p(out);
                    out.push_str(&format!("<div{style}>\n"));
                    self.render_nodes(children, out, allow_para);
                    self.close_p(out);
                    out.push_str("</div>\n");
                } else {
                    if allow_para {
                        self.open_p(out);
                    }
                    out.push_str(&format!("<span{style}>"));
                    self.render_nodes(children, out, false);
                    out.push_str("</span>");
                }
            }
            Node::UnorderedList(items) => {
                self.close_p(out);
                out.push_str("<ul>\n");
                for item in items {
                    out.push_str("<li>");
                    self.render_node(item, out, false);
                    out.push_str("</li>\n");
                }
                out.push_str("</ul>\n");
            }
            Node::OrderedList(items) => {
                self.close_p(out);
                out.push_str("<ol>\n");
                for item in items {
                    out.push_str("<li>");
                    self.render_node(item, out, false);
                    out.push_str("</li>\n");
                }
                out.push_str("</ol>\n");
            }
            Node::Table(rows) => {
                self.close_p(out);
                out.push_str("<table>\n");
                for row in rows {
                    out.push_str("<tr>");
                    let tag = if row.header { "th" } else { "td" };
                    for cell in &row.cells {
                        out.push_str(&format!("<{tag}>"));
                        self.render_nodes(cell, out, false);
                        out.push_str(&format!("</{tag}>"));
                    }
                    out.push_str("</tr>\n");
                }
                out.push_str("</table>\n");
            }
            Node::Ref {
                uri,
                is_seshao,
                with,
                children,
                ..
            } => {
                if allow_para {
                    self.open_p(out);
                }
                let rewritten = if *is_seshao {
                    rewrite_seshao_ref(&self.cfg.seshao_prefix, uri, with.as_deref())
                } else {
                    uri.clone()
                };
                out.push_str(&format!("<a href=\"{}\">", escape_attr(&rewritten)));
                if children.is_empty() {
                    out.push_str(&escape_html(&rewritten));
                } else {
                    self.render_nodes(children, out, false);
                }
                out.push_str("</a>");
            }
            Node::Image { uri, alt, .. } => {
                if allow_para {
                    self.open_p(out);
                }
                out.push_str(&format!(
                    "<img src=\"{}\" alt=\"{}\">",
                    escape_attr(uri),
                    escape_attr(alt)
                ));
            }
            Node::Note(children) => {
                if allow_para {
                    self.open_p(out);
                }
                self.notes.push(children.clone());
                let n = self.notes.len();
                out.push_str(&format!(
                    "<sup id=\"fnref-{n}\"><a href=\"#fn-{n}\">[{n}]</a></sup>"
                ));
            }
            Node::CustomLogic { id, attrs } => {
                if is_inline_custom_logic(attrs) {
                    if allow_para {
                        self.open_p(out);
                    }
                    if let Some(snippet) = self.cfg.resolve_custom_logic("http", id) {
                        out.push_str(snippet.trim());
                    }
                } else {
                    self.close_p(out);
                    if let Some(snippet) = self.cfg.resolve_custom_logic("http", id) {
                        out.push_str(snippet);
                        out.push('\n');
                    }
                }
            }
            Node::Unknown { children, .. } => {
                // Default fallback contract: unwrap and render children.
                self.render_nodes(children, out, allow_para);
            }
        }
    }
}

fn is_inline_custom_logic(attrs: &std::collections::BTreeMap<String, crate::ast::Value>) -> bool {
    attrs.get("inline").and_then(|v| v.as_bool()) == Some(true)
}

fn has_block_child(nodes: &[Node]) -> bool {
    nodes.iter().any(|n| match n {
        Node::Section { .. }
        | Node::Heading { .. }
        | Node::Quote(_)
        | Node::Line
        | Node::LiteralBlock { .. }
        | Node::UnorderedList(_)
        | Node::OrderedList(_)
        | Node::Table(_) => true,
        Node::CustomLogic { attrs, .. } => !is_inline_custom_logic(attrs),
        Node::Group(ns)
        | Node::Foreground { children: ns, .. }
        | Node::Background { children: ns, .. }
        | Node::Font { children: ns, .. }
        | Node::FontSize { children: ns, .. }
        | Node::Unknown { children: ns, .. } => has_block_child(ns),
        _ => false,
    })
}

pub fn render_body_fragment(doc: &Document, cfg: &Config) -> String {
    let mut ctx = HtmlCtx {
        cfg,
        notes: Vec::new(),
        in_para: false,
    };
    let mut body = String::new();
    ctx.render_nodes(&doc.body, &mut body, true);
    ctx.close_p(&mut body);

    if !ctx.notes.is_empty() {
        body.push_str("<hr>\n<section class=\"footnotes\">\n<ol>\n");
        let notes = std::mem::take(&mut ctx.notes);
        for (idx, note_nodes) in notes.iter().enumerate() {
            let n = idx + 1;
            body.push_str(&format!("<li id=\"fn-{n}\">"));
            ctx.render_nodes(note_nodes, &mut body, false);
            body.push_str(&format!(" <a href=\"#fnref-{n}\">↩</a></li>\n"));
        }
        body.push_str("</ol>\n</section>\n");
    }
    body
}

pub fn render_document(doc: &Document, cfg: &Config) -> String {
    render_document_with_assets(doc, cfg, None, None, None)
}

pub fn render_document_with_css(
    doc: &Document,
    cfg: &Config,
    inline_css: Option<&str>,
) -> String {
    render_document_with_assets(doc, cfg, inline_css, None, None)
}

pub fn render_document_with_assets(
    doc: &Document,
    cfg: &Config,
    inline_css: Option<&str>,
    preload_font_href: Option<&str>,
    canonical_url: Option<&str>,
) -> String {
    let title = doc
        .title()
        .unwrap_or_else(|| cfg.site_title.clone());

    let mut meta_tags = String::new();
    for (k, v) in &doc.metadata {
        meta_tags.push_str(&format!(
            "  <meta name=\"{}\" content=\"{}\">\n",
            escape_attr(k),
            escape_attr(&v.as_str_lossy())
        ));
    }

    let canonical_link = match canonical_url.map(str::trim).filter(|u| !u.is_empty()) {
        Some(url) if url.starts_with("https://") || url.starts_with("http://") => {
            format!("  <link rel=\"canonical\" href=\"{}\">\n", escape_attr(url))
        }
        _ => String::new(),
    };

    let preload_link = match preload_font_href {
        Some(href)
            if href.starts_with('/')
                && !href.starts_with("//")
                && href.ends_with(".woff2") =>
        {
            format!(
                "  <link rel=\"preload\" as=\"font\" type=\"font/woff2\" href=\"{}\" crossorigin>\n",
                escape_attr(href)
            )
        }
        _ => String::new(),
    };

    let safe_inline_css = inline_css
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.to_ascii_lowercase().contains("</style"));
    let mut inline_css_block = String::new();
    if let Some(css) = safe_inline_css {
        for line in css.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                inline_css_block.push_str(trimmed);
                inline_css_block.push('\n');
            }
        }
    }

    let page_bg = doc.page_background.as_deref();
    let page_fg = doc.page_foreground.as_deref();
    let page_font = doc.page_font.as_deref();
    let page_font_size = doc.page_font_size.as_deref();
    let mut page_theme_css = String::new();
    if page_bg.is_some() || page_fg.is_some() || page_font.is_some() || page_font_size.is_some() {
        page_theme_css.push_str("body{");
        if let Some(bg) = page_bg.filter(|s| is_valid_hex_color(s)) {
            page_theme_css.push_str(&format!("background-color:#{bg};"));
        }
        if let Some(fg) = page_fg.filter(|s| is_valid_hex_color(s)) {
            page_theme_css.push_str(&format!("color:#{fg};"));
        }
        if let Some(font) = page_font.filter(|s| is_safe_css_font(s)) {
            page_theme_css.push_str(&format!("font-family:{font};"));
        }
        if let Some(size) = page_font_size.filter(|s| is_valid_css_number(s)) {
            page_theme_css.push_str(&format!("font-size:{size}rem;"));
        }
        page_theme_css.push_str("}\n");
    }

    let body = render_body_fragment(doc, cfg);

    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n  <meta charset=\"utf-8\">\n  <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n  <link rel=\"icon\" href=\"/favicon.svg\" type=\"image/svg+xml\">\n{}{}  <link rel=\"alternate\" type=\"application/atom+xml\" title=\"Atom Feed\" href=\"/atom.xml\">\n  <link rel=\"alternate\" type=\"application/rss+xml\" title=\"RSS Feed\" href=\"/rss.xml\">\n  <link rel=\"alternate\" type=\"application/feed+json\" title=\"JSON Feed\" href=\"/feed.json\">\n  <title>{}</title>\n{}  <style>\n{}body{{max-width:72ch;margin:2rem auto;padding:0 1rem;font-family:system-ui,sans-serif;line-height:1.55}}\n{}a{{color:inherit}}hr{{color:inherit;border:none;border-top:1px solid currentColor}}pre{{border:1px solid currentColor;padding:0.75rem;overflow-x:auto}}blockquote{{border-left:3px solid currentColor;margin-left:0;padding-left:1rem}}table{{border-collapse:collapse;margin:1rem 0}}th,td{{border:1px solid currentColor;padding:0.35rem 0.6rem}}\n  </style>\n</head>\n<body>\n<main>\n{}\n</main>\n</body>\n</html>\n",
        canonical_link,
        preload_link,
        escape_html(&title),
        meta_tags,
        inline_css_block,
        page_theme_css,
        body
    )
}

pub fn render_directory(cfg: &Config, title: &str, entries: &[(String, String, bool)]) -> String {
    let mut items = String::new();
    for (name, href, is_dir) in entries {
        let label = if *is_dir {
            format!("{name}/")
        } else {
            name.clone()
        };
        let link = rewrite_dir_seshao(&cfg.seshao_prefix, href);
        items.push_str(&format!(
            "  <li><a href=\"{}\">{}</a></li>\n",
            escape_attr(&link),
            escape_html(&label)
        ));
    }
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head><meta charset=\"utf-8\"><title>{}</title></head>\n<body>\n<h1>{}</h1>\n<ul>\n{}</ul>\n</body>\n</html>\n",
        escape_html(title),
        escape_html(title),
        items
    )
}

pub fn render_error(code: u16, msg: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head><meta charset=\"utf-8\"><title>{code} {}</title></head>\n<body><h1>{code}</h1><p>{}</p></body>\n</html>\n",
        escape_html(msg),
        escape_html(msg)
    )
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn is_valid_hex_color(s: &str) -> bool {
    matches!(s.len(), 3 | 4 | 6 | 8) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_valid_css_number(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut seen_dot = false;
    let mut seen_digit = false;
    for b in s.bytes() {
        if b.is_ascii_digit() {
            seen_digit = true;
        } else if b == b'.' && !seen_dot {
            seen_dot = true;
        } else {
            return false;
        }
    }
    seen_digit
}

/// Allow any CSS font-family string (including Unicode, quotes, spaces, dots, commas)
/// while blocking characters that can break out of a CSS declaration or `<style>` block.
fn is_safe_css_font(s: &str) -> bool {
    !s.is_empty()
        && !s.chars().any(|c| {
            c.is_control() || matches!(c, '<' | '>' | ';' | '{' | '}' | '\\')
        })
}

fn escape_attr(s: &str) -> String {
    escape_html(s).replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::eval_document_str;
    use crate::eval::Env;

    #[test]
    fn page_font_preserves_quotes_and_unicode_inside_style() {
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
            custom_logic: crate::config::CustomLogicConfig::default(),
        };
        let src = r#"(* :font ["Monaspace Xenon", "Noto Sans", ui-monospace, monospace])
(* :background (# 000000))
(* :foreground (# ebdbb2))
(* :font-size (+ 1.1))
(text [hi])"#;
        let doc = eval_document_str(src, Env::new()).unwrap();
        let html = render_document(&doc, &cfg);
        assert!(html.contains(
            r#"font-family:"Monaspace Xenon", "Noto Sans", ui-monospace, monospace;"#
        ));
        assert!(html.contains("background-color:#000000;"));
        assert!(html.contains("color:#ebdbb2;"));
        assert!(html.contains("font-size:1.1rem;"));
        assert!(!html.contains("&quot;Monaspace Xenon&quot;"));
        assert!(!html.contains(r#"<link rel="stylesheet" href="/fonts/fonts.css">"#));

        let css = "@font-face {\n  font-family: \"Monaspace Xenon\";\n}";
        let inlined = render_document_with_assets(&doc, &cfg, Some(css), Some("/fonts/monaspace-xenon-ascii.woff2"), Some("https://walkercwhite.com/"));
        assert!(inlined.contains(r#"<link rel="canonical" href="https://walkercwhite.com/">"#));
        assert!(inlined.contains("@font-face {\nfont-family: \"Monaspace Xenon\";\n}\n"));
        assert!(inlined.contains(r#"<link rel="preload" as="font" type="font/woff2" href="/fonts/monaspace-xenon-ascii.woff2" crossorigin>"#));
        assert!(!inlined.contains(r#"<link rel="stylesheet" href="/fonts/fonts.css">"#));

        let unsafe_css = "</style><script>alert(1)</script>";
        let blocked = render_document_with_css(&doc, &cfg, Some(unsafe_css));
        assert!(!blocked.contains("<script>"));
    }

    #[test]
    fn page_font_allows_unicode_and_blocks_style_breakout() {
        assert!(is_safe_css_font(r#""Noto Serif CJK JP", "Source Code Pro 2.0", monospace"#));
        assert!(!is_safe_css_font("foo; } body { background: red }"));
        assert!(!is_safe_css_font("</style><script>alert(1)</script>"));
    }

    #[test]
    fn block_wrappers_use_div_and_hr_uses_current_color() {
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
            custom_logic: crate::config::CustomLogicConfig::default(),
        };
        let doc = eval_document_str("(foreground (# a89984) (line))", Env::new()).unwrap();
        let html = render_document(&doc, &cfg);
        assert!(html.contains("border-top:1px solid currentColor"));
        assert!(html.contains("<div style=\"color: #a89984\">\n<hr>\n</div>\n"));
        assert!(!html.contains("<span style=\"color: #a89984\"><hr>"));
    }

    #[test]
    fn custom_logic_honors_inline_attr() {
        let mut custom_logic = crate::config::CustomLogicConfig::default();
        custom_logic
            .http
            .insert("btn".to_string(), "<button>Play</button>".to_string());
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
            custom_logic,
        };
        let inline_doc =
            eval_document_str("(text [Listen ])\n(custom-logic :btn :-inline :true)", Env::new())
                .unwrap();
        let inline_html = render_document(&inline_doc, &cfg);
        assert!(inline_html.contains("<p>Listen <button>Play</button></p>\n"));

        let block_doc =
            eval_document_str("(text [Above])\n(custom-logic :btn)", Env::new()).unwrap();
        let block_html = render_document(&block_doc, &cfg);
        assert!(block_html.contains("<p>Above</p>\n<button>Play</button>\n"));
    }
}
