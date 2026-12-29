mod ssh;

use seshao_garbagio::ast::Document;
use seshao_garbagio::bake::bake_document;
use seshao_garbagio::config::Config;
use seshao_garbagio::eval::{eval_document_str, eval_document_str_with, load_upstream_env};
use seshao_garbagio::render::{
    self, extract_query_param, extract_with_param, list_directory_entries, mime_type_for,
    percent_decode, resolve_literal_path, resolve_seshao_doc_path,
};
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

fn run_bake_cli(args: &[String]) -> Result<(), String> {
    let (content_root, doc_path) = match args {
        [file] => {
            let doc = PathBuf::from(file)
                .canonicalize()
                .map_err(|e| format!("failed to open {file}: {e}"))?;
            // Walk up while parent directories contain `.seshao`.
            let mut root = doc
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf();
            let mut cur = root.clone();
            while let Some(parent) = cur.parent() {
                if parent.join(".seshao").is_file() {
                    root = parent.to_path_buf();
                }
                cur = parent.to_path_buf();
            }
            (root, doc)
        }
        [cfg_file, file] => {
            let cfg = Config::load(Path::new(cfg_file))?;
            let doc = PathBuf::from(file)
                .canonicalize()
                .map_err(|e| format!("failed to open {file}: {e}"))?;
            (cfg.content_root, doc)
        }
        _ => {
            return Err(
                "usage: seshao-garbagio --bake [config.toml] <file.seshao>".to_string(),
            );
        }
    };

    let env = load_upstream_env(&content_root, &doc_path)?;
    let src = fs::read_to_string(&doc_path)
        .map_err(|e| format!("failed to read {}: {e}", doc_path.display()))?;
    let doc = eval_document_str(&src, env)
        .map_err(|e| format!("in {}: {e}", doc_path.display()))?;
    print!("{}", bake_document(&doc));
    Ok(())
}

#[tokio::main]
async fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(first) = raw_args.first()
        && first == "--bake"
    {
        if let Err(e) = run_bake_cli(&raw_args[1..]) {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return;
    }

    let config_path = raw_args
        .first()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("config.toml"));

    let cfg = match Config::load(&config_path) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };

    println!("content_root: {}", cfg.content_root.display());

    let mut handles = Vec::new();

    if let Some(addr) = cfg.http_socket {
        let c = Arc::clone(&cfg);
        handles.push(tokio::spawn(async move {
            if let Err(e) = run_http(c, addr).await {
                eprintln!("http server error: {e}");
            }
        }));
    }
    if let Some(addr) = cfg.gopher_socket {
        let c = Arc::clone(&cfg);
        handles.push(tokio::spawn(async move {
            if let Err(e) = run_gopher(c, addr).await {
                eprintln!("gopher server error: {e}");
            }
        }));
    }
    if let Some(addr) = cfg.finger_socket {
        let c = Arc::clone(&cfg);
        handles.push(tokio::spawn(async move {
            if let Err(e) = run_finger(c, addr).await {
                eprintln!("finger server error: {e}");
            }
        }));
    }
    if let Some(addr) = cfg.spartan_socket {
        let c = Arc::clone(&cfg);
        handles.push(tokio::spawn(async move {
            if let Err(e) = run_spartan(c, addr).await {
                eprintln!("spartan server error: {e}");
            }
        }));
    }
    if let Some(addr) = cfg.gemini_socket {
        let c = Arc::clone(&cfg);
        handles.push(tokio::spawn(async move {
            if let Err(e) = run_gemini(c, addr).await {
                eprintln!("gemini server error: {e}");
            }
        }));
    }
    if let Some(addr) = cfg.ansi_socket {
        let c = Arc::clone(&cfg);
        handles.push(tokio::spawn(async move {
            if let Err(e) = run_ansi(c, addr).await {
                eprintln!("ansi server error: {e}");
            }
        }));
    }
    if let Some(addr) = cfg.ssh_socket {
        let c = Arc::clone(&cfg);
        handles.push(tokio::spawn(async move {
            let base_url = format_base_url(&c, "ansi", addr, 22);
            if let Err(e) = ssh::run_ssh(c, addr, base_url).await {
                eprintln!("ssh server error: {e}");
            }
        }));
    }

    if handles.is_empty() {
        eprintln!("no protocol sockets configured");
        std::process::exit(1);
    }

    for h in handles {
        let _ = h.await;
    }
}

