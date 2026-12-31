mod ssh;

use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use seshao_garbagio::ast::Document;
use seshao_garbagio::bake::bake_document;
use seshao_garbagio::config::Config;
use seshao_garbagio::eval::{eval_document_str, load_upstream_env};
use seshao_garbagio::render::{self, extract_query_param, extract_with_param, percent_decode};
use seshao_garbagio::site::{
    HTTP_KEEP_ALIVE_TIMEOUT_SECS, MAX_HTTP_REQUESTS_PER_CONN, MIN_GZIP_BYTES, PrebakedWire,
    PreparedBody, Site, StaticEntry, build_site, cache_control_for, compute_fingerprint,
    fnv1a_64_etag, gzip_compress, is_compressible_mime,
};
use seshao_garbagio::telnet::{TelnetEvent, TelnetParser};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;

const MAX_REQUEST_LINE_BYTES: usize = 2048;
const MAX_HTTP_HEADERS: usize = 32;
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(HTTP_KEEP_ALIVE_TIMEOUT_SECS);
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const INTERACTIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const POLL_INTERVAL: Duration = Duration::from_secs(1);
const MAX_TELNET_CMD_LEN: usize = 256;
// Keep single log lines under Docker's 16 KiB journald log-driver chunk limit.
pub(crate) const MAX_LOG_LEN: usize = 15 * 1024;
const ACCESS_LOG_QUEUE_CAP: usize = 4096;
const ACCESS_LOG_BATCH_MAX_BYTES: usize = 64 * 1024;
const ACCESS_LOG_BATCH_MAX_LINES: usize = 256;

struct AccessLogger {
    tx: std::sync::mpsc::SyncSender<String>,
    dropped: Arc<AtomicU64>,
}

fn access_logger() -> &'static AccessLogger {
    static LOGGER: OnceLock<AccessLogger> = OnceLock::new();
    LOGGER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<String>(ACCESS_LOG_QUEUE_CAP);
        let dropped = Arc::new(AtomicU64::new(0));
        let dropped_bg = Arc::clone(&dropped);
        let _ = std::thread::Builder::new()
            .name("seshao-logger".to_string())
            .spawn(move || {
                use std::io::Write;
                let stdout = std::io::stdout();
                let mut batch = String::with_capacity(ACCESS_LOG_BATCH_MAX_BYTES);
                while let Ok(first) = rx.recv() {
                    batch.clear();
                    batch.push_str(&first);
                    batch.push('\n');
                    let mut count = 1usize;
                    while count < ACCESS_LOG_BATCH_MAX_LINES
                        && batch.len() < ACCESS_LOG_BATCH_MAX_BYTES
                    {
                        match rx.try_recv() {
                            Ok(line) => {
                                batch.push_str(&line);
                                batch.push('\n');
                                count += 1;
                            }
                            Err(_) => break,
                        }
                    }
                    let d = dropped_bg.swap(0, Ordering::Relaxed);
                    if d > 0 {
                        let _ = std::fmt::Write::write_fmt(
                            &mut batch,
                            format_args!("event=log_dropped count={d}\n"),
                        );
                    }
                    let mut lock = stdout.lock();
                    let _ = lock.write_all(batch.as_bytes());
                    let _ = lock.flush();
                }
            });
        AccessLogger { tx, dropped }
    })
}

/// Enqueue an access log line without blocking Tokio worker threads.
/// Drops lines and emits `event=log_dropped count=<N>` if the bounded queue overflows.
pub(crate) fn log_access(line: String) {
    let logger = access_logger();
    if logger.tx.try_send(line).is_err() {
        logger.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

fn push_json_str(out: &mut String, s: &str, max_len: usize) {
    out.push('"');
    let mut written = 0usize;
    for ch in s.chars() {
        if written >= max_len {
            out.push_str("...");
            break;
        }
        match ch {
            '"' => {
                out.push_str("\\\"");
                written += 1;
            }
            '\\' => {
                out.push_str("\\\\");
                written += 1;
            }
            c if c.is_control() => {
                out.push(' ');
                written += 1;
            }
            c => {
                out.push(c);
                written += c.len_utf8();
            }
        }
    }
    out.push('"');
}

/// Handle to the current immutable virtual `Site` snapshot.
pub type SiteHandle = Arc<RwLock<Arc<Site>>>;
type TlsHandle = Arc<RwLock<Option<TlsAcceptor>>>;

fn current_site(handle: &SiteHandle) -> Arc<Site> {
    Arc::clone(&handle.read().unwrap_or_else(|e| e.into_inner()))
}

fn current_tls(handle: &TlsHandle) -> Option<TlsAcceptor> {
    handle.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn run_bake_cli(args: &[String]) -> Result<(), String> {
    let (content_root, doc_path) = match args {
        [file] => {
            let doc = PathBuf::from(file)
                .canonicalize()
                .map_err(|e| format!("failed to open {file}: {e}"))?;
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
            return Err("usage: seshao-garbagio --bake [config.toml] <file.seshao>".to_string());
        }
    };

    let env = load_upstream_env(&content_root, &doc_path)?;
    let src = fs::read_to_string(&doc_path)
        .map_err(|e| format!("failed to read {}: {e}", doc_path.display()))?;
    let doc = eval_document_str(&src, env).map_err(|e| format!("in {}: {e}", doc_path.display()))?;
    print!("{}", bake_document(&doc));
    Ok(())
}

fn load_tls_acceptor(cert_path: &Path, key_path: &Path) -> Result<TlsAcceptor, String> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
        .map_err(|e| format!("failed to open cert {}: {e}", cert_path.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("failed to parse cert {}: {e}", cert_path.display()))?;
    let key = PrivateKeyDer::from_pem_file(key_path)
        .map_err(|e| format!("failed to load key {}: {e}", key_path.display()))?;
    let tls_cfg = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("TLS config error: {e}"))?;
    Ok(TlsAcceptor::from(Arc::new(tls_cfg)))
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

fn public_host_for(cfg: &Config, addr: SocketAddr) -> String {
    cfg.public_host
        .clone()
        .unwrap_or_else(|| addr.ip().to_string())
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

    let finger_base_url = cfg
        .finger_socket
        .map(|addr| format_base_url(&cfg, "finger", addr, 79))
        .unwrap_or_else(|| {
            let host = cfg.public_host.as_deref().unwrap_or("localhost");
            format!("finger://{host}")
        });

    // Build initial immutable Site snapshot before opening listeners.
    let initial_site = {
        let c = Arc::clone(&cfg);
        let fbu = finger_base_url.clone();
        match tokio::task::spawn_blocking(move || build_site(&c, &fbu))
            .await
            .expect("site builder panicked")
        {
            Ok(s) => Arc::new(s),
            Err(e) => {
                eprintln!("error building initial site: {e}");
                std::process::exit(1);
            }
        }
    };
    println!(
        "content_root: {} ({} docs, {} static files)",
        cfg.content_root.display(),
        initial_site.docs.len(),
        initial_site.static_files.len()
    );
    let site_handle: SiteHandle = Arc::new(RwLock::new(initial_site));
    let https_tls: TlsHandle = Arc::new(RwLock::new(None));
    let gemini_tls: TlsHandle = Arc::new(RwLock::new(None));

    // Preload TLS acceptors if configured.
    if let (Some(_), Some(cert), Some(key)) = (&cfg.https_socket, &cfg.https_cert, &cfg.https_key) {
        match load_tls_acceptor(cert, key) {
            Ok(acc) => *https_tls.write().unwrap_or_else(|e| e.into_inner()) = Some(acc),
            Err(e) => eprintln!("https   disabled ({e})"),
        }
    }
    if let (Some(_), Some(cert), Some(key)) =
        (&cfg.gemini_socket, &cfg.gemini_cert, &cfg.gemini_key)
    {
        match load_tls_acceptor(cert, key) {
            Ok(acc) => *gemini_tls.write().unwrap_or_else(|e| e.into_inner()) = Some(acc),
            Err(e) => eprintln!("gemini  disabled ({e})"),
        }
    }

    // Background poller: zero-dep mtime/size fingerprint check every 1 s.
    {
        let c = Arc::clone(&cfg);
        let sh = site_handle.clone();
        let fbu = finger_base_url.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(POLL_INTERVAL);
            loop {
                interval.tick().await;
                let root = c.content_root.clone();
                let Ok(new_fp) =
                    tokio::task::spawn_blocking(move || compute_fingerprint(&root)).await
                else {
                    continue;
                };
                if new_fp == current_site(&sh).fingerprint {
                    continue;
                }
                rebuild_site(&c, &sh, &fbu).await;
            }
        });
    }

    // SIGHUP reloads Site snapshot AND TLS certificates (for Let's Encrypt renewals).
    #[cfg(unix)]
    {
        let c = Arc::clone(&cfg);
        let sh = site_handle.clone();
        let fbu = finger_base_url.clone();
        let h_tls = https_tls.clone();
        let g_tls = gemini_tls.clone();
        tokio::spawn(async move {
            if let Ok(mut hup) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            {
                while hup.recv().await.is_some() {
                    eprintln!("SIGHUP received: reloading site and TLS certs");
                    rebuild_site(&c, &sh, &fbu).await;
                    if let (Some(cert), Some(key)) = (&c.https_cert, &c.https_key) {
                        match load_tls_acceptor(cert, key) {
                            Ok(acc) => *h_tls.write().unwrap_or_else(|e| e.into_inner()) = Some(acc),
                            Err(e) => eprintln!("https cert reload failed (keeping old): {e}"),
                        }
                    }
                    if let (Some(cert), Some(key)) = (&c.gemini_cert, &c.gemini_key) {
                        match load_tls_acceptor(cert, key) {
                            Ok(acc) => *g_tls.write().unwrap_or_else(|e| e.into_inner()) = Some(acc),
                            Err(e) => eprintln!("gemini cert reload failed (keeping old): {e}"),
                        }
                    }
                }
            }
        });
    }

    let global_sem = Arc::new(Semaphore::new(cfg.max_connections));
    let mut handles = Vec::new();

    if let Some(addr) = cfg.http_socket {
        let c = Arc::clone(&cfg);
        let sh = site_handle.clone();
        let tls = https_tls.clone();
        let https_base = cfg
            .https_socket
            .map(|a| format_base_url(&cfg, "https", a, 443));
        let gs = Arc::clone(&global_sem);
        handles.push(tokio::spawn(async move {
            if let Err(e) = run_http(c, sh, addr, tls, https_base, gs).await {
                eprintln!("http server error: {e}");
            }
        }));
    }
    if let Some(addr) = cfg.https_socket {
        let c = Arc::clone(&cfg);
        let sh = site_handle.clone();
        let tls = https_tls.clone();
        let gs = Arc::clone(&global_sem);
        handles.push(tokio::spawn(async move {
            if let Err(e) = run_https(c, sh, tls, addr, gs).await {
                eprintln!("https server error: {e}");
            }
        }));
    }
    if let Some(addr) = cfg.gopher_socket {
        let c = Arc::clone(&cfg);
        let sh = site_handle.clone();
        let gs = Arc::clone(&global_sem);
        handles.push(tokio::spawn(async move {
            if let Err(e) = run_gopher(c, sh, addr, gs).await {
                eprintln!("gopher server error: {e}");
            }
        }));
    }
    if let Some(addr) = cfg.finger_socket {
        let c = Arc::clone(&cfg);
        let sh = site_handle.clone();
        let gs = Arc::clone(&global_sem);
        handles.push(tokio::spawn(async move {
            if let Err(e) = run_finger(c, sh, addr, gs).await {
                eprintln!("finger server error: {e}");
            }
        }));
    }
    if let Some(addr) = cfg.spartan_socket {
        let c = Arc::clone(&cfg);
        let sh = site_handle.clone();
        let gs = Arc::clone(&global_sem);
        handles.push(tokio::spawn(async move {
            if let Err(e) = run_spartan(c, sh, addr, gs).await {
                eprintln!("spartan server error: {e}");
            }
        }));
    }
    if let Some(addr) = cfg.gemini_socket {
        let c = Arc::clone(&cfg);
        let sh = site_handle.clone();
        let tls = gemini_tls.clone();
        let gs = Arc::clone(&global_sem);
        handles.push(tokio::spawn(async move {
            if let Err(e) = run_gemini(c, sh, tls, addr, gs).await {
                eprintln!("gemini server error: {e}");
            }
        }));
    }
    if let Some(addr) = cfg.telnet_socket {
        let c = Arc::clone(&cfg);
        let sh = site_handle.clone();
        let gs = Arc::clone(&global_sem);
        handles.push(tokio::spawn(async move {
            if let Err(e) = run_telnet(c, sh, addr, gs).await {
                eprintln!("telnet server error: {e}");
            }
        }));
    }
    if let Some(addr) = cfg.ssh_socket {
        let c = Arc::clone(&cfg);
        let sh = site_handle.clone();
        let gs = Arc::clone(&global_sem);
        handles.push(tokio::spawn(async move {
            let base_url = format_base_url(&c, "ssh", addr, 22);
            if let Err(e) = ssh::run_ssh(c, sh, addr, base_url, gs).await {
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

async fn rebuild_site(cfg: &Arc<Config>, handle: &SiteHandle, finger_base_url: &str) {
    let c = Arc::clone(cfg);
    let fbu = finger_base_url.to_string();
    match tokio::task::spawn_blocking(move || build_site(&c, &fbu)).await {
        Ok(Ok(new_site)) => {
            *handle.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(new_site);
            eprintln!("site reloaded");
        }
        Ok(Err(e)) => {
            eprintln!("site reload failed (keeping previous snapshot): {e}");
        }
        Err(e) => {
            eprintln!("site reload task panicked (keeping previous snapshot): {e}");
        }
    }
}

/// Bounded line reader: enforces both timeout and byte cap so slowloris/giant lines fail fast.
async fn read_line_limited<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
) -> Result<Option<String>, LineReadError> {
    let mut out = Vec::new();
    let res = tokio::time::timeout(READ_TIMEOUT, async {
        loop {
            let buf = reader.fill_buf().await.map_err(|_| LineReadError::Io)?;
            if buf.is_empty() {
                if out.is_empty() {
                    return Ok(None);
                }
                break;
            }
            if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let take = pos + 1;
                if out.len() + take > max_bytes {
                    return Err(LineReadError::TooLong);
                }
                out.extend_from_slice(&buf[..take]);
                reader.consume(take);
                break;
            } else {
                let len = buf.len();
                if out.len() + len > max_bytes {
                    return Err(LineReadError::TooLong);
                }
                out.extend_from_slice(buf);
                reader.consume(len);
            }
        }
        Ok(Some(String::from_utf8_lossy(&out).to_string()))
    })
    .await;
    match res {
        Ok(inner) => inner,
        Err(_) => Err(LineReadError::Timeout),
    }
}

enum LineReadError {
    Timeout,
    TooLong,
    Io,
}

async fn write_all_timed<W: AsyncWrite + Unpin>(writer: &mut W, bytes: &[u8]) -> std::io::Result<()> {
    tokio::time::timeout(WRITE_TIMEOUT, writer.write_all(bytes))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timed out"))??;
    tokio::time::timeout(WRITE_TIMEOUT, writer.flush())
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "flush timed out"))?
}

async fn write_head_and_body_timed<W: AsyncWrite + Unpin>(
    writer: &mut W,
    head: &[u8],
    body: &[u8],
) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(head.len() + body.len());
    buf.extend_from_slice(head);
    buf.extend_from_slice(body);
    write_all_timed(writer, &buf).await
}

async fn write_no_flush_timed<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
) -> std::io::Result<()> {
    tokio::time::timeout(WRITE_TIMEOUT, writer.write_all(bytes))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timed out"))?
}

async fn accept_conn(listener: &TcpListener) -> (TcpStream, SocketAddr) {
    loop {
        match listener.accept().await {
            Ok((stream, addr)) => {
                // Disable Nagle so coalesced header+body writes never stall on Delayed ACK.
                let _ = stream.set_nodelay(true);
                return (stream, addr);
            }
            Err(_) => {
                // Brief sleep avoids busy-spinning on EMFILE / ENFILE.
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

async fn stream_open_file_timed<W: AsyncWrite + Unpin>(
    writer: &mut W,
    mut file: tokio::fs::File,
) -> std::io::Result<()> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        tokio::time::timeout(WRITE_TIMEOUT, writer.write_all(&buf[..n]))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "write timed out"))??;
    }
    tokio::time::timeout(WRITE_TIMEOUT, writer.flush())
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "flush timed out"))?
}

