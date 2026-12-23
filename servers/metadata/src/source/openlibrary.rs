#[cfg(feature = "builder")]
use super::MAX_DESCRIPTION_BYTES;
#[cfg(feature = "builder")]
use crate::build::KeyReference;
use crate::source::{configure_read_only, Index};
#[cfg(feature = "builder")]
use crate::Deserialize;
#[cfg(feature = "builder")]
use crate::PathBuf;
use crate::{error, MetadataError, OpenFlags, Path, Pool, SqliteConnectionManager, QUERY_CONCURRENCY, READ_CACHE_KIB, READ_MMAP_BYTES};

#[cfg(feature = "builder")]
pub(crate) fn deserialize_string_array<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::String(value) => vec![value],
        serde_json::Value::Array(values) => values.into_iter().filter_map(|value| value.as_str().map(ToOwned::to_owned)).collect(),
        _ => Vec::new(),
    })
}

#[cfg(feature = "builder")]
pub(crate) fn deserialize_optional_string<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::String(value) => Some(value),
        serde_json::Value::Number(value) => Some(value.to_string()),
        _ => None,
    })
}

#[cfg(feature = "builder")]
pub(crate) fn deserialize_optional_description<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::String(value) => Some(value),
        serde_json::Value::Object(mut value) => value.remove("value").and_then(|value| value.as_str().map(ToOwned::to_owned)),
        _ => None,
    })
}

#[cfg(feature = "builder")]
pub(crate) fn valid_open_library_description(value: &str) -> Option<String> {
    valid_open_library_text(value, MAX_DESCRIPTION_BYTES)
}

#[cfg(feature = "builder")]
pub(crate) fn valid_open_library_text(value: &str, maximum_bytes: usize) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > maximum_bytes || value.chars().any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t')) {
        return None;
    }
    Some(value.to_owned())
}

#[cfg(feature = "builder")]
pub(crate) fn deserialize_key_references<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<KeyReference>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    let values = match value {
        serde_json::Value::Array(values) => values,
        value @ serde_json::Value::Object(_) => vec![value],
        _ => Vec::new(),
    };
    Ok(values.into_iter().filter_map(|value| value.get("key").and_then(serde_json::Value::as_str).map(|key| KeyReference { key: key.to_owned() })).collect())
}

#[cfg(feature = "builder")]
pub(crate) fn deserialize_work_author_references<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<KeyReference>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    let values = match value {
        serde_json::Value::Array(values) => values,
        value @ serde_json::Value::Object(_) => vec![value],
        _ => Vec::new(),
    };
    Ok(values.into_iter().filter_map(|value| value.get("author").and_then(|author| author.get("key")).or_else(|| value.get("key")).and_then(serde_json::Value::as_str).map(|key| KeyReference { key: key.to_owned() })).collect())
}

#[cfg(feature = "builder")]
pub(crate) fn building_path(output: &Path) -> PathBuf {
    let mut name = output.file_name().unwrap_or_default().to_os_string();
    name.push(".building");
    output.with_file_name(name)
}

#[cfg(feature = "builder")]
pub(crate) fn dump_date(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy();
    name.as_bytes().windows(10).find_map(|window| {
        let value = std::str::from_utf8(window).ok()?;
        (value.as_bytes().get(4) == Some(&b'-') && value.as_bytes().get(7) == Some(&b'-') && value.chars().enumerate().all(|(index, character)| matches!(index, 4 | 7) || character.is_ascii_digit())).then(|| value.to_owned())
    })
}

#[cfg(feature = "builder")]
pub(crate) fn valid_dump_date(value: &str) -> bool {
    value.len() == 10 && value.as_bytes().get(4) == Some(&b'-') && value.as_bytes().get(7) == Some(&b'-') && value.chars().enumerate().all(|(index, character)| matches!(index, 4 | 7) || character.is_ascii_digit())
}