fn load_and_eval_seshao(cfg: &Config, path: &Path, with: Option<&str>) -> Result<Document, String> {
    let env = load_upstream_env(&cfg.content_root, path)?;
    let src = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    eval_document_str_with(&src, env, with).map_err(|e| format!("in {}: {e}", path.display()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeshaoFormat {
    Native,
    Html,
    Txt,
    Gmi,
    Gopher,
    Raw,
}

enum ResolvedTarget {
    Seshao { path: PathBuf, format: SeshaoFormat },
    Dir(PathBuf),
    Static(PathBuf),
    NotFound,
}

fn resolve_target(cfg: &Config, req_path: &str) -> ResolvedTarget {
    let decoded = percent_decode(req_path);
    let clean_path = decoded
        .split('?')
        .next()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("");

    // Virtual `:-seshao` prefix (default `/s/...`): explicit extension selects output format.
    let pfx = cfg.seshao_prefix.trim_end_matches('/');
    if clean_path == pfx || clean_path.starts_with(&format!("{pfx}/")) {
        let rest = clean_path.strip_prefix(pfx).unwrap_or("");
        let (stem, format) = if let Some(s) = rest.strip_suffix(".html") {
            (s, SeshaoFormat::Html)
        } else if let Some(s) = rest.strip_suffix(".txt") {
            (s, SeshaoFormat::Txt)
        } else if let Some(s) = rest.strip_suffix(".gmi") {
            (s, SeshaoFormat::Gmi)
        } else if let Some(s) = rest.strip_suffix(".gopher") {
            (s, SeshaoFormat::Gopher)
        } else if let Some(s) = rest.strip_suffix(".seshao") {
            (s, SeshaoFormat::Raw)
        } else {
            (rest, SeshaoFormat::Native)
        };
        let Some(path) = resolve_seshao_doc_path(&cfg.content_root, stem) else {
            return ResolvedTarget::NotFound;
        };
        return match format {
            SeshaoFormat::Raw => ResolvedTarget::Static(path),
            other => ResolvedTarget::Seshao {
                path,
                format: other,
            },
        };
    }

    // Strict literal filesystem lookup (`:-uri`). Bare `/coolbeanz` and missing `/foo.txt` 404.
    let Some(path) = resolve_literal_path(&cfg.content_root, &decoded) else {
        return ResolvedTarget::NotFound;
    };
    if path.is_dir() {
        let index = path.join("index.seshao");
        if index.is_file() {
            return ResolvedTarget::Seshao {
                path: index,
                format: SeshaoFormat::Native,
            };
        }
        return ResolvedTarget::Dir(path);
    }
    ResolvedTarget::Static(path)
}

fn render_with_format(
    cfg: &Config,
    doc: &Document,
    format: SeshaoFormat,
    native_protocol: &str,
    host: &str,
    port: u16,
    self_selector: &str,
    base_url: &str,
) -> (&'static str, Vec<u8>) {
    let effective = match format {
        SeshaoFormat::Native => match native_protocol {
            "http" => SeshaoFormat::Html,
            "gopher" => SeshaoFormat::Gopher,
            "gemini" | "spartan" => SeshaoFormat::Gmi,
            "finger" => SeshaoFormat::Txt,
            _ => SeshaoFormat::Txt,
        },
        other => other,
    };
    match effective {
        SeshaoFormat::Html => (
            "text/html; charset=utf-8",
            render::html::render_document(doc, cfg).into_bytes(),
        ),
        SeshaoFormat::Txt => {
            let mut text = render::finger::render_document(doc, cfg, native_protocol, base_url);
            if native_protocol == "gopher" {
                text.push_str(".\r\n");
            }
            ("text/plain; charset=utf-8", text.into_bytes())
        }
        SeshaoFormat::Gmi => (
            "text/gemini; charset=utf-8",
            render::gemini::render_document(doc, cfg, native_protocol).into_bytes(),
        ),
        SeshaoFormat::Gopher => (
            "text/plain; charset=utf-8",
            render::gopher::render_document(doc, cfg, host, port, self_selector).into_bytes(),
        ),
        SeshaoFormat::Native | SeshaoFormat::Raw => {
            ("text/plain; charset=utf-8", Vec::new())
        }
    }
}

// ---------------------------------------------------------------------------
// HTTP (HTML)
// ---------------------------------------------------------------------------

async fn run_http(cfg: Arc<Config>, addr: SocketAddr) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    println!("http    listening on http://{addr}");
    loop {
        let (stream, _) = listener.accept().await?;
        let c = Arc::clone(&cfg);
        tokio::spawn(async move {
            let _ = handle_http(stream, c).await;
        });
    }
}

async fn handle_http(stream: TcpStream, cfg: Arc<Config>) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut buf = BufReader::new(reader);
    let mut request_line = String::new();
    if buf.read_line(&mut request_line).await? == 0 {
        return Ok(());
    }
    // Drain request headers.
    let mut header = String::new();
    loop {
        header.clear();
        if buf.read_line(&mut header).await? == 0 || header == "\r\n" || header == "\n" {
            break;
        }
    }

    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return write_http(&mut writer, 400, "Bad Request", "text/html; charset=utf-8", render::html::render_error(400, "Bad Request").as_bytes()).await;
    }
    let method = parts[0];
    if method != "GET" && method != "HEAD" {
        return write_http(&mut writer, 405, "Method Not Allowed", "text/html; charset=utf-8", render::html::render_error(405, "Method Not Allowed").as_bytes()).await;
    }

    let req_path = parts[1];
    let with_wrapper = extract_with_param(req_path);
    let base_url = format!(
        "http://{}",
        cfg.public_host
            .as_deref()
            .unwrap_or("127.0.0.1:8080")
    );
    match resolve_target(&cfg, req_path) {
        ResolvedTarget::Seshao { path, format } => {
            match load_and_eval_seshao(&cfg, &path, with_wrapper.as_deref()) {
                Ok(doc) => {
                    let (ct, body) = render_with_format(
                        &cfg, &doc, format, "http", "127.0.0.1", 8080, req_path, &base_url,
                    );
                    write_http(&mut writer, 200, "OK", ct, &body).await
                }
                Err(e) => {
                    let body = render::html::render_error(500, &e);
                    write_http(
                        &mut writer,
                        500,
                        "Internal Server Error",
                        "text/html; charset=utf-8",
                        body.as_bytes(),
                    )
                    .await
                }
            }
        }
        ResolvedTarget::Dir(dir) => {
            let entries = list_directory_entries(&dir, &cfg.content_root);
            let title = format!("Index of {req_path}");
            let html = render::html::render_directory(&cfg, &title, &entries);
            write_http(&mut writer, 200, "OK", "text/html; charset=utf-8", html.as_bytes()).await
        }
        ResolvedTarget::Static(path) => match fs::read(&path) {
            Ok(bytes) => {
                write_http(&mut writer, 200, "OK", mime_type_for(&path), &bytes).await
            }
            Err(_) => {
                let body = render::html::render_error(404, "Not Found");
                write_http(&mut writer, 404, "Not Found", "text/html; charset=utf-8", body.as_bytes()).await
            }
        },
        ResolvedTarget::NotFound => {
            let body = render::html::render_error(404, "Not Found");
            write_http(&mut writer, 404, "Not Found", "text/html; charset=utf-8", body.as_bytes()).await
        }
    }
}