async fn stream_file_timed<W: AsyncWrite + Unpin>(
    writer: &mut W,
    path: &Path,
) -> std::io::Result<()> {
    let file = tokio::fs::File::open(path).await?;
    stream_open_file_timed(writer, file).await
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
    Doc {
        doc: Arc<Document>,
        pre_html: Option<PreparedBody>,
        pre_gemini: Option<Arc<[u8]>>,
        pre_spartan: Option<Arc<[u8]>>,
        pre_finger: Option<Arc<[u8]>>,
        format: SeshaoFormat,
    },
    UnknownWrapper,
    Dir {
        key: String,
        entries: Vec<(String, String, bool)>,
    },
    Static(StaticEntry),
    NotFound,
}

fn resolve_target(
    cfg: &Config,
    site: &Site,
    req_path: &str,
    with_wrapper: Option<&str>,
) -> ResolvedTarget {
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
            if s == "/" {
                return ResolvedTarget::NotFound;
            }
            (s, SeshaoFormat::Raw)
        } else {
            (rest, SeshaoFormat::Native)
        };
        if format == SeshaoFormat::Raw {
            let key = if stem.is_empty() || stem == "/" {
                "/index.seshao".to_string()
            } else {
                let s = if stem.starts_with('/') {
                    stem.to_string()
                } else {
                    format!("/{stem}")
                };
                format!("{s}.seshao")
            };
            return match site.get_static(&key) {
                Some(entry) => ResolvedTarget::Static(entry.clone()),
                None => ResolvedTarget::NotFound,
            };
        }
        let Some(cached) = site.get_doc_by_stem(stem) else {
            return ResolvedTarget::NotFound;
        };
        return match cached.get(with_wrapper) {
            Some(doc) => ResolvedTarget::Doc {
                doc,
                pre_html: cached.get_html(with_wrapper),
                pre_gemini: cached.get_gemini(with_wrapper),
                pre_spartan: cached.get_spartan(with_wrapper),
                pre_finger: cached.get_finger(with_wrapper),
                format,
            },
            None => ResolvedTarget::UnknownWrapper,
        };
    }

    // Strict literal lookup in virtual site map (`:-uri`). User input never touches `std::fs`.
    if let Some(entry) = site.get_static(clean_path) {
        return ResolvedTarget::Static(entry.clone());
    }
    let dir_key = Site::normalize_dir_key(clean_path);
    if let Some(entries) = site.dirs.get(&dir_key) {
        let index_stem = if dir_key.is_empty() {
            "/index".to_string()
        } else {
            format!("{dir_key}/index")
        };
        if let Some(cached) = site.docs.get(&index_stem) {
            return match cached.get(with_wrapper) {
                Some(doc) => ResolvedTarget::Doc {
                    doc,
                    pre_html: cached.get_html(with_wrapper),
                    pre_gemini: cached.get_gemini(with_wrapper),
                    pre_spartan: cached.get_spartan(with_wrapper),
                    pre_finger: cached.get_finger(with_wrapper),
                    format: SeshaoFormat::Native,
                },
                None => ResolvedTarget::UnknownWrapper,
            };
        }
        return ResolvedTarget::Dir {
            key: if dir_key.is_empty() {
                "/".to_string()
            } else {
                format!("{dir_key}/")
            },
            entries: entries.clone(),
        };
    }
    ResolvedTarget::NotFound
}

#[allow(clippy::too_many_arguments)]
fn render_with_format(
    cfg: &Config,
    doc: &Document,
    format: SeshaoFormat,
    native_protocol: &str,
    host: &str,
    port: u16,
    self_selector: &str,
    base_url: &str,
    html_assets: Option<(Option<&str>, Option<&str>)>,
) -> (&'static str, Vec<u8>) {
    let effective = match format {
        SeshaoFormat::Native => match native_protocol {
            "http" | "https" => SeshaoFormat::Html,
            "gopher" => SeshaoFormat::Gopher,
            "gemini" | "spartan" => SeshaoFormat::Gmi,
            "finger" => SeshaoFormat::Txt,
            _ => SeshaoFormat::Txt,
        },
        other => other,
    };
    match effective {
        SeshaoFormat::Html => {
            let (inline_css, preload_href) = html_assets.unwrap_or((None, None));
            let canonical_url = seshao_garbagio::site::canonical_url_for_request(cfg, self_selector);
            (
                "text/html; charset=utf-8",
                render::html::render_document_with_assets(
                    doc,
                    cfg,
                    inline_css,
                    preload_href,
                    canonical_url.as_deref(),
                )
                .into_bytes(),
            )
        }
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
        SeshaoFormat::Native | SeshaoFormat::Raw => ("text/plain; charset=utf-8", Vec::new()),
    }
}

// ---------------------------------------------------------------------------
// HTTP & HTTPS (both served natively; Upgrade-Insecure-Requests -> 307 HTTPS)
// ---------------------------------------------------------------------------

async fn run_http(
    cfg: Arc<Config>,
    site: SiteHandle,
    addr: SocketAddr,
    https_tls: TlsHandle,
    https_base_url: Option<String>,
    global_sem: Arc<Semaphore>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    let proto_sem = Arc::new(Semaphore::new(cfg.max_http_connections));
    let host = public_host_for(&cfg, addr);
    let port = addr.port();
    let base_url = format_base_url(&cfg, "http", addr, 80);
    println!("http    listening on http://{addr}");
    loop {
        let (stream, peer) = accept_conn(&listener).await;
        let peer_ip = peer.ip().to_canonical();
        let (Ok(gp), Ok(pp)) = (
            Arc::clone(&global_sem).try_acquire_owned(),
            Arc::clone(&proto_sem).try_acquire_owned(),
        ) else {
            drop(stream);
            continue;
        };
        let c = Arc::clone(&cfg);
        let sh = site.clone();
        let h = host.clone();
        let bu = base_url.clone();
        let https_redirect_base = if current_tls(&https_tls).is_some() {
            https_base_url.clone()
        } else {
            None
        };
        tokio::spawn(async move {
            let _permits = (gp, pp);
            let _ = handle_http_stream(
                stream,
                c,
                sh,
                "http",
                &h,
                port,
                &bu,
                https_redirect_base.as_deref(),
                peer_ip,
            )
            .await;
        });
    }
}

