use crate::ast::Document;
use crate::config::Config;
use crate::render::gemini;

/// Spartan serves `text/gemini` documents directly over TCP.
pub fn render_document(doc: &Document, cfg: &Config) -> String {
    gemini::render_document(doc, cfg, "spartan")
}

pub fn render_directory(cfg: &Config, title: &str, entries: &[(String, String, bool)]) -> String {
    gemini::render_directory(cfg, title, entries)
}