async fn write_http<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    code: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    writer.write_all(head.as_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await
}

// ---------------------------------------------------------------------------
// Gopher (RFC 1436)
// ---------------------------------------------------------------------------

async fn run_gopher(cfg: Arc<Config>, addr: SocketAddr) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    println!("gopher  listening on gopher://{addr}");
    loop {
        let (stream, _) = listener.accept().await?;
        let c = Arc::clone(&cfg);
        let host = cfg
            .public_host
            .clone()
            .unwrap_or_else(|| addr.ip().to_string());
        let port = addr.port();
        let base_url = format_base_url(&cfg, "gopher", addr, 70);
        tokio::spawn(async move {
            let _ = handle_gopher(stream, c, host, port, base_url).await;
        });
    }
}

fn format_base_url(cfg: &Config, scheme: &str, addr: SocketAddr, default_port: u16) -> String {
    let host = cfg
        .public_host
        .clone()
        .unwrap_or_else(|| addr.ip().to_string());
    if addr.port() == default_port {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{}", addr.port())
    }
}

async fn handle_gopher(
    stream: TcpStream,
    cfg: Arc<Config>,
    host: String,
    port: u16,
    base_url: String,
) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut buf = BufReader::new(reader);
    let mut selector = String::new();
    let _ = buf.read_line(&mut selector).await?;
    let selector = selector.trim_end_matches(['\r', '\n']).trim();
    let selector = if selector.is_empty() { "/" } else { selector };
    let with_wrapper = extract_with_param(selector);
    let wants_txt_query = extract_query_param(selector, "format").as_deref() == Some("txt");

    let payload = match resolve_target(&cfg, selector) {
        ResolvedTarget::Seshao { path, format } => {
            match load_and_eval_seshao(&cfg, &path, with_wrapper.as_deref()) {
                Ok(doc) => {
                    let eff = if wants_txt_query {
                        SeshaoFormat::Txt
                    } else {
                        format
                    };
                    render_with_format(&cfg, &doc, eff, "gopher", &host, port, selector, &base_url).1
                }
                Err(e) => render::gopher::render_error(&e, &host, port).into_bytes(),
            }
        }
        ResolvedTarget::Dir(dir) => {
            let entries = list_directory_entries(&dir, &cfg.content_root);
            render::gopher::render_directory(&cfg, &entries, &host, port).into_bytes()
        }
        ResolvedTarget::Static(path) => fs::read(&path).unwrap_or_else(|_| {
            render::gopher::render_error("Not found", &host, port).into_bytes()
        }),
        ResolvedTarget::NotFound => render::gopher::render_error("Not found", &host, port).into_bytes(),
    };

    writer.write_all(&payload).await?;
    writer.flush().await
}

