use crate::ast::Document;
use crate::config::Config;
use crate::render::html;

#[derive(Debug, Clone)]
pub struct FeedItem {
    pub id: String,
    pub link: String,
    pub title: String,
    pub created_at: String,
    pub updated_rfc3339: String,
    pub pub_date_rfc2822: String,
    pub html_content: String,
}

/// Parse the major component from a `:-version` value (e.g. "2", "2.1.0", "v3.0" -> 2/3).
/// Defaults to `1` when omitted or unparseable.
pub fn major_version(version: Option<&str>) -> u64 {
    let Some(raw) = version else {
        return 1;
    };
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    trimmed
        .split('.')
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(1)
}

/// Deterministic feed entry ID using `:-id` (if set) + major `:-version`:
/// - With `:-id`: `urn:seshao:<id>:v<major>` (defaults to `:v1` when `:-version` is absent)
/// - Without `:-id`, with `:-version`: `tag:<host>,<YYYY-MM-DD>:<stem>:v<major>`
/// - Without either: `https://<host><stem>`
pub fn feed_entry_id(
    host: &str,
    stem: &str,
    created_at: &str,
    raw_id: Option<&str>,
    version: Option<&str>,
) -> String {
    if let Some(id) = raw_id.map(str::trim).filter(|s| !s.is_empty()) {
        let major = major_version(version);
        return format!("urn:seshao:{id}:v{major}");
    }
    if let Some(ver) = version.map(str::trim).filter(|s| !s.is_empty()) {
        let date_only = created_at.split('T').next().unwrap_or(created_at).trim();
        let major = major_version(Some(ver));
        return format!("tag:{host},{date_only}:{stem}:v{major}");
    }
    format!("https://{host}{stem}")
}

/// Build a `FeedItem` from a `.seshao` document. Returns `None` if `:-created-at` is absent.
pub fn build_feed_item(
    doc: &Document,
    cfg: &Config,
    host: &str,
    stem: &str,
) -> Option<FeedItem> {
    let created_at = doc
        .metadata
        .get("created-at")
        .map(|v| v.as_str_lossy().trim().to_string())
        .filter(|s| !s.is_empty())?;
    let raw_id = doc.metadata.get("id").map(|v| v.as_str_lossy());
    let version = doc.metadata.get("version").map(|v| v.as_str_lossy());
    let title = doc
        .title()
        .unwrap_or_else(|| stem.rsplit('/').next().unwrap_or(stem).to_string());
    let link = format!("https://{host}{stem}");
    let id = feed_entry_id(host, stem, &created_at, raw_id.as_deref(), version.as_deref());
    let updated_rfc3339 = format_rfc3339(&created_at);
    let pub_date_rfc2822 = format_rfc2822(&created_at);
    let html_content = html::render_body_fragment(doc, cfg);
    Some(FeedItem {
        id,
        link,
        title,
        created_at,
        updated_rfc3339,
        pub_date_rfc2822,
        html_content,
    })
}

pub fn render_atom(title: &str, site_url: &str, feed_url: &str, items: &[FeedItem]) -> String {
    let updated = items
        .first()
        .map(|i| i.updated_rfc3339.as_str())
        .unwrap_or("1970-01-01T00:00:00Z");

    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    out.push_str("<feed xmlns=\"http://www.w3.org/2005/Atom\">\n");
    out.push_str(&format!("  <id>{}</id>\n", escape_xml(feed_url)));
    out.push_str(&format!("  <title>{}</title>\n", escape_xml(title)));
    out.push_str(&format!("  <updated>{}</updated>\n", escape_xml(updated)));
    out.push_str(&format!(
        "  <link rel=\"self\" type=\"application/atom+xml\" href=\"{}\"/>\n",
        escape_xml(feed_url)
    ));
    out.push_str(&format!(
        "  <link rel=\"alternate\" type=\"text/html\" href=\"{}\"/>\n",
        escape_xml(site_url)
    ));

    for item in items {
        out.push_str("  <entry>\n");
        out.push_str(&format!("    <id>{}</id>\n", escape_xml(&item.id)));
        out.push_str(&format!("    <title>{}</title>\n", escape_xml(&item.title)));
        out.push_str(&format!(
            "    <link rel=\"alternate\" type=\"text/html\" href=\"{}\"/>\n",
            escape_xml(&item.link)
        ));
        out.push_str(&format!(
            "    <updated>{}</updated>\n",
            escape_xml(&item.updated_rfc3339)
        ));
        out.push_str(&format!(
            "    <content type=\"html\">{}</content>\n",
            escape_xml(&item.html_content)
        ));
        out.push_str("  </entry>\n");
    }
    out.push_str("</feed>\n");
    out
}

