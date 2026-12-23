//! Complete metadata sets written in bounded SQL batches on every platform.
use crate::transactions::WriteTransaction;

use crate::DatabaseError;
use crate::sync::apply::{SubjectProjection, project_subjects, retained_subject_concepts};
use crate::sync::storage_i64;
use book_model::{base_language, browse_text};
use content_address::BookId;
use library_replica::{BookAddition, BookDetails};
use rusqlite::{limits::Limit, params_from_iter, types::Value};
use std::collections::{BTreeSet, HashMap, HashSet};

const BATCH_ROWS: usize = 1024;
const BOOK_COLUMNS: &str = "format,added_at,title,subtitle,search_title,author,search_author,year";

fn batch_rows(tx: &WriteTransaction<'_>, width: usize) -> Result<usize, DatabaseError> {
    let rows = tx.limit(Limit::SQLITE_LIMIT_VARIABLE_NUMBER)? as usize / width;
    if rows == 0 {
        return Err(DatabaseError::from("SQLite parameter limit cannot fit one metadata row"));
    }
    Ok(rows.min(BATCH_ROWS))
}

fn placeholders(rows: usize, width: usize) -> String {
    let row = format!("({})", vec!["?"; width].join(","));
    vec![row; rows].join(",")
}

/// SQL fragments are fixed at the call sites; all incoming data is bound.
fn write_rows<const N: usize>(tx: &WriteTransaction<'_>, rows: &[[Value; N]], prefix: &str, suffix: &str) -> Result<(), DatabaseError> {
    for chunk in rows.chunks(batch_rows(tx, N)?) {
        let sql = format!("{prefix}{}{suffix}", placeholders(chunk.len(), N));
        tx.execute(&sql, params_from_iter(chunk.iter().flatten()))?;
    }
    Ok(())
}

/// Keep complete sets untouched when their contents already match. Queries are
/// bounded by the same parameter budget as writes, including empty incoming sets.
fn retain_changed_sets<const N: usize>(tx: &WriteTransaction<'_>, books: &[[Value; 1]], rows: &mut Vec<[Value; N]>, table: &str, columns: &str) -> Result<(), DatabaseError> {
    let mut incoming = HashMap::<i64, Vec<Vec<Value>>>::new();
    for row in rows.iter() {
        let Value::Integer(id) = row[0] else { unreachable!("book row id") };
        incoming.entry(id).or_default().push(row.to_vec());
    }
    let mut changed = HashSet::new();
    for chunk in books.chunks(batch_rows(tx, 1)?) {
        let sql = format!("SELECT {columns} FROM {table} WHERE book_row_id IN ({})", vec!["?"; chunk.len()].join(","));
        let mut statement = tx.prepare(&sql)?;
        let existing = statement.query_map(params_from_iter(chunk.iter().flatten()), |row| (0..N).map(|column| row.get::<_, Value>(column)).collect::<Result<Vec<_>, _>>())?;
        let mut previous = HashMap::<i64, Vec<Vec<Value>>>::new();
        for row in existing {
            let row = row?;
            let Value::Integer(id) = row[0] else { unreachable!("book row id") };
            previous.entry(id).or_default().push(row);
        }
        for [id] in chunk {
            let Value::Integer(id) = id else { unreachable!("book row id") };
            let old = previous.get(id).map(Vec::as_slice).unwrap_or_default();
            let new = incoming.get(id).map(Vec::as_slice).unwrap_or_default();
            if old.len() != new.len() || old.iter().any(|row| !new.contains(row)) {
                changed.insert(*id);
            }
        }
    }
    let affected = changed.iter().map(|id| [Value::Integer(*id)]).collect::<Vec<_>>();
    write_rows(tx, &affected, &format!("DELETE FROM {table} WHERE book_row_id IN (VALUES "), ")")?;
    rows.retain(|row| matches!(row[0], Value::Integer(id) if changed.contains(&id)));
    Ok(())
}

#[derive(Default)]
struct SubjectRows {
    subjects: Vec<[Value; 6]>,
    concepts: Vec<[Value; 3]>,
    evidence: Vec<[Value; 5]>,
}

impl SubjectRows {
    // Resolve retained identities before any old evidence is removed.
    fn add(&mut self, tx: &WriteTransaction<'_>, id: i64, projected: &SubjectProjection) -> Result<(), DatabaseError> {
        let assignments = retained_subject_concepts(tx, id, projected)?;
        for (position, subject) in projected.subjects.iter().enumerate() {
            self.subjects.push([id.into(), (position as i64).into(), subject.name().to_owned().into(), subject.source().to_owned().into(), subject.authority().map(str::to_owned).into(), subject.code().map(str::to_owned).into()]);
        }
        for concept in assignments.iter().map(|(_, concept)| *concept).collect::<BTreeSet<_>>() {
            self.concepts.push([id.into(), concept.into(), subject_projection::UNIFIED_PROJECTION_VERSION.into()]);
        }
        for (index, concept) in assignments {
            let code = &projected.subject_codes[index];
            for position in code.evidence_positions() {
                self.evidence.push([id.into(), concept.into(), (*position as i64).into(), code.system_id().to_owned().into(), code.code().to_owned().into()]);
            }
        }
        Ok(())
    }

