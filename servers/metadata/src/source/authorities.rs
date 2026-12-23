//! Independent authority title lookup contract.
pub(crate) const INDEX: super::Index = super::Index { suffix: ".authorities.sqlite3", version: 1, name: "authority titles", tables: &["SELECT key,author_keys,source,control_number,codes FROM authority_title LIMIT 0"] };