async fn run_https(
    cfg: Arc<Config>,
    site: SiteHandle,
    tls_handle: TlsHandle,
    addr: SocketAddr,
    global_sem: Arc<Semaphore>,
) -> std::io::Result<()> {
    if current_tls(&tls_handle).is_none() {
        return Ok(());
    }
    let listener = TcpListener::bind(addr).await?;
    let proto_sem = Arc::new(Semaphore::new(cfg.max_http_connections));
    let host = public_host_for(&cfg, addr);
    let port = addr.port();
    let base_url = format_base_url(&cfg, "https", addr, 443);
    println!("https   listening on https://{addr}");
    loop {
        let (stream, peer) = accept_conn(&listener).await;
        let peer_ip = peer.ip().to_canonical();
        let Some(acc) = current_tls(&tls_handle) else {
            drop(stream);
            continue;
        };
        let (Ok(gp), Ok(pp)) = (
            Arc::clone(&global_sem).try_acquire_owned(),
            Arc::clone(&proto_sem).try_acquire_owned(),
        ) else {
            drop(stream);
            continue;
        };
        let c = Arc::clone(&cfg);
        let sh = site.clone();
        let h = host.clone();
        let bu = base_url.clone();
        tokio::spawn(async move {
            let _permits = (gp, pp);
            if let Ok(Ok(tls)) =
                tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acc.accept(stream)).await
            {
                let _ = handle_http_stream(tls, c, sh, "https", &h, port, &bu, None, peer_ip).await;
            }
        });
    }
}

pub(crate) fn sanitize_log(s: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_len));
    for ch in s.chars() {
        if out.len() >= max_len {
            out.push_str("...");
            break;
        }
        if ch.is_control() || ch == '"' || ch == '\\' {
            out.push('?');
        } else {
            out.push(ch);
        }
    }
    out
}

const HTTP_CONN_BUF_INIT: usize = 4096;
const HTTP_CONN_BUF_MAX: usize = MAX_REQUEST_LINE_BYTES + MAX_HTTP_HEADER_BYTES + 16;

enum HttpHeadError {
    UriTooLong,
    HeadersTooLarge,
    TimeoutOrIo,
}

/// Reused per-connection HTTP request head buffer (eliminates per-line Vec/String allocations).
struct HttpConnBuf {
    data: Vec<u8>,
    pos: usize,
    filled: usize,
}

impl HttpConnBuf {
    fn new() -> Self {
        Self {
            data: vec![0u8; HTTP_CONN_BUF_INIT],
            pos: 0,
            filled: 0,
        }
    }

    fn consume(&mut self, n: usize) {
        self.pos += n;
        if self.pos >= self.filled {
            self.pos = 0;
            self.filled = 0;
        }
    }

    fn compact(&mut self) {
        if self.pos > 0 {
            let rem = self.filled - self.pos;
            self.data.copy_within(self.pos..self.filled, 0);
            self.pos = 0;
            self.filled = rem;
        }
    }

    fn scan_head(bytes: &[u8]) -> Result<Option<(usize, usize)>, HttpHeadError> {
        let mut line_start = 0usize;
        let mut line_idx = 0usize;
        let mut total_hdr_bytes = 0usize;
        while let Some(rel) = bytes[line_start..].iter().position(|&b| b == b'\n') {
            let line_end_with_lf = line_start + rel + 1;
            let raw_line = &bytes[line_start..line_start + rel];
            let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            if line_idx == 0 {
                if line_end_with_lf > MAX_REQUEST_LINE_BYTES {
                    return Err(HttpHeadError::UriTooLong);
                }
                if line.is_empty() {
                    return Ok(Some((line_start, line_end_with_lf)));
                }
            } else if line.is_empty() {
                return Ok(Some((line_start, line_end_with_lf)));
            } else {
                total_hdr_bytes += line_end_with_lf - line_start;
                if line_idx > MAX_HTTP_HEADERS || total_hdr_bytes > MAX_HTTP_HEADER_BYTES {
                    return Err(HttpHeadError::HeadersTooLarge);
                }
            }
            line_start = line_end_with_lf;
            line_idx += 1;
        }
        // Check partial (unterminated) line caps before waiting for more bytes.
        let partial_len = bytes.len() - line_start;
        if line_idx == 0 && partial_len > MAX_REQUEST_LINE_BYTES {
            return Err(HttpHeadError::UriTooLong);
        }
        if line_idx > 0 && total_hdr_bytes + partial_len > MAX_HTTP_HEADER_BYTES {
            return Err(HttpHeadError::HeadersTooLarge);
        }
        Ok(None)
    }

    async fn read_http_head<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        first_byte_timeout: Duration,
    ) -> Result<Option<(usize, usize)>, HttpHeadError> {
        self.compact();
        let mut hdr_deadline: Option<tokio::time::Instant> = None;
        loop {
            if self.filled > 0 {
                if let Some(found) = Self::scan_head(&self.data[..self.filled])? {
                    return Ok(Some(found));
                }
                if hdr_deadline.is_none() {
                    hdr_deadline = Some(tokio::time::Instant::now() + READ_TIMEOUT);
                }
            }
            if self.filled == self.data.len() {
                if self.data.len() >= HTTP_CONN_BUF_MAX {
                    return Err(HttpHeadError::HeadersTooLarge);
                }
                let next_cap = (self.data.len() * 2).min(HTTP_CONN_BUF_MAX);
                self.data.resize(next_cap, 0);
            }
            let read_res = match hdr_deadline {
                None => {
                    tokio::time::timeout(first_byte_timeout, reader.read(&mut self.data[self.filled..]))
                        .await
                }
                Some(dl) => {
                    tokio::time::timeout_at(dl, reader.read(&mut self.data[self.filled..])).await
                }
            };
            match read_res {
                Ok(Ok(0)) => return Ok(None),
                Ok(Ok(n)) => self.filled += n,
                _ => return Err(HttpHeadError::TimeoutOrIo),
            }
        }
    }
}

fn trim_ascii_ws(b: &[u8]) -> &[u8] {
    let start = b
        .iter()
        .position(|&c| !matches!(c, b' ' | b'\t'))
        .unwrap_or(b.len());
    let end = b
        .iter()
        .rposition(|&c| !matches!(c, b' ' | b'\t'))
        .map(|i| i + 1)
        .unwrap_or(start);
    &b[start..end]
}

fn connection_hdr(keep_alive: bool) -> String {
    if keep_alive {
        format!(
            "Connection: keep-alive\r\nKeep-Alive: timeout={}, max={MAX_HTTP_REQUESTS_PER_CONN}\r\n",
            HTTP_KEEP_ALIVE_TIMEOUT.as_secs()
        )
    } else {
        "Connection: close\r\n".to_string()
    }
}

fn accepts_gzip(header_val: &str) -> bool {
    for part in header_val.split(',') {
        let mut pieces = part.split(';');
        let Some(enc) = pieces.next().map(str::trim) else {
            continue;
        };
        if !enc.eq_ignore_ascii_case("gzip") {
            continue;
        }
        let mut rejected = false;
        for param in pieces {
            if let Some((k, v)) = param.split_once('=')
                && k.trim().eq_ignore_ascii_case("q")
                && v.trim().parse::<f32>().is_ok_and(|q| q <= 0.0)
            {
                rejected = true;
                break;
            }
        }
        if !rejected {
            return true;
        }
    }
    false
}

fn if_none_match_matches(header_val: &str, etag: &str) -> bool {
    let bare_etag = etag.strip_prefix("W/").unwrap_or(etag);
    for tok in header_val.split(',') {
        let t = tok.trim();
        if t == "*" {
            return true;
        }
        let bare_t = t.strip_prefix("W/").unwrap_or(t);
        if bare_t == bare_etag {
            return true;
        }
    }
    false
}