/// Attach each input once per connection. All readers use this same pool.
/// Optional inputs have empty tables or views with the same query contract.
pub(crate) fn open_catalogue_pool(path: &Path, descriptions: Option<&Path>, providers: Option<&Path>, indexes: &[(&str, &Index)]) -> Result<Pool<SqliteConnectionManager>, MetadataError> {
    let path = path.canonicalize().map_err(error)?;
    let mut attachments = indexes.iter().map(|(name, index)| Ok((name.to_string(), index.require(&path)?))).collect::<Result<Vec<_>, MetadataError>>()?;
    // Builders may open a source before the edition description index exists.
    if !attachments.iter().any(|(name, _)| name == "edition_descriptions") {
        if let Some(descriptions) = crate::source::descriptions::INDEX.existing(&path)? {
            attachments.push(("edition_descriptions".into(), descriptions));
        }
    }
    if let Some(descriptions) = descriptions {
        attachments.push(("work_descriptions".into(), descriptions.to_owned()));
    }
    if let Some(providers) = providers {
        attachments.push(("providers".into(), providers.to_owned()));
    }
    let attachments = attachments.into_iter().map(|(name, path)| Ok((name, crate::snapshot::immutable_uri(&path)?))).collect::<Result<Vec<_>, MetadataError>>()?;
    let manager = SqliteConnectionManager::file(path).with_flags(OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI).with_init(move |c| {
        c.set_prepared_statement_cache_capacity(64);
        for (name, path) in &attachments {
            c.execute(&format!("ATTACH DATABASE ?1 AS {name}"), [path])?;
            c.execute_batch(&format!("PRAGMA {name}.cache_size=-{READ_CACHE_KIB}; PRAGMA {name}.mmap_size={READ_MMAP_BYTES};"))?;
        }
        if attachments.iter().any(|(name, _)| name == "edition_descriptions") {
            c.execute_batch("CREATE TEMP VIEW edition_description AS SELECT edition_id,description FROM edition_descriptions.edition_description;")?;
        }
        if attachments.iter().any(|(name, _)| name == "work_descriptions") {
            c.execute_batch(
                "CREATE TEMP VIEW isbn_work_description AS SELECT work_id,description FROM work_descriptions.work_description; CREATE TEMP VIEW isbn_work_bisac AS SELECT work_id,code FROM work_descriptions.work_bisac_subject;",
            )?;
        } else {
            c.execute_batch("CREATE TEMP VIEW isbn_work_description AS SELECT work_id,description FROM main.work_description; CREATE TEMP TABLE isbn_work_bisac(work_id INTEGER,code TEXT);")?;
        }
        if attachments.iter().any(|(name, _)| name == "providers") {
            c.execute_batch("CREATE TEMP VIEW provider_result AS SELECT provider,isbn13,status,classifications,subjects FROM providers.provider_result;")?;
        } else {
            c.execute_batch("CREATE TEMP TABLE provider_result(provider TEXT,isbn13 INTEGER,status TEXT,classifications BLOB,subjects BLOB);")?;
        }
        for (name, definition) in [
            ("edition_description", "edition_id INTEGER PRIMARY KEY,description TEXT NOT NULL"),
            ("isbn_lcc", "isbn13 INTEGER,notation TEXT,lc_record_id TEXT"),
            ("lc_record", "lc_record_id TEXT PRIMARY KEY,metadata TEXT NOT NULL"),
            ("lc_record_isbn", "isbn13 INTEGER,lc_record_id TEXT"),
            ("lc_record_lcc", "lc_record_id TEXT,notation TEXT"),
            ("lc_title", "title_key TEXT,lc_record_id TEXT"),
        ] {
            let present: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_list WHERE name=?1)", [name], |r| r.get(0))?;
            if !present {
                c.execute_batch(&format!("CREATE TEMP TABLE {name}({definition});"))?;
            }
        }
        configure_read_only(c)
    });
    Pool::builder().max_size(QUERY_CONCURRENCY).min_idle(Some(1)).build(manager).map_err(error)
}
