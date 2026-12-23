//! Search-key contract used by index construction and lookup.
use crate::*;
use metadata_contract::matching::{author_credits, NormalizedAuthor};
pub(crate) const MAX_AUTHOR_KEYS: usize = 512;
pub(crate) const INDEX: super::Index = super::Index { suffix: ".work-search.sqlite3", version: 1, name: "work search", tables: &["SELECT key,work_id FROM work_search LIMIT 0"] };

pub(crate) fn hash_key(value: &str) -> [u8; 8] {
    blake3::hash(value.as_bytes()).as_bytes()[..8].try_into().unwrap()
}

/// Compatible names either share a full word and another word's initial,
/// or agree on all name words (including mononyms and initial-only credits).
/// Include every normalized variant so aliases and omitted names remain eligible.
pub(crate) fn author_keys(names: &[String]) -> BTreeSet<[u8; 8]> {
    let mut keys = BTreeSet::new();
    for name in author_credits(names) {
        if matches!(name.trim().to_ascii_lowercase().as_str(), "unknown" | "untitled") {
            continue;
        }
        let author = NormalizedAuthor::new(&name);
        for variant in author.variants {
            let mut words = variant.words;
            for (i, word) in words.iter().enumerate().filter(|(_, word)| word.chars().count() > 1) {
                for initial in words.iter().enumerate().filter(|(j, _)| *j != i).filter_map(|(_, other)| other.chars().next()).collect::<BTreeSet<_>>() {
                    keys.insert(hash_key(&format!("word:{word}|initial:{initial}")));
                }
            }
            // Sorted words also retain initial-only credits in any name order.
            words.sort_unstable();
            keys.insert(hash_key(&format!("exact:{}", words.join(" "))));
        }
    }
    keys
}

pub(crate) fn search_key(title: &str, author: &[u8; 8]) -> [u8; 16] {
    let mut key = [0; 16];
    key[..8].copy_from_slice(&hash_key(title));
    key[8..].copy_from_slice(author);
    key
}
