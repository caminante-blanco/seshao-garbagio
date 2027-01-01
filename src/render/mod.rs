pub mod ansi;
pub mod feed;
pub mod finger;
pub mod gemini;
pub mod gopher;
pub mod html;
pub mod spartan;

use crate::ast::{Node, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Return true when `(custom-logic ... :-inline :true)` opts into inline placement.
pub fn is_inline_custom_logic(attrs: &BTreeMap<String, Value>) -> bool {
    attrs.get("inline").and_then(|v| v.as_bool()) == Some(true)
}

/// Return true if `uri` begins with an RFC 3986 URI scheme (`ALPHA *( ALPHA / DIGIT / "+" / "-" / "." ) ":"`),
/// e.g. `https://`, `mailto:`, `xmpp:`, `tel:`, `gemini://`.
pub fn has_uri_scheme(uri: &str) -> bool {
    let Some((scheme, _)) = uri.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Strictly resolve a literal filesystem path inside `content_root` (no extension guessing).
pub fn resolve_literal_path(content_root: &Path, req_path: &str) -> Option<PathBuf> {
    let trimmed = req_path
        .split('?')
        .next()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("")
        .trim_start_matches('/');

    let mut clean = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(part) => {
                if part == ".seshao" {
                    return None;
                }
                clean.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }

    let joined = content_root.join(&clean);
    if joined.exists() {
        let canon = joined.canonicalize().ok()?;
        if canon.starts_with(content_root) {
            return Some(canon);
        }
    }
    None
}

/// Resolve a virtual `:-seshao` target (without the prefix) to its `.seshao` source file.
pub fn resolve_seshao_doc_path(content_root: &Path, stem: &str) -> Option<PathBuf> {
    let trimmed = stem
        .split('?')
        .next()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("")
        .trim_start_matches('/');

    let mut clean = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(part) => {
                if part == ".seshao" {
                    return None;
                }
                clean.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }

    let candidate = if clean.as_os_str().is_empty() {
        content_root.join("index.seshao")
    } else {
        let base = content_root.join(&clean);
        if base.is_dir() {
            base.join("index.seshao")
        } else if base.extension().and_then(|e| e.to_str()) == Some("seshao") {
            base
        } else {
            let mut os = base.into_os_string();
            os.push(".seshao");
            PathBuf::from(os)
        }
    };

    if candidate.is_file() {
        let canon = candidate.canonicalize().ok()?;
        if canon.starts_with(content_root) {
            return Some(canon);
        }
    }
    None
}

/// Rewrite internal `:-seshao` references under `prefix` (e.g. `"/s/coolbeanz"` or `"/s/coolbeanz.txt"`).
pub fn rewrite_seshao_ref(prefix: &str, uri: &str, with: Option<&str>) -> String {
    if uri.contains("://") || uri.starts_with("mailto:") || uri.starts_with('#') {
        return uri.to_string();
    }
    let pfx = prefix.trim_end_matches('/');
    let rel = if uri.starts_with('/') {
        uri.to_string()
    } else {
        format!("/{uri}")
    };
    let path = if let Some(stripped) = rel.strip_prefix(&format!("{pfx}/")) {
        format!("{pfx}/{stripped}")
    } else {
        format!("{pfx}{rel}")
    };
    match with {
        Some(w) if !w.is_empty() => format!("{path}?with={w}"),
        _ => path,
    }
}

/// Extract a named query parameter from a request path/selector.
pub fn extract_query_param(req_path: &str, key: &str) -> Option<String> {
    let without_frag = req_path.split('#').next().unwrap_or("");
    let query = without_frag.split_once('?')?.1;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            let decoded = percent_decode(v);
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    None
}

/// Extract the optional `with` query parameter from a request path/selector.
pub fn extract_with_param(req_path: &str) -> Option<String> {
    let val = extract_query_param(req_path, "with")?;
    let clean = val.strip_prefix(':').unwrap_or(&val).to_string();
    if clean.is_empty() { None } else { Some(clean) }
}

/// Rewrite internal `.seshao` paths under `prefix` for directory listings.
pub fn rewrite_dir_seshao(prefix: &str, href: &str) -> String {
    if let Some(base) = href.strip_suffix(".seshao") {
        let clean = if base.is_empty() { "/index" } else { base };
        return rewrite_seshao_ref(prefix, clean, None);
    }
    href.to_string()
}

pub fn mime_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "txt" | "md" | "org" | "seshao" => "text/plain; charset=utf-8",
        "gmi" => "text/gemini; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "mp3" => "audio/mpeg",
        "ogg" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

pub fn list_directory_entries(dir: &Path, content_root: &Path) -> Vec<(String, String, bool)> {
    let mut entries = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return entries;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let file_name = entry.file_name().to_string_lossy().to_string();
        if file_name.starts_with('.') {
            continue;
        }
        let Ok(rel) = path.strip_prefix(content_root) else {
            continue;
        };
        let is_dir = path.is_dir();
        let href = format!("/{}", rel.to_string_lossy().replace('\\', "/"));
        entries.push((file_name, href, is_dir));
    }
    entries.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    entries
}

pub fn plain_text_of(nodes: &[Node]) -> String {
    let mut out = String::new();
    for n in nodes {
        push_plain_text(n, &mut out);
    }
    out
}

fn push_plain_text(node: &Node, out: &mut String) {
    match node {
        Node::Text(s) => out.push_str(s),
        Node::Group(ns)
        | Node::Section { children: ns, .. }
        | Node::Heading { children: ns, .. }
        | Node::Quote(ns)
        | Node::Italic(ns)
        | Node::Bold(ns)
        | Node::Strikethrough(ns)
        | Node::Literal(ns)
        | Node::Foreground { children: ns, .. }
        | Node::Background { children: ns, .. }
        | Node::Font { children: ns, .. }
        | Node::FontSize { children: ns, .. }
        | Node::UnorderedList(ns)
        | Node::OrderedList(ns)
        | Node::Ref { children: ns, .. }
        | Node::Note(ns)
        | Node::Unknown { children: ns, .. } => {
            for n in ns {
                push_plain_text(n, out);
            }
        }
        Node::LiteralBlock { content, .. } => out.push_str(content),
        Node::Image { alt, .. } => out.push_str(alt),
        Node::Line | Node::Table(_) | Node::CustomLogic { .. } => {}
    }
}

/// Fit table column widths so the rendered table (`  | col | col |`) never exceeds `max_width`.
pub fn fit_table_widths(natural: &[usize], max_width: usize) -> Vec<usize> {
    let mut widths = natural.to_vec();
    let num_cols = widths.len();
    if num_cols == 0 {
        return widths;
    }
    let overhead = 3 + 3 * num_cols; // "  |" + " cell |" per column
    let budget = max_width.saturating_sub(overhead).max(num_cols);
    while widths.iter().sum::<usize>() > budget {
        let Some((idx, _)) = widths
            .iter()
            .enumerate()
            .max_by_key(|(_, w)| **w)
        else {
            break;
        };
        if widths[idx] <= 1 {
            break;
        }
        widths[idx] -= 1;
    }
    widths
}

/// Wrap text to `max_width`, hard-breaking any single token wider than `max_width`.
pub fn wrap_cell_lines(text: &str, max_width: usize) -> Vec<String> {
    let limit = max_width.max(1);
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut current = String::new();
        for word in raw_line.split_whitespace() {
            let w_len = word.chars().count();
            if current.is_empty() {
                if w_len <= limit {
                    current.push_str(word);
                } else {
                    push_hard_wrapped(word, limit, &mut out, &mut current);
                }
            } else if current.chars().count() + 1 + w_len <= limit {
                current.push(' ');
                current.push_str(word);
            } else {
                out.push(std::mem::take(&mut current));
                if w_len <= limit {
                    current.push_str(word);
                } else {
                    push_hard_wrapped(word, limit, &mut out, &mut current);
                }
            }
        }
        if !current.is_empty() {
            out.push(current);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn push_hard_wrapped(word: &str, limit: usize, out: &mut Vec<String>, current: &mut String) {
    let mut chunk = String::new();
    for ch in word.chars() {
        if chunk.chars().count() == limit {
            out.push(std::mem::take(&mut chunk));
        }
        chunk.push(ch);
    }
    *current = chunk;
}

pub fn wrap_lines(text: &str, max_width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut current = String::new();
        for word in raw_line.split_whitespace() {
            if current.is_empty() {
                current.push_str(word);
            } else if current.chars().count() + 1 + word.chars().count() <= max_width {
                current.push(' ');
                current.push_str(word);
            } else {
                out.push(current);
                current = word.to_string();
            }
        }
        if !current.is_empty() {
            out.push(current);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}
