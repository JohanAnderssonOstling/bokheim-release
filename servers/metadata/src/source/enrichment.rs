use crate::source::{authority_edition_id, descriptions};
use crate::{error, open_library_id, sql_placeholders, AuthorMetadata, AuthorityIdentifier, BTreeMap, BTreeSet, Classification, ClassificationScheme, Connection, EvidenceScope, MetadataError, RichIsbnMetadataResult};

pub(crate) fn attach_rich_fields(connection: &Connection, metadata: &mut [RichIsbnMetadataResult], descriptions: &BTreeMap<i64, String>, bisac: &BTreeMap<i64, Vec<Classification>>) -> Result<(), MetadataError> {
    let edition_ids = metadata.iter().flat_map(|result| &result.matches).flat_map(|matched| &matched.exact_edition_ids).filter_map(|value| authority_edition_id(value)).collect::<BTreeSet<_>>();
    let edition_descriptions = descriptions::load(connection, &edition_ids, "(SELECT edition_id,description FROM edition_description WHERE description IS NOT NULL AND trim(description)!='')", "edition_id")?;

    for matched in metadata.iter_mut().flat_map(|result| &mut result.matches) {
        let work_id = matched.open_library_work_id.as_deref().and_then(|value| open_library_id(value, 'W'));
        matched.classifications.extend(work_id.and_then(|work_id| bisac.get(&work_id)).into_iter().flatten().cloned());
        matched.description = work_id.and_then(|id| descriptions.get(&id).cloned()).or_else(|| {
            descriptions::unique(matched.exact_edition_ids.iter().filter_map(|id| authority_edition_id(id)).filter_map(|id| edition_descriptions.get(&id).map(String::as_str)))
        });
    }
    Ok(())
}

pub(crate) fn load_work_bisac_classifications(connection: &Connection, ids: &BTreeSet<i64>) -> Result<BTreeMap<i64, Vec<Classification>>, MetadataError> {
    let mut classifications = BTreeMap::<i64, Vec<Classification>>::new();
    for chunk in ids.iter().copied().collect::<Vec<_>>().chunks(500) {
        let sql = format!("SELECT DISTINCT work_id,code FROM isbn_work_bisac WHERE work_id IN ({}) ORDER BY work_id,code", sql_placeholders(chunk.len()));
        let mut statement = connection.prepare(&sql).map_err(error)?;
        let rows = statement.query_map(rusqlite::params_from_iter(chunk.iter()), |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))).map_err(error)?;
        for row in rows {
            let (work_id, notation) = row.map_err(error)?;
            classifications.entry(work_id).or_default().push(Classification { evidence: Vec::new(), scheme: ClassificationScheme::Bisac, notation, source: EvidenceScope::Work });
        }
    }
    Ok(classifications)
}

pub(crate) fn attach_authors(connection: &Connection, results: &mut [RichIsbnMetadataResult]) -> Result<(), MetadataError> {
    let edition_ids = results.iter().flat_map(|result| &result.matches).flat_map(|matched| &matched.exact_edition_ids).filter_map(|value| authority_edition_id(value)).collect::<BTreeSet<_>>();
    let work_ids = results.iter().flat_map(|result| &result.matches).filter_map(|matched| matched.open_library_work_id.as_deref().and_then(|value| open_library_id(value, 'W'))).collect::<BTreeSet<_>>();
    let edition_authors = load_author_relations(connection, "edition_author", "edition_id", &edition_ids)?;
    let work_authors = load_author_relations(connection, "work_author", "work_id", &work_ids)?;
    let author_ids = edition_authors.values().chain(work_authors.values()).flatten().map(|(author_id, _)| *author_id).collect::<BTreeSet<_>>();
    let names = load_author_names(connection, &author_ids)?;
    let identifiers = load_author_identifiers(connection, &author_ids)?;

    for matched in results.iter_mut().flat_map(|result| &mut result.matches) {
        let mut authors = BTreeMap::<i64, (EvidenceScope, u32)>::new();
        for edition_id in matched.exact_edition_ids.iter().filter_map(|value| authority_edition_id(value)) {
            merge_author_relations(&mut authors, edition_authors.get(&edition_id), EvidenceScope::ExactEdition);
        }
        if let Some(work_id) = matched.open_library_work_id.as_deref().and_then(|value| open_library_id(value, 'W')) {
            merge_author_relations(&mut authors, work_authors.get(&work_id), EvidenceScope::Work);
        }
        matched.authors = authors
            .into_iter()
            .map(|(author_id, (source, position))| AuthorMetadata {
                open_library_author_id: if author_id > 0 { format!("OL{author_id}A") } else { String::new() },
                name: names.get(&author_id).cloned().flatten(),
                identifiers: identifiers.get(&author_id).cloned().unwrap_or_default(),
                source,
                position,
            })
            .collect();
        matched.authors.sort_by_key(|author| (author.source, author.position, author.open_library_author_id.clone()));
    }
    Ok(())
}