// ---------------------------------------------------------------------------
// Finger (RFC 1288)
// ---------------------------------------------------------------------------

async fn run_finger(cfg: Arc<Config>, addr: SocketAddr) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    println!("finger  listening on finger://{addr}");
    loop {
        let (stream, _) = listener.accept().await?;
        let c = Arc::clone(&cfg);
        let base_url = format_base_url(&cfg, "finger", addr, 79);
        tokio::spawn(async move {
            let _ = handle_finger(stream, c, base_url).await;
        });
    }
}

fn render_finger_level(
    cfg: &Config,
    dir: &Path,
    req_path: &str,
    with: Option<&str>,
    base_url: &str,
) -> String {
    let mut posts: Vec<(String, String, Document)> = Vec::new();
    let mut subdirs: Vec<(String, String)> = Vec::new();

    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            if path.is_dir() {
                if let Ok(rel) = path.strip_prefix(&cfg.content_root) {
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    subdirs.push((name, format!("/{rel_str}/")));
                }
            } else if path.extension().and_then(|e| e.to_str()) == Some("seshao")
                && let Ok(doc) = load_and_eval_seshao(cfg, &path, with)
            {
                let date = doc
                    .metadata
                    .get("created-at")
                    .map(|v| v.as_str_lossy())
                    .unwrap_or_default();
                posts.push((date, name, doc));
            }
        }
    }

    // Reverse chronological order (newest created-at first), tie-break by filename.
    posts.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    subdirs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = String::new();
    let level_label = if req_path.is_empty() { "/" } else { req_path };
    out.push_str(&format!("SESHAO Finger — {level_label} (newest first)\r\n"));
    out.push_str(&"=".repeat(76));
    out.push_str("\r\n\r\n");

    for (idx, (_, name, doc)) in posts.iter().enumerate() {
        if idx > 0 {
            out.push_str("\r\n");
            out.push_str(&"=".repeat(76));
            out.push_str("\r\n\r\n");
        }
        out.push_str(&format!("[file: {name}]\r\n"));
        out.push_str(&render::finger::render_document(doc, cfg, "finger", base_url));
    }

    if !subdirs.is_empty() {
        out.push_str("\r\n");
        out.push_str(&"=".repeat(76));
        out.push_str("\r\nNested levels:\r\n");
        let base = base_url.trim_end_matches('/');
        for (name, href) in subdirs {
            out.push_str(&format!("  {name}/ -> {base}{href}\r\n"));
        }
    }

    if posts.is_empty() && out.lines().count() <= 2 {
        out.push_str("No .seshao posts at this level.\r\n");
    }

    out
}