    fn write(mut self, tx: &WriteTransaction<'_>, affected: &[[Value; 1]]) -> Result<(), DatabaseError> {
        retain_changed_sets(tx, affected, &mut self.subjects, "book_subject", "book_row_id,position,name,source,authority,code")?;
        retain_changed_sets(tx, affected, &mut self.concepts, "book_unified_concept", "book_row_id,concept_id,mapper_version")?;
        write_rows(tx, &self.subjects, "INSERT INTO book_subject(book_row_id,position,name,source,authority,code) VALUES ", "")?;
        write_rows(tx, &self.concepts, "INSERT INTO book_unified_concept(book_row_id,concept_id,mapper_version) VALUES ", "")?;
        // Concept removal can cascade to evidence, so compare evidence after it.
        retain_changed_sets(tx, affected, &mut self.evidence, "book_unified_concept_evidence", "book_row_id,concept_id,subject_position,source_system_id,source_code")?;
        write_rows(tx, &self.evidence, "INSERT INTO book_unified_concept_evidence(book_row_id,concept_id,subject_position,source_system_id,source_code) VALUES ", " ON CONFLICT DO NOTHING")
    }
}

/// Taxonomy refresh and metadata admission share the same subject writer.
pub(crate) fn write_subject_projection(tx: &WriteTransaction<'_>, book_id: i64, projected: &SubjectProjection) -> Result<(), DatabaseError> {
    let mut rows = SubjectRows::default();
    rows.add(tx, book_id, projected)?;
    rows.write(tx, &[[book_id.into()]])
}

