//! Parsing helpers for a single spec document: formats, frontmatter, leading
//! titles, author lists, and the many date notations specs use.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use chrono::NaiveDate;
use lazy_static::lazy_static;
use regex::Regex;
use serde::{Deserialize, Serialize};
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Clone, Copy)]
pub enum DocFormat {
    Asciidoc,
    Markdown,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
struct ParsedMetadata {
    title: String,
    status: String,
    created: Option<i64>,
    updated: Option<i64>,
    authors: Vec<String>,
    links: Vec<Link>,
}

#[allow(dead_code)]
#[derive(Debug)]
struct ParsedDoc {
    metadata: ParsedMetadata,
    body: String,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct Link {
    pub label: String,
    pub href: String,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum FrontmatterAuthors {
    Single(String),
    List(Vec<String>),
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct Frontmatter {
    title: Option<String>,
    status: Option<String>,
    created: Option<String>,
    updated: Option<String>,
    authors: Option<FrontmatterAuthors>,
    links: Option<HashMap<String, String>>,
}

impl FrontmatterAuthors {
    #[allow(dead_code)]
    fn into_vec(self) -> Vec<String> {
        match self {
            FrontmatterAuthors::Single(value) => vec![value],
            FrontmatterAuthors::List(values) => values,
        }
    }
}

#[allow(dead_code)]
fn parse_doc_metadata(source: &str, format: &DocFormat, fallback_title: &str) -> ParsedMetadata {
    let mut status = "DRAFT".to_string();
    let mut created = None;
    let mut updated = None;
    let mut authors = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with(':') {
            continue;
        }
        let rest = &trimmed[1..];
        let Some((key, raw_value)) = rest.split_once(':') else {
            continue;
        };
        let value = raw_value.trim();
        match key.to_lowercase().as_str() {
            "status" => {
                if !value.is_empty() {
                    status = value.to_string();
                }
            }
            "created" => {
                created = parse_date(value);
            }
            "updated" | "date" => {
                updated = parse_date(value);
            }
            "author" | "authors" if !value.is_empty() => {
                authors.extend(
                    value
                        .split([',', ';'])
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string()),
                );
            }
            _ => {}
        }
    }

    let title = extract_leading_title(source, format).unwrap_or_else(|| fallback_title.to_string());

    ParsedMetadata {
        title,
        status,
        created,
        updated,
        authors: normalize_authors(authors),
        links: Vec::new(),
    }
}

fn parse_markdown_frontmatter(source: &str) -> Option<(Frontmatter, String)> {
    let mut lines = source.split_inclusive('\n');
    let first_line = lines.next()?;
    if first_line.trim() != "---" {
        return None;
    }

    let mut frontmatter_block = String::new();
    let mut consumed = first_line.len();

    for line in lines {
        consumed += line.len();
        if line.trim() == "---" {
            let frontmatter: Frontmatter = parse_frontmatter_block(&frontmatter_block);
            let body = source.get(consumed..).unwrap_or("").to_string();
            return Some((frontmatter, body));
        }
        frontmatter_block.push_str(line);
    }

    None
}

fn parse_frontmatter_block(block: &str) -> Frontmatter {
    serde_yaml::from_str(block).unwrap_or_else(|_| {
        let cleaned = sanitize_frontmatter_block(block);
        serde_yaml::from_str(&cleaned).unwrap_or_default()
    })
}

fn sanitize_frontmatter_block(block: &str) -> String {
    lazy_static! {
        static ref BARE_DASH_VALUE: Regex = Regex::new(r"^(\s*[^:#]+:\s*)-\s*$").unwrap();
    }

    block
        .lines()
        .map(|line| {
            if let Some(prefix) = BARE_DASH_VALUE
                .captures(line)
                .and_then(|caps| caps.get(1).map(|m| m.as_str()))
            {
                format!("{prefix}\"\"")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn strip_frontmatter(source: &str, format: &DocFormat) -> String {
    match format {
        DocFormat::Markdown => parse_markdown_frontmatter(source)
            .map(|(_, body)| body)
            .unwrap_or_else(|| source.to_string()),
        DocFormat::Asciidoc => source.to_string(),
    }
}

#[allow(dead_code)]
fn parse_doc(source: &str, format: &DocFormat, fallback_title: &str) -> ParsedDoc {
    if let DocFormat::Markdown = format {
        if let Some((frontmatter, body)) = parse_markdown_frontmatter(source) {
            let links = frontmatter
                .links
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(label, href)| {
                    let trimmed_href = href.trim();
                    let trimmed_label = label.trim();
                    if trimmed_href.is_empty() || trimmed_label.is_empty() {
                        None
                    } else {
                        Some(Link {
                            label: trimmed_label.to_string(),
                            href: trimmed_href.to_string(),
                        })
                    }
                })
                .collect::<Vec<_>>();

            let leading_title = extract_leading_title(&body, format);
            let frontmatter_title = frontmatter
                .title
                .map(|title| title.trim().to_string())
                .filter(|title| !title.is_empty());

            let metadata = ParsedMetadata {
                title: leading_title
                    .or(frontmatter_title)
                    .unwrap_or_else(|| fallback_title.to_string()),
                status: frontmatter.status.unwrap_or_else(|| "DRAFT".to_string()),
                created: frontmatter.created.as_deref().and_then(parse_date),
                updated: frontmatter.updated.as_deref().and_then(parse_date),
                authors: normalize_authors(
                    frontmatter
                        .authors
                        .map(FrontmatterAuthors::into_vec)
                        .unwrap_or_default(),
                ),
                links,
            };
            return ParsedDoc { metadata, body };
        }
    }

    let metadata = parse_doc_metadata(source, format, fallback_title);
    ParsedDoc {
        metadata,
        body: source.to_string(),
    }
}

pub fn normalize_authors<I>(authors: I) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    lazy_static! {
        static ref EMAIL_RE: Regex = Regex::new(r"(?i)\s*<[^>]+>").unwrap();
    }

    authors
        .into_iter()
        .filter_map(|author| {
            let cleaned = EMAIL_RE.replace_all(author.trim(), "").trim().to_string();
            if cleaned.is_empty() {
                None
            } else {
                Some(cleaned)
            }
        })
        .collect()
}

pub fn parse_date(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }

    parse_numeric_date(trimmed)
        .or_else(|| parse_named_month_date(trimmed))
        .or_else(|| {
            chrono::DateTime::parse_from_rfc3339(trimmed)
                .ok()
                .map(|dt| dt.timestamp_millis())
        })
        .or_else(|| {
            chrono::DateTime::parse_from_rfc2822(trimmed)
                .ok()
                .map(|dt| dt.timestamp_millis())
        })
}

pub fn extract_leading_title(source: &str, format: &DocFormat) -> Option<String> {
    match format {
        DocFormat::Asciidoc => extract_asciidoc_leading_title(source),
        DocFormat::Markdown => extract_markdown_leading_h1(source),
    }
}

fn extract_markdown_leading_h1(source: &str) -> Option<String> {
    let mut lines = source.lines().peekable();
    let mut in_comment = false;

    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if in_comment {
            if trimmed.contains("-->") {
                in_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("<!--") {
            in_comment = !trimmed.contains("-->");
            continue;
        }

        if trimmed.is_empty() {
            continue;
        }

        let trimmed_start = line.trim_start();
        if trimmed_start.starts_with('#') {
            let hashes = trimmed_start.chars().take_while(|c| *c == '#').count();
            if hashes >= 1 {
                let title = trimmed_start.trim_start_matches('#').trim();
                if !title.is_empty() {
                    return Some(title.to_string());
                }
            }
            return None;
        }

        if let Some(underline) = lines.peek() {
            let underline_trimmed = underline.trim();
            if !underline_trimmed.is_empty() && underline_trimmed.chars().all(|c| c == '=') {
                lines.next();
                return Some(trimmed.to_string()).filter(|title| !title.is_empty());
            }
        }

        return None;
    }

    None
}

fn extract_asciidoc_leading_title(source: &str) -> Option<String> {
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") || trimmed.starts_with("/*") {
            continue;
        }

        if trimmed.is_empty() {
            continue;
        }

        let leading_equals = trimmed.chars().take_while(|c| *c == '=').count();
        if leading_equals >= 1 {
            let title = trimmed.trim_start_matches('=').trim();
            if !title.is_empty() {
                return Some(title.to_string());
            }
        }

        return None;
    }

    None
}

pub fn display_name_from_dir(dir_name: &str) -> String {
    lazy_static! {
        static ref NAME_PREFIX_RE: Regex = Regex::new(r"^(?:[A-Za-z]+[-_])?\d+[-_]").unwrap();
    }

    let cleaned = NAME_PREFIX_RE
        .replace(dir_name, "")
        .trim_end_matches(".md")
        .trim_end_matches(".markdown")
        .trim_end_matches(".adoc")
        .trim_end_matches(".asciidoc")
        .to_string();
    if cleaned.is_empty() {
        dir_name.to_string()
    } else {
        cleaned
    }
}

pub fn find_doc_file(dir: &Path) -> Result<(PathBuf, DocFormat)> {
    let mut asciidoc_files = Vec::new();
    let mut markdown_files = Vec::new();

    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        // Regular files only: symlinks are never followed.
        if !entry.file_type()?.is_file() {
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();

        match ext.as_str() {
            "adoc" | "asciidoc" => asciidoc_files.push(path),
            "md" | "markdown" => markdown_files.push(path),
            _ => {}
        }
    }

    if let Some(path) = markdown_files.into_iter().min() {
        return Ok((path, DocFormat::Markdown));
    }
    if let Some(path) = asciidoc_files.into_iter().min() {
        return Ok((path, DocFormat::Asciidoc));
    }

    bail!(
        "No spec document found in {} (expected .md/.markdown or .adoc/.asciidoc file)",
        dir.display()
    );
}

fn parse_numeric_date(input: &str) -> Option<i64> {
    lazy_static! {
        static ref NUMERIC_RE: Regex = Regex::new(
            r"(?xi)^\(?(\d{4})-(\d{2})-(\d{2})\)?(?:\s+(\d{1,2}):(\d{2})(?::(\d{2}))?)?$|^(\d{1,4})[/. -](\d{1,2})[/. -](\d{1,4})(?:\s+(\d{1,2}):(\d{2})(?::(\d{2}))?)?$"
        )
        .unwrap();
    }

    let input_trimmed = input.trim();
    let caps = NUMERIC_RE.captures(input_trimmed)?;

    // ISO yyyy-mm-dd (with optional parentheses) possibly with time
    if let (Some(y), Some(m), Some(d)) = (caps.get(1), caps.get(2), caps.get(3)) {
        let hour = caps.get(4).map(|m| m.as_str());
        let minute = caps.get(5).map(|m| m.as_str());
        let second_part = caps.get(6).map(|m| m.as_str());
        let time = parse_time_parts(hour, minute, second_part);
        return build_utc_timestamp(
            y.as_str().parse().ok()?,
            m.as_str().parse().ok()?,
            d.as_str().parse().ok()?,
            time,
        );
    }

    let first = caps.get(7)?.as_str();
    let second = caps.get(8)?.as_str();
    let third = caps.get(9)?.as_str();
    let hour = caps.get(10).map(|m| m.as_str());
    let minute = caps.get(11).map(|m| m.as_str());
    let second_part = caps.get(12).map(|m| m.as_str());

    let time = parse_time_parts(hour, minute, second_part);

    if first.len() == 4 {
        return build_utc_timestamp(
            first.parse().ok()?,
            second.parse().ok()?,
            third.parse().ok()?,
            time,
        );
    }

    if third.len() == 4 {
        let first_num: i32 = first.parse().ok()?;
        let second_num: i32 = second.parse().ok()?;
        let year: i32 = third.parse().ok()?;

        if first_num > 12 {
            return build_utc_timestamp(year, second_num, first_num, time);
        }

        if second_num > 12 {
            return build_utc_timestamp(year, first_num, second_num, time);
        }

        return build_utc_timestamp(year, second_num, first_num, time);
    }

    None
}

fn parse_named_month_date(input: &str) -> Option<i64> {
    lazy_static! {
        static ref MONTH_FIRST_RE: Regex = Regex::new(
            r"(?iu)^([\p{L}.]+)\s+(\d{1,2})(?:,)?\s+(\d{4})(?:\s+(\d{1,2}):(\d{2})(?::(\d{2}))?)?$"
        )
        .unwrap();
        static ref DAY_FIRST_RE: Regex = Regex::new(
            r"(?iu)^(\d{1,2})\s+([\p{L}.]+)\s+(\d{4})(?:\s+(\d{1,2}):(\d{2})(?::(\d{2}))?)?$"
        )
        .unwrap();
    }

    if let Some(caps) = MONTH_FIRST_RE.captures(input) {
        let month = lookup_month_index(caps.get(1)?.as_str())?;
        let day: i32 = caps.get(2)?.as_str().parse().ok()?;
        let year: i32 = caps.get(3)?.as_str().parse().ok()?;
        let time = parse_time_parts(
            caps.get(4).map(|m| m.as_str()),
            caps.get(5).map(|m| m.as_str()),
            caps.get(6).map(|m| m.as_str()),
        );
        return build_utc_timestamp(year, month, day, time);
    }

    if let Some(caps) = DAY_FIRST_RE.captures(input) {
        let day: i32 = caps.get(1)?.as_str().parse().ok()?;
        let month = lookup_month_index(caps.get(2)?.as_str())?;
        let year: i32 = caps.get(3)?.as_str().parse().ok()?;
        let time = parse_time_parts(
            caps.get(4).map(|m| m.as_str()),
            caps.get(5).map(|m| m.as_str()),
            caps.get(6).map(|m| m.as_str()),
        );
        return build_utc_timestamp(year, month, day, time);
    }

    None
}

fn lookup_month_index(raw: &str) -> Option<i32> {
    lazy_static! {
        static ref MONTHS: HashMap<String, i32> = HashMap::from([
            ("january".into(), 1),
            ("jan".into(), 1),
            ("januar".into(), 1),
            ("february".into(), 2),
            ("feb".into(), 2),
            ("februar".into(), 2),
            ("march".into(), 3),
            ("mar".into(), 3),
            ("marz".into(), 3),
            ("maerz".into(), 3),
            ("april".into(), 4),
            ("apr".into(), 4),
            ("may".into(), 5),
            ("mai".into(), 5),
            ("june".into(), 6),
            ("jun".into(), 6),
            ("juni".into(), 6),
            ("july".into(), 7),
            ("jul".into(), 7),
            ("juli".into(), 7),
            ("august".into(), 8),
            ("aug".into(), 8),
            ("september".into(), 9),
            ("sep".into(), 9),
            ("sept".into(), 9),
            ("october".into(), 10),
            ("oct".into(), 10),
            ("oktober".into(), 10),
            ("okt".into(), 10),
            ("november".into(), 11),
            ("nov".into(), 11),
            ("december".into(), 12),
            ("dec".into(), 12),
            ("dezember".into(), 12),
            ("dez".into(), 12),
        ]);
    }

    let normalized = raw
        .nfkd()
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase()
        .replace('.', "");

    MONTHS.get(&normalized).copied()
}

fn parse_time_parts(
    hour: Option<&str>,
    minute: Option<&str>,
    second: Option<&str>,
) -> (u32, u32, u32) {
    let h = hour.and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
    let m = minute.and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
    let s = second.and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
    (h, m, s)
}

fn build_utc_timestamp(year: i32, month: i32, day: i32, (h, m, s): (u32, u32, u32)) -> Option<i64> {
    let date = NaiveDate::from_ymd_opt(year, month as u32, day.try_into().ok()?)?;
    let dt = date.and_hms_opt(h, m, s)?;
    Some(dt.and_utc().timestamp_millis())
}