async fn handle_http_stream<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    cfg: Arc<Config>,
    site_handle: SiteHandle,
    scheme: &str,
    host: &str,
    port: u16,
    base_url: &str,
    https_redirect_base: Option<&str>,
    peer_ip: std::net::IpAddr,
) -> std::io::Result<()> {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut conn_buf = HttpConnBuf::new();

    for req_idx in 0..MAX_HTTP_REQUESTS_PER_CONN {
        let line_timeout = if req_idx == 0 {
            READ_TIMEOUT
        } else {
            HTTP_KEEP_ALIVE_TIMEOUT
        };
        let (head_end, consume_len) = match conn_buf.read_http_head(&mut reader, line_timeout).await {
            Ok(Some(span)) => span,
            Ok(None) | Err(HttpHeadError::TimeoutOrIo) => return Ok(()),
            Err(HttpHeadError::UriTooLong) => {
                let body = render::html::render_error(414, "URI Too Long");
                return write_http(
                    &mut writer,
                    414,
                    "URI Too Long",
                    "text/html; charset=utf-8",
                    body.as_bytes(),
                    false,
                    false,
                )
                .await;
            }
            Err(HttpHeadError::HeadersTooLarge) => {
                let body = render::html::render_error(431, "Request Header Fields Too Large");
                return write_http(
                    &mut writer,
                    431,
                    "Request Header Fields Too Large",
                    "text/html; charset=utf-8",
                    body.as_bytes(),
                    false,
                    false,
                )
                .await;
            }
        };

        let head_bytes = &conn_buf.data[..head_end];
        let (raw_req_line, raw_headers) = match head_bytes.iter().position(|&b| b == b'\n') {
            Some(pos) => (&head_bytes[..pos], &head_bytes[pos + 1..]),
            None => (head_bytes, &[][..]),
        };
        let req_line_bytes = raw_req_line.strip_suffix(b"\r").unwrap_or(raw_req_line);
        let request_line = String::from_utf8_lossy(req_line_bytes);

        let mut req_host: Option<&str> = None;
        let mut conn_close = false;
        let mut conn_keep_alive = false;
        let mut req_accepts_gzip = false;
        let mut req_upgrade_insecure = false;
        let mut req_if_none_match: Option<&str> = None;
        let mut headers_json = String::with_capacity(256);
        headers_json.push('{');
        let mut logged_hdr_bytes = 0usize;

        for raw_h in raw_headers.split(|&b| b == b'\n') {
            let h = raw_h.strip_suffix(b"\r").unwrap_or(raw_h);
            if h.is_empty() {
                continue;
            }
            if let Some(colon) = h.iter().position(|&b| b == b':') {
                let key_b = trim_ascii_ws(&h[..colon]);
                let val_b = trim_ascii_ws(&h[colon + 1..]);
                if req_host.is_none() && key_b.eq_ignore_ascii_case(b"host") {
                    req_host = std::str::from_utf8(val_b).ok();
                } else if key_b.eq_ignore_ascii_case(b"connection") {
                    for tok in val_b.split(|&b| b == b',') {
                        let t = trim_ascii_ws(tok);
                        if t.eq_ignore_ascii_case(b"close") {
                            conn_close = true;
                        } else if t.eq_ignore_ascii_case(b"keep-alive") {
                            conn_keep_alive = true;
                        }
                    }
                } else if key_b.eq_ignore_ascii_case(b"accept-encoding") {
                    if let Ok(val) = std::str::from_utf8(val_b)
                        && accepts_gzip(val)
                    {
                        req_accepts_gzip = true;
                    }
                } else if req_if_none_match.is_none()
                    && key_b.eq_ignore_ascii_case(b"if-none-match")
                {
                    req_if_none_match = std::str::from_utf8(val_b).ok();
                } else if key_b.eq_ignore_ascii_case(b"upgrade-insecure-requests") && val_b == b"1" {
                    req_upgrade_insecure = true;
                }
                if logged_hdr_bytes < 2048 {
                    if headers_json.len() > 1 {
                        headers_json.push(',');
                    }
                    let before = headers_json.len();
                    let key_s = String::from_utf8_lossy(key_b);
                    push_json_str(&mut headers_json, &key_s, 64);
                    headers_json.push(':');
                    if key_b.eq_ignore_ascii_case(b"authorization")
                        || key_b.eq_ignore_ascii_case(b"proxy-authorization")
                        || key_b.eq_ignore_ascii_case(b"cookie")
                    {
                        headers_json.push_str("\"[redacted]\"");
                    } else {
                        let val_s = String::from_utf8_lossy(val_b);
                        push_json_str(&mut headers_json, &val_s, 512);
                    }
                    logged_hdr_bytes += headers_json.len() - before;
                }
            }
        }

        headers_json.push('}');
        log_access(format!(
            "proto={scheme} ip={peer_ip} req=\"{}\" headers={headers_json}",
            sanitize_log(request_line.trim(), MAX_LOG_LEN)
        ));

        let mut parts_iter = request_line.split_whitespace();
        let (Some(method), Some(req_path)) = (parts_iter.next(), parts_iter.next()) else {
            let body = render::html::render_error(400, "Bad Request");
            return write_http(
                &mut writer,
                400,
                "Bad Request",
                "text/html; charset=utf-8",
                body.as_bytes(),
                false,
                false,
            )
            .await;
        };
        if method != "GET" && method != "HEAD" {
            let body = render::html::render_error(405, "Method Not Allowed");
            return write_http(
                &mut writer,
                405,
                "Method Not Allowed",
                "text/html; charset=utf-8",
                body.as_bytes(),
                false,
                false,
            )
            .await;
        }
        let is_head = method == "HEAD";
        let http_version = parts_iter.next().unwrap_or("HTTP/1.0");
        let keep_alive = (req_idx + 1 < MAX_HTTP_REQUESTS_PER_CONN)
            && if http_version.eq_ignore_ascii_case("HTTP/1.1") {
                !conn_close
            } else {
                conn_keep_alive && !conn_close
            };

        let mut handled_early = false;

        // Optional ACME HTTP-01 challenge responder (served before www redirect, strict token filter).
        if scheme == "http" {
            if let Some(webroot) = cfg.acme_webroot.as_deref() {
                if let Some(raw_token) = req_path.strip_prefix("/.well-known/acme-challenge/") {
                    let token = raw_token.split('?').next().unwrap_or(raw_token);
                    let valid = !token.is_empty()
                        && token.len() <= 128
                        && token
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
                    if valid {
                        let challenge_path = webroot
                            .join(".well-known")
                            .join("acme-challenge")
                            .join(token);
                        let meta_ok = matches!(
                            tokio::fs::metadata(&challenge_path).await,
                            Ok(m) if m.is_file() && m.len() <= 16 * 1024
                        );
                        if !meta_ok {
                            let body = render::html::render_error(404, "Not Found");
                            write_http(
                                &mut writer,
                                404,
                                "Not Found",
                                "text/html; charset=utf-8",
                                body.as_bytes(),
                                is_head,
                                keep_alive,
                            )
                            .await?;
                        } else {
                            match tokio::fs::read(&challenge_path).await {
                                Ok(bytes) if bytes.len() <= 16 * 1024 => {
                                    write_http(
                                        &mut writer,
                                        200,
                                        "OK",
                                        "text/plain; charset=utf-8",
                                        &bytes,
                                        is_head,
                                        keep_alive,
                                    )
                                    .await?;
                                }
                                _ => {
                                    let body = render::html::render_error(404, "Not Found");
                                    write_http(
                                        &mut writer,
                                        404,
                                        "Not Found",
                                        "text/html; charset=utf-8",
                                        body.as_bytes(),
                                        is_head,
                                        keep_alive,
                                    )
                                    .await?;
                                }
                            }
                        }
                        handled_early = true;
                    }
                }
            }
        }

        // Native redirect: www.<configured-host> -> <configured-host> (no open redirect).
        // When HTTPS is active on HTTP, honor `Upgrade-Insecure-Requests: 1` with a
        // single-hop `307` + `Vary: Upgrade-Insecure-Requests` so modern browsers upgrade
        // while plain HTTP/retro clients remain completely unaffected.
        if !handled_early
            && let Some(h) = req_host
        {
            let bare = h.split(':').next().unwrap_or(h);
            if bare.len() > 4 && bare[..4].eq_ignore_ascii_case("www.") {
                let target_host = &bare[4..];
                if !target_host.is_empty()
                    && req_path.starts_with('/')
                    && target_host.eq_ignore_ascii_case(host)
                {
                    let (code, reason, loc, vary) =
                        match (scheme, req_upgrade_insecure, https_redirect_base) {
                            ("http", true, Some(h_base)) => (
                                307,
                                "Temporary Redirect",
                                format!("{h_base}{req_path}"),
                                "Vary: Upgrade-Insecure-Requests\r\n",
                            ),
                            ("http", false, Some(_)) => (
                                301,
                                "Moved Permanently",
                                format!("{base_url}{req_path}"),
                                "Vary: Upgrade-Insecure-Requests\r\n",
                            ),
                            _ => (
                                301,
                                "Moved Permanently",
                                format!("{base_url}{req_path}"),
                                "",
                            ),
                        };
                    let resp = format!(
                        "HTTP/1.1 {code} {reason}\r\nLocation: {loc}\r\n{vary}Content-Length: 0\r\n{}\r\n",
                        connection_hdr(keep_alive)
                    );
                    write_all_timed(&mut writer, resp.as_bytes()).await?;
                    handled_early = true;
                }
            } else if scheme == "http"
                && req_upgrade_insecure
                && req_path.starts_with('/')
                && bare.eq_ignore_ascii_case(host)
                && let Some(h_base) = https_redirect_base
            {
                let loc = format!("{h_base}{req_path}");
                let resp = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: {loc}\r\nVary: Upgrade-Insecure-Requests\r\nContent-Length: 0\r\n{}\r\n",
                    connection_hdr(keep_alive)
                );
                write_all_timed(&mut writer, resp.as_bytes()).await?;
                handled_early = true;
            }
        }

        if !handled_early {
            let with_wrapper = extract_with_param(req_path);
            let site = current_site(&site_handle);

            match resolve_target(&cfg, &site, req_path, with_wrapper.as_deref()) {
                ResolvedTarget::Doc {
                    doc,
                    pre_html,
                    format,
                    ..
                } => {
                    if matches!(format, SeshaoFormat::Native | SeshaoFormat::Html)
                        && let Some(prepared) = pre_html
                    {
                        write_http_prepared(
                            &mut writer,
                            "text/html; charset=utf-8",
                            &prepared.bytes,
                            prepared.gzip.as_deref(),
                            &prepared.etag,
                            prepared.prebaked.as_ref(),
                            is_head,
                            keep_alive,
                            req_if_none_match,
                            req_accepts_gzip,
                        )
                        .await?;
                    } else {
                        let (ct, body) = render_with_format(
                            &cfg,
                            &doc,
                            format,
                            scheme,
                            host,
                            port,
                            req_path,
                            base_url,
                            Some((
                                site.inline_fonts_css.as_deref(),
                                site.preload_font_href.as_deref(),
                            )),
                        );
                        write_http_ex(
                            &mut writer,
                            200,
                            "OK",
                            ct,
                            &body,
                            is_head,
                            keep_alive,
                            req_if_none_match,
                            req_accepts_gzip,
                        )
                        .await?;
                    }
                }
                ResolvedTarget::UnknownWrapper => {
                    let body = render::html::render_error(404, "Not Found");
                    write_http(
                        &mut writer,
                        404,
                        "Not Found",
                        "text/html; charset=utf-8",
                        body.as_bytes(),
                        is_head,
                        keep_alive,
                    )
                    .await?;
                }
                ResolvedTarget::Dir { key, entries } => {
                    let norm = Site::normalize_dir_key(&key);
                    if let Some(prepared) = site.dir_html.get(&norm) {
                        write_http_prepared(
                            &mut writer,
                            "text/html; charset=utf-8",
                            &prepared.bytes,
                            prepared.gzip.as_deref(),
                            &prepared.etag,
                            prepared.prebaked.as_ref(),
                            is_head,
                            keep_alive,
                            req_if_none_match,
                            req_accepts_gzip,
                        )
                        .await?;
                    } else {
                        let title = format!("Index of {key}");
                        let html = render::html::render_directory(&cfg, &title, &entries);
                        write_http_ex(
                            &mut writer,
                            200,
                            "OK",
                            "text/html; charset=utf-8",
                            html.as_bytes(),
                            is_head,
                            keep_alive,
                            req_if_none_match,
                            req_accepts_gzip,
                        )
                        .await?;
                    }
                }
                ResolvedTarget::Static(StaticEntry::InMemory {
                    mime,
                    bytes,
                    gzip,
                    etag,
                    prebaked,
                }) => {
                    write_http_prepared(
                        &mut writer,
                        mime,
                        &bytes,
                        gzip.as_deref(),
                        &etag,
                        prebaked.as_ref(),
                        is_head,
                        keep_alive,
                        req_if_none_match,
                        req_accepts_gzip,
                    )
                    .await?;
                }
                ResolvedTarget::Static(StaticEntry::OnDisk { mime, path, .. }) => {
                    let Ok(file) = tokio::fs::File::open(&path).await else {
                        let body = render::html::render_error(404, "Not Found");
                        write_http(
                            &mut writer,
                            404,
                            "Not Found",
                            "text/html; charset=utf-8",
                            body.as_bytes(),
                            is_head,
                            keep_alive,
                        )
                        .await?;
                        conn_buf.consume(consume_len);
                        if keep_alive {
                            continue;
                        }
                        return Ok(());
                    };
                    let len = file.metadata().await?.len();
                    let cache_hdr = cache_control_for(mime);
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {len}\r\n{cache_hdr}X-Content-Type-Options: nosniff\r\n{}\r\n",
                        connection_hdr(keep_alive)
                    );
                    if is_head {
                        write_all_timed(&mut writer, head.as_bytes()).await?;
                    } else {
                        write_no_flush_timed(&mut writer, head.as_bytes()).await?;
                        stream_open_file_timed(&mut writer, file).await?;
                    }
                }
                ResolvedTarget::NotFound => {
                    let body = render::html::render_error(404, "Not Found");
                    write_http(
                        &mut writer,
                        404,
                        "Not Found",
                        "text/html; charset=utf-8",
                        body.as_bytes(),
                        is_head,
                        keep_alive,
                    )
                    .await?;
                }
            }
        }

        conn_buf.consume(consume_len);
        if !keep_alive {
            return Ok(());
        }
    }

    Ok(())
}

async fn write_http<W: AsyncWrite + Unpin>(
    writer: &mut W,
    code: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    is_head: bool,
    keep_alive: bool,
) -> std::io::Result<()> {
    write_http_ex(writer, code, reason, content_type, body, is_head, keep_alive, None, false).await
}

