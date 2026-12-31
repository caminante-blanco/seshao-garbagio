use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub content_root: PathBuf,
    pub http_socket: Option<SocketAddr>,
    pub https_socket: Option<SocketAddr>,
    pub gopher_socket: Option<SocketAddr>,
    pub finger_socket: Option<SocketAddr>,
    pub spartan_socket: Option<SocketAddr>,
    pub gemini_socket: Option<SocketAddr>,
    #[serde(alias = "ansi_socket")]
    pub telnet_socket: Option<SocketAddr>,
    pub ssh_socket: Option<SocketAddr>,
    pub https_cert: Option<PathBuf>,
    pub https_key: Option<PathBuf>,
    pub gemini_cert: Option<PathBuf>,
    pub gemini_key: Option<PathBuf>,
    pub ssh_host_key: Option<PathBuf>,
    /// Optional ACME HTTP-01 webroot (serves `/.well-known/acme-challenge/<token>` on HTTP).
    pub acme_webroot: Option<PathBuf>,
    #[serde(default = "default_site_title")]
    pub site_title: String,
    /// Optional feed-level author name (falls back to `site_title` when unset).
    pub site_author: Option<String>,
    /// Optional public hostname used when emitting absolute links in plain-text outputs.
    pub public_host: Option<String>,
    /// Wire path prefix reserved for virtual `:-seshao` routes (default: `"/s"`).
    #[serde(default = "default_seshao_prefix")]
    pub seshao_prefix: String,
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
    #[serde(default = "default_max_http_connections")]
    pub max_http_connections: usize,
    #[serde(default = "default_max_other_connections")]
    pub max_other_connections: usize,
    #[serde(default = "default_max_ssh_connections")]
    pub max_ssh_connections: usize,
    #[serde(default)]
    pub custom_logic: CustomLogicConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CustomLogicConfig {
    #[serde(default)]
    pub http: HashMap<String, String>,
    #[serde(default)]
    pub text: HashMap<String, String>,
    #[serde(default)]
    pub gopher: HashMap<String, String>,
    #[serde(default)]
    pub gemini: HashMap<String, String>,
    #[serde(default)]
    pub spartan: HashMap<String, String>,
    #[serde(default)]
    pub finger: HashMap<String, String>,
}

fn default_site_title() -> String {
    "SESHAO".to_string()
}

fn default_seshao_prefix() -> String {
    "/s".to_string()
}

fn default_max_connections() -> usize {
    40_960
}

fn default_max_http_connections() -> usize {
    16_384
}

fn default_max_other_connections() -> usize {
    1_024
}

fn default_max_ssh_connections() -> usize {
    128
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read config {}: {e}", path.display()))?;
        let mut cfg: Config =
            toml::from_str(&raw).map_err(|e| format!("failed to parse config TOML: {e}"))?;

        let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
        if cfg.content_root.is_relative() {
            cfg.content_root = base_dir.join(&cfg.content_root);
        }
        cfg.content_root = cfg.content_root.canonicalize().map_err(|e| {
            format!(
                "failed to canonicalize content_root {}: {e}",
                cfg.content_root.display()
            )
        })?;

        let trimmed = cfg.seshao_prefix.trim_matches('/');
        cfg.seshao_prefix = if trimmed.is_empty() {
            "/s".to_string()
        } else {
            format!("/{trimmed}")
        };

        if let Some(cert) = cfg.https_cert.take() {
            cfg.https_cert = Some(if cert.is_relative() {
                base_dir.join(cert)
            } else {
                cert
            });
        }
        if let Some(key) = cfg.https_key.take() {
            cfg.https_key = Some(if key.is_relative() {
                base_dir.join(key)
            } else {
                key
            });
        }
        if let Some(cert) = cfg.gemini_cert.take() {
            cfg.gemini_cert = Some(if cert.is_relative() {
                base_dir.join(cert)
            } else {
                cert
            });
        }
        if let Some(key) = cfg.gemini_key.take() {
            cfg.gemini_key = Some(if key.is_relative() {
                base_dir.join(key)
            } else {
                key
            });
        }
        if let Some(key) = cfg.ssh_host_key.take() {
            cfg.ssh_host_key = Some(if key.is_relative() {
                base_dir.join(key)
            } else {
                key
            });
        }
        if let Some(webroot) = cfg.acme_webroot.take() {
            cfg.acme_webroot = Some(if webroot.is_relative() {
                base_dir.join(webroot)
            } else {
                webroot
            });
        }

        // Resolve file-backed custom logic entries relative to config dir if they exist.
        for map in [
            &mut cfg.custom_logic.http,
            &mut cfg.custom_logic.text,
            &mut cfg.custom_logic.gopher,
            &mut cfg.custom_logic.gemini,
            &mut cfg.custom_logic.spartan,
            &mut cfg.custom_logic.finger,
        ] {
            for val in map.values_mut() {
                let candidate = base_dir.join(&*val);
                if candidate.is_file()
                    && let Ok(contents) = fs::read_to_string(&candidate)
                {
                    *val = contents;
                }
            }
        }

        Ok(cfg)
    }

    pub fn resolve_custom_logic(&self, protocol: &str, id: &str) -> Option<&str> {
        let specific = match protocol {
            "http" => self.custom_logic.http.get(id),
            "gopher" => self.custom_logic.gopher.get(id),
            "gemini" => self.custom_logic.gemini.get(id),
            "spartan" => self.custom_logic.spartan.get(id),
            "finger" => self.custom_logic.finger.get(id),
            _ => None,
        };
        if let Some(s) = specific {
            return Some(s.as_str());
        }
        if protocol != "http" {
            return self.custom_logic.text.get(id).map(String::as_str);
        }
        None
    }
}
