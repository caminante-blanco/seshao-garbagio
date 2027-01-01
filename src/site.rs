use crate::ast::{Document, Node};
use crate::config::Config;
use crate::eval::{eval_document_with, load_upstream_env};
use crate::parser::parse_document;
use crate::render::{self, mime_type_for};
use flate2::Compression;
use flate2::write::GzEncoder;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

/// Files up to 16 MiB are cached in RAM; larger files store a pre-validated path for streaming.
pub const MAX_IN_MEMORY_STATIC_BYTES: usize = 16 * 1024 * 1024;
pub const MIN_GZIP_BYTES: usize = 256;
pub const MAX_PREBAKED_WIRE_BYTES: usize = 64 * 1024;
pub const HTTP_KEEP_ALIVE_TIMEOUT_SECS: u64 = 15;
pub const MAX_HTTP_REQUESTS_PER_CONN: usize = 100;

pub fn cache_control_for(content_type: &str) -> &'static str {
    if content_type.starts_with("font/") {
        "Cache-Control: public, max-age=31536000, immutable\r\n"
    } else if content_type.starts_with("text/css")
        || content_type.starts_with("text/javascript")
        || content_type.starts_with("image/")
        || content_type.starts_with("audio/")
    {
        "Cache-Control: public, max-age=86400\r\n"
    } else if content_type.starts_with("application/atom+xml")
        || content_type.starts_with("application/rss+xml")
        || content_type.starts_with("application/feed+json")
    {
        "Cache-Control: public, max-age=300\r\n"
    } else {
        ""
    }
}

/// Complete pre-formatted HTTP/1.1 wire responses (`headers + body`) so hot `GET` requests
/// perform a single `write_all` of an immutable slice with zero `format!`, allocation, or copy.
#[derive(Debug, Clone)]
pub struct PrebakedWire {
    pub plain_ka: Arc<[u8]>,
    pub plain_close: Arc<[u8]>,
    pub gz_ka: Option<Arc<[u8]>>,
    pub gz_close: Option<Arc<[u8]>>,
    pub not_mod_ka: Arc<[u8]>,
    pub not_mod_close: Arc<[u8]>,
}

fn build_wire(
    content_type: &str,
    etag: &str,
    cache_hdr: &str,
    vary_hdr: &str,
    enc_hdr: &str,
    conn_hdr: &str,
    payload: &[u8],
) -> Arc<[u8]> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{enc_hdr}{vary_hdr}ETag: {etag}\r\n{cache_hdr}X-Content-Type-Options: nosniff\r\n{conn_hdr}\r\n",
        payload.len()
    );
    let mut out = Vec::with_capacity(head.len() + payload.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(payload);
    Arc::from(out.into_boxed_slice())
}

fn build_304(etag: &str, cache_hdr: &str, vary_hdr: &str, conn_hdr: &str) -> Arc<[u8]> {
    let head = format!(
        "HTTP/1.1 304 Not Modified\r\nETag: {etag}\r\n{cache_hdr}{vary_hdr}X-Content-Type-Options: nosniff\r\n{conn_hdr}\r\n"
    );
    Arc::from(head.into_bytes().into_boxed_slice())
}

fn prebake_wire(
    mime: &str,
    bytes: &[u8],
    gzip: Option<&[u8]>,
    etag: &str,
) -> Option<PrebakedWire> {
    if bytes.len() > MAX_PREBAKED_WIRE_BYTES {
        return None;
    }
    let cache_hdr = cache_control_for(mime);
    let vary_hdr = if is_compressible_mime(mime) {
        "Vary: Accept-Encoding\r\n"
    } else {
        ""
    };
    let ka_hdr = format!(
        "Connection: keep-alive\r\nKeep-Alive: timeout={HTTP_KEEP_ALIVE_TIMEOUT_SECS}, max={MAX_HTTP_REQUESTS_PER_CONN}\r\n"
    );
    let close_hdr = "Connection: close\r\n";
    let (gz_ka, gz_close) = match gzip {
        Some(gz) => (
            Some(build_wire(
                mime,
                etag,
                cache_hdr,
                vary_hdr,
                "Content-Encoding: gzip\r\n",
                &ka_hdr,
                gz,
            )),
            Some(build_wire(
                mime,
                etag,
                cache_hdr,
                vary_hdr,
                "Content-Encoding: gzip\r\n",
                close_hdr,
                gz,
            )),
        ),
        None => (None, None),
    };
    Some(PrebakedWire {
        plain_ka: build_wire(mime, etag, cache_hdr, vary_hdr, "", &ka_hdr, bytes),
        plain_close: build_wire(mime, etag, cache_hdr, vary_hdr, "", close_hdr, bytes),
        gz_ka,
        gz_close,
        not_mod_ka: build_304(etag, cache_hdr, vary_hdr, &ka_hdr),
        not_mod_close: build_304(etag, cache_hdr, vary_hdr, close_hdr),
    })
}

pub fn is_compressible_mime(content_type: &str) -> bool {
    content_type.starts_with("text/")
        || content_type.starts_with("application/json")
        || content_type.starts_with("application/xml")
        || content_type.starts_with("application/atom+xml")
        || content_type.starts_with("application/rss+xml")
        || content_type.starts_with("application/feed+json")
        || content_type.starts_with("image/svg+xml")
}

pub fn fnv1a_64_etag(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("W/\"{hash:016x}-{:x}\"", bytes.len())
}

pub fn gzip_compress(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::with_capacity(bytes.len() / 2), Compression::fast());
    enc.write_all(bytes).ok()?;
    let out = enc.finish().ok()?;
    if out.len() < bytes.len() {
        Some(out)
    } else {
        None
    }
}

/// Pre-computed HTTP representation (identity bytes, optional gzip bytes, and weak ETag).
/// Lives inside an immutable `Site` snapshot so any filesystem change atomically replaces it.
#[derive(Debug, Clone)]
pub struct PreparedBody {
    pub bytes: Arc<[u8]>,
    pub gzip: Option<Arc<[u8]>>,
    pub etag: String,
    pub prebaked: Option<PrebakedWire>,
}