#[allow(clippy::too_many_arguments)]
async fn write_http_prepared<W: AsyncWrite + Unpin>(
    writer: &mut W,
    content_type: &str,
    bytes: &[u8],
    gzip: Option<&[u8]>,
    etag: &str,
    prebaked: Option<&PrebakedWire>,
    is_head: bool,
    keep_alive: bool,
    if_none_match: Option<&str>,
    client_accepts_gzip: bool,
) -> std::io::Result<()> {
    let not_mod = if_none_match.is_some_and(|inm| if_none_match_matches(inm, etag));
    if !is_head
        && let Some(wire) = prebaked
    {
        if not_mod {
            let slice = if keep_alive {
                &wire.not_mod_ka
            } else {
                &wire.not_mod_close
            };
            return write_all_timed(writer, slice).await;
        }
        if client_accepts_gzip
            && let Some(gz) = if keep_alive {
                wire.gz_ka.as_deref()
            } else {
                wire.gz_close.as_deref()
            }
        {
            return write_all_timed(writer, gz).await;
        }
        let slice = if keep_alive {
            &wire.plain_ka
        } else {
            &wire.plain_close
        };
        return write_all_timed(writer, slice).await;
    }

    let cache_hdr = cache_control_for(content_type);
    let vary_hdr = if is_compressible_mime(content_type) {
        "Vary: Accept-Encoding\r\n"
    } else {
        ""
    };
    if not_mod {
        let head = format!(
            "HTTP/1.1 304 Not Modified\r\nETag: {etag}\r\n{cache_hdr}{vary_hdr}X-Content-Type-Options: nosniff\r\n{}\r\n",
            connection_hdr(keep_alive)
        );
        return write_all_timed(writer, head.as_bytes()).await;
    }

    let (payload, enc_hdr): (&[u8], &str) = match (client_accepts_gzip, gzip) {
        (true, Some(gz)) => (gz, "Content-Encoding: gzip\r\n"),
        _ => (bytes, ""),
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{enc_hdr}{vary_hdr}ETag: {etag}\r\n{cache_hdr}X-Content-Type-Options: nosniff\r\n{}\r\n",
        payload.len(),
        connection_hdr(keep_alive)
    );
    if is_head {
        write_all_timed(writer, head.as_bytes()).await
    } else {
        write_head_and_body_timed(writer, head.as_bytes(), payload).await
    }
}

#[allow(clippy::too_many_arguments)]
async fn write_http_ex<W: AsyncWrite + Unpin>(
    writer: &mut W,
    code: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    is_head: bool,
    keep_alive: bool,
    if_none_match: Option<&str>,
    client_accepts_gzip: bool,
) -> std::io::Result<()> {
    let cache_hdr = cache_control_for(content_type);
    let compressible = code == 200 && is_compressible_mime(content_type);
    let vary_hdr = if compressible {
        "Vary: Accept-Encoding\r\n"
    } else {
        ""
    };
    let etag_hdr = if code == 200 {
        let etag = fnv1a_64_etag(body);
        if let Some(inm) = if_none_match
            && if_none_match_matches(inm, &etag)
        {
            let head = format!(
                "HTTP/1.1 304 Not Modified\r\nETag: {etag}\r\n{cache_hdr}{vary_hdr}X-Content-Type-Options: nosniff\r\n{}\r\n",
                connection_hdr(keep_alive)
            );
            return write_all_timed(writer, head.as_bytes()).await;
        }
        format!("ETag: {etag}\r\n")
    } else {
        String::new()
    };

    let gzipped = if compressible && client_accepts_gzip && body.len() >= MIN_GZIP_BYTES {
        gzip_compress(body)
    } else {
        None
    };
    let (payload, enc_hdr): (&[u8], &str) = match gzipped.as_deref() {
        Some(gz) => (gz, "Content-Encoding: gzip\r\n"),
        None => (body, ""),
    };

    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{enc_hdr}{vary_hdr}{etag_hdr}{cache_hdr}X-Content-Type-Options: nosniff\r\n{}\r\n",
        payload.len(),
        connection_hdr(keep_alive)
    );
    if is_head {
        write_all_timed(writer, head.as_bytes()).await
    } else {
        write_head_and_body_timed(writer, head.as_bytes(), payload).await
    }
}

// ---------------------------------------------------------------------------
// Gopher (RFC 1436)
// ---------------------------------------------------------------------------

async fn run_gopher(
    cfg: Arc<Config>,
    site: SiteHandle,
    addr: SocketAddr,
    global_sem: Arc<Semaphore>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    let proto_sem = Arc::new(Semaphore::new(cfg.max_other_connections));
    let host = public_host_for(&cfg, addr);
    let port = addr.port();
    let base_url = format_base_url(&cfg, "gopher", addr, 70);
    println!("gopher  listening on gopher://{addr}");
    loop {
        let (stream, peer) = accept_conn(&listener).await;
        let peer_ip = peer.ip().to_canonical();
        let (Ok(gp), Ok(pp)) = (
            Arc::clone(&global_sem).try_acquire_owned(),
            Arc::clone(&proto_sem).try_acquire_owned(),
        ) else {
            drop(stream);
            continue;
        };
        let c = Arc::clone(&cfg);
        let sh = site.clone();
        let h = host.clone();
        let bu = base_url.clone();
        tokio::spawn(async move {
            let _permits = (gp, pp);
            let _ = handle_gopher(stream, c, sh, h, port, bu, peer_ip).await;
        });
    }
}

async fn handle_gopher(
    stream: TcpStream,
    cfg: Arc<Config>,
    site_handle: SiteHandle,
    host: String,
    port: u16,
    base_url: String,
    peer_ip: std::net::IpAddr,
) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut buf = BufReader::new(reader);
    let selector = match read_line_limited(&mut buf, MAX_REQUEST_LINE_BYTES).await {
        Ok(Some(l)) => l,
        Ok(None) => "/".to_string(),
        Err(_) => {
            log_access(format!("proto=gopher ip={peer_ip} req=\"<bad-request>\""));
            let err = render::gopher::render_error("Bad request", &host, port);
            return write_all_timed(&mut writer, err.as_bytes()).await;
        }
    };
    log_access(format!("proto=gopher ip={peer_ip} req=\"{}\"", sanitize_log(selector.trim(), MAX_LOG_LEN)));
    let selector = selector.trim_end_matches(['\r', '\n']).trim();
    let selector = if selector.is_empty() { "/" } else { selector };
    let with_wrapper = extract_with_param(selector);
    let wants_txt_query = extract_query_param(selector, "format").as_deref() == Some("txt");
    let site = current_site(&site_handle);

    match resolve_target(&cfg, &site, selector, with_wrapper.as_deref()) {
        ResolvedTarget::Doc { doc, format, .. } => {
            let eff = if wants_txt_query {
                SeshaoFormat::Txt
            } else {
                format
            };
            let body =
                render_with_format(&cfg, &doc, eff, "gopher", &host, port, selector, &base_url, None).1;
            write_all_timed(&mut writer, &body).await
        }
        ResolvedTarget::Dir { entries, .. } => {
            let body = render::gopher::render_directory(&cfg, &entries, &host, port);
            write_all_timed(&mut writer, body.as_bytes()).await
        }
        ResolvedTarget::Static(StaticEntry::InMemory { bytes, .. }) => {
            write_all_timed(&mut writer, &bytes).await
        }
        ResolvedTarget::Static(StaticEntry::OnDisk { path, .. }) => {
            stream_file_timed(&mut writer, &path).await
        }
        ResolvedTarget::UnknownWrapper | ResolvedTarget::NotFound => {
            let err = render::gopher::render_error("Not found", &host, port);
            write_all_timed(&mut writer, err.as_bytes()).await
        }
    }
}

// ---------------------------------------------------------------------------
// Finger (RFC 1288)
// ---------------------------------------------------------------------------

async fn run_finger(
    cfg: Arc<Config>,
    site: SiteHandle,
    addr: SocketAddr,
    global_sem: Arc<Semaphore>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    let proto_sem = Arc::new(Semaphore::new(cfg.max_other_connections));
    let host = public_host_for(&cfg, addr);
    let port = addr.port();
    let base_url = format_base_url(&cfg, "finger", addr, 79);
    println!("finger  listening on finger://{addr}");
    loop {
        let (stream, peer) = accept_conn(&listener).await;
        let peer_ip = peer.ip().to_canonical();
        let (Ok(gp), Ok(pp)) = (
            Arc::clone(&global_sem).try_acquire_owned(),
            Arc::clone(&proto_sem).try_acquire_owned(),
        ) else {
            drop(stream);
            continue;
        };
        let c = Arc::clone(&cfg);
        let sh = site.clone();
        let h = host.clone();
        let bu = base_url.clone();
        tokio::spawn(async move {
            let _permits = (gp, pp);
            let _ = handle_finger(stream, c, sh, h, port, bu, peer_ip).await;
        });
    }
}

async fn handle_finger(
    stream: TcpStream,
    cfg: Arc<Config>,
    site_handle: SiteHandle,
    host: String,
    port: u16,
    base_url: String,
    peer_ip: std::net::IpAddr,
) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut buf = BufReader::new(reader);
    let query = match read_line_limited(&mut buf, MAX_REQUEST_LINE_BYTES).await {
        Ok(Some(l)) => l,
        Ok(None) => String::new(),
        Err(_) => {
            log_access(format!("proto=finger ip={peer_ip} req=\"<bad-request>\""));
            return write_all_timed(&mut writer, b"Bad request.\r\n").await;
        }
    };
    let trimmed = query.trim();
    log_access(format!("proto=finger ip={peer_ip} req=\"{}\"", sanitize_log(trimmed, MAX_LOG_LEN)));
    let cleaned = if trimmed == "/W" {
        ""
    } else if let Some(rest) = trimmed.strip_prefix("/W")
        && rest.starts_with(|c: char| c.is_ascii_whitespace())
    {
        rest.trim()
    } else {
        trimmed
    };
    let target_path = if cleaned.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", cleaned.trim_start_matches('/'))
    };
    let with_wrapper = extract_with_param(&target_path);
    let decoded = percent_decode(&target_path);
    let clean_path = decoded
        .split('?')
        .next()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("");
    let site = current_site(&site_handle);

    // Server rendering choice (not part of the spec): for directory levels in Finger,
    // serve the pre-rendered reverse-chronological listing from `site.finger_levels`.
    let dir_key = Site::normalize_dir_key(clean_path);
    if with_wrapper.is_none()
        && let Some(level) = site.finger_levels.get(&dir_key)
    {
        return write_all_timed(&mut writer, level.as_bytes()).await;
    }

    match resolve_target(&cfg, &site, &target_path, with_wrapper.as_deref()) {
        ResolvedTarget::Doc {
            doc,
            pre_finger,
            format,
            ..
        } => {
            if matches!(format, SeshaoFormat::Native | SeshaoFormat::Txt)
                && let Some(bytes) = pre_finger
            {
                write_all_timed(&mut writer, &bytes).await
            } else {
                let body = render_with_format(
                    &cfg,
                    &doc,
                    format,
                    "finger",
                    &host,
                    port,
                    &target_path,
                    &base_url,
                    None,
                )
                .1;
                write_all_timed(&mut writer, &body).await
            }
        }
        ResolvedTarget::Dir { .. } => {
            if let Some(level) = site.finger_levels.get(&dir_key) {
                write_all_timed(&mut writer, level.as_bytes()).await
            } else {
                write_all_timed(&mut writer, b"User/document not found.\r\n").await
            }
        }
        ResolvedTarget::Static(StaticEntry::InMemory { bytes, .. }) => {
            let text = String::from_utf8_lossy(&bytes)
                .replace("\r\n", "\n")
                .replace('\n', "\r\n");
            let safe = render::finger::sanitize_finger_ascii(&text);
            write_all_timed(&mut writer, safe.as_bytes()).await
        }
        ResolvedTarget::Static(StaticEntry::OnDisk { path, .. }) => {
            stream_file_timed(&mut writer, &path).await
        }
        ResolvedTarget::UnknownWrapper | ResolvedTarget::NotFound => {
            write_all_timed(&mut writer, b"User/document not found.\r\n").await
        }
    }
}

