//! Namespace-aware textual lookups over an XMP packet.
//!
//! Textual scanning is intentional so packets truncated mid-write remain inspectable.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

pub const HDRGM_NS: &str = "http://ns.adobe.com/hdr-gain-map/1.0/";
pub const CONTAINER_NS: &str = "http://ns.google.com/photos/1.0/container/";
pub const ITEM_NS: &str = "http://ns.google.com/photos/1.0/container/item/";
pub const APDI_NS: &str = "http://ns.apple.com/pixeldatainfo/1.0/";
pub const HDRGAINMAP_NS: &str = "http://ns.apple.com/HDRGainMap/1.0/";

static XMLNS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"xmlns:([A-Za-z_][\w.\-]*)\s*=\s*["']([^"']+)["']"#).unwrap());

fn default_prefix(namespace: &str) -> Option<&'static str> {
    match namespace {
        HDRGM_NS => Some("hdrgm"),
        CONTAINER_NS => Some("Container"),
        ITEM_NS => Some("Item"),
        APDI_NS => Some("apdi"),
        HDRGAINMAP_NS => Some("HDRGainMap"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerItem {
    pub semantic: String,
    pub mime: String,
    pub length: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Xmp {
    pub text: String,
    prefixes: HashMap<String, Vec<String>>,
}

impl Xmp {
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let mut prefixes: HashMap<String, Vec<String>> = HashMap::new();
        for cap in XMLNS_RE.captures_iter(&text) {
            let prefix = cap[1].to_string();
            let uri = cap[2].to_string();
            prefixes.entry(uri).or_default().push(prefix);
        }
        Self { text, prefixes }
    }

    pub fn declares(&self, namespace: &str) -> bool {
        self.prefixes.contains_key(namespace)
    }

    pub fn prefixes_for(&self, namespace: &str) -> Vec<String> {
        let mut declared = self.prefixes.get(namespace).cloned().unwrap_or_default();
        if let Some(fallback) = default_prefix(namespace) {
            let fb = fallback.to_string();
            // Do not fall back when another namespace already claimed this prefix.
            if !declared.contains(&fb) && !self.claimed_by_other(fallback, namespace) {
                declared.push(fb);
            }
        }
        declared
    }

    fn claimed_by_other(&self, prefix: &str, namespace: &str) -> bool {
        self.prefixes
            .iter()
            .any(|(uri, list)| uri != namespace && list.iter().any(|p| p == prefix))
    }

    pub fn get(&self, namespace: &str, name: &str) -> Option<String> {
        let prefixes = self.prefixes_for(namespace);
        lookup(&self.text, &prefixes, name)
    }

    pub fn has(&self, namespace: &str, name: &str) -> bool {
        self.get(namespace, name).is_some()
    }

    pub fn container_items(&self) -> Vec<ContainerItem> {
        let item_prefixes = self.prefixes_for(ITEM_NS);
        let container_prefixes = self.prefixes_for(CONTAINER_NS);
        let mut items = Vec::new();
        for chunk in split_container_items(&self.text, &container_prefixes) {
            let Some(semantic) = lookup(chunk, &item_prefixes, "Semantic") else {
                continue;
            };
            let mime = lookup(chunk, &item_prefixes, "Mime").unwrap_or_default();
            let length = lookup(chunk, &item_prefixes, "Length").and_then(|raw| {
                (!raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| raw.parse::<u64>().ok())
                    .flatten()
            });
            items.push(ContainerItem {
                semantic,
                mime,
                length,
            });
        }
        items
    }

    pub fn gain_map_item(&self) -> Option<ContainerItem> {
        self.container_items()
            .into_iter()
            .find(|i| i.semantic == "GainMap")
    }
}

fn is_word_or_colon(ch: char) -> bool {
    ch == ':' || ch == '_' || ch.is_alphanumeric()
}

fn lookup(text: &str, prefixes: &[String], name: &str) -> Option<String> {
    for prefix in prefixes {
        let qualified = format!("{prefix}:{name}");
        if let Some(val) = find_qualified_attr(text, &qualified) {
            return Some(val);
        }
        if let Some(val) = find_qualified_element(text, &qualified) {
            return Some(val);
        }
    }
    None
}

fn find_qualified_attr(text: &str, qualified: &str) -> Option<String> {
    let mut from = 0;
    while let Some(rel) = text[from..].find(qualified) {
        let start = from + rel;
        let prev_ok = text[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_or_colon(c));
        let after = start + qualified.len();
        from = after;
        if !prev_ok {
            continue;
        }
        let rest = text[after..].trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let mut chars = rest.chars();
        let quote = chars.next()?;
        if quote != '"' && quote != '\'' {
            continue;
        }
        let content = &rest[quote.len_utf8()..];
        if let Some(end) = content.find(quote) {
            return Some(content[..end].to_string());
        }
    }
    None
}

fn find_qualified_element(text: &str, qualified: &str) -> Option<String> {
    let open = format!("<{qualified}");
    let close = format!("</{qualified}>");
    let mut from = 0;
    while let Some(rel) = text[from..].find(&open) {
        let start = from + rel;
        let after_open = start + open.len();
        let next_ch = text[after_open..].chars().next()?;
        if next_ch != '>' && next_ch != '/' && !next_ch.is_whitespace() {
            from = after_open;
            continue;
        }
        let gt_rel = text[after_open..].find('>')?;
        if text[after_open..after_open + gt_rel]
            .trim_end()
            .ends_with('/')
        {
            from = after_open + gt_rel + 1;
            continue;
        }
        let content_start = after_open + gt_rel + 1;
        if let Some(close_rel) = text[content_start..].find(&close) {
            return Some(
                text[content_start..content_start + close_rel]
                    .trim()
                    .to_string(),
            );
        }
        from = after_open;
    }
    None
}

fn split_container_items<'a>(text: &'a str, container_prefixes: &[String]) -> Vec<&'a str> {
    let mut openers: Vec<String> = container_prefixes
        .iter()
        .map(|p| format!("<{p}:Item"))
        .collect();
    openers.push("<rdf:li".to_string());
    for opener in openers {
        let mut starts = Vec::new();
        let mut from = 0;
        while let Some(rel) = text[from..].find(&opener) {
            let pos = from + rel;
            starts.push(pos);
            from = pos + opener.len();
        }
        if starts.is_empty() || (opener == "<rdf:li" && starts.len() < 2) {
            continue;
        }
        let mut chunks = Vec::with_capacity(starts.len());
        for i in 0..starts.len() {
            let end = starts.get(i + 1).copied().unwrap_or(text.len());
            chunks.push(&text[starts[i]..end]);
        }
        return chunks;
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_prefix_collision_and_custom_prefix() {
        let doc = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/">
            <rdf:Description
                xmlns:hdrgm="http://example.com/other/"
                xmlns:g="http://ns.adobe.com/hdr-gain-map/1.0/"
                hdrgm:Version="9.9"
                g:Version="1.0"
                g:GainMapMax="2.5"/>
        </x:xmpmeta>"#;
        let pkt = Xmp::new(doc);
        assert!(pkt.declares(HDRGM_NS));
        assert_eq!(pkt.prefixes_for(HDRGM_NS), vec!["g".to_string()]);
        assert_eq!(pkt.get(HDRGM_NS, "Version").as_deref(), Some("1.0"));
        assert_eq!(pkt.get(HDRGM_NS, "GainMapMax").as_deref(), Some("2.5"));
    }

    #[test]
    fn undeclared_default_prefix_works_when_unclaimed() {
        let pkt = Xmp::new(r#"<rdf:Description hdrgm:Version="1.0"/>"#);
        assert!(!pkt.declares(HDRGM_NS));
        assert_eq!(pkt.get(HDRGM_NS, "Version").as_deref(), Some("1.0"));
    }

    #[test]
    fn attribute_quotes_match_opening_delimiter_and_prevent_prefix_collisions() {
        let pkt = Xmp::new(
            r#"<rdf:Description my_hdrgm:Version="bad" hdrgm:Version='1"0' hdrgm:Unclosed="abc/>"#,
        );
        assert_eq!(pkt.get(HDRGM_NS, "Version").as_deref(), Some("1\"0"));
        assert_eq!(pkt.get(HDRGM_NS, "Unclosed"), None);
    }

    #[test]
    fn element_lookup_checks_delimiter_and_skips_self_closing_tags() {
        let pkt = Xmp::new(
            r#"<rdf:Description><hdrgm:GainMapMaxFoo>9.0</hdrgm:GainMapMaxFoo><hdrgm:GainMapMax/><hdrgm:GainMapMax >2.25</hdrgm:GainMapMax></rdf:Description>"#,
        );
        assert_eq!(pkt.get(HDRGM_NS, "GainMapMax").as_deref(), Some("2.25"));
    }

    #[test]
    fn container_items_parse_gain_map_and_ignore_non_numeric_length() {
        let doc = r#"<rdf:Description
            xmlns:Container="http://ns.google.com/photos/1.0/container/"
            xmlns:Item="http://ns.google.com/photos/1.0/container/item/">
            <Container:Directory><rdf:Seq>
                <rdf:li><Container:Item Item:Semantic="Primary" Item:Mime="image/jpeg"/></rdf:li>
                <rdf:li><Container:Item Item:Semantic="GainMap" Item:Mime="image/jpeg" Item:Length="4096"/></rdf:li>
                <rdf:li><Container:Item Item:Semantic="Other" Item:Mime="image/jpeg" Item:Length="12x"/></rdf:li>
            </rdf:Seq></Container:Directory>
        </rdf:Description>"#;
        let pkt = Xmp::new(doc);
        let items = pkt.container_items();
        assert_eq!(items.len(), 3);
        assert_eq!(items[2].length, None);
        let gm = pkt.gain_map_item().unwrap();
        assert_eq!(gm.semantic, "GainMap");
        assert_eq!(gm.mime, "image/jpeg");
        assert_eq!(gm.length, Some(4096));
    }
}