pub(crate) fn load_author_relations(connection: &Connection, table: &str, id_column: &str, ids: &BTreeSet<i64>) -> Result<BTreeMap<i64, Vec<(i64, u32)>>, MetadataError> {
    let mut relations = BTreeMap::<i64, Vec<(i64, u32)>>::new();
    for chunk in ids.iter().copied().collect::<Vec<_>>().chunks(500) {
        let sql = format!("SELECT {id_column},author_id,position FROM {table} WHERE {id_column} IN ({}) ORDER BY {id_column},position", sql_placeholders(chunk.len()));
        let mut statement = connection.prepare(&sql).map_err(error)?;
        let rows = statement.query_map(rusqlite::params_from_iter(chunk.iter()), |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?))).map_err(error)?;
        for row in rows {
            let (owner_id, author_id, position) = row.map_err(error)?;
            relations.entry(owner_id).or_default().push((author_id, u32::try_from(position).map_err(error)?));
        }
    }
    Ok(relations)
}

pub(crate) fn merge_author_relations(authors: &mut BTreeMap<i64, (EvidenceScope, u32)>, relations: Option<&Vec<(i64, u32)>>, source: EvidenceScope) {
    for &(author_id, position) in relations.into_iter().flatten() {
        authors
            .entry(author_id)
            .and_modify(|existing| {
                if (source, position) < *existing {
                    *existing = (source, position);
                }
            })
            .or_insert((source, position));
    }
}

pub(crate) fn load_author_names(connection: &Connection, ids: &BTreeSet<i64>) -> Result<BTreeMap<i64, Option<String>>, MetadataError> {
    let mut names = BTreeMap::new();
    for chunk in ids.iter().copied().collect::<Vec<_>>().chunks(500) {
        let sql = format!("SELECT author_id,name FROM author WHERE author_id IN ({})", sql_placeholders(chunk.len()));
        let mut statement = connection.prepare(&sql).map_err(error)?;
        let rows = statement.query_map(rusqlite::params_from_iter(chunk.iter()), |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))).map_err(error)?;
        for row in rows {
            let (author_id, name) = row.map_err(error)?;
            names.insert(author_id, name);
        }
    }
    Ok(names)
}

pub(crate) fn load_author_identifiers(connection: &Connection, ids: &BTreeSet<i64>) -> Result<BTreeMap<i64, Vec<AuthorityIdentifier>>, MetadataError> {
    let mut identifiers = BTreeMap::<i64, Vec<AuthorityIdentifier>>::new();
    for chunk in ids.iter().copied().collect::<Vec<_>>().chunks(500) {
        let sql = format!("SELECT author_id,authority,external_id FROM author_identifier WHERE author_id IN ({}) ORDER BY author_id,authority,external_id", sql_placeholders(chunk.len()));
        let mut statement = connection.prepare(&sql).map_err(error)?;
        let rows = statement.query_map(rusqlite::params_from_iter(chunk.iter()), |row| Ok((row.get::<_, i64>(0)?, AuthorityIdentifier { authority: row.get(1)?, value: row.get(2)? }))).map_err(error)?;
        for row in rows {
            let (author_id, identifier) = row.map_err(error)?;
            identifiers.entry(author_id).or_default().push(identifier);
        }
    }
    Ok(identifiers)
}