// ---------------------------------------------------------------------------
// Spartan
// ---------------------------------------------------------------------------

async fn run_spartan(
    cfg: Arc<Config>,
    site: SiteHandle,
    addr: SocketAddr,
    global_sem: Arc<Semaphore>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    let proto_sem = Arc::new(Semaphore::new(cfg.max_other_connections));
    let host = public_host_for(&cfg, addr);
    let port = addr.port();
    let base_url = format_base_url(&cfg, "spartan", addr, 300);
    println!("spartan listening on spartan://{addr}");
    loop {
        let (stream, peer) = accept_conn(&listener).await;
        let peer_ip = peer.ip().to_canonical();
        let (Ok(gp), Ok(pp)) = (
            Arc::clone(&global_sem).try_acquire_owned(),
            Arc::clone(&proto_sem).try_acquire_owned(),
        ) else {
            drop(stream);
            continue;
        };
        let c = Arc::clone(&cfg);
        let sh = site.clone();
        let h = host.clone();
        let bu = base_url.clone();
        tokio::spawn(async move {
            let _permits = (gp, pp);
            let _ = handle_spartan(stream, c, sh, h, port, bu, peer_ip).await;
        });
    }
}

async fn handle_spartan(
    stream: TcpStream,
    cfg: Arc<Config>,
    site_handle: SiteHandle,
    host: String,
    port: u16,
    base_url: String,
    peer_ip: std::net::IpAddr,
) -> std::io::Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut buf = BufReader::new(reader);
    let line = match read_line_limited(&mut buf, MAX_REQUEST_LINE_BYTES).await {
        Ok(Some(l)) => l,
        Ok(None) => {
            log_access(format!("proto=spartan ip={peer_ip} req=\"<eof>\""));
            return Ok(());
        }
        Err(_) => {
            log_access(format!("proto=spartan ip={peer_ip} req=\"<bad-request>\""));
            return write_all_timed(&mut writer, b"4 Bad request\r\n").await;
        }
    };
    log_access(format!("proto=spartan ip={peer_ip} req=\"{}\"", sanitize_log(line.trim(), MAX_LOG_LEN)));
    let parts: Vec<&str> = line.trim_end_matches(['\r', '\n']).split(' ').collect();
    if parts.len() != 3 {
        return write_all_timed(&mut writer, b"4 Bad request\r\n").await;
    }
    // Read-only server: reject non-zero upload content length.
    if parts[2].parse::<u64>().unwrap_or(1) != 0 {
        return write_all_timed(&mut writer, b"4 Bad request\r\n").await;
    }
    let req_path = parts[1];
    let with_wrapper = extract_with_param(req_path);
    let site = current_site(&site_handle);

    match resolve_target(&cfg, &site, req_path, with_wrapper.as_deref()) {
        ResolvedTarget::Doc {
            doc,
            pre_spartan,
            format,
            ..
        } => {
            if matches!(format, SeshaoFormat::Native | SeshaoFormat::Gmi)
                && let Some(bytes) = pre_spartan
            {
                write_head_and_body_timed(&mut writer, b"2 text/gemini; charset=utf-8\r\n", &bytes)
                    .await
            } else {
                let (ct, body) = render_with_format(
                    &cfg,
                    &doc,
                    format,
                    "spartan",
                    &host,
                    port,
                    req_path,
                    &base_url,
                    None,
                );
                write_head_and_body_timed(&mut writer, format!("2 {ct}\r\n").as_bytes(), &body)
                    .await
            }
        }
        ResolvedTarget::Dir { key, entries } => {
            let body = render::spartan::render_directory(&cfg, &format!("Index of {key}"), &entries);
            write_head_and_body_timed(&mut writer, b"2 text/gemini; charset=utf-8\r\n", body.as_bytes()).await
        }
        ResolvedTarget::Static(StaticEntry::InMemory { mime, bytes, .. }) => {
            write_head_and_body_timed(&mut writer, format!("2 {mime}\r\n").as_bytes(), &bytes).await
        }
        ResolvedTarget::Static(StaticEntry::OnDisk { mime, path, .. }) => {
            let Ok(file) = tokio::fs::File::open(&path).await else {
                return write_all_timed(&mut writer, b"4 Not found\r\n").await;
            };
            write_no_flush_timed(&mut writer, format!("2 {mime}\r\n").as_bytes()).await?;
            stream_open_file_timed(&mut writer, file).await
        }
        ResolvedTarget::UnknownWrapper | ResolvedTarget::NotFound => {
            write_all_timed(&mut writer, b"4 Not found\r\n").await
        }
    }
}

// ---------------------------------------------------------------------------
// Gemini (TLS 1.2+)
// ---------------------------------------------------------------------------

async fn run_gemini(
    cfg: Arc<Config>,
    site: SiteHandle,
    tls_handle: TlsHandle,
    addr: SocketAddr,
    global_sem: Arc<Semaphore>,
) -> std::io::Result<()> {
    if current_tls(&tls_handle).is_none() {
        return Ok(());
    }
    let listener = TcpListener::bind(addr).await?;
    let proto_sem = Arc::new(Semaphore::new(cfg.max_other_connections));
    let host = public_host_for(&cfg, addr);
    let port = addr.port();
    let base_url = format_base_url(&cfg, "gemini", addr, 1965);
    println!("gemini  listening on gemini://{addr}");
    loop {
        let (stream, peer) = accept_conn(&listener).await;
        let peer_ip = peer.ip().to_canonical();
        let Some(acc) = current_tls(&tls_handle) else {
            drop(stream);
            continue;
        };
        let (Ok(gp), Ok(pp)) = (
            Arc::clone(&global_sem).try_acquire_owned(),
            Arc::clone(&proto_sem).try_acquire_owned(),
        ) else {
            drop(stream);
            continue;
        };
        let c = Arc::clone(&cfg);
        let sh = site.clone();
        let h = host.clone();
        let bu = base_url.clone();
        tokio::spawn(async move {
            let _permits = (gp, pp);
            if let Ok(Ok(tls)) =
                tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acc.accept(stream)).await
            {
                let _ = handle_gemini(tls, c, sh, h, port, bu, peer_ip).await;
            }
        });
    }
}

async fn handle_gemini(
    stream: tokio_rustls::server::TlsStream<TcpStream>,
    cfg: Arc<Config>,
    site_handle: SiteHandle,
    host: String,
    port: u16,
    base_url: String,
    peer_ip: std::net::IpAddr,
) -> std::io::Result<()> {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut buf = BufReader::new(reader);
    let url = match read_line_limited(&mut buf, MAX_REQUEST_LINE_BYTES).await {
        Ok(Some(l)) => l,
        Ok(None) => {
            log_access(format!("proto=gemini ip={peer_ip} req=\"<eof>\""));
            return Ok(());
        }
        Err(_) => {
            log_access(format!("proto=gemini ip={peer_ip} req=\"<bad-request>\""));
            return write_all_timed(&mut writer, b"59 Bad request\r\n").await;
        }
    };
    let url = url.trim_end_matches(['\r', '\n']);
    log_access(format!("proto=gemini ip={peer_ip} req=\"{}\"", sanitize_log(url, MAX_LOG_LEN)));
    let rest = if url.len() >= 9 && url[..9].eq_ignore_ascii_case("gemini://") {
        &url[9..]
    } else {
        return write_all_timed(&mut writer, b"59 Bad request\r\n").await;
    };
    let req_path = match rest.find(['/', '?']) {
        Some(idx) => {
            let tail = &rest[idx..];
            if tail.starts_with('?') {
                // Keep query string even when client omits trailing slash.
                format!("/{tail}")
            } else {
                tail.to_string()
            }
        }
        None => "/".to_string(),
    };
    let req_path = req_path.as_str();
    let with_wrapper = extract_with_param(req_path);
    let site = current_site(&site_handle);

    match resolve_target(&cfg, &site, req_path, with_wrapper.as_deref()) {
        ResolvedTarget::Doc {
            doc,
            pre_gemini,
            format,
            ..
        } => {
            if matches!(format, SeshaoFormat::Native | SeshaoFormat::Gmi)
                && let Some(bytes) = pre_gemini
            {
                write_head_and_body_timed(&mut writer, b"20 text/gemini; charset=utf-8\r\n", &bytes)
                    .await
            } else {
                let (ct, body) = render_with_format(
                    &cfg,
                    &doc,
                    format,
                    "gemini",
                    &host,
                    port,
                    req_path,
                    &base_url,
                    None,
                );
                write_head_and_body_timed(&mut writer, format!("20 {ct}\r\n").as_bytes(), &body)
                    .await
            }
        }
        ResolvedTarget::Dir { key, entries } => {
            let body = render::gemini::render_directory(&cfg, &format!("Index of {key}"), &entries);
            write_head_and_body_timed(&mut writer, b"20 text/gemini; charset=utf-8\r\n", body.as_bytes()).await
        }
        ResolvedTarget::Static(StaticEntry::InMemory { mime, bytes, .. }) => {
            write_head_and_body_timed(&mut writer, format!("20 {mime}\r\n").as_bytes(), &bytes).await
        }
        ResolvedTarget::Static(StaticEntry::OnDisk { mime, path, .. }) => {
            let Ok(file) = tokio::fs::File::open(&path).await else {
                return write_all_timed(&mut writer, b"51 Not found\r\n").await;
            };
            write_no_flush_timed(&mut writer, format!("20 {mime}\r\n").as_bytes()).await?;
            stream_open_file_timed(&mut writer, file).await
        }
        ResolvedTarget::UnknownWrapper | ResolvedTarget::NotFound => {
            write_all_timed(&mut writer, b"51 Not found\r\n").await
        }
    }
}

// ---------------------------------------------------------------------------
// ANSI / Telnet (RFC 854 IAC on port 23; stays silent for one-shot raw TCP `nc`)
// ---------------------------------------------------------------------------

async fn run_telnet(
    cfg: Arc<Config>,
    site: SiteHandle,
    addr: SocketAddr,
    global_sem: Arc<Semaphore>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    let proto_sem = Arc::new(Semaphore::new(cfg.max_other_connections));
    let base_url = format_base_url(&cfg, "telnet", addr, 23);
    println!("telnet  listening on telnet://{addr} (RFC 854 IAC enabled)");
    loop {
        let (stream, peer) = accept_conn(&listener).await;
        let peer_ip = peer.ip().to_canonical();
        let (Ok(gp), Ok(pp)) = (
            Arc::clone(&global_sem).try_acquire_owned(),
            Arc::clone(&proto_sem).try_acquire_owned(),
        ) else {
            drop(stream);
            continue;
        };
        let c = Arc::clone(&cfg);
        let sh = site.clone();
        let bu = base_url.clone();
        tokio::spawn(async move {
            let _permits = (gp, pp);
            log_access(format!("proto=telnet ip={peer_ip} connect"));
            let _ = handle_telnet(stream, c, sh, bu, peer_ip).await;
        });
    }
}