impl PreparedBody {
    pub fn from_vec(mime: &str, bytes: Vec<u8>) -> Self {
        let etag = fnv1a_64_etag(&bytes);
        let gzip = if is_compressible_mime(mime) && bytes.len() >= MIN_GZIP_BYTES {
            gzip_compress(&bytes).map(|v| Arc::from(v.into_boxed_slice()))
        } else {
            None
        };
        let prebaked = prebake_wire(mime, &bytes, gzip.as_deref(), &etag);
        Self {
            bytes: Arc::from(bytes.into_boxed_slice()),
            gzip,
            etag,
            prebaked,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CachedDoc {
    /// Pre-evaluated default document (no `:-with` wrapper).
    pub default: Arc<Document>,
    /// Pre-evaluated `:-with` wrapper variants (only valid 1-arg `def`s in scope).
    pub wrappers: HashMap<String, Arc<Document>>,
    /// Pre-rendered HTML (+ gzip + ETag) for the default document.
    pub default_html: Option<PreparedBody>,
    /// Pre-rendered HTML (+ gzip + ETag) for each `:-with` wrapper variant.
    pub wrapper_html: HashMap<String, PreparedBody>,
    /// Pre-rendered Gemini body for default and each `:-with` wrapper.
    pub default_gemini: Option<Arc<[u8]>>,
    pub wrapper_gemini: HashMap<String, Arc<[u8]>>,
    /// Pre-rendered Spartan body for default and each `:-with` wrapper.
    pub default_spartan: Option<Arc<[u8]>>,
    pub wrapper_spartan: HashMap<String, Arc<[u8]>>,
    /// Pre-rendered Finger body for default and each `:-with` wrapper.
    pub default_finger: Option<Arc<[u8]>>,
    pub wrapper_finger: HashMap<String, Arc<[u8]>>,
    /// Relative path inside `content_root` (used for Finger level listing labels).
    pub file_name: String,
}

impl CachedDoc {
    pub fn get(&self, with: Option<&str>) -> Option<Arc<Document>> {
        match with {
            None => Some(Arc::clone(&self.default)),
            Some(name) => self.wrappers.get(name).cloned(),
        }
    }

    pub fn get_html(&self, with: Option<&str>) -> Option<PreparedBody> {
        match with {
            None => self.default_html.clone(),
            Some(name) => self.wrapper_html.get(name).cloned(),
        }
    }

    pub fn get_gemini(&self, with: Option<&str>) -> Option<Arc<[u8]>> {
        match with {
            None => self.default_gemini.clone(),
            Some(name) => self.wrapper_gemini.get(name).cloned(),
        }
    }

    pub fn get_spartan(&self, with: Option<&str>) -> Option<Arc<[u8]>> {
        match with {
            None => self.default_spartan.clone(),
            Some(name) => self.wrapper_spartan.get(name).cloned(),
        }
    }

    pub fn get_finger(&self, with: Option<&str>) -> Option<Arc<[u8]>> {
        match with {
            None => self.default_finger.clone(),
            Some(name) => self.wrapper_finger.get(name).cloned(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum StaticEntry {
    InMemory {
        mime: &'static str,
        bytes: Arc<[u8]>,
        gzip: Option<Arc<[u8]>>,
        etag: String,
        prebaked: Option<PrebakedWire>,
    },
    /// Pre-validated canonical path strictly inside `content_root` (never built from request input).
    OnDisk {
        mime: &'static str,
        len: u64,
        path: PathBuf,
    },
}

/// Lightweight snapshot of `(relative_path, byte_len, mtime)` used for change detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteFingerprint(Vec<(String, u64, Option<SystemTime>)>);

/// Immutable in-memory virtual site map. Request handlers only perform `HashMap` lookups and
/// never construct OS paths from user input.
#[derive(Debug)]
pub struct Site {
    /// Normalized `.seshao` document stems (e.g., `"/index"`, `"/coolbeanz"`, `"/sub/nested"`).
    pub docs: HashMap<String, CachedDoc>,
    /// Exact literal static paths (includes `*.seshao` and `.seshao` dotfiles; excludes all other dotfiles).
    pub static_files: HashMap<String, StaticEntry>,
    /// Pre-computed directory listings (dotfiles hidden from listings).
    pub dirs: HashMap<String, Vec<(String, String, bool)>>,
    /// Pre-rendered HTML (+ gzip + ETag) directory listing pages keyed by normalized dir key.
    pub dir_html: HashMap<String, PreparedBody>,
    /// Pre-rendered reverse-chronological Finger level pages (keyed by `""` / `"/sub"`).
    pub finger_levels: HashMap<String, String>,
    /// Optional sanitized `/fonts/fonts.css` contents for inlining into HTML `<style>`.
    pub inline_fonts_css: Option<String>,
    /// Optional first `.woff2` font href parsed from `inline_fonts_css` for `<link rel="preload">`.
    pub preload_font_href: Option<String>,
    pub fingerprint: SiteFingerprint,
}

/// Compute a cheap fingerprint of every indexable file under `content_root` without reading file contents.
pub fn compute_fingerprint(content_root: &Path) -> SiteFingerprint {
    let mut items = Vec::new();
    let mut visited = HashSet::new();
    if let Ok(canon_root) = content_root.canonicalize() {
        visited.insert(canon_root);
    }
    collect_fingerprint(content_root, content_root, &mut visited, &mut items);
    items.sort();
    SiteFingerprint(items)
}

fn collect_fingerprint(
    content_root: &Path,
    dir: &Path,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<(String, u64, Option<SystemTime>)>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        // Skip all dotfiles except `.seshao`.
        if name.starts_with('.') && name != ".seshao" {
            continue;
        }
        let path = entry.path();
        let Ok(canon) = path.canonicalize() else {
            continue;
        };
        if !canon.starts_with(content_root) {
            continue;
        }
        let Ok(meta) = fs::metadata(&canon) else {
            continue;
        };
        if meta.is_dir() {
            if entry.file_type().is_ok_and(|ft| ft.is_symlink()) {
                continue;
            }
            if visited.insert(canon.clone()) {
                collect_fingerprint(content_root, &canon, visited, out);
            }
        } else if meta.is_file()
            && let Ok(rel) = path.strip_prefix(content_root)
        {
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            out.push((rel_str, meta.len(), meta.modified().ok()));
        }
    }
}

/// Walk `content_root` once and build a complete, immutable `Site` snapshot.
pub fn build_site(cfg: &Config, finger_base_url: &str) -> Result<Site, String> {
    let root = &cfg.content_root;
    let fingerprint = compute_fingerprint(root);

    let mut docs: HashMap<String, CachedDoc> = HashMap::new();
    let mut static_files: HashMap<String, StaticEntry> = HashMap::new();
    let mut dirs: HashMap<String, Vec<(String, String, bool)>> = HashMap::new();
    // Track per-directory posts & child subdirs for Finger level linearization.
    let mut dir_posts: BTreeMap<String, Vec<(String, String, Arc<Document>)>> = BTreeMap::new();
    let mut dir_subdirs: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();

    let mut visited = HashSet::new();
    if let Ok(canon_root) = root.canonicalize() {
        visited.insert(canon_root);
    }

    walk_dir(
        cfg,
        root,
        root,
        &mut visited,
        &mut docs,
        &mut static_files,
        &mut dirs,
        &mut dir_posts,
        &mut dir_subdirs,
    )?;

    // Build pre-rendered Finger level views + in-memory Atom/RSS/JSON/Gemfeed feeds (zero on-disk state).
    // Note: `:-id` collision checking is a seshao-garbagio build-time linter, not part of SPEC.md.
    let feed_host = match cfg.public_host.as_deref() {
        Some(h) if !h.trim().is_empty() => h.trim(),
        _ => {
            eprintln!("WARN: public_host is unset; feed URLs will use 'localhost'");
            "localhost"
        }
    };
    let site_url = format!("https://{feed_host}/");
    let mut seen_ids: HashMap<String, String> = HashMap::new();
    let mut all_feed_items: Vec<render::feed::FeedItem> = Vec::new();
    let mut dir_feed_items: BTreeMap<String, Vec<render::feed::FeedItem>> = BTreeMap::new();

    let mut stems_sorted: Vec<&String> = docs.keys().collect();
    stems_sorted.sort();
    for stem in stems_sorted {
        let doc = &docs[stem].default;
        if let Some(raw_id) = doc
            .metadata
            .get("id")
            .map(|v| v.as_str_lossy().trim().to_string())
            .filter(|s| !s.is_empty())
        {
            if let Some(prev_stem) = seen_ids.insert(raw_id.clone(), stem.clone()) {
                return Err(format!(
                    "duplicate :-id '{raw_id}' in {prev_stem}.seshao and {stem}.seshao"
                ));
            }
        }
        if let Some(item) = render::feed::build_feed_item(doc, cfg, feed_host, stem) {
            // Propagate into every ancestor directory feed so nested posts appear at parent levels.
            let mut cursor = stem.as_str();
            while let Some((parent, _)) = cursor.rsplit_once('/') {
                if parent.is_empty() {
                    break;
                }
                dir_feed_items
                    .entry(parent.to_string())
                    .or_default()
                    .push(item.clone());
                cursor = parent;
            }
            all_feed_items.push(item);
        }
    }

    let insert_feed = |static_files: &mut HashMap<String, StaticEntry>,
                       path: String,
                       mime: &'static str,
                       body: String| {
        if static_files.contains_key(&path) {
            eprintln!("WARN: generated feed '{path}' shadows an existing static file on disk");
        }
        let prepared = PreparedBody::from_vec(mime, body.into_bytes());
        static_files.insert(
            path,
            StaticEntry::InMemory {
                mime,
                bytes: prepared.bytes,
                gzip: prepared.gzip,
                etag: prepared.etag,
                prebaked: prepared.prebaked,
            },
        );
    };

    all_feed_items.sort_by(|a, b| {
        b.sort_epoch
            .cmp(&a.sort_epoch)
            .then_with(|| a.link.cmp(&b.link))
    });
    let feed_author = cfg.site_author.as_deref().unwrap_or(&cfg.site_title);
    let root_atom = render::feed::render_atom(
        &cfg.site_title,
        feed_author,
        &site_url,
        &format!("https://{feed_host}/atom.xml"),
        &all_feed_items,
    );
    insert_feed(
        &mut static_files,
        "/atom.xml".to_string(),
        "application/atom+xml; charset=utf-8",
        root_atom,
    );
    let root_rss = render::feed::render_rss(
        &cfg.site_title,
        &site_url,
        &format!("https://{feed_host}/rss.xml"),
        &all_feed_items,
    );
    insert_feed(
        &mut static_files,
        "/rss.xml".to_string(),
        "application/rss+xml; charset=utf-8",
        root_rss,
    );
    let root_gmi = render::feed::render_gemfeed(&cfg.site_title, feed_host, &all_feed_items);
    insert_feed(
        &mut static_files,
        "/feed.gmi".to_string(),
        "text/gemini; charset=utf-8",
        root_gmi,
    );
    let root_json = render::feed::render_json_feed(
        &cfg.site_title,
        &site_url,
        &format!("https://{feed_host}/feed.json"),
        &all_feed_items,
    );
    insert_feed(
        &mut static_files,
        "/feed.json".to_string(),
        "application/feed+json; charset=utf-8",
        root_json,
    );
    let mut sitemap_entries: Vec<(String, Option<String>)> = docs
        .iter()
        .map(|(stem, cached)| {
            let lastmod = cached
                .default
                .metadata
                .get("created-at")
                .map(|v| v.as_str_lossy().trim().to_string())
                .filter(|s| !s.is_empty());
            (stem.clone(), lastmod)
        })
        .collect();
    sitemap_entries.sort_by(|a, b| a.0.cmp(&b.0));
    let root_sitemap = render::feed::render_sitemap(feed_host, &sitemap_entries);
    insert_feed(
        &mut static_files,
        "/sitemap.xml".to_string(),
        "application/xml; charset=utf-8",
        root_sitemap,
    );
    for (dir_key, mut items) in dir_feed_items {
        items.sort_by(|a, b| {
            b.sort_epoch
                .cmp(&a.sort_epoch)
                .then_with(|| a.link.cmp(&b.link))
        });
        let feed_title = format!("{} — {dir_key}", cfg.site_title);
        let dir_url_path = render::feed::encode_uri_path(&dir_key);
        let dir_url = format!("https://{feed_host}{dir_url_path}/");
        let atom_xml = render::feed::render_atom(
            &feed_title,
            feed_author,
            &dir_url,
            &format!("https://{feed_host}{dir_url_path}/atom.xml"),
            &items,
        );
        insert_feed(
            &mut static_files,
            format!("{dir_key}/atom.xml"),
            "application/atom+xml; charset=utf-8",
            atom_xml,
        );
        let rss_xml = render::feed::render_rss(
            &feed_title,
            &dir_url,
            &format!("https://{feed_host}{dir_url_path}/rss.xml"),
            &items,
        );
        insert_feed(
            &mut static_files,
            format!("{dir_key}/rss.xml"),
            "application/rss+xml; charset=utf-8",
            rss_xml,
        );
        let gmi_feed = render::feed::render_gemfeed(&feed_title, feed_host, &items);
        insert_feed(
            &mut static_files,
            format!("{dir_key}/feed.gmi"),
            "text/gemini; charset=utf-8",
            gmi_feed,
        );
        let json_feed = render::feed::render_json_feed(
            &feed_title,
            &dir_url,
            &format!("https://{feed_host}{dir_url_path}/feed.json"),
            &items,
        );
        insert_feed(
            &mut static_files,
            format!("{dir_key}/feed.json"),
            "application/feed+json; charset=utf-8",
            json_feed,
        );
    }

    // Pre-extract `/fonts/fonts.css` for inlining directly into HTML `<style>`.
    let inline_fonts_css = match static_files.get("/fonts/fonts.css") {
        Some(StaticEntry::InMemory { bytes, .. }) if bytes.len() <= 64 * 1024 => {
            std::str::from_utf8(bytes)
                .ok()
                .filter(|s| !s.to_ascii_lowercase().contains("</style"))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        }
        _ => None,
    };
    let preload_font_href = inline_fonts_css
        .as_deref()
        .and_then(extract_first_woff2_href);

    // Propagate each wrapper's active `:-with` name onto outgoing `:-seshao` links that omit
    // an explicit `:-with`, provided the target document actually defines that wrapper.
    // Because this rewrites the AST inside the immutable `Site` snapshot before rendering,
    // HTTP, HTTPS, Gopher, Gemini, Spartan, Finger, Telnet, and SSH all stay consistent with
    // zero cookies, sessions, or JS.
    let wrapper_targets: HashMap<String, HashSet<String>> = docs
        .iter()
        .map(|(stem, c)| (stem.clone(), c.wrappers.keys().cloned().collect()))
        .collect();
    for cached in docs.values_mut() {
        for (wname, wdoc) in cached.wrappers.iter_mut() {
            let rewritten = inherit_with_in_doc(wdoc, wname, |uri| {
                target_has_wrapper(&wrapper_targets, &cfg.seshao_prefix, uri, wname)
            });
            *wdoc = Arc::new(rewritten);
        }
    }

    // Pre-render HTML (+ gzip + ETag), Gemini, Spartan, and Finger bodies for every document
    // and `:-with` wrapper inside the immutable `Site` snapshot so requests serve straight from RAM.
    for (route_key, cached) in docs.iter_mut() {
        let canonical_url = canonical_url_for_key(cfg, route_key);
        let html = render::html::render_document_with_assets(
            &cached.default,
            cfg,
            inline_fonts_css.as_deref(),
            preload_font_href.as_deref(),
            canonical_url.as_deref(),
        );
        cached.default_html = Some(PreparedBody::from_vec(
            "text/html; charset=utf-8",
            html.into_bytes(),
        ));
        cached.default_gemini = Some(Arc::from(
            render::gemini::render_document(&cached.default, cfg, "gemini")
                .into_bytes()
                .into_boxed_slice(),
        ));
        cached.default_spartan = Some(Arc::from(
            render::gemini::render_document(&cached.default, cfg, "spartan")
                .into_bytes()
                .into_boxed_slice(),
        ));
        cached.default_finger = Some(Arc::from(
            render::finger::render_document(&cached.default, cfg, "finger", finger_base_url)
                .into_bytes()
                .into_boxed_slice(),
        ));
        let mut w_html = HashMap::with_capacity(cached.wrappers.len());
        let mut w_gemini = HashMap::with_capacity(cached.wrappers.len());
        let mut w_spartan = HashMap::with_capacity(cached.wrappers.len());
        let mut w_finger = HashMap::with_capacity(cached.wrappers.len());
        for (wname, wdoc) in &cached.wrappers {
            let rendered = render::html::render_document_with_assets(
                wdoc,
                cfg,
                inline_fonts_css.as_deref(),
                preload_font_href.as_deref(),
                canonical_url.as_deref(),
            );
            w_html.insert(
                wname.clone(),
                PreparedBody::from_vec("text/html; charset=utf-8", rendered.into_bytes()),
            );
            w_gemini.insert(
                wname.clone(),
                Arc::from(
                    render::gemini::render_document(wdoc, cfg, "gemini")
                        .into_bytes()
                        .into_boxed_slice(),
                ),
            );
            w_spartan.insert(
                wname.clone(),
                Arc::from(
                    render::gemini::render_document(wdoc, cfg, "spartan")
                        .into_bytes()
                        .into_boxed_slice(),
                ),
            );
            w_finger.insert(
                wname.clone(),
                Arc::from(
                    render::finger::render_document(wdoc, cfg, "finger", finger_base_url)
                        .into_bytes()
                        .into_boxed_slice(),
                ),
            );
        }
        cached.wrapper_html = w_html;
        cached.wrapper_gemini = w_gemini;
        cached.wrapper_spartan = w_spartan;
        cached.wrapper_finger = w_finger;
    }

    // Pre-render HTML directory listing pages (+ gzip + ETag).
    let mut dir_html: HashMap<String, PreparedBody> = HashMap::with_capacity(dirs.len());
    for (dir_key, entries) in &dirs {
        let label = if dir_key.is_empty() {
            "/".to_string()
        } else {
            format!("{dir_key}/")
        };
        let title = format!("Index of {label}");
        let html = render::html::render_directory(cfg, &title, entries);
        dir_html.insert(
            dir_key.clone(),
            PreparedBody::from_vec("text/html; charset=utf-8", html.into_bytes()),
        );
    }

    // Determine which directories have `.seshao` posts directly or in descendants so
    // asset-only directories (like `fonts/`) are omitted from Finger `Nested levels:`.
    let mut dirs_with_posts: HashSet<String> = HashSet::new();
    for (dk, posts) in &dir_posts {
        if !posts.is_empty() {
            let mut cur = dk.as_str();
            loop {
                dirs_with_posts.insert(cur.to_string());
                if cur.is_empty() {
                    break;
                }
                cur = match cur.rsplit_once('/') {
                    Some((parent, _)) => parent,
                    None => "",
                };
            }
        }
    }

    // Build pre-rendered Finger level views for root and directories containing `.seshao` posts.
    let mut finger_levels: HashMap<String, String> = HashMap::new();
    let all_dir_keys: Vec<String> = dirs.keys().cloned().collect();
    for dir_key in all_dir_keys {
        if !dir_key.is_empty() && !dirs_with_posts.contains(&dir_key) {
            continue;
        }
        let mut posts = dir_posts.remove(&dir_key).unwrap_or_default();
        let mut subdirs: Vec<(String, String)> = dir_subdirs
            .remove(&dir_key)
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, href)| {
                let child_key = Site::normalize_dir_key(href);
                dirs_with_posts.contains(&child_key)
            })
            .collect();
        posts.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        subdirs.sort_by(|a, b| a.0.cmp(&b.0));

        let mut out = String::new();
        for (idx, (_, _, doc)) in posts.iter().enumerate() {
            if idx > 0 {
                out.push_str("\r\n");
                out.push_str(&"=".repeat(70));
                out.push_str("\r\n\r\n");
            }
            out.push_str(&render::finger::render_document(
                doc,
                cfg,
                "finger",
                finger_base_url,
            ));
        }

        if !subdirs.is_empty() {
            out.push_str("\r\n");
            out.push_str(&"=".repeat(70));
            out.push_str("\r\nSubdirectories:\r\n");
            let base = finger_base_url.trim_end_matches('/');
            for (name, href) in &subdirs {
                out.push_str(&format!("  {name}/ -> {base}{href}\r\n"));
            }
        }

        if posts.is_empty() && subdirs.is_empty() {
            out.push_str("No .seshao posts at this level.\r\n");
        }

        finger_levels.insert(dir_key, render::finger::sanitize_finger_ascii(&out));
    }

    Ok(Site {
        docs,
        static_files,
        dirs,
        dir_html,
        finger_levels,
        inline_fonts_css,
        preload_font_href,
        fingerprint,
    })
}

fn target_has_wrapper(
    wrapper_targets: &HashMap<String, HashSet<String>>,
    seshao_prefix: &str,
    uri: &str,
    wrapper: &str,
) -> bool {
    if uri.starts_with('#') || render::has_uri_scheme(uri) {
        return false;
    }
    let clean = uri
        .split('?')
        .next()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("");
    let pfx = seshao_prefix.trim_end_matches('/');
    let rel = if !pfx.is_empty() && clean.starts_with(&format!("{pfx}/")) {
        &clean[pfx.len()..]
    } else if !pfx.is_empty() && clean == pfx {
        "/"
    } else {
        clean
    };
    if rel.ends_with(".seshao") {
        return false;
    }
    let stem = rel
        .strip_suffix(".html")
        .or_else(|| rel.strip_suffix(".txt"))
        .or_else(|| rel.strip_suffix(".gmi"))
        .or_else(|| rel.strip_suffix(".gopher"))
        .unwrap_or(rel);
    let trimmed = stem.trim_end_matches('/');
    let key = if trimmed.is_empty() || trimmed == "/" {
        "/index".to_string()
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };
    if let Some(ws) = wrapper_targets.get(&key) {
        return ws.contains(wrapper);
    }
    let index_key = format!("{key}/index");
    wrapper_targets
        .get(&index_key)
        .is_some_and(|ws| ws.contains(wrapper))
}

fn inherit_with_in_doc(
    doc: &Document,
    active_with: &str,
    can_inherit: impl Fn(&str) -> bool,
) -> Document {
    let mut out = doc.clone();
    inherit_with_in_nodes(&mut out.body, active_with, &can_inherit);
    out
}

fn inherit_with_in_nodes(
    nodes: &mut [Node],
    active_with: &str,
    can_inherit: &impl Fn(&str) -> bool,
) {
    for node in nodes {
        match node {
            Node::Ref {
                uri,
                is_seshao: true,
                with,
                children,
                ..
            } => {
                if with.is_none() && can_inherit(uri) {
                    *with = Some(active_with.to_string());
                }
                inherit_with_in_nodes(children, active_with, can_inherit);
            }
            Node::Ref { children, .. }
            | Node::Group(children)
            | Node::Section { children, .. }
            | Node::Heading { children, .. }
            | Node::Quote(children)
            | Node::Italic(children)
            | Node::Bold(children)
            | Node::Strikethrough(children)
            | Node::Literal(children)
            | Node::Foreground { children, .. }
            | Node::Background { children, .. }
            | Node::Font { children, .. }
            | Node::FontSize { children, .. }
            | Node::UnorderedList(children)
            | Node::OrderedList(children)
            | Node::Note(children)
            | Node::Unknown { children, .. } => {
                inherit_with_in_nodes(children, active_with, can_inherit);
            }
            Node::Table(rows) => {
                for row in rows {
                    for cell in &mut row.cells {
                        inherit_with_in_nodes(cell, active_with, can_inherit);
                    }
                }
            }
            Node::Text(_)
            | Node::Line
            | Node::LiteralBlock { .. }
            | Node::Image { .. }
            | Node::CustomLogic { .. } => {}
        }
    }
}

fn extract_first_woff2_href(css: &str) -> Option<String> {
    let mut rest = css;
    while let Some(idx) = rest.find("url(") {
        let after = rest[idx + 4..].trim_start();
        let (candidate, next_rest) = if let Some(q) = after.strip_prefix('"') {
            let end = q.find('"')?;
            (&q[..end], &q[end + 1..])
        } else if let Some(q) = after.strip_prefix('\'') {
            let end = q.find('\'')?;
            (&q[..end], &q[end + 1..])
        } else {
            let end = after.find(')')?;
            (after[..end].trim(), &after[end + 1..])
        };
        if candidate.starts_with('/')
            && !candidate.starts_with("//")
            && candidate.ends_with(".woff2")
            && !candidate
                .chars()
                .any(|c| c.is_control() || matches!(c, '"' | '\'' | '<' | '>' | ' '))
        {
            return Some(candidate.to_string());
        }
        rest = next_rest;
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn walk_dir(
    cfg: &Config,
    content_root: &Path,
    dir: &Path,
    visited: &mut HashSet<PathBuf>,
    docs: &mut HashMap<String, CachedDoc>,
    static_files: &mut HashMap<String, StaticEntry>,
    dirs: &mut HashMap<String, Vec<(String, String, bool)>>,
    dir_posts: &mut BTreeMap<String, Vec<(String, String, Arc<Document>)>>,
    dir_subdirs: &mut BTreeMap<String, Vec<(String, String)>>,
) -> Result<(), String> {
    let rel_dir = dir
        .strip_prefix(content_root)
        .map_err(|e| format!("failed to strip prefix: {e}"))?;
    let dir_key = if rel_dir.as_os_str().is_empty() {
        String::new()
    } else {
        format!("/{}", rel_dir.to_string_lossy().replace('\\', "/"))
    };

    let mut listing: Vec<(String, String, bool)> = Vec::new();
    let rd = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?;

    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let is_dotfile = name.starts_with('.');
        // Strictly ignore all dotfiles/dotdirs except literal `.seshao` files.
        if is_dotfile && name != ".seshao" {
            continue;
        }

        let raw_path = entry.path();
        let Ok(canon) = raw_path.canonicalize() else {
            continue;
        };
        if !canon.starts_with(content_root) {
            continue;
        }
        let Ok(meta) = fs::metadata(&canon) else {
            continue;
        };
        let Ok(rel) = raw_path.strip_prefix(content_root) else {
            continue;
        };
        let url_path = format!("/{}", rel.to_string_lossy().replace('\\', "/"));

        if meta.is_dir() {
            if is_dotfile || entry.file_type().is_ok_and(|ft| ft.is_symlink()) {
                continue;
            }
            if !visited.insert(canon.clone()) {
                continue;
            }
            listing.push((name.clone(), url_path.clone(), true));
            dir_subdirs
                .entry(dir_key.clone())
                .or_default()
                .push((name, format!("{url_path}/")));
            walk_dir(
                cfg,
                content_root,
                &canon,
                visited,
                docs,
                static_files,
                dirs,
                dir_posts,
                dir_subdirs,
            )?;
        } else if meta.is_file() {
            // Index literal static file (including `.seshao` dotfiles and `*.seshao` sources).
            let mime = mime_type_for(&raw_path);
            let static_entry = if meta.len() <= MAX_IN_MEMORY_STATIC_BYTES as u64 {
                let bytes = fs::read(&canon)
                    .map_err(|e| format!("failed to read {}: {e}", canon.display()))?;
                let prepared = PreparedBody::from_vec(mime, bytes);
                StaticEntry::InMemory {
                    mime,
                    bytes: prepared.bytes,
                    gzip: prepared.gzip,
                    etag: prepared.etag,
                    prebaked: prepared.prebaked,
                }
            } else {
                StaticEntry::OnDisk {
                    mime,
                    len: meta.len(),
                    path: canon.clone(),
                }
            };
            static_files.insert(url_path.clone(), static_entry);

            // Keep dotfiles (including `.seshao`) out of visible directory listings.
            if !is_dotfile {
                listing.push((name.clone(), url_path.clone(), false));
            }

            // If this is a named `*.seshao` document (not the `.seshao` dotfile), parse & eval it.
            if !is_dotfile && raw_path.extension().and_then(|e| e.to_str()) == Some("seshao") {
                let stem = url_path.strip_suffix(".seshao").unwrap_or(&url_path);
                let src = fs::read_to_string(&canon)
                    .map_err(|e| format!("failed to read {}: {e}", canon.display()))?;
                let exprs =
                    parse_document(&src).map_err(|e| format!("in {}: {e}", canon.display()))?;
                let base_env = load_upstream_env(content_root, &canon)?;
                let default_doc = eval_document_with(&exprs, base_env.clone(), None)
                    .map_err(|e| format!("in {}: {e}", canon.display()))?;
                let default_arc = Arc::new(default_doc);

                // Pre-evaluate valid 1-argument `def` wrapper variants from upstream `.seshao`.
                let mut wrappers = HashMap::new();
                for wname in base_env.one_arg_macros() {
                    if let Ok(wdoc) = eval_document_with(&exprs, base_env.clone(), Some(&wname)) {
                        wrappers.insert(wname, Arc::new(wdoc));
                    }
                }

                let date = default_arc
                    .metadata
                    .get("created-at")
                    .map(|v| v.as_str_lossy())
                    .unwrap_or_default();
                dir_posts
                    .entry(dir_key.clone())
                    .or_default()
                    .push((date, name.clone(), Arc::clone(&default_arc)));

                docs.insert(
                    stem.to_string(),
                    CachedDoc {
                        default: default_arc,
                        wrappers,
                        default_html: None,
                        wrapper_html: HashMap::new(),
                        default_gemini: None,
                        wrapper_gemini: HashMap::new(),
                        default_spartan: None,
                        wrapper_spartan: HashMap::new(),
                        default_finger: None,
                        wrapper_finger: HashMap::new(),
                        file_name: name,
                    },
                );
            }
        }
    }

    listing.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    dirs.insert(dir_key, listing);
    Ok(())
}

impl Site {
    /// Look up a normalized directory key (`""` for root, `"/sub"` for `/sub/`).
    pub fn normalize_dir_key(path: &str) -> String {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() || trimmed == "/" {
            String::new()
        } else if trimmed.starts_with('/') {
            trimmed.to_string()
        } else {
            format!("/{trimmed}")
        }
    }

    /// Look up a `.seshao` document by virtual stem (e.g., `""`, `"/"`, `"/coolbeanz"`, `"/sub/"`).
    pub fn get_doc_by_stem(&self, stem: &str) -> Option<&CachedDoc> {
        let trimmed = stem.trim_end_matches('/');
        if trimmed.is_empty() || trimmed == "/" {
            return self.docs.get("/index");
        }
        let with_slash = if trimmed.starts_with('/') {
            trimmed.to_string()
        } else {
            format!("/{trimmed}")
        };
        if let Some(doc) = self.docs.get(&with_slash) {
            return Some(doc);
        }
        if let Some(base) = with_slash.strip_suffix(".seshao")
            && let Some(doc) = self.docs.get(base)
        {
            return Some(doc);
        }
        let index_key = format!("{with_slash}/index");
        self.docs.get(&index_key)
    }

    pub fn get_static(&self, path: &str) -> Option<&StaticEntry> {
        let key = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        self.static_files.get(&key)
    }
}

/// Build the unwrapped canonical URL for a normalized `.seshao` route key
/// (e.g., `"/index"` -> `"https://host/"`, `"/sub/index"` -> `"https://host/sub/"`).
pub fn canonical_url_for_key(cfg: &Config, key: &str) -> Option<String> {
    let host = cfg
        .public_host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())?;
    let scheme = if cfg.https_socket.is_some() {
        "https"
    } else {
        "http"
    };
    if key == "/index" {
        Some(format!("{scheme}://{host}/"))
    } else if let Some(prefix) = key.strip_suffix("/index") {
        Some(format!("{scheme}://{host}{prefix}/"))
    } else if key.starts_with('/') {
        Some(format!("{scheme}://{host}{key}"))
    } else {
        Some(format!("{scheme}://{host}/{key}"))
    }
}

/// Build the unwrapped canonical URL for an incoming HTTP request path.
pub fn canonical_url_for_request(cfg: &Config, req_path: &str) -> Option<String> {
    let path = req_path.split('?').next().unwrap_or(req_path);
    let prefix = cfg.seshao_prefix.trim_end_matches('/');
    let stripped = if !prefix.is_empty() && path.starts_with(prefix) {
        let rest = &path[prefix.len()..];
        if rest.is_empty() || rest.starts_with('/') {
            rest
        } else {
            path
        }
    } else {
        path
    };
    let stem = stripped
        .strip_suffix(".seshao")
        .unwrap_or(stripped)
        .trim_end_matches('/');
    let key = if stem.is_empty() {
        "/index".to_string()
    } else if stem.starts_with('/') {
        stem.to_string()
    } else {
        format!("/{stem}")
    };
    canonical_url_for_key(cfg, &key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CustomLogicConfig;

    #[test]
    fn builds_site_allowing_seshao_dotfile_and_blocking_other_dotfiles() {
        let tmp = std::env::temp_dir().join(format!("seshao_site_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join(".seshao"), "(* :background (# fbf1c7))\n(def :dark (:x) ((* :background (# 282828))) (x))\n").unwrap();
        fs::write(tmp.join(".env"), "SECRET=nope\n").unwrap();
        fs::write(tmp.join("index.seshao"), "(metadata :-title [Hi])\n(text [Hello])\n").unwrap();
        fs::write(tmp.join("hello.txt"), "world").unwrap();

        let cfg = Config {
            content_root: tmp.canonicalize().unwrap(),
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

        let site = build_site(&cfg, "finger://127.0.0.1:7979").unwrap();
        // `.seshao` IS allowed directly as raw text, `.env` is NOT.
        assert!(site.get_static("/.seshao").is_some());
        assert!(site.get_static("/.env").is_none());
        assert!(site.get_static("/hello.txt").is_some());
        // `.seshao` stays hidden from visible directory listings.
        let root_listing = site.dirs.get("").unwrap();
        assert!(!root_listing.iter().any(|(n, _, _)| n == ".seshao" || n == ".env"));
        // Default doc and `:dark` wrapper are pre-evaluated AND pre-rendered to HTML+gzip+ETag.
        let doc = site.get_doc_by_stem("/").unwrap();
        assert_eq!(doc.default.page_background.as_deref(), Some("fbf1c7"));
        assert_eq!(doc.get(Some("dark")).unwrap().page_background.as_deref(), Some("282828"));
        assert!(doc.get(Some("nonexistent")).is_none());
        let html_def = doc.get_html(None).unwrap();
        assert!(std::str::from_utf8(&html_def.bytes).unwrap().contains("fbf1c7"));
        assert!(html_def.gzip.is_some());
        assert!(html_def.etag.starts_with("W/\""));
        let html_dark = doc.get_html(Some("dark")).unwrap();
        assert!(std::str::from_utf8(&html_dark.bytes).unwrap().contains("282828"));
        assert_ne!(html_def.etag, html_dark.etag);
        // Finger level view is pre-rendered.
        assert!(site.finger_levels.get("").unwrap().contains("Hello"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn finger_omits_asset_only_dirs_and_inlines_fonts_css() {
        let tmp = std::env::temp_dir().join(format!("seshao_finger_fonts_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("fonts")).unwrap();
        fs::create_dir_all(tmp.join("posts")).unwrap();
        fs::write(tmp.join("index.seshao"), "(text [Hi \u{2014} world])\n").unwrap();
        fs::write(tmp.join("fonts/fonts.css"), "@font-face { font-family: \"Test\"; }\n").unwrap();
        fs::write(tmp.join("posts/hello.seshao"), "(text [Post])\n").unwrap();

        let cfg = Config {
            content_root: tmp.canonicalize().unwrap(),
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

        let site = build_site(&cfg, "finger://walkercwhite.com").unwrap();
        let root_finger = site.finger_levels.get("").unwrap();
        assert!(root_finger.is_ascii(), "finger output must be ASCII: {root_finger}");
        assert!(root_finger.contains("Hi -- world"));
        assert!(root_finger.contains("posts/ -> finger://walkercwhite.com/posts/"));
        assert!(!root_finger.contains("fonts/"));
        assert!(!site.finger_levels.contains_key("/fonts"));
        assert!(site.finger_levels.contains_key("/posts"));
        assert_eq!(
            site.inline_fonts_css.as_deref(),
            Some("@font-face { font-family: \"Test\"; }")
        );
        assert_eq!(
            extract_first_woff2_href(
                "@font-face { src: url(\"/fonts/ascii.woff2\") format(\"woff2\"); } @font-face { src: url(\"/fonts/ext.woff2\"); }"
            )
            .as_deref(),
            Some("/fonts/ascii.woff2")
        );
        assert_eq!(extract_first_woff2_href("@font-face { src: url(\"https://evil/x.woff2\"); }"), None);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn with_wrapper_inherits_on_seshao_refs_when_target_defines_it() {
        let tmp = std::env::temp_dir().join(format!("seshao_with_inherit_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("sub")).unwrap();
        fs::write(
            tmp.join(".seshao"),
            "(def :light-mode (:x) ((* :background (# ffffff))) (x))\n(def :dark-mode (:x) ((* :background (# 000000))) (x))\n",
        )
        .unwrap();
        fs::write(
            tmp.join("sub/.seshao"),
            "(def :sub-only (:x) ((* :background (# 123456))) (x))\n",
        )
        .unwrap();
        fs::write(
            tmp.join("index.seshao"),
            "(ref :-seshao [/child] [Child])\n(ref :-seshao [/sub/page] [Sub])\n(ref :-seshao [/index] :-with :dark-mode [Dark])\n(ref :-seshao [/child.seshao] [Raw])\n(ref :-uri [https://example.com/] [Ext])\n",
        )
        .unwrap();
        fs::write(tmp.join("child.seshao"), "(text [Child body])\n").unwrap();
        fs::write(
            tmp.join("sub/page.seshao"),
            "(ref :-seshao [/index] [Home])\n",
        )
        .unwrap();

        let cfg = Config {
            content_root: tmp.canonicalize().unwrap(),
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

        let site = build_site(&cfg, "finger://walkercwhite.com").unwrap();
        let idx = site.get_doc_by_stem("/").unwrap();

        // Default page keeps bare links.
        let def_body = idx.get_html(None).unwrap();
        let def_html = std::str::from_utf8(&def_body.bytes).unwrap();
        assert!(def_html.contains(r#"href="/s/child""#));
        assert!(def_html.contains(r#"href="/s/sub/page""#));

        // Light mode propagates to `/child` and `/sub/page`, preserves explicit `dark-mode`,
        // and leaves raw `.seshao` and external URIs untouched.
        let light_body = idx.get_html(Some("light-mode")).unwrap();
        let light_html = std::str::from_utf8(&light_body.bytes).unwrap();
        assert!(light_html.contains(r#"href="/s/child?with=light-mode""#));
        assert!(light_html.contains(r#"href="/s/sub/page?with=light-mode""#));
        assert!(light_html.contains(r#"href="/s/index?with=dark-mode""#));
        assert!(light_html.contains(r#"href="/s/child.seshao""#));
        assert!(!light_html.contains("child.seshao?with="));
        assert!(light_html.contains(r#"href="https://example.com/""#));

        // Finger pre-rendered light-mode variant also inherits `?with=light-mode`.
        let light_finger_buf = idx.get_finger(Some("light-mode")).unwrap();
        let light_finger = std::str::from_utf8(&light_finger_buf).unwrap();
        assert!(light_finger.contains("finger://walkercwhite.com/s/child?with=light-mode"));

        // Subdir-only wrapper does NOT leak onto upward link to `/index` (which lacks `:sub-only`).
        let sub_page = site.get_doc_by_stem("/sub/page").unwrap();
        let sub_only_body = sub_page.get_html(Some("sub-only")).unwrap();
        let sub_only_html = std::str::from_utf8(&sub_only_body.bytes).unwrap();
        assert!(sub_only_html.contains(r#"href="/s/index""#));
        assert!(!sub_only_html.contains("?with=sub-only"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn builds_atom_and_rss_feeds_and_lints_duplicate_ids() {
        let tmp = std::env::temp_dir().join(format!("seshao_feed_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("notes/2026")).unwrap();
        // Undated page must be excluded from feeds.
        fs::write(tmp.join("index.seshao"), "(metadata :-title [Home])\n(text [Hi])\n").unwrap();
        // Deeply nested dated post with :-id and semver.
        fs::write(
            tmp.join("notes/2026/first.seshao"),
            "(metadata :-title [First] :-created-at (= 2026-12-29) :-id [post-1] :-version [2.1.0])\n(text [Body one])\n",
        )
        .unwrap();
        // Dated post without :-id falls back to canonical URL.
        fs::write(
            tmp.join("second.seshao"),
            "(metadata :-title [Second] :-created-at (= 2026-12-30))\n(text [Body two])\n",
        )
        .unwrap();

        let cfg = Config {
            content_root: tmp.canonicalize().unwrap(),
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
            site_author: Some("Walker White".to_string()),
            public_host: Some("walkercwhite.com".to_string()),
            seshao_prefix: "/s".to_string(),
            max_connections: 100,
            max_http_connections: 100,
            max_other_connections: 100,
            max_ssh_connections: 100,
            custom_logic: CustomLogicConfig::default(),
        };

        let site = build_site(&cfg, "finger://walkercwhite.com").unwrap();
        let Some(StaticEntry::InMemory { mime, bytes, .. }) = site.get_static("/atom.xml") else {
            panic!("missing /atom.xml");
        };
        assert_eq!(*mime, "application/atom+xml; charset=utf-8");
        let atom = std::str::from_utf8(bytes).unwrap();
        assert!(atom.contains("<title>Test</title>"));
        assert!(atom.contains("<author><name>Walker White</name></author>"));
        assert!(atom.contains("tag:walkercwhite.com,2026-12-29:post-1:v2"));
        assert!(atom.contains("https://walkercwhite.com/second"));
        assert!(!atom.contains("<title>Home</title>"));

        let Some(StaticEntry::InMemory { mime: rmime, bytes: rbytes, .. }) = site.get_static("/rss.xml") else {
            panic!("missing /rss.xml");
        };
        assert_eq!(*rmime, "application/rss+xml; charset=utf-8");
        let rss = std::str::from_utf8(rbytes).unwrap();
        assert!(rss.contains("tag:walkercwhite.com,2026-12-29:post-1:v2"));

        // Ancestor and nested directory feeds both contain notes/2026/first.seshao.
        let Some(StaticEntry::InMemory { bytes: nbytes, .. }) = site.get_static("/notes/atom.xml") else {
            panic!("missing /notes/atom.xml");
        };
        let notes_atom = std::str::from_utf8(nbytes).unwrap();
        assert!(notes_atom.contains("tag:walkercwhite.com,2026-12-29:post-1:v2"));
        assert!(!notes_atom.contains("Body two"));
        assert!(site.get_static("/notes/2026/atom.xml").is_some());

        // Gemfeed exists at root and per directory.
        let Some(StaticEntry::InMemory { mime: gmime, bytes: gbytes, .. }) = site.get_static("/feed.gmi") else {
            panic!("missing /feed.gmi");
        };
        assert_eq!(*gmime, "text/gemini; charset=utf-8");
        let gmi = std::str::from_utf8(gbytes).unwrap();
        assert!(gmi.contains("=> gemini://walkercwhite.com/notes/2026/first 2026-12-29 First"));
        assert!(site.get_static("/notes/feed.gmi").is_some());
        assert!(site.get_static("/notes/2026/feed.gmi").is_some());

        // JSON Feed 1.1 exists at root and per directory.
        let Some(StaticEntry::InMemory { mime: jmime, bytes: jbytes, .. }) = site.get_static("/feed.json") else {
            panic!("missing /feed.json");
        };
        assert_eq!(*jmime, "application/feed+json; charset=utf-8");
        let jval: serde_json::Value = serde_json::from_slice(jbytes).unwrap();
        assert_eq!(jval["version"], "https://jsonfeed.org/version/1.1");
        assert!(site.get_static("/notes/feed.json").is_some());

        // Duplicate :-id must fail the build-time linter.
        fs::write(
            tmp.join("dup.seshao"),
            "(metadata :-title [Dup] :-created-at (= 2026-12-30) :-id [post-1])\n(text [Oops])\n",
        )
        .unwrap();
        let err = build_site(&cfg, "finger://walkercwhite.com").unwrap_err();
        assert!(err.contains("duplicate :-id 'post-1'"), "unexpected err: {err}");

        let _ = fs::remove_dir_all(&tmp);
    }
}
