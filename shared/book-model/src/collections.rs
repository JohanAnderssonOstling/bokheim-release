//! Collection declarations shared by file inspection and enrichment.
use crate::comparison_key;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub type CollectionId = Uuid;

/// A read-only membership. Source text stays available when parsing improves.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookCollection {
    pub name: String,
    pub edition: Option<String>,
    pub position: Option<String>,
    pub sources: Vec<String>,
    pub raw: Vec<String>,
}

impl BookCollection {
    pub fn id(&self) -> CollectionId {
        Uuid::new_v5(&Uuid::NAMESPACE_URL, format!("bokheim:collection:{}", self.key()).as_bytes())
    }

    /// Names use basic normalization only; there are no aliases.
    pub fn key(&self) -> String {
        comparison_key(&self.name)
    }
}

/// Accept only bounded numbering expressions, never a name made of numbers.
fn position(value: &str) -> Option<String> {
    let value = value.trim().trim_end_matches('.').trim();
    let lower = value.to_ascii_lowercase();
    let mut number = value;
    for prefix in ["volume", "vol.", "vol", "v.", "no.", "number", "book", "part", "#"] {
        if lower.starts_with(prefix) {
            let rest = &value[prefix.len()..];
            if prefix.ends_with('.') || prefix == "#" || rest.starts_with(char::is_whitespace) {
                number = rest.trim();
                break;
            }
        }
    }
    if number.is_empty() || number.len() > 64 {
        return None;
    }
    let parts = number.split(['-', '–', ',', '&', '.']).map(str::trim).collect::<Vec<_>>();
    let valid = parts.iter().all(|part| !part.is_empty() && part.len() <= 6 && (part.bytes().all(|c| c.is_ascii_digit()) || roman(part)));
    valid.then(|| number.to_owned())
}

fn roman(value: &str) -> bool {
    if value.is_empty() || value.len() > 15 || !value.bytes().all(|c| b"IVXLCDM".contains(&c)) {
        return false;
    }
    let mut remaining = value;
    // Roman numerals have one ordered, canonical spelling.
    for (one, five, ten) in [("M", "", ""), ("C", "D", "M"), ("X", "L", "C"), ("I", "V", "X")] {
        if !ten.is_empty() && remaining.starts_with(&format!("{one}{ten}")) {
            remaining = &remaining[2..];
        } else if !five.is_empty() && remaining.starts_with(&format!("{one}{five}")) {
            remaining = &remaining[2..];
        } else {
            if !five.is_empty() {
                remaining = remaining.strip_prefix(five).unwrap_or(remaining);
            }
            for _ in 0..3 {
                remaining = remaining.strip_prefix(one).unwrap_or(remaining);
            }
        }
    }
    remaining.is_empty()
}

fn clean(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control) {
        return None;
    }
    Some(value.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Parse the full ordered array: some providers separate the name and number.
pub fn parse_collection_values(values: &[String], source: &str) -> Vec<BookCollection> {
    let mut result: Vec<BookCollection> = Vec::new();
    let mut pending = None;
    for raw in values.iter().take(256) {
        let Some(value) = clean(raw) else {
            pending = None;
            continue;
        };
        if let Some(number) = position(&value) {
            if let Some(index) = pending.take() {
                let entry: &mut BookCollection = &mut result[index];
                if entry.position.is_none() {
                    entry.position = Some(number);
                    entry.raw.push(raw.clone());
                }
            }
            continue;
        }
        let value = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')).unwrap_or(&value).trim();
        let lower = value.to_ascii_lowercase();
        let mut name = value.trim_end_matches([' ', ',', ';', '.']).to_owned();
        let mut number = None;
        for marker in [", volume ", " volume ", ", vol. ", " vol. ", " vol.", " v.", "--", ";", ", #", " #", ", book "] {
            if let Some(index) = lower.rfind(marker) {
                if let Some(parsed) = position(&value[index + marker.len()..]) {
                    let candidate = value[..index].trim_end_matches([' ', ',', ';', '-', '.']);
                    if candidate.chars().any(char::is_alphabetic) {
                        name = candidate.to_owned();
                        number = Some(parsed);
                        break;
                    }
                }
            }
        }
        let mut edition = None;
        if name.ends_with(')') {
            if let Some(index) = name.rfind('(') {
                let qualifier = name[index + 1..name.len() - 1].trim();
                if qualifier.len() == 4 && qualifier.bytes().all(|c| c.is_ascii_digit()) {
                    edition = Some(qualifier.to_owned());
                    name.truncate(index);
                    name = name.trim().to_owned();
                } else if number.is_none() {
                    if let Some(parsed) = position(qualifier) {
                        number = Some(parsed);
                        name.truncate(index);
                        name = name.trim().to_owned();
                    }
                }
            }
        }
        if !name.chars().any(char::is_alphabetic) {
            pending = None;
            continue;
        }
        pending = Some(result.len());
        result.push(BookCollection { name, edition, position: number, sources: vec![source.to_owned()], raw: vec![raw.clone()] });
    }
    merge_collections(result)
}

/// Combine matching declarations; conflicting positions do not affect grouping.
pub fn merge_collections(values: impl IntoIterator<Item = BookCollection>) -> Vec<BookCollection> {
    let mut groups = BTreeMap::<String, Vec<BookCollection>>::new();
    for value in values {
        if clean(&value.name).is_some() && value.name.chars().any(char::is_alphabetic) {
            groups.entry(value.key()).or_default().push(value);
        }
    }
    groups
        .into_values()
        .map(|values| {
            let positions = values.iter().filter_map(|v| v.position.clone()).collect::<BTreeSet<_>>();
            let editions = values.iter().filter_map(|v| v.edition.clone()).collect::<BTreeSet<_>>();
            let mut entry = values[0].clone();
            entry.position = (positions.len() == 1 && editions.len() <= 1).then(|| positions.into_iter().next().unwrap());
            entry.edition = (editions.len() == 1).then(|| editions.into_iter().next().unwrap());
            entry.sources = values.iter().flat_map(|v| v.sources.iter().cloned()).collect::<BTreeSet<_>>().into_iter().take(64).collect();
            entry.raw = values.into_iter().flat_map(|v| v.raw).collect::<BTreeSet<_>>().into_iter().take(256).collect();
            entry
        })
        .take(256)
        .collect()
}