pub fn render_ansi_route(
    cfg: &Config,
    site_handle: &SiteHandle,
    req_path: &str,
    base_url: &str,
) -> (
    String,
    Vec<(usize, String, bool)>,
    Option<(u8, u8, u8)>,
    Option<(u8, u8, u8)>,
) {
    let with_wrapper = extract_with_param(req_path);
    let site = current_site(site_handle);
    match resolve_target(cfg, &site, req_path, with_wrapper.as_deref()) {
        ResolvedTarget::Doc { doc, .. } => {
            let page = render::ansi::render_page(&doc, cfg, base_url);
            (page.rendered, page.links, page.page_bg, page.page_fg)
        }
        ResolvedTarget::Dir { key, entries } => {
            let mut s = format!("\x1b[1mIndex of {key}\x1b[0m\r\n\r\n");
            let mut links = Vec::new();
            for (idx, (name, href, is_dir)) in entries.into_iter().enumerate() {
                let n = idx + 1;
                let target = if is_dir {
                    format!("{href}/")
                } else {
                    render::rewrite_dir_seshao(&cfg.seshao_prefix, &href)
                };
                s.push_str(&format!("  [{n}] {name} ({target})\r\n"));
                links.push((n, target, true));
            }
            (s, links, None, None)
        }
        ResolvedTarget::Static(StaticEntry::InMemory { mime, bytes, .. }) => {
            const MAX_ANSI_STATIC_BYTES: usize = 256 * 1024;
            if !mime.starts_with("text/")
                && !mime.starts_with("application/json")
                && !mime.starts_with("application/xml")
                && !mime.starts_with("application/atom+xml")
                && !mime.starts_with("application/rss+xml")
                && !mime.starts_with("application/feed+json")
            {
                return (
                    format!("Binary file ({mime}, {} bytes) — download over HTTP/HTTPS/Gemini/Gopher.\r\n", bytes.len()),
                    Vec::new(),
                    None,
                    None,
                );
            }
            if bytes.len() > MAX_ANSI_STATIC_BYTES {
                return (
                    "File too large to display over ANSI/SSH\r\n".to_string(),
                    Vec::new(),
                    None,
                    None,
                );
            }
            let raw = String::from_utf8_lossy(&bytes);
            let mut safe = String::with_capacity(raw.len());
            for ch in raw.chars() {
                match ch {
                    '\n' => {
                        if !safe.ends_with('\r') {
                            safe.push('\r');
                        }
                        safe.push('\n');
                    }
                    '\r' | '\t' => safe.push(ch),
                    c if c.is_control() => {}
                    c => safe.push(c),
                }
            }
            (safe, Vec::new(), None, None)
        }
        ResolvedTarget::Static(StaticEntry::OnDisk { mime, .. }) => {
            (
                format!("File too large to display over ANSI/SSH ({mime}) — download over HTTP/HTTPS/Gemini/Gopher.\r\n"),
                Vec::new(),
                None,
                None,
            )
        }
        ResolvedTarget::UnknownWrapper | ResolvedTarget::NotFound => (
            "\x1b[31mNot found\x1b[0m\r\n".to_string(),
            Vec::new(),
            None,
            None,
        ),
    }
}

async fn render_telnet_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    cfg: &Config,
    site_handle: &SiteHandle,
    current: &str,
    base_url: &str,
    status_msg: Option<&str>,
) -> std::io::Result<Vec<(usize, String, bool)>> {
    let (out, links, page_bg, page_fg) = render_ansi_route(cfg, site_handle, current, base_url);
    let osc = render::ansi::page_osc_colors(page_bg, page_fg);
    let fg = render::ansi::page_base_fg(page_fg);
    let mut frame = format!("{osc}\x1b[0m\x1b[2J\x1b[H");
    frame.push_str(&out);
    if let Some(msg) = status_msg {
        frame.push_str(&format!("\r\n\x1b[33m{msg}\x1b[0m\r\n"));
    }
    let max_n = links.len();
    frame.push_str(&format!(
        "\r\n{fg}[{current}]  1-{max_n}: link  |  b: back  |  r: reload  |  /path: go  |  q: quit\x1b[0m{fg}\r\n> "
    ));
    write_all_timed(writer, frame.as_bytes()).await?;
    Ok(links)
}

