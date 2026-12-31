use crate::ast::Document;
use crate::config::Config;
use crate::render::html;

#[derive(Debug, Clone)]
pub struct FeedItem {
    pub id: String,
    pub link: String,
    pub title: String,
    pub author: Option<String>,
    pub created_at: String,
    pub sort_epoch: i64,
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

fn canonical_stem_path(stem: &str) -> String {
    if stem == "/index" {
        "/".to_string()
    } else if let Some(prefix) = stem.strip_suffix("/index") {
        format!("{prefix}/")
    } else if stem.starts_with('/') {
        stem.to_string()
    } else {
        format!("/{stem}")
    }
}

/// Deterministic RFC 4151 `tag:` feed entry ID using `:-id` (if set) + major `:-version`:
/// - With `:-id`: `tag:<host>,<YYYY-MM-DD>:<id>:v<major>` (defaults to `:v1` when `:-version` is absent)
/// - Without `:-id`, with `:-version`: `tag:<host>,<YYYY-MM-DD>:<stem>:v<major>`
/// - Without either: `https://<host><canonical_stem>`
pub fn feed_entry_id(
    host: &str,
    stem: &str,
    created_at: &str,
    raw_id: Option<&str>,
    version: Option<&str>,
) -> String {
    let clean_stem = canonical_stem_path(stem);
    let date_only = created_at.split('T').next().unwrap_or(created_at).trim();
    let date_tag = if is_valid_date_prefix(date_only) {
        date_only
    } else {
        "1970-01-01"
    };
    if let Some(id) = raw_id.map(str::trim).filter(|s| !s.is_empty()) {
        let major = major_version(version);
        return format!("tag:{host},{date_tag}:{}:v{major}", encode_uri_component(id));
    }
    if let Some(ver) = version.map(str::trim).filter(|s| !s.is_empty()) {
        let major = major_version(Some(ver));
        return format!(
            "tag:{host},{date_tag}:{}:v{major}",
            encode_uri_path(&clean_stem)
        );
    }
    format!("https://{host}{}", encode_uri_path(&clean_stem))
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
    let author = doc
        .metadata
        .get("author")
        .map(|v| v.as_str_lossy().trim().to_string())
        .filter(|s| !s.is_empty());
    let clean_stem = canonical_stem_path(stem);
    let link = format!("https://{host}{}", encode_uri_path(&clean_stem));
    let id = feed_entry_id(host, stem, &created_at, raw_id.as_deref(), version.as_deref());
    let updated_rfc3339 = format_rfc3339(&created_at);
    let pub_date_rfc2822 = format_rfc2822(&created_at);
    let sort_epoch = parse_epoch_utc(&created_at);
    let html_content = html::render_body_fragment(doc, cfg);
    Some(FeedItem {
        id,
        link,
        title,
        author,
        created_at,
        sort_epoch,
        updated_rfc3339,
        pub_date_rfc2822,
        html_content,
    })
}

pub fn render_atom(
    title: &str,
    author: &str,
    site_url: &str,
    feed_url: &str,
    items: &[FeedItem],
) -> String {
    let updated = items
        .first()
        .map(|i| i.updated_rfc3339.as_str())
        .unwrap_or("1970-01-01T00:00:00Z");

    let mut out = String::new();
    out.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    out.push_str("<feed xmlns=\"http://www.w3.org/2005/Atom\">\n");
    out.push_str(&format!("  <id>{}</id>\n", escape_xml(feed_url)));
    out.push_str(&format!("  <title>{}</title>\n", escape_xml(title)));
    out.push_str(&format!(
        "  <author><name>{}</name></author>\n",
        escape_xml(author)
    ));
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
        if let Some(ref author) = item.author {
            out.push_str(&format!(
                "    <author><name>{}</name></author>\n",
                escape_xml(author)
            ));
        }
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
        if let Some(ref author) = item.author {
            out.push_str(&format!("      <author>{}</author>\n", escape_xml(author)));
        }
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

/// Render a JSON Feed 1.1 document (`application/feed+json`).
pub fn render_json_feed(title: &str, site_url: &str, feed_url: &str, items: &[FeedItem]) -> String {
    let entries: Vec<serde_json::Value> = items
        .iter()
        .map(|item| {
            let mut obj = serde_json::json!({
                "id": item.id,
                "url": item.link,
                "title": item.title,
                "date_published": item.updated_rfc3339,
                "content_html": item.html_content,
            });
            if let Some(ref author) = item.author {
                obj["authors"] = serde_json::json!([{ "name": author }]);
            }
            obj
        })
        .collect();
    let doc = serde_json::json!({
        "version": "https://jsonfeed.org/version/1.1",
        "title": title,
        "home_page_url": site_url,
        "feed_url": feed_url,
        "items": entries,
    });
    serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_string()) + "\n"
}

fn sanitize_gemtext_line(s: &str) -> String {
    s.chars()
        .map(|c| {
            let cp = c as u32;
            if c == '\r' || c == '\n' {
                ' '
            } else if cp < 0x20 || cp == 0x7F {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .trim()
        .to_string()
}

/// Render a Gemfeed (`text/gemini`) index of entries newest first.
pub fn render_gemfeed(title: &str, host: &str, items: &[FeedItem]) -> String {
    let mut out = String::new();
    let safe_title = sanitize_gemtext_line(title);
    let safe_host = sanitize_gemtext_line(host);
    out.push_str(&format!("# {safe_title}\n\n"));
    for item in items {
        let raw_date = item
            .created_at
            .split('T')
            .next()
            .unwrap_or(&item.created_at)
            .trim();
        let date_only = if is_valid_date_prefix(raw_date) {
            raw_date
        } else {
            "1970-01-01"
        };
        let gmi_link = item
            .link
            .strip_prefix(&format!("https://{host}"))
            .map(|p| format!("gemini://{safe_host}{p}"))
            .unwrap_or_else(|| sanitize_gemtext_line(&item.link));
        let label = sanitize_gemtext_line(&item.title);
        out.push_str(&format!("=> {gmi_link} {date_only} {label}\n"));
    }
    out
}

fn split_time_and_tz(time_with_tz: &str) -> (&str, String) {
    let t = time_with_tz.trim();
    if let Some(base) = t.strip_suffix(['Z', 'z']) {
        return (strip_fractional(base), "+0000".to_string());
    }
    if let Some((base, off)) = t.rsplit_once('+') {
        return (strip_fractional(base), format_tz_offset('+', off));
    }
    if let Some((base, off)) = t.rsplit_once('-') {
        return (strip_fractional(base), format_tz_offset('-', off));
    }
    (strip_fractional(t), "+0000".to_string())
}

fn strip_fractional(hms: &str) -> &str {
    hms.split('.').next().unwrap_or(hms)
}

fn format_tz_offset(sign: char, off: &str) -> String {
    let clean: String = off.chars().filter(|c| c.is_ascii_digit()).collect();
    if clean.len() == 4 {
        format!("{sign}{clean}")
    } else if clean.len() == 2 {
        format!("{sign}{clean}00")
    } else {
        "+0000".to_string()
    }
}

/// Parse a `YYYY-MM-DD` or RFC 3339 timestamp into Unix epoch seconds (UTC).
/// Falls back to `0` on invalid dates.
pub fn parse_epoch_utc(date: &str) -> i64 {
    let d = date.trim();
    let (date_part, time_with_tz) = match d.split_once('T') {
        Some((dp, tp)) => (dp, tp),
        None => (d, "00:00:00Z"),
    };
    if !is_valid_date_prefix(date_part) {
        return 0;
    }
    let y = date_part[0..4].parse::<i64>().unwrap();
    let m = date_part[5..7].parse::<u32>().unwrap();
    let day = date_part[8..10].parse::<u32>().unwrap();
    let (hms, tz) = split_time_and_tz(time_with_tz);
    let (hh, mm, ss) = if is_valid_hms(hms) {
        (
            hms[0..2].parse::<i64>().unwrap_or(0),
            hms[3..5].parse::<i64>().unwrap_or(0),
            hms[6..8].parse::<i64>().unwrap_or(0),
        )
    } else {
        (0, 0, 0)
    };
    let tz_offset_secs = parse_tz_offset_secs(&tz);
    let days = days_from_civil(y, m, day);
    days * 86_400 + hh * 3_600 + mm * 60 + ss - tz_offset_secs
}

/// Howard Hinnant's civil-from-days inverse (days since 1970-01-01).
fn days_from_civil(mut y: i64, m: u32, d: u32) -> i64 {
    if m <= 2 {
        y -= 1;
    }
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn parse_tz_offset_secs(tz: &str) -> i64 {
    if tz.len() != 5 {
        return 0;
    }
    let sign = match tz.as_bytes()[0] {
        b'+' => 1_i64,
        b'-' => -1_i64,
        _ => return 0,
    };
    let hh = tz[1..3].parse::<i64>().unwrap_or(0);
    let mm = tz[3..5].parse::<i64>().unwrap_or(0);
    sign * (hh * 3_600 + mm * 60)
}

fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn is_valid_date_prefix(date_part: &str) -> bool {
    let bytes = date_part.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    if !bytes[0..4].iter().all(|b| b.is_ascii_digit())
        || !bytes[5..7].iter().all(|b| b.is_ascii_digit())
        || !bytes[8..10].iter().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let (Ok(y), Ok(m), Ok(d)) = (
        date_part[0..4].parse::<i32>(),
        date_part[5..7].parse::<u32>(),
        date_part[8..10].parse::<u32>(),
    ) else {
        return false;
    };
    (1..=12).contains(&m) && d >= 1 && d <= days_in_month(y, m)
}

fn is_valid_hms(hms: &str) -> bool {
    let b = hms.as_bytes();
    if b.len() != 8 || b[2] != b':' || b[5] != b':' {
        return false;
    }
    if !b[0..2].iter().all(|c| c.is_ascii_digit())
        || !b[3..5].iter().all(|c| c.is_ascii_digit())
        || !b[6..8].iter().all(|c| c.is_ascii_digit())
    {
        return false;
    }
    let hh = hms[0..2].parse::<u32>().unwrap_or(99);
    let mm = hms[3..5].parse::<u32>().unwrap_or(99);
    let ss = hms[6..8].parse::<u32>().unwrap_or(99);
    hh <= 23 && mm <= 59 && ss <= 60
}

fn format_rfc3339(date: &str) -> String {
    let d = date.trim();
    if let Some((date_part, time_part)) = d.split_once('T') {
        if !is_valid_date_prefix(date_part) {
            return "1970-01-01T00:00:00Z".to_string();
        }
        let (hms, _) = split_time_and_tz(time_part);
        if !is_valid_hms(hms) {
            return format!("{date_part}T00:00:00Z");
        }
        let has_tz = time_part.ends_with(['Z', 'z'])
            || time_part.contains('+')
            || time_part.contains('-');
        if has_tz {
            d.to_string()
        } else {
            format!("{d}Z")
        }
    } else if is_valid_date_prefix(d) {
        format!("{d}T00:00:00Z")
    } else {
        "1970-01-01T00:00:00Z".to_string()
    }
}

fn format_rfc2822(date: &str) -> String {
    let d = date.trim();
    let (date_part, time_with_tz) = match d.split_once('T') {
        Some((dp, tp)) => (dp, tp),
        None => (d, "00:00:00Z"),
    };
    if !is_valid_date_prefix(date_part) {
        return "Thu, 01 Jan 1970 00:00:00 +0000".to_string();
    }
    let y = date_part[0..4].parse::<i32>().unwrap();
    let m = date_part[5..7].parse::<u32>().unwrap();
    let day = date_part[8..10].parse::<u32>().unwrap();
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let wd = weekday_name(y, m, day);
    let (hms, tz) = split_time_and_tz(time_with_tz);
    let safe_hms = if is_valid_hms(hms) { hms } else { "00:00:00" };
    format!(
        "{wd}, {day:02} {} {y:04} {safe_hms} {tz}",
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

fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn encode_uri_path(path: &str) -> String {
    path.split('/')
        .map(encode_uri_component)
        .collect::<Vec<_>>()
        .join("/")
}

fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        // Strip characters forbidden in XML 1.0 (control chars except \t, \n, \r, plus FFFE/FFFF).
        let cp = c as u32;
        if cp <= 0x08 || cp == 0x0B || cp == 0x0C || (0x0E..=0x1F).contains(&cp) || cp == 0xFFFE || cp == 0xFFFF {
            continue;
        }
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// Render an in-memory Sitemaps 0.9 XML document from `(stem, optional_lastmod)` pairs.
pub fn render_sitemap(host: &str, entries: &[(String, Option<String>)]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n",
    );
    for (stem, lastmod) in entries {
        let clean_stem = canonical_stem_path(stem);
        let loc = format!("https://{host}{}", encode_uri_path(&clean_stem));
        out.push_str("  <url>\n");
        out.push_str(&format!("    <loc>{}</loc>\n", escape_xml(&loc)));
        if let Some(raw) = lastmod.as_deref() {
            let date_only = raw.split('T').next().unwrap_or(raw).trim();
            if is_valid_date_prefix(date_only) {
                out.push_str(&format!("    <lastmod>{date_only}</lastmod>\n"));
            }
        }
        out.push_str("  </url>\n");
    }
    out.push_str("</urlset>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_id_uses_major_version_and_fallbacks() {
        assert_eq!(
            feed_entry_id("walkercwhite.com", "/notes/a", "2026-12-30", Some("hello"), None),
            "tag:walkercwhite.com,2026-12-30:hello:v1"
        );
        assert_eq!(
            feed_entry_id("walkercwhite.com", "/notes/a", "2026-12-30", Some("hello"), Some("1.4.2")),
            "tag:walkercwhite.com,2026-12-30:hello:v1"
        );
        assert_eq!(
            feed_entry_id("walkercwhite.com", "/moved/a", "2026-12-30", Some("hello"), Some("2.0.0")),
            "tag:walkercwhite.com,2026-12-30:hello:v2"
        );
        assert_eq!(
            feed_entry_id("walkercwhite.com", "/notes/a", "2026-12-30", None, Some("2.1.0")),
            "tag:walkercwhite.com,2026-12-30:/notes/a:v2"
        );
        assert_eq!(
            feed_entry_id("walkercwhite.com", "/notes/my post", "2026-12-30", None, None),
            "https://walkercwhite.com/notes/my%20post"
        );
    }

    #[test]
    fn formats_dates_rfc3339_and_rfc2822_including_offsets() {
        assert_eq!(format_rfc3339("2026-12-30"), "2026-12-30T00:00:00Z");
        assert_eq!(
            format_rfc3339("2026-12-30T12:00:00-06:00"),
            "2026-12-30T12:00:00-06:00"
        );
        assert_eq!(
            format_rfc2822("2026-12-30"),
            "Wed, 30 Dec 2026 00:00:00 +0000"
        );
        assert_eq!(
            format_rfc2822("2026-12-30T12:00:00.123-06:00"),
            "Wed, 30 Dec 2026 12:00:00 -0600"
        );
        assert_eq!(
            format_rfc2822("2026-12-30T12:00:00+02:00"),
            "Wed, 30 Dec 2026 12:00:00 +0200"
        );
        assert_eq!(format_rfc3339("not-a-date"), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn escape_xml_strips_illegal_control_chars() {
        assert_eq!(escape_xml("a\x00b\x0bc\td\n"), "abc\td\n");
    }

    #[test]
    fn renders_gemfeed_links() {
        let items = vec![FeedItem {
            id: "urn:seshao:p1:v1".into(),
            link: "https://walkercwhite.com/notes/hi".into(),
            title: "Hello\nWorld".into(),
            author: Some("Walker".into()),
            created_at: "2026-12-30T12:00:00Z".into(),
            sort_epoch: parse_epoch_utc("2026-12-30T12:00:00Z"),
            updated_rfc3339: "2026-12-30T12:00:00Z".into(),
            pub_date_rfc2822: "Wed, 30 Dec 2026 12:00:00 +0000".into(),
            html_content: "<p>Hi</p>".into(),
        }];
        let gmi = render_gemfeed("SESHAO", "walkercwhite.com", &items);
        assert!(gmi.contains("# SESHAO\n\n"));
        assert!(gmi.contains("=> gemini://walkercwhite.com/notes/hi 2026-12-30 Hello World\n"));
    }

    #[test]
    fn parse_epoch_utc_orders_mixed_offsets() {
        let a = parse_epoch_utc("2026-12-30T12:00:00Z");
        let b = parse_epoch_utc("2026-12-30T07:00:00-06:00"); // 13:00Z (newer than a)
        let c = parse_epoch_utc("2026-12-30T13:30:00+02:00"); // 11:30Z (older than a)
        assert!(b > a);
        assert!(a > c);
    }

    #[test]
    fn renders_json_feed_1_1() {
        let items = vec![FeedItem {
            id: "urn:seshao:p1:v1".into(),
            link: "https://walkercwhite.com/notes/hi".into(),
            title: "Hello World".into(),
            author: Some("Walker".into()),
            created_at: "2026-12-30T12:00:00Z".into(),
            sort_epoch: parse_epoch_utc("2026-12-30T12:00:00Z"),
            updated_rfc3339: "2026-12-30T12:00:00Z".into(),
            pub_date_rfc2822: "Wed, 30 Dec 2026 12:00:00 +0000".into(),
            html_content: "<p>Hi</p>".into(),
        }];
        let json = render_json_feed(
            "SESHAO",
            "https://walkercwhite.com/",
            "https://walkercwhite.com/feed.json",
            &items,
        );
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["version"], "https://jsonfeed.org/version/1.1");
        assert_eq!(v["items"][0]["id"], "urn:seshao:p1:v1");
        assert_eq!(v["items"][0]["authors"][0]["name"], "Walker");
        assert_eq!(v["items"][0]["content_html"], "<p>Hi</p>");
    }
}