async fn handle_finger(
    stream: TcpStream,
    cfg: Arc<Config>,
    base_url: String,
) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut buf = BufReader::new(reader);
    let mut query = String::new();
    let _ = buf.read_line(&mut query).await?;
    let trimmed = query.trim();
    let cleaned = trimmed.strip_prefix("/W").map(str::trim).unwrap_or(trimmed);
    let target_path = if cleaned.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", cleaned.trim_start_matches('/'))
    };
    let with_wrapper = extract_with_param(&target_path);

    // Server rendering choice (not part of the spec): for directory levels in Finger,
    // linearize all `.seshao` posts at that level in reverse chronological order with
    // links to nested subdirectories.
    let decoded = percent_decode(&target_path);
    let maybe_dir = resolve_literal_path(&cfg.content_root, &decoded).filter(|p| p.is_dir());
    let text = if let Some(dir) = maybe_dir {
        render_finger_level(&cfg, &dir, &decoded, with_wrapper.as_deref(), &base_url)
    } else {
        match resolve_target(&cfg, &target_path) {
            ResolvedTarget::Seshao { path, format } => {
                match load_and_eval_seshao(&cfg, &path, with_wrapper.as_deref()) {
                    Ok(doc) => {
                        let (_, body) = render_with_format(
                            &cfg,
                            &doc,
                            format,
                            "finger",
                            "127.0.0.1",
                            7979,
                            &target_path,
                            &base_url,
                        );
                        String::from_utf8_lossy(&body).to_string()
                    }
                    Err(e) => format!("Error: {e}\r\n"),
                }
            }
            ResolvedTarget::Dir(dir) => {
                render_finger_level(&cfg, &dir, &decoded, with_wrapper.as_deref(), &base_url)
            }
            ResolvedTarget::Static(path) => {
                let raw = fs::read_to_string(&path).unwrap_or_else(|_| "Not found\n".to_string());
                raw.replace('\n', "\r\n")
            }
            ResolvedTarget::NotFound => "User/document not found.\r\n".to_string(),
        }
    };

    writer.write_all(text.as_bytes()).await?;
    writer.flush().await
}

// ---------------------------------------------------------------------------
// Spartan
// ---------------------------------------------------------------------------

async fn run_spartan(cfg: Arc<Config>, addr: SocketAddr) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    println!("spartan listening on spartan://{addr}");
    loop {
        let (stream, _) = listener.accept().await?;
        let c = Arc::clone(&cfg);
        tokio::spawn(async move {
            let _ = handle_spartan(stream, c).await;
        });
    }
}