async fn handle_telnet(
    stream: TcpStream,
    cfg: Arc<Config>,
    site_handle: SiteHandle,
    base_url: String,
    peer_ip: std::net::IpAddr,
) -> std::io::Result<()> {
    let (mut reader, mut writer) = stream.into_split();
    let mut telnet = TelnetParser::new();
    let mut raw_buf = [0u8; 512];
    let mut cmd_buf = String::new();
    let mut saw_iac = false;

    // Peek briefly: if a client sends a plain path immediately (one-shot `nc` / script),
    // serve it once and close. If it sends Telnet IAC bytes, negotiate and enter interactive mode.
    let initial = tokio::time::timeout(Duration::from_millis(200), reader.read(&mut raw_buf)).await;
    if let Ok(Ok(n)) = initial
        && n > 0
    {
        let (events, replies) = telnet.feed(&raw_buf[..n]);
        if !replies.is_empty() {
            saw_iac = true;
            write_all_timed(&mut writer, &replies).await?;
        }
        let mut ready_cmd = None;
        for ev in events {
            match ev {
                TelnetEvent::Data(b'\r') | TelnetEvent::Data(b'\n') => {
                    ready_cmd = Some(std::mem::take(&mut cmd_buf));
                    break;
                }
                TelnetEvent::Data(b) if (0x20..=0x7e).contains(&b) && cmd_buf.len() < MAX_TELNET_CMD_LEN => {
                    cmd_buf.push(b as char);
                }
                _ => {}
            }
        }
        if !saw_iac && let Some(path_str) = ready_cmd {
            let trimmed = path_str.trim();
            log_access(format!("proto=telnet ip={peer_ip} req=\"{}\"", sanitize_log(trimmed, MAX_LOG_LEN)));
            let req_path = if trimmed.is_empty() { "/" } else { trimmed };
            let (out, _, page_bg, page_fg) =
                render_ansi_route(&cfg, &site_handle, req_path, &base_url);
            if page_bg.is_some() || page_fg.is_some() {
                let osc = render::ansi::page_osc_colors(page_bg, page_fg);
                return write_head_and_body_timed(&mut writer, osc.as_bytes(), out.as_bytes()).await;
            }
            return write_all_timed(&mut writer, out.as_bytes()).await;
        }
    }

    // Interactive Telnet BBS session loop.
    let mut current = "/".to_string();
    let mut history: Vec<String> = Vec::new();
    let mut status_msg: Option<String> = None;
    let mut links =
        render_telnet_frame(&mut writer, &cfg, &site_handle, &current, &base_url, None).await?;

    let mut last_was_cr = false;
    let mut esc = ssh::EscState::None;

    loop {
        let n = match tokio::time::timeout(INTERACTIVE_IDLE_TIMEOUT, reader.read(&mut raw_buf)).await
        {
            Ok(Ok(n)) if n > 0 => n,
            _ => break,
        };
        let (events, replies) = telnet.feed(&raw_buf[..n]);
        if !replies.is_empty() {
            write_all_timed(&mut writer, &replies).await?;
        }

        let mut cmds: Vec<String> = Vec::new();
        for ev in events {
            match ev {
                TelnetEvent::Data(b) if esc != ssh::EscState::None => {
                    if b == 0x03 {
                        // Always allow Ctrl-C to abort an unterminated escape sequence.
                        esc = ssh::EscState::None;
                        last_was_cr = false;
                        if cmds.len() < ssh::MAX_CMDS_PER_CHUNK {
                            cmds.push("q".to_string());
                        }
                        continue;
                    }
                    match esc {
                        ssh::EscState::Start => match b {
                            b'[' | b'O' => {
                                esc = ssh::EscState::Csi;
                                continue;
                            }
                            b']' => {
                                esc = ssh::EscState::Osc { saw_esc: false };
                                continue;
                            }
                            _ => {
                                esc = ssh::EscState::None;
                                // Fall through for lone ESC followed by printable key.
                            }
                        },
                        ssh::EscState::Csi => {
                            if (0x40..=0x7e).contains(&b) {
                                esc = ssh::EscState::None;
                            }
                            continue;
                        }
                        ssh::EscState::Osc { saw_esc } => {
                            if b == 0x07 || b == 0x9c || (saw_esc && b == 0x5c) {
                                esc = ssh::EscState::None;
                            } else {
                                esc = ssh::EscState::Osc { saw_esc: b == 0x1b };
                            }
                            continue;
                        }
                        ssh::EscState::None => {}
                    }
                    if b == 0x1b {
                        last_was_cr = false;
                        esc = ssh::EscState::Start;
                    } else if b == b'\r' {
                        last_was_cr = true;
                        let cmd = std::mem::take(&mut cmd_buf);
                        if cmds.len() < ssh::MAX_CMDS_PER_CHUNK
                            && !(cmd.is_empty() && cmds.last().is_some_and(String::is_empty))
                        {
                            cmds.push(cmd);
                        }
                    } else if b == b'\n' {
                        if std::mem::take(&mut last_was_cr) {
                            continue;
                        }
                        let cmd = std::mem::take(&mut cmd_buf);
                        if cmds.len() < ssh::MAX_CMDS_PER_CHUNK
                            && !(cmd.is_empty() && cmds.last().is_some_and(String::is_empty))
                        {
                            cmds.push(cmd);
                        }
                    } else if b == 0x03 {
                        last_was_cr = false;
                        if cmds.len() < ssh::MAX_CMDS_PER_CHUNK {
                            cmds.push("q".to_string());
                        }
                    } else if b == 0x7f || b == 0x08 {
                        last_was_cr = false;
                        cmd_buf.pop();
                    } else if (0x20..=0x7e).contains(&b) && cmd_buf.len() < MAX_TELNET_CMD_LEN {
                        last_was_cr = false;
                        cmd_buf.push(b as char);
                    }
                }
                TelnetEvent::Data(0x1b) => {
                    last_was_cr = false;
                    esc = ssh::EscState::Start;
                }
                TelnetEvent::Data(b'\r') => {
                    last_was_cr = true;
                    let cmd = std::mem::take(&mut cmd_buf);
                    if cmds.len() < ssh::MAX_CMDS_PER_CHUNK
                        && !(cmd.is_empty() && cmds.last().is_some_and(String::is_empty))
                    {
                        cmds.push(cmd);
                    }
                }
                TelnetEvent::Data(b'\n') => {
                    if std::mem::take(&mut last_was_cr) {
                        continue;
                    }
                    let cmd = std::mem::take(&mut cmd_buf);
                    if cmds.len() < ssh::MAX_CMDS_PER_CHUNK
                        && !(cmd.is_empty() && cmds.last().is_some_and(String::is_empty))
                    {
                        cmds.push(cmd);
                    }
                }
                TelnetEvent::Data(0x03) | TelnetEvent::Interrupt => {
                    last_was_cr = false;
                    if cmds.len() < ssh::MAX_CMDS_PER_CHUNK {
                        cmds.push("q".to_string());
                    }
                }
                TelnetEvent::Data(0x7f) | TelnetEvent::Data(0x08) | TelnetEvent::EraseChar => {
                    last_was_cr = false;
                    cmd_buf.pop();
                }
                TelnetEvent::EraseLine => {
                    last_was_cr = false;
                    cmd_buf.clear();
                }
                TelnetEvent::AreYouThere => {
                    last_was_cr = false;
                    write_all_timed(&mut writer, b"\r\n[SESHAO is here]\r\n> ").await?;
                }
                TelnetEvent::WindowSize(_, _) => {}
                TelnetEvent::Data(b)
                    if (0x20..=0x7e).contains(&b) && cmd_buf.len() < MAX_TELNET_CMD_LEN =>
                {
                    last_was_cr = false;
                    cmd_buf.push(b as char);
                }
                _ => {
                    last_was_cr = false;
                }
            }
        }

        for cmd in cmds {
            let cmd = cmd.trim();
            log_access(format!(
                "proto=telnet ip={peer_ip} event=input cmd=\"{}\"",
                sanitize_log(cmd, MAX_LOG_LEN)
            ));
            if cmd.eq_ignore_ascii_case("q") || cmd.eq_ignore_ascii_case("quit") {
                let bye = format!("{}Bye.\r\n", render::ansi::reset_osc_colors());
                let _ = write_all_timed(&mut writer, bye.as_bytes()).await;
                return Ok(());
            } else if cmd.eq_ignore_ascii_case("b") || cmd.eq_ignore_ascii_case("back") {
                if let Some(prev) = history.pop() {
                    current = prev;
                } else {
                    status_msg = Some("Already at the start of history.".to_string());
                }
            } else if cmd.eq_ignore_ascii_case("r")
                || cmd.eq_ignore_ascii_case("reload")
                || cmd.is_empty()
            {
                // re-render
            } else if cmd.starts_with('/') {
                if cmd != current {
                    if history.len() >= 64 {
                        history.remove(0);
                    }
                    history.push(current);
                    current = cmd.to_string();
                }
            } else if let Ok(idx) = cmd.parse::<usize>() {
                if let Some((_, target, is_internal)) =
                    links.iter().find(|(num, _, _)| *num == idx)
                {
                    if *is_internal {
                        if target != &current {
                            if history.len() >= 64 {
                                history.remove(0);
                            }
                            history.push(current);
                            current = target.clone();
                        }
                    } else {
                        status_msg = Some(format!("External link (not fetched): {target}"));
                    }
                } else {
                    status_msg = Some(format!("No link [{idx}] on this page."));
                }
            } else {
                status_msg = Some(format!("Unknown command: {cmd}"));
            }

            links = render_telnet_frame(
                &mut writer,
                &cfg,
                &site_handle,
                &current,
                &base_url,
                status_msg.take().as_deref(),
            )
            .await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_control_sets_expected_headers() {
        assert_eq!(
            cache_control_for("font/woff2"),
            "Cache-Control: public, max-age=31536000, immutable\r\n"
        );
        assert_eq!(
            cache_control_for("text/css; charset=utf-8"),
            "Cache-Control: public, max-age=86400\r\n"
        );
        assert_eq!(
            cache_control_for("image/svg+xml"),
            "Cache-Control: public, max-age=86400\r\n"
        );
        assert_eq!(cache_control_for("text/html; charset=utf-8"), "");
        assert_eq!(
            cache_control_for("application/atom+xml; charset=utf-8"),
            "Cache-Control: public, max-age=300\r\n"
        );
        assert!(accepts_gzip("gzip, deflate, br"));
        assert!(accepts_gzip("br;q=1.0, gzip;q=0.5"));
        assert!(!accepts_gzip("gzip;q=0, br"));
        assert!(!accepts_gzip("identity"));
        assert!(if_none_match_matches("W/\"abc-1\"", "W/\"abc-1\""));
        assert!(if_none_match_matches("\"other\", \"abc-1\"", "W/\"abc-1\""));
        assert!(if_none_match_matches("*", "W/\"abc-1\""));
        assert!(!if_none_match_matches("\"nope\"", "W/\"abc-1\""));
    }

    #[tokio::test]
    async fn http_gzip_etag_and_304_work_without_breaking_plain_clients() {
        let html = "<!DOCTYPE html><html><body><p>Hello world repeated many times for gzip compression! </p></body></html>".repeat(8);
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let write_task = tokio::spawn(async move {
            let (mut _r, mut w) = tokio::io::split(server);
            let etag = fnv1a_64_etag(html.as_bytes());
            // 1. Plain client (no Accept-Encoding) gets raw bytes + ETag.
            write_http_ex(
                &mut w,
                200,
                "OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
                false,
                true,
                None,
                false,
            )
            .await
            .unwrap();
            // 2. Gzip client gets Content-Encoding: gzip + Vary: Accept-Encoding.
            write_http_ex(
                &mut w,
                200,
                "OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
                false,
                true,
                None,
                true,
            )
            .await
            .unwrap();
            // 3. Matching If-None-Match gets 304 Not Modified.
            write_http_ex(
                &mut w,
                200,
                "OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
                false,
                false,
                Some(&etag),
                true,
            )
            .await
            .unwrap();
        });
        let mut out = Vec::new();
        client.read_to_end(&mut out).await.unwrap();
        write_task.await.unwrap();
        let lossy = String::from_utf8_lossy(&out);
        assert!(lossy.contains("Vary: Accept-Encoding\r\n"));
        assert!(lossy.contains("ETag: W/\""));
        assert!(lossy.contains("Content-Encoding: gzip\r\n"));
        assert!(lossy.contains("HTTP/1.1 304 Not Modified\r\n"));
    }

    #[tokio::test]
    async fn http_keep_alive_serves_multiple_requests_and_honors_close() {
        let tmp = std::env::temp_dir().join(format!("seshao_http_ka_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("fonts")).unwrap();
        fs::write(tmp.join("index.seshao"), "(text [Hello])\n").unwrap();
        fs::write(
            tmp.join("fonts/fonts.css"),
            "@font-face { font-family: \"Test\"; }\n",
        )
        .unwrap();

        let cfg = Arc::new(Config {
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
            public_host: Some("walkercwhite.com".to_string()),
            seshao_prefix: "/s".to_string(),
            max_connections: 100,
            max_http_connections: 100,
            max_other_connections: 100,
            max_ssh_connections: 100,
            custom_logic: seshao_garbagio::config::CustomLogicConfig::default(),
        });
        let site = Arc::new(build_site(&cfg, "finger://walkercwhite.com").unwrap());
        let sh: SiteHandle = Arc::new(RwLock::new(site));

        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let peer_ip = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let task = tokio::spawn(handle_http_stream(
            server,
            Arc::clone(&cfg),
            Arc::clone(&sh),
            "http",
            "walkercwhite.com",
            80,
            "http://walkercwhite.com",
            None,
            peer_ip,
        ));

        // First request: HTTP/1.1 default keep-alive; fonts.css should be inlined.
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: walkercwhite.com\r\n\r\n")
            .await
            .unwrap();
        // Second request on same connection: static CSS with Cache-Control and explicit close.
        client
            .write_all(
                b"GET /fonts/fonts.css HTTP/1.1\r\nHost: walkercwhite.com\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();

        let mut resp = Vec::new();
        client.read_to_end(&mut resp).await.unwrap();
        task.await.unwrap().unwrap();

        let text = String::from_utf8(resp).unwrap();
        assert!(text.contains("Connection: keep-alive\r\n"), "resp: {text}");
        assert!(text.contains("@font-face { font-family: \"Test\"; }"));
        assert!(!text.contains(r#"<link rel="stylesheet" href="/fonts/fonts.css">"#));
        assert!(text.contains("Cache-Control: public, max-age=86400\r\n"));
        assert!(text.contains("Connection: close\r\n"));
        assert_eq!(text.matches("HTTP/1.1 200 OK").count(), 2);

        let _ = fs::remove_dir_all(&tmp);
    }

    async fn send_upgrade_test_req(
        scheme: &'static str,
        https_redirect_base: Option<&'static str>,
        raw_req: &str,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let tmp = std::env::temp_dir().join(format!(
            "seshao-upgrade-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&tmp);
        fs::write(tmp.join("index.seshao"), "(text [Hello])\n").unwrap();

        let cfg = Arc::new(Config {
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
            public_host: Some("walkercwhite.com".to_string()),
            seshao_prefix: "/s".to_string(),
            max_connections: 100,
            max_http_connections: 100,
            max_other_connections: 100,
            max_ssh_connections: 100,
            custom_logic: seshao_garbagio::config::CustomLogicConfig::default(),
        });
        let site = Arc::new(build_site(&cfg, "finger://walkercwhite.com").unwrap());
        let sh: SiteHandle = Arc::new(RwLock::new(site));

        let (mut client, server) = tokio::io::duplex(16 * 1024);
        let base_url = format!("{scheme}://walkercwhite.com");
        let port = if scheme == "https" { 443 } else { 80 };
        let peer_ip = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let task = tokio::spawn(async move {
            handle_http_stream(
                server,
                cfg,
                sh,
                scheme,
                "walkercwhite.com",
                port,
                &base_url,
                https_redirect_base,
                peer_ip,
            )
            .await
        });

        client.write_all(raw_req.as_bytes()).await.unwrap();
        client.shutdown().await.unwrap();
        let mut resp = String::new();
        client.read_to_string(&mut resp).await.unwrap();
        task.await.unwrap().unwrap();
        let _ = fs::remove_dir_all(&tmp);
        resp
    }

    #[tokio::test]
    async fn http_upgrades_when_header_present() {
        let resp = send_upgrade_test_req(
            "http",
            Some("https://walkercwhite.com"),
            "GET /posts/?a=1 HTTP/1.1\r\nHost: walkercwhite.com\r\nUpgrade-Insecure-Requests: 1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 307 Temporary Redirect\r\n"), "{resp}");
        assert!(resp.contains("Location: https://walkercwhite.com/posts/?a=1\r\n"), "{resp}");
        assert!(resp.contains("Vary: Upgrade-Insecure-Requests\r\n"), "{resp}");
    }

    #[tokio::test]
    async fn http_serves_normally_without_upgrade_header() {
        let resp = send_upgrade_test_req(
            "http",
            Some("https://walkercwhite.com"),
            "GET / HTTP/1.1\r\nHost: walkercwhite.com\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
    }

    #[tokio::test]
    async fn http_www_single_hop_upgrade() {
        let resp = send_upgrade_test_req(
            "http",
            Some("https://walkercwhite.com"),
            "GET /hello HTTP/1.1\r\nHost: www.walkercwhite.com\r\nUpgrade-Insecure-Requests: 1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 307 Temporary Redirect\r\n"), "{resp}");
        assert!(resp.contains("Location: https://walkercwhite.com/hello\r\n"), "{resp}");
        assert!(resp.contains("Vary: Upgrade-Insecure-Requests\r\n"), "{resp}");
    }

    #[tokio::test]
    async fn http_www_without_upgrade_stays_301_http() {
        let resp = send_upgrade_test_req(
            "http",
            Some("https://walkercwhite.com"),
            "GET /hello HTTP/1.1\r\nHost: www.walkercwhite.com\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 301 Moved Permanently\r\n"), "{resp}");
        assert!(resp.contains("Location: http://walkercwhite.com/hello\r\n"), "{resp}");
        assert!(resp.contains("Vary: Upgrade-Insecure-Requests\r\n"), "{resp}");
    }

    #[tokio::test]
    async fn http_ip_host_not_redirected() {
        let resp = send_upgrade_test_req(
            "http",
            Some("https://walkercwhite.com"),
            "GET / HTTP/1.1\r\nHost: 192.9.238.246\r\nUpgrade-Insecure-Requests: 1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
    }

    #[tokio::test]
    async fn http_no_redirect_when_https_disabled() {
        let resp = send_upgrade_test_req(
            "http",
            None,
            "GET / HTTP/1.1\r\nHost: walkercwhite.com\r\nUpgrade-Insecure-Requests: 1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
    }
}