pub(super) fn project<'a>(tx: &WriteTransaction<'_>, inputs: impl Iterator<Item = (&'a BookId, Option<&'a BookAddition>)>) -> Result<(), DatabaseError> {
    let inputs = inputs.collect::<Vec<_>>();
    if inputs.is_empty() {
        return Ok(());
    }
    // Resolve local row IDs once per group instead of embedding hash lookups
    // in every credit, language and subject write. Missing books stay absent.
    let mut ids = HashMap::<BookId, i64>::new();
    for chunk in inputs.chunks(batch_rows(tx, 1)?) {
        let sql = format!("SELECT content_hash,row_id FROM book WHERE content_hash IN ({})", vec!["?"; chunk.len()].join(","));
        let mut statement = tx.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(chunk.iter().map(|(hash, _)| *hash)), |row| Ok((row.get(0)?, row.get(1)?)))?;
        for row in rows {
            let (hash, id) = row?;
            ids.insert(hash, id);
        }
    }
    let mut books = Vec::new();
    let mut records = Vec::new();
    let mut credit_counts = Vec::new();
    let mut credits = Vec::new();
    let mut languages = Vec::new();
    let mut collections = Vec::new();
    let mut subjects = SubjectRows::default();
    for (hash, addition) in inputs {
        let Some(&id) = ids.get(hash) else { continue };
        let empty = BookDetails::default();
        let metadata = addition.map_or(&empty, |addition| &addition.record.metadata);
        // Old replicated additions can arrive after this device's SQL upgrade.
        // The validated state envelope begins with field 1 and version 42.
        tx.execute("INSERT OR IGNORE INTO collection_inspection_pending SELECT state_key FROM sync_state_version WHERE state_kind='book_add' AND state_key=?1 AND state_subkey='' AND substr(body,1,2)=x'082a'", [*hash])?;
        let projected = project_subjects(metadata.book.subjects.clone());
        let resolved = tx.resolve_credits(&metadata.contributors, true)?;
        let title = addition.map(|_| metadata.title.clone());
        let subtitle = metadata.subtitle.clone();
        let (author, search, search_author) = browse_text(title.as_deref(), subtitle.as_deref(), resolved.iter().map(|(_, credit)| credit));
        let added_at = addition.map(|addition| storage_i64(addition.facts.added_at, "book addition timestamp")).transpose()?;
        books.push([id.into(), addition.map(|addition| addition.facts.format as i64).into(), added_at.into(), title.into(), subtitle.into(), search.into(), author.into(), search_author.into(), metadata.book.year.map(i64::from).into()]);
        records.push([id.into(), addition.map(|_| metadata_contract::record_transport::encode_details_bytes(metadata)).transpose()?.into()]);
        credit_counts.push([id.into(), (resolved.len() as i64).into()]);
        for (position, (identity, credit)) in resolved.into_iter().enumerate() {
            credits.push([id.into(), identity.into(), (position as i64).into(), credit.name().to_owned().into(), credit.role_code().0.to_vec().into()]);
        }
        // Languages can collapse to the same base code (e.g. en-US and en-GB).
        for language in metadata.book.languages.iter().map(|language| base_language(language.as_str())).filter(|language| !language.is_empty()).collect::<BTreeSet<_>>() {
            languages.push([id.into(), language.into()]);
        }
        subjects.add(tx, id, &projected)?;
        for collection in book_model::merge_collections(metadata.book.collections.clone()) {
            collections.push([id.into(), collection.id().to_string().into(), collection.name.into(), collection.position.into()]);
        }
    }
    // Combining the scalar updates avoids rewriting the book row and firing
    // the same browse invalidations several times. Unchanged rows are skipped.
    let set = BOOK_COLUMNS.split(',').map(|column| format!("{column}=incoming.{column}")).collect::<Vec<_>>().join(",");
    let incoming = BOOK_COLUMNS.split(',').map(|column| format!("incoming.{column}")).collect::<Vec<_>>().join(",");
    let previous = BOOK_COLUMNS.split(',').map(|column| format!("book.{column}")).collect::<Vec<_>>().join(",");
    write_rows(tx, &books, &format!("WITH incoming(row_id,{BOOK_COLUMNS}) AS (VALUES "), &format!(") UPDATE book SET {set} FROM incoming WHERE book.row_id=incoming.row_id AND ({previous}) IS NOT ({incoming})"))?;
    write_rows(tx, &records, "INSERT INTO book_metadata(book_row_id,metadata) VALUES ", " ON CONFLICT(book_row_id) DO UPDATE SET metadata=excluded.metadata WHERE book_metadata.metadata IS NOT excluded.metadata")?;
    let affected = ids.values().map(|id| [Value::Integer(*id)]).collect::<Vec<_>>();
    retain_changed_sets(tx, &affected, &mut collections, "book_collection", "book_row_id,collection_id,name,position")?;
    write_rows(tx, &collections, "INSERT INTO book_collection(book_row_id,collection_id,name,position) VALUES ", "")?;
    write_rows(
        tx,
        &credit_counts,
        "WITH incoming(book_row_id,credit_count) AS (VALUES ",
        ") DELETE FROM book_contributor WHERE (book_row_id,position) IN (SELECT c.book_row_id,c.position FROM incoming i JOIN book_contributor c ON c.book_row_id=i.book_row_id WHERE c.position>=i.credit_count)",
    )?;
    // Upsert credits rather than deleting unchanged credits on rebuilds.
    write_rows(
        tx,
        &credits,
        "INSERT INTO book_contributor(book_row_id,author_identity_id,position,name,role) VALUES ",
        " ON CONFLICT(book_row_id,position) DO UPDATE SET author_identity_id=excluded.author_identity_id,name=excluded.name,role=excluded.role WHERE (book_contributor.author_identity_id,book_contributor.name,book_contributor.role) IS NOT (excluded.author_identity_id,excluded.name,excluded.role)",
    )?;
    let affected = books.iter().map(|row| [row[0].clone()]).collect::<Vec<_>>();
    retain_changed_sets(tx, &affected, &mut languages, "book_language", "book_row_id,language")?;
    write_rows(tx, &languages, "INSERT INTO book_language(book_row_id,language) VALUES ", " ON CONFLICT DO NOTHING")?;
    subjects.write(tx, &affected)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;
    use book_model::{AUTHOR_MARC_RELATOR_CODE, BookFormat, BookRecord, BookSubject, Contributor, LanguageTag, MarcRelatorCode};
    use library_replica::BookFacts;
    use rusqlite::OptionalExtension;

    #[test]
    fn metadata_batches_replace_complete_sets_preserve_credit_roles_and_roll_back() {
        let db = Database::open(":memory:").unwrap();
        db.initialize_library().unwrap();
        let hashes = (1..=25).map(|index| (&format!("{index:064x}")).parse::<BookId>().unwrap()).collect::<Vec<_>>();
        for hash in &hashes {
            db.connection.execute("INSERT INTO book(content_hash) VALUES(?1)", [hash]).unwrap();
        }
        let author = Contributor::new("First Author", AUTHOR_MARC_RELATOR_CODE).unwrap();
        let editor = Contributor::new("An Editor", MarcRelatorCode(*b"edt")).unwrap();
        let mut addition = BookAddition {
            facts: BookFacts { added_at: 42, format: BookFormat::Epub },
            record: BookRecord {
                metadata: BookDetails {
                    title: "A title".into(),
                    subtitle: Some("A subtitle".into()),
                    contributors: vec![author.clone(), editor],
                    book: book_model::BookMetadata {
                        languages: vec![LanguageTag::parse("en-US").unwrap(), LanguageTag::parse("en-GB").unwrap()],
                        subjects: vec![BookSubject::new(None, "A subject", "file", None, None).unwrap()],
                        ..Default::default()
                    },
                },
                description: String::new(),
            },
            navigation: None,
            pdf: None,
            recording: None,
            enrichment: None,
        };
        db.connection.set_limit(Limit::SQLITE_LIMIT_VARIABLE_NUMBER, 18).unwrap();
        db.write(|tx| project(tx, hashes.iter().map(|hash| (hash, Some(&addition))))).unwrap();
        assert_eq!(db.connection.query_row("SELECT count(*) FROM book_contributor", [], |row| row.get::<_, i64>(0)).unwrap(), 50);
        assert_eq!(db.connection.query_row("SELECT count(*) FROM book_language", [], |row| row.get::<_, i64>(0)).unwrap(), 25);
        assert_eq!(db.connection.query_row("SELECT count(*) FROM book WHERE author='First Author' AND title='A title' AND added_at=42", [], |row| row.get::<_, i64>(0)).unwrap(), 25);
        let identities: i64 = db.connection.query_row("SELECT count(*) FROM author_identity", [], |row| row.get(0)).unwrap();
        addition.record.metadata.contributors = vec![author];
        addition.record.metadata.book.languages.clear();
        addition.record.metadata.book.subjects.clear();
        addition.record.metadata.title = "Changed title".into();
        db.connection.execute_batch("CREATE TEMP TRIGGER reject_metadata BEFORE UPDATE OF title ON book WHEN NEW.title='Changed title' BEGIN SELECT RAISE(ABORT,'injected metadata failure'); END;").unwrap();
        assert!(db.write(|tx| project(tx, hashes.iter().map(|hash| (hash, Some(&addition))))).is_err());
        assert_eq!(db.connection.query_row("SELECT count(*) FROM book WHERE title='A title'", [], |row| row.get::<_, i64>(0)).unwrap(), 25);
        assert_eq!(db.connection.query_row("SELECT count(*) FROM book_contributor", [], |row| row.get::<_, i64>(0)).unwrap(), 50);
        db.connection.execute_batch("DROP TRIGGER reject_metadata").unwrap();
        db.write(|tx| project(tx, hashes.iter().map(|hash| (hash, Some(&addition))))).unwrap();
        assert_eq!(db.connection.query_row("SELECT count(*) FROM book_contributor", [], |row| row.get::<_, i64>(0)).unwrap(), 25);
        assert_eq!(db.connection.query_row("SELECT count(*) FROM book_language", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
        assert_eq!(db.connection.query_row("SELECT count(*) FROM book_subject", [], |row| row.get::<_, i64>(0)).unwrap(), 0);
        assert_eq!(db.connection.query_row("SELECT count(*) FROM author_identity", [], |row| row.get::<_, i64>(0)).unwrap(), identities);
        db.write(|tx| project(tx, hashes.iter().map(|hash| (hash, None)))).unwrap();
        assert_eq!(db.connection.query_row("SELECT count(*) FROM book WHERE title IS NULL AND format IS NULL AND author=''", [], |row| row.get::<_, i64>(0)).unwrap(), 25);
        assert!(db.connection.query_row("PRAGMA foreign_key_check", [], |_| Ok(())).optional().unwrap().is_none());
    }

    #[test]
    fn multirow_updates_and_inserts_respect_a_lowered_parameter_limit() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        // A write transaction reserves the lock through the library's book table.
        db.execute_batch("CREATE TABLE book(row_id INTEGER PRIMARY KEY); CREATE TABLE items(id INTEGER PRIMARY KEY,name TEXT); INSERT INTO items VALUES(1,'old'),(2,'old'),(3,'old');").unwrap();
        db.set_limit(Limit::SQLITE_LIMIT_VARIABLE_NUMBER, 4).unwrap();
        let tx = WriteTransaction::new(&db).unwrap();
        let rows = vec![[1.into(), "one".to_owned().into()], [2.into(), "two".to_owned().into()], [3.into(), "three".to_owned().into()]];
        write_rows(&tx, &rows, "WITH incoming(id,name) AS (VALUES ", ") UPDATE items SET name=incoming.name FROM incoming WHERE items.id=incoming.id").unwrap();
        let names = tx.prepare("SELECT name FROM items ORDER BY id").unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(names, ["one", "two", "three"]);
        write_rows(&tx, &[[4.into(), "four".to_owned().into()]], "INSERT INTO items(id,name) VALUES ", "").unwrap();
        assert_eq!(tx.query_row("SELECT count(*) FROM items", [], |row| row.get::<_, i64>(0)).unwrap(), 4);
    }
}