pub fn render_rss(title: &str, site_url: &str, feed_url: &str, items: &[FeedItem]) -> String {
    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    out.push_str("<rss version=\"2.0\" xmlns:atom=\"http://www.w3.org/2005/Atom\">\n");
    out.push_str("  <channel>\n");
    out.push_str(&format!("    <title>{}</title>\n", escape_xml(title)));
    out.push_str(&format!("    <link>{}</link>\n", escape_xml(site_url)));
    out.push_str(&format!(
        "    <description>{}</description>\n",
        escape_xml(title)
    ));
    out.push_str(&format!(
        "    <atom:link href=\"{}\" rel=\"self\" type=\"application/rss+xml\"/>\n",
        escape_xml(feed_url)
    ));
    if let Some(first) = items.first() {
        out.push_str(&format!(
            "    <lastBuildDate>{}</lastBuildDate>\n",
            escape_xml(&first.pub_date_rfc2822)
        ));
    }

    for item in items {
        out.push_str("    <item>\n");
        out.push_str(&format!(
            "      <guid isPermaLink=\"false\">{}</guid>\n",
            escape_xml(&item.id)
        ));
        out.push_str(&format!("      <title>{}</title>\n", escape_xml(&item.title)));
        out.push_str(&format!("      <link>{}</link>\n", escape_xml(&item.link)));
        out.push_str(&format!(
            "      <pubDate>{}</pubDate>\n",
            escape_xml(&item.pub_date_rfc2822)
        ));
        out.push_str(&format!(
            "      <description>{}</description>\n",
            escape_xml(&item.html_content)
        ));
        out.push_str("    </item>\n");
    }
    out.push_str("  </channel>\n");
    out.push_str("</rss>\n");
    out
}

fn format_rfc3339(date: &str) -> String {
    let d = date.trim();
    if d.contains('T') {
        if d.ends_with('Z') || d.contains('+') {
            d.to_string()
        } else {
            format!("{d}Z")
        }
    } else if d.len() == 10 && d.as_bytes()[4] == b'-' && d.as_bytes()[7] == b'-' {
        format!("{d}T00:00:00Z")
    } else {
        "1970-01-01T00:00:00Z".to_string()
    }
}

fn format_rfc2822(date: &str) -> String {
    let d = date.trim();
    let date_part = d.split('T').next().unwrap_or(d);
    let mut parts = date_part.split('-');
    let (Some(ys), Some(ms), Some(ds)) = (parts.next(), parts.next(), parts.next()) else {
        return "Thu, 01 Jan 1970 00:00:00 +0000".to_string();
    };
    let (Ok(y), Ok(m), Ok(day)) = (ys.parse::<i32>(), ms.parse::<u32>(), ds.parse::<u32>()) else {
        return "Thu, 01 Jan 1970 00:00:00 +0000".to_string();
    };
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return "Thu, 01 Jan 1970 00:00:00 +0000".to_string();
    }
    let wd = weekday_name(y, m, day);
    let time_part = d
        .split_once('T')
        .map(|(_, t)| t.trim_end_matches('Z').split('+').next().unwrap_or("00:00:00"))
        .unwrap_or("00:00:00");
    format!(
        "{wd}, {day:02} {} {y:04} {time_part} +0000",
        months[(m - 1) as usize]
    )
}

/// Sakamoto's algorithm for weekday name from Gregorian date.
fn weekday_name(mut y: i32, m: u32, d: u32) -> &'static str {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    const NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    if m < 3 {
        y -= 1;
    }
    let idx = (y + y / 4 - y / 100 + y / 400 + T[(m - 1) as usize] + d as i32).rem_euclid(7);
    NAMES[idx as usize]
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_id_uses_major_version_and_fallbacks() {
        assert_eq!(
            feed_entry_id("walkercwhite.com", "/notes/a", "2026-12-30", Some("hello"), None),
            "urn:seshao:hello:v1"
        );
        assert_eq!(
            feed_entry_id("walkercwhite.com", "/notes/a", "2026-12-30", Some("hello"), Some("1.4.2")),
            "urn:seshao:hello:v1"
        );
        assert_eq!(
            feed_entry_id("walkercwhite.com", "/moved/a", "2026-12-30", Some("hello"), Some("2.0.0")),
            "urn:seshao:hello:v2"
        );
        assert_eq!(
            feed_entry_id("walkercwhite.com", "/notes/a", "2026-12-30", None, Some("2.1.0")),
            "tag:walkercwhite.com,2026-12-30:/notes/a:v2"
        );
        assert_eq!(
            feed_entry_id("walkercwhite.com", "/notes/a", "2026-12-30", None, None),
            "https://walkercwhite.com/notes/a"
        );
    }

    #[test]
    fn formats_dates_rfc3339_and_rfc2822() {
        assert_eq!(format_rfc3339("2026-12-30"), "2026-12-30T00:00:00Z");
        assert_eq!(format_rfc2822("2026-12-30"), "Wed, 30 Dec 2026 00:00:00 +0000");
    }
}
