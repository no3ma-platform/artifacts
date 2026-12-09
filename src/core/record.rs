use crate::core::key::{CanonicalKey, ShapeRef, ShortId};
use regex_lite::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::OnceLock;

/// A single normalized, storage-agnostic Artifact record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArtifactRecord {
    pub key: CanonicalKey,
    pub shape: ShapeRef,
    pub id: ShortId,
    #[serde(default)]
    pub fields: Map<String, Value>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub rev: Option<String>,
}

impl ArtifactRecord {
    pub fn title(&self) -> Option<&str> {
        self.fields
            .get("title")
            .or_else(|| self.fields.get("name"))
            .and_then(Value::as_str)
    }
}

/// Parsed inline wiki-link `[[id]]` or `[[id|title]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WikiLink {
    pub id: String,
    pub label: Option<String>,
}

fn wiki_link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\[\[([a-z][a-z0-9]{1,7}-[a-z0-9]{4})(?:\|([^\]]+))?\]\]")
            .expect("valid wiki link regex")
    })
}

pub fn extract_wiki_links(text: &str) -> Vec<WikiLink> {
    wiki_link_re()
        .captures_iter(text)
        .map(|cap| WikiLink {
            id: cap[1].to_string(),
            label: cap.get(2).map(|m| m.as_str().trim().to_string()),
        })
        .collect()
}

/// Refreshes inline `[[id|Old]]` labels from `titles`, returning `(updated_text, refreshed_count)`.
pub fn refresh_wiki_link_labels(text: &str, titles: &HashMap<String, String>) -> (String, usize) {
    let re = wiki_link_re();
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut count = 0usize;
    for cap in re.captures_iter(text) {
        let whole = cap.get(0).unwrap();
        let id = &cap[1];
        out.push_str(&text[last..whole.start()]);
        if let Some(current_title) = titles.get(id) {
            let expected = format!("[[{id}|{current_title}]]");
            if whole.as_str() != expected {
                count += 1;
            }
            out.push_str(&expected);
        } else {
            out.push_str(whole.as_str());
        }
        last = whole.end();
    }
    out.push_str(&text[last..]);
    (out, count)
}

/// Parses a Markdown body into `(preamble, Vec<(heading_name, section_content)>)` split on `## <name>`.
/// Lines starting with `## ` inside fenced code blocks (` ``` ` or `~~~`) are kept as section content.
pub fn parse_sections(body: &str) -> (String, Vec<(String, String)>) {
    let mut preamble = Vec::<&str>::new();
    let mut sections: Vec<(String, Vec<&str>)> = Vec::new();
    let mut active_fence: Option<(char, usize)> = None;
    for line in body.lines() {
        let trimmed = line.trim_start();
        if let Some((fence_ch, fence_len)) = active_fence {
            let count = trimmed.chars().take_while(|&c| c == fence_ch).count();
            if count >= fence_len && trimmed[count..].trim().is_empty() {
                active_fence = None;
            }
            push_body_line(&mut preamble, &mut sections, line);
            continue;
        }
        if let Some(fence) = opening_fence(trimmed) {
            active_fence = Some(fence);
            push_body_line(&mut preamble, &mut sections, line);
            continue;
        }
        if let Some(heading) = line.strip_prefix("## ") {
            sections.push((heading.trim().to_string(), Vec::new()));
        } else {
            push_body_line(&mut preamble, &mut sections, line);
        }
    }
    let pre = preamble.join("\n").trim().to_string();
    let parsed = sections
        .into_iter()
        .map(|(name, lines)| (name, lines.join("\n").trim().to_string()))
        .collect();
    (pre, parsed)
}

fn push_body_line<'a>(
    preamble: &mut Vec<&'a str>,
    sections: &mut [(String, Vec<&'a str>)],
    line: &'a str,
) {
    if let Some((_, lines)) = sections.last_mut() {
        lines.push(line);
    } else {
        preamble.push(line);
    }
}

fn opening_fence(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    (count >= 3).then_some((first, count))
}

pub fn render_sections(preamble: &str, sections: &[(String, String)]) -> String {
    let mut blocks = Vec::new();
    if !preamble.trim().is_empty() {
        blocks.push(preamble.trim().to_string());
    }
    for (name, content) in sections {
        if content.trim().is_empty() {
            blocks.push(format!("## {name}"));
        } else {
            blocks.push(format!("## {name}\n\n{}", content.trim()));
        }
    }
    blocks.join("\n\n")
}

pub fn get_section(body: &str, name: &str) -> Option<String> {
    let (_, sections) = parse_sections(body);
    sections
        .into_iter()
        .find(|(h, _)| h.eq_ignore_ascii_case(name))
        .map(|(_, c)| c)
}

pub fn set_section(body: Option<&str>, name: &str, content: &str) -> String {
    let (pre, mut sections) = parse_sections(body.unwrap_or(""));
    if let Some((_, existing)) = sections
        .iter_mut()
        .find(|(h, _)| h.eq_ignore_ascii_case(name))
    {
        *existing = content.trim().to_string();
    } else {
        sections.push((name.to_string(), content.trim().to_string()));
    }
    render_sections(&pre, &sections)
}

pub fn append_section(body: Option<&str>, name: &str, addition: &str) -> String {
    let (pre, mut sections) = parse_sections(body.unwrap_or(""));
    let add = addition.trim();
    if let Some((_, existing)) = sections
        .iter_mut()
        .find(|(h, _)| h.eq_ignore_ascii_case(name))
    {
        if existing.is_empty() {
            *existing = add.to_string();
        } else if !add.is_empty() {
            existing.push('\n');
            existing.push_str(add);
        }
    } else {
        sections.push((name.to_string(), add.to_string()));
    }
    render_sections(&pre, &sections)
}