async fn handle_spartan(stream: TcpStream, cfg: Arc<Config>) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut buf = BufReader::new(reader);
    let mut line = String::new();
    if buf.read_line(&mut line).await? == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = line.trim_end_matches(['\r', '\n']).split(' ').collect();
    if parts.len() != 3 {
        writer.write_all(b"4 Bad request\r\n").await?;
        return writer.flush().await;
    }
    let req_path = parts[1];
    let with_wrapper = extract_with_param(req_path);
    match resolve_target(&cfg, req_path) {
        ResolvedTarget::Seshao { path, format } => {
            match load_and_eval_seshao(&cfg, &path, with_wrapper.as_deref()) {
                Ok(doc) => {
                    let (ct, body) = render_with_format(
                        &cfg,
                        &doc,
                        format,
                        "spartan",
                        "127.0.0.1",
                        3000,
                        req_path,
                        "spartan://127.0.0.1:3000",
                    );
                    writer.write_all(format!("2 {ct}\r\n").as_bytes()).await?;
                    writer.write_all(&body).await?;
                }
                Err(e) => {
                    writer.write_all(format!("5 {e}\r\n").as_bytes()).await?;
                }
            }
        }
        ResolvedTarget::Dir(dir) => {
            let entries = list_directory_entries(&dir, &cfg.content_root);
            let body =
                render::spartan::render_directory(&cfg, &format!("Index of {req_path}"), &entries);
            writer
                .write_all(b"2 text/gemini; charset=utf-8\r\n")
                .await?;
            writer.write_all(body.as_bytes()).await?;
        }
        ResolvedTarget::Static(path) => match fs::read(&path) {
            Ok(bytes) => {
                let header = format!("2 {}\r\n", mime_type_for(&path));
                writer.write_all(header.as_bytes()).await?;
                writer.write_all(&bytes).await?;
            }
            Err(_) => writer.write_all(b"4 Not found\r\n").await?,
        },
        ResolvedTarget::NotFound => writer.write_all(b"4 Not found\r\n").await?,
    }
    writer.flush().await
}

// ---------------------------------------------------------------------------
// Gemini (TLS 1.2+)
// ---------------------------------------------------------------------------

async fn run_gemini(cfg: Arc<Config>, addr: SocketAddr) -> std::io::Result<()> {
    let (Some(cert_path), Some(key_path)) = (&cfg.gemini_cert, &cfg.gemini_key) else {
        eprintln!("gemini  disabled (set gemini_cert and gemini_key in config)");
        return Ok(());
    };
    if !cert_path.is_file() || !key_path.is_file() {
        eprintln!(
            "gemini  disabled (missing cert/key: {}, {})",
            cert_path.display(),
            key_path.display()
        );
        return Ok(());
    }

    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let key = PrivateKeyDer::from_pem_file(key_path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    let tls_cfg = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let acceptor = TlsAcceptor::from(Arc::new(tls_cfg));

    let listener = TcpListener::bind(addr).await?;
    println!("gemini  listening on gemini://{addr}");
    loop {
        let (stream, _) = listener.accept().await?;
        let acc = acceptor.clone();
        let c = Arc::clone(&cfg);
        tokio::spawn(async move {
            if let Ok(tls) = acc.accept(stream).await {
                let _ = handle_gemini(tls, c).await;
            }
        });
    }
}

async fn handle_gemini(
    stream: tokio_rustls::server::TlsStream<TcpStream>,
    cfg: Arc<Config>,
) -> std::io::Result<()> {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut buf = BufReader::new(reader);
    let mut url = String::new();
    if buf.read_line(&mut url).await? == 0 {
        return Ok(());
    }
    let url = url.trim_end_matches(['\r', '\n']);
    let Some(rest) = url.strip_prefix("gemini://") else {
        writer.write_all(b"59 Bad request\r\n").await?;
        return writer.flush().await;
    };
    let req_path = match rest.find('/') {
        Some(idx) => &rest[idx..],
        None => "/",
    };
    let with_wrapper = extract_with_param(req_path);

    match resolve_target(&cfg, req_path) {
        ResolvedTarget::Seshao { path, format } => {
            match load_and_eval_seshao(&cfg, &path, with_wrapper.as_deref()) {
                Ok(doc) => {
                    let (ct, body) = render_with_format(
                        &cfg,
                        &doc,
                        format,
                        "gemini",
                        "127.0.0.1",
                        1965,
                        req_path,
                        "gemini://127.0.0.1:1965",
                    );
                    writer.write_all(format!("20 {ct}\r\n").as_bytes()).await?;
                    writer.write_all(&body).await?;
                }
                Err(e) => {
                    writer.write_all(format!("40 {e}\r\n").as_bytes()).await?;
                }
            }
        }
        ResolvedTarget::Dir(dir) => {
            let entries = list_directory_entries(&dir, &cfg.content_root);
            let body =
                render::gemini::render_directory(&cfg, &format!("Index of {req_path}"), &entries);
            writer
                .write_all(b"20 text/gemini; charset=utf-8\r\n")
                .await?;
            writer.write_all(body.as_bytes()).await?;
        }
        ResolvedTarget::Static(path) => match fs::read(&path) {
            Ok(bytes) => {
                let header = format!("20 {}\r\n", mime_type_for(&path));
                writer.write_all(header.as_bytes()).await?;
                writer.write_all(&bytes).await?;
            }
            Err(_) => writer.write_all(b"51 Not found\r\n").await?,
        },
        ResolvedTarget::NotFound => writer.write_all(b"51 Not found\r\n").await?,
    }
    writer.flush().await
}

// ---------------------------------------------------------------------------
// ANSI Truecolor TCP (tests style subscription for :foreground, :background, :bold, :italic, :strikethrough)
// ---------------------------------------------------------------------------

async fn run_ansi(cfg: Arc<Config>, addr: SocketAddr) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    println!("ansi    listening on tcp://{addr}");
    loop {
        let (stream, _) = listener.accept().await?;
        let c = Arc::clone(&cfg);
        let base_url = format_base_url(&cfg, "ansi", addr, 23);
        tokio::spawn(async move {
            let _ = handle_ansi(stream, c, base_url).await;
        });
    }
}

fn render_ansi_route(
    cfg: &Config,
    req_path: &str,
    base_url: &str,
) -> (
    String,
    Vec<(usize, String, bool)>,
    Option<(u8, u8, u8)>,
    Option<(u8, u8, u8)>,
) {
    let with_wrapper = extract_with_param(req_path);
    match resolve_target(cfg, req_path) {
        ResolvedTarget::Seshao { path, .. } => {
            match load_and_eval_seshao(cfg, &path, with_wrapper.as_deref()) {
                Ok(doc) => {
                    let page = render::ansi::render_page(&doc, cfg, base_url);
                    (page.rendered, page.links, page.page_bg, page.page_fg)
                }
                Err(e) => (
                    format!("\x1b[31mError: {e}\x1b[0m\r\n"),
                    Vec::new(),
                    None,
                    None,
                ),
            }
        }
        ResolvedTarget::Dir(dir) => {
            let entries = list_directory_entries(&dir, &cfg.content_root);
            let mut s = format!("\x1b[1mIndex of {req_path}\x1b[0m\r\n\r\n");
            let mut links = Vec::new();
            for (idx, (name, href, is_dir)) in entries.into_iter().enumerate() {
                let n = idx + 1;
                let target = if is_dir {
                    format!("{href}/")
                } else {
                    render::rewrite_dir_seshao(&cfg.seshao_prefix, &href)
                };
                s.push_str(&format!("  \x1b[2m[{n}]\x1b[0m {name} ({target})\r\n"));
                links.push((n, target, true));
            }
            (s, links, None, None)
        }
        ResolvedTarget::Static(path) => {
            let txt = fs::read_to_string(&path).unwrap_or_else(|_| "Not found\r\n".to_string());
            (txt.replace('\n', "\r\n"), Vec::new(), None, None)
        }
        ResolvedTarget::NotFound => (
            "\x1b[31mNot found\x1b[0m\r\n".to_string(),
            Vec::new(),
            None,
            None,
        ),
    }
}

async fn handle_ansi(
    stream: TcpStream,
    cfg: Arc<Config>,
    base_url: String,
) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut buf = BufReader::new(reader);
    let mut line = String::new();

    // If a client sends an initial path immediately (one-shot `nc` / script), render it once and close.
    let initial = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        buf.read_line(&mut line),
    )
    .await;

    if let Ok(Ok(n)) = initial
        && n > 0
    {
        let trimmed = line.trim();
        let req_path = if trimmed.is_empty() { "/" } else { trimmed };
        let (out, _, _, _) = render_ansi_route(&cfg, req_path, &base_url);
        writer.write_all(out.as_bytes()).await?;
        return writer.flush().await;
    }

    // Interactive BBS/Telnet session loop: numbered links, back, reload, /path, quit.
    let mut current = "/".to_string();
    let mut history: Vec<String> = Vec::new();
    let mut status_msg: Option<String> = None;

    loop {
        let (out, links, page_bg, page_fg) = render_ansi_route(&cfg, &current, &base_url);
        let base_sgr = render::ansi::page_base_sgr(page_bg, page_fg);
        let mut frame = if page_bg.is_some() {
            format!("{base_sgr}\x1b[2J\x1b[H")
        } else {
            "\x1b[0m\x1b[2J\x1b[H".to_string()
        };
        frame.push_str(&out);
        if let Some(msg) = status_msg.take() {
            if page_bg.is_some() {
                frame.push_str(&format!("{base_sgr}\x1b[K\r\n{base_sgr}\x1b[33m{msg}{base_sgr}\x1b[K\r\n"));
            } else {
                frame.push_str(&format!("\r\n\x1b[33m{msg}\x1b[0m\r\n"));
            }
        }
        let max_n = links.len();
        if page_bg.is_some() {
            frame.push_str(&format!(
                "{base_sgr}\x1b[K\r\n{base_sgr}\x1b[2m[{current}]  1-{max_n}: link  |  b: back  |  r: reload  |  /path: go  |  q: quit{base_sgr}\x1b[K\r\n{base_sgr}> "
            ));
        } else {
            frame.push_str(&format!(
                "\r\n\x1b[2m[{current}]  1-{max_n}: link  |  b: back  |  r: reload  |  /path: go  |  q: quit\x1b[0m\r\n> "
            ));
        }
        writer.write_all(frame.as_bytes()).await?;
        writer.flush().await?;

        line.clear();
        let n = buf.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        let cmd = line.trim();
        if cmd.eq_ignore_ascii_case("q") || cmd.eq_ignore_ascii_case("quit") {
            writer.write_all(b"\x1b[0mBye.\r\n").await?;
            writer.flush().await?;
            break;
        } else if cmd.eq_ignore_ascii_case("b") || cmd.eq_ignore_ascii_case("back") {
            if let Some(prev) = history.pop() {
                current = prev;
            } else {
                status_msg = Some("Already at the start of history.".to_string());
            }
        } else if cmd.eq_ignore_ascii_case("r") || cmd.eq_ignore_ascii_case("reload") || cmd.is_empty() {
            continue;
        } else if cmd.starts_with('/') {
            history.push(current);
            current = cmd.to_string();
        } else if let Ok(idx) = cmd.parse::<usize>() {
            if let Some((_, target, is_internal)) = links.iter().find(|(num, _, _)| *num == idx) {
                if *is_internal {
                    history.push(current);
                    current = target.clone();
                } else {
                    status_msg = Some(format!("External link (not fetched): {target}"));
                }
            } else {
                status_msg = Some(format!("No link [{idx}] on this page."));
            }
        } else {
            status_msg = Some(format!("Unknown command: {cmd}"));
        }
    }

    Ok(())
}
