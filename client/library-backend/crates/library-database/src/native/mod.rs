//! Native (on-device) filesystem state: work, directories, staged books.

use crate::CommittedChange;
use crate::placements::DirectoryOperationsSql;
use crate::placements::{directory_relative_path, live_book_placements_in, stored_book_path_column, stored_placement_path};
use crate::query_methods::{parse_uuid_column, query_last, query_rows, text_column};
use content_address::ContentHash;
use library_model::portable_name_key;
use library_model::{BookContent, PublishedStagedBook, RelativeBookPath};
use rusqlite::{Connection, Row};
mod failures;
pub use failures::FailedFile;
pub(crate) mod observations;
mod relocation;

pub(crate) use crate::shared_sql::SharedSql;
// ---- native ----
// Native staged-book snapshots and conditional projection commits.

pub(crate) use crate::{Database, DatabaseError};
pub(crate) use content_address::BookId;
pub(crate) use include_sqlite_sql::include_sql;
pub(crate) use library_model::DirId;

#[derive(Clone, Debug)]
pub struct NativeBookSnapshot {
    pub book_id: BookId,
    pub directory: DirId,
    pub relative_path: RelativeBookPath,
    pub occupied_names: Vec<String>,
    pub format: book_model::BookFormat,
    pub audiobook_track_titles: Vec<(String, String)>,
}

impl Database {
    /// A replacement content folder has no verified local bytes. Keep canonical
    /// membership, reading state, and remote presence; clear physical observations
    /// so repair never materializes missing books.
    pub fn reset_local_storage(&self) -> Result<Vec<BookId>, DatabaseError> {
        self.write(|tx| {
            let affected = tx
                .prepare(
                    "SELECT content_hash FROM book WHERE row_id IN (
                    SELECT book_row_id FROM library_book_presence WHERE downloaded
                 )",
                )?
                .query_map([], |row| row.get(0))?
                .collect::<Result<Vec<BookId>, _>>()?;
            tx.execute_batch(
                "UPDATE book_dir SET is_downloaded=0,local_hash=NULL,size_bytes=NULL,file_name=NULL;
                 DELETE FROM local_file_projection;
                 DELETE FROM local_book_cleanup;
                 DELETE FROM local_directory_projection;
                 UPDATE book_transfer SET upload_id=NULL,upload_size=NULL;",
            )?;
            Ok(affected)
        })
    }

    /// Recheck the prepared layout, publish, and record the result in one transaction.
    /// The publisher must do no asynchronous work or database operations.
    pub fn complete_downloaded_book_with_content(
        &self, planned: NativeBookSnapshot, size_bytes: u64, checksum: ContentHash, publish: impl FnOnce(&[String]) -> Result<Option<PublishedStagedBook>, DatabaseError>,
    ) -> Result<bool, DatabaseError> {
        self.write(|connection| {
            let Some(snapshot) = Self::book_download_snapshot_in(connection, &planned.book_id, Some(planned.directory))?
                .filter(|current| current.relative_path == planned.relative_path && current.format == planned.format && current.audiobook_track_titles == planned.audiobook_track_titles)
            else {
                return Ok(false);
            };
            let Some(publication) = publish(&snapshot.occupied_names)? else { return Ok(false) };
            connection.execute("DELETE FROM local_book_cleanup WHERE content_hash=?1", [snapshot.book_id])?;
            let directory = snapshot.directory;
            let conflict = connection.shared_book_name_conflict(&directory.to_string(), &portable_name_key(&publication.name), &snapshot.book_id, |row| row.get::<_, bool>(0))?;
            crate::content_identity::record_alias(connection, snapshot.book_id, checksum)?;
            if conflict {
                if publication.published {
                    connection.shared_scanner_publish_projection(&snapshot.book_id, &directory.to_string(), &publication.relative_path, publication.physical_size_bytes.map(i64::try_from).transpose()?)?;
                }
                return Ok(true);
            }
            connection.native_rename_book(&directory.to_string(), &snapshot.book_id, &publication.name)?;
            if publication.published && publication.fingerprint.is_none() {
                return Err(DatabaseError::from("published native file has no fingerprint"));
            }
            observations::record_file(connection, &directory.to_string(), &snapshot.book_id, &publication, observations::Revision::Remote { size: i64::try_from(size_bytes)? })?;

            connection.native_record_remote_book(&snapshot.book_id)?;

            connection.shared_request_thumbnail(&snapshot.book_id)?;
            crate::content_identity::freeze_content(connection, snapshot.book_id, checksum, Some(size_bytes))?;
            crate::content_identity::observe_content(connection, snapshot.book_id, snapshot.directory, checksum)?;
            Ok(true)
        })
    }
}

include_sql!("src/native/sql/schema/tables.sql");
include_sql!("src/native/sql/schema/index.sql");
include_sql!("src/native/sql/native_file_work.sql");

// ---- work ----
// Operation-local plans and conditional commits of physical facts.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeFileWorkSnapshot {
    pub book_id: BookId,
    pub destinations: Vec<(DirId, RelativeBookPath)>,
    pub book_paths: Vec<RelativeBookPath>,
    pub removals: Vec<RelativeBookPath>,
    pub content: BookContent,
}

impl Database {
    /// Plans contain only current facts and live for the owning operation.
    pub fn native_file_work(&self, books: Option<&[BookId]>) -> Result<Vec<NativeFileWorkSnapshot>, DatabaseError> {
        let mut books = match books {
            Some(books) => books.to_vec(),
            None => query_rows(|read| self.connection.native_projected_books(read), |row| row.get::<_, BookId>(0))?,
        };
        books.sort_unstable();
        books.dedup();
        let mut pending = Vec::new();
        for book in books {
            if let Some(snapshot) = book_file_work(&self.connection, &book)? {
                pending.push(snapshot);
            }
        }
        Ok(pending)
    }

    /// Capture descendants and retained Trash sources before a local tree edit.
    pub fn file_change_scope(&self, mut books: Vec<BookId>, directories: Vec<DirId>) -> Result<(Vec<BookId>, Vec<DirId>), DatabaseError> {
        if directories.is_empty() {
            books.sort_unstable();
            books.dedup();
            return Ok((books, directories));
        }
        let roots = serde_json::to_string(&directories)?;
        let directories = self
            .connection
            .prepare_cached(
                "WITH RECURSIVE scope(id) AS (
                SELECT value FROM json_each(?1)
                UNION SELECT d.id FROM dir d JOIN scope s ON d.parent_id=s.id WHERE d.id!=s.id
                UNION SELECT d.id FROM local_directory_intent i JOIN scope s ON i.parent_id=s.id JOIN dir d ON d.id=i.id WHERE d.id!=s.id
            ) SELECT id FROM scope ORDER BY id",
            )?
            .query_map([roots], |row| directory_id_column(row, 0))?
            .collect::<Result<Vec<_>, _>>()?;
        let requested = serde_json::to_string(&directories)?;
        books.extend(
            self.connection
                .prepare_cached(
                    "SELECT b.content_hash FROM book_dir bd JOIN book b ON b.row_id=bd.book_row_id
                WHERE bd.dir_id IN (SELECT value FROM json_each(?1)) OR bd.trash_origin_dir_id IN (SELECT value FROM json_each(?1))
             UNION SELECT content_hash FROM book WHERE trash_origin_dir_id IN (SELECT value FROM json_each(?1))
             UNION SELECT content_hash FROM local_file_projection WHERE dir_id IN (SELECT value FROM json_each(?1))",
                )?
                .query_map([requested], |row| row.get::<_, BookId>(0))?
                .collect::<Result<Vec<_>, _>>()?,
        );
        books.sort_unstable();
        books.dedup();
        Ok((books, directories))
    }

    pub fn native_file_work_snapshot(&self, book: BookId) -> Result<Option<NativeFileWorkSnapshot>, DatabaseError> {
        book_file_work(&self.connection, &book)
    }

    /// Exclude this book's current name when selecting a publication destination.
    pub fn native_file_names(&self, book: BookId, directory: DirId) -> Result<Vec<String>, DatabaseError> {
        let own_name = self.transfer_destination_name(&book, &directory)?;
        let mut occupied = self.shared_occupied_file_names(&directory)?;
        if let Some(own_name) = own_name {
            occupied.retain(|other| portable_name_key(other) != portable_name_key(&own_name));
        }
        Ok(occupied)
    }

    /// Check the whole book once. Commit successful physical steps even if a
    /// later step fails, so recovery keeps their recorded locations.
    pub fn complete_native_file_changes(
        &self, snapshot: NativeFileWorkSnapshot, mut publish: impl FnMut(&[String]) -> Result<PublishedStagedBook, DatabaseError>, mut remove: impl FnMut(&RelativeBookPath) -> Result<(), DatabaseError>,
    ) -> Result<(), DatabaseError> {
        self.write(|transaction| {
            let Some(current) = book_file_work(transaction, &snapshot.book_id)? else { return Ok(Ok(())) };
            if current != snapshot {
                return Err(DatabaseError::from("file placement changed during reconciliation; retry"));
            }
            let hash = &snapshot.book_id;
            let mut retained_paths = Vec::new();
            for (directory, _) in &snapshot.destinations {
                let publication = match publish(&self.native_file_names(*hash, *directory)?) {
                    Ok(publication) => publication,
                    Err(error) => return Ok(Err(error)),
                };
                transaction.changed(CommittedChange::Contents);
                let directory = directory.to_string();
                observations::record_file(transaction, &directory, hash, &publication, observations::Revision::Retained)?;
                transaction.shared_request_thumbnail(hash)?;
                retained_paths.push(publication.relative_path);
            }
            for path in snapshot.removals.iter().filter(|path| !retained_paths.iter().any(|retained| retained == path.as_str())) {
                if let Err(error) = remove(path) {
                    return Ok(Err(error));
                }
                transaction.changed(CommittedChange::Contents);
                // A materialized destination can have replaced this directory's old observation.
                observations::forget_file_at_path(transaction, hash, path)?;
            }
            Ok(Ok(()))
        })?
    }

    pub fn native_directory_changes(&self) -> Result<Vec<DirId>, DatabaseError> {
        query_rows(|read| self.connection.directory_work_roots(read), |row| directory_id_column(row, 0)).map_err(Into::into)
    }

    pub fn native_directory_revision(&self) -> Result<i64, DatabaseError> {
        Ok(self.connection.query_row("SELECT tree_revision FROM local_scan_clock WHERE singleton=1", [], |row| row.get(0))?)
    }

    pub fn pending_directory_purges(&self) -> Result<Vec<(DirId, String)>, DatabaseError> {
        Ok(query_rows(|read| self.connection.native_directory_purges(read), |row| Ok((directory_id_column(row, 0)?, row.get(1)?)))?)
    }

    /// Detach the purged tree and acknowledge it under the same write transaction.
    pub fn complete_directory_purge(&self, directory: DirId, relative: &str, remove: impl FnOnce() -> Result<(), DatabaseError>) -> Result<(), DatabaseError> {
        self.write(|tx| {
            if directory == library_model::ROOT_DIR_ID || relative.is_empty() || !tx.native_directory_purge_ready(&directory.to_string(), relative, &format!("{relative}/"), |row| row.get::<_, bool>(0))? {
                return Ok(());
            }
            remove()?;
            tx.native_forget_purged_directory(&directory.to_string(), relative)?;
            Ok(())
        })
    }

    /// The library-relative path of a live directory, empty at the root.
    pub fn native_directory_path(&self, directory: DirId) -> Result<Option<String>, DatabaseError> {
        directory_relative_path(&self.connection, &directory)
    }

    /// The library-relative path a book named `name` would occupy in `parent`,
    /// or `None` when `parent` is not a live directory. Callers combine this
    /// with their own library root to reach a filesystem path; this crate
    /// never resolves or touches the filesystem itself.
    pub fn native_book_path(&self, parent: DirId, name: &str) -> Result<Option<RelativeBookPath>, DatabaseError> {
        self.native_directory_path(parent)?.map(|folder| stored_placement_path(&folder, name)).transpose()
    }
}

/// Compare all live placements with this book's recorded physical files.
pub(crate) fn book_file_work(connection: &Connection, hash: &BookId) -> Result<Option<NativeFileWorkSnapshot>, DatabaseError> {
    if connection.query_row("SELECT EXISTS(SELECT 1 FROM local_book_cleanup c JOIN book b ON b.content_hash=c.content_hash WHERE c.content_hash=?1 AND c.purge=0)", [hash], |row| row.get::<_, bool>(0))? {
        return Ok(None);
    }
    let sources = query_rows(|read| connection.native_file_projection_paths(hash, read), |row| Ok((row.get::<_, String>(0)?, stored_book_path_column(row, 1)?, row.get::<_, bool>(2)?, row.get::<_, bool>(3)?)))?;
    let mut placements = live_book_placements_in(connection, hash)?;
    placements.sort_by(|left, right| left.2.cmp(&right.2));
    let removals = sources.iter().filter(|(_, path, retired, retained)| *retired || (!retained && !placements.is_empty() && !placements.iter().any(|(_, _, live, _)| live == path))).map(|(_, path, _, _)| path.clone()).collect::<Vec<_>>();
    let mut destinations = Vec::new();
    for (directory, _, path, downloaded) in placements {
        // Before removing any source, verify or rebuild every live destination.
        if !sources.is_empty() && (!removals.is_empty() || !downloaded || !sources.iter().any(|(dir, source, _, _)| dir == &directory && source == &path)) {
            destinations.push((DirId::parse_str(&directory)?, path));
        }
    }
    if destinations.is_empty() && removals.is_empty() {
        return Ok(None);
    }
    let content = crate::content_identity::book_content(connection, *hash)?;
    Ok(Some(NativeFileWorkSnapshot { book_id: *hash, destinations, book_paths: sources.into_iter().map(|(_, path, _, _)| path).collect(), removals, content }))
}

// ---- directory ----
// Native directory snapshots and conditional materialization commits.

#[derive(Clone, Debug)]
pub struct NativeDirectorySnapshot {
    pub id: DirId,
    pub relative_path: String,
    pub projected_path: Option<String>,
    pub name: String,
    pub sibling_names: Vec<String>,
}

impl Database {
    pub fn native_directory_snapshot(&self, id: &DirId) -> Result<Option<NativeDirectorySnapshot>, DatabaseError> {
        self.with_read_snapshot(|| {
            let Some(relative_path) = directory_relative_path(&self.connection, id)? else { return Ok(None) };
            let directory = query_last(
                |read| self.connection.native_directory_snapshot(id.to_string().as_str(), read),
                |row| {
                    let sibling_names = query_rows(|read| self.connection.native_directory_sibling_names(text_column(row, 1)?, read), |row| row.get(0))?;
                    Ok(NativeDirectorySnapshot { id: *id, relative_path: format!("/{relative_path}"), projected_path: row.get(0)?, name: row.get(2)?, sibling_names })
                },
            )?;
            Ok(directory)
        })
    }

    /// Physical locations remain recoverable after a directory is hidden or trashed.
    pub fn native_directory_projected_path(&self, id: &DirId) -> Result<Option<String>, DatabaseError> {
        use rusqlite::OptionalExtension;
        Ok(self.connection.observations_directory_path(&(id.to_string()), |row| row.get(0)).optional()?)
    }

    /// Desired and recorded physical paths, including hidden directories.
    pub fn native_directory_paths(&self, id: &DirId) -> Result<(Option<String>, Option<String>), DatabaseError> {
        Ok((self.native_directory_path(*id)?.map(|path| format!("/{path}")), self.native_directory_projected_path(id)?))
    }

    /// Select, stage, and record a directory under the same write transaction.
    /// A physical move interrupted before commit is recovered by the next pass.
    pub fn stage_native_directory(&self, id: DirId, stage: impl FnOnce(&str, Option<&str>) -> Result<Option<String>, DatabaseError>) -> Result<(), DatabaseError> {
        self.write(|transaction| {
            let (desired, old) = self.native_directory_paths(&id)?;
            if let Some(old) = old
                && let Some(staged) = stage(&old, desired.as_deref())?
            {
                relocate_directory_projection(transaction, &id, &old, &staged)?;
            }
            Ok(())
        })
    }

    /// Inspect and publish a directory under one write transaction. The short
    /// publisher reports whether the folder is physically materialized.
    pub fn materialize_native_directory<P: FnOnce() -> Result<bool, DatabaseError>>(&self, id: DirId, prepare: impl FnOnce(&NativeDirectorySnapshot) -> Result<(Option<String>, P), DatabaseError>) -> Result<(), DatabaseError> {
        self.write(|transaction| {
            let Some(snapshot) = self.native_directory_snapshot(&id)? else { return Ok(()) };
            let (renamed_to, publish) = prepare(&snapshot)?;
            let final_name = renamed_to.as_deref().unwrap_or(&snapshot.name);
            if let Some(renamed_to) = renamed_to.as_deref() {
                if snapshot.id == library_model::ROOT_DIR_ID {
                    return Err(DatabaseError::from("the root directory is reserved"));
                }
                if transaction.native_directory_rename_conflict(snapshot.id.to_string().as_str(), renamed_to, |row| row.get(0))? {
                    return Err(DatabaseError::from("destination folder name is occupied; resume next batch"));
                }
                crate::sync::apply::registers::record_local(transaction, library_replica::LibraryStateEntry::DirectoryName { dir_id: snapshot.id, name: renamed_to.to_owned() })?;
                transaction.project()?;
            }
            if publish()? {
                transaction.changed(CommittedChange::Contents);
                let final_path = match snapshot.relative_path.rsplit_once('/') {
                    Some((parent, _)) if !parent.is_empty() => format!("{parent}/{final_name}"),
                    _ => format!("/{final_name}"),
                };
                let previous = snapshot.projected_path.as_deref().unwrap_or(&snapshot.relative_path);
                relocate_directory_projection(transaction, &snapshot.id, previous, &final_path)?;
            }
            Ok(())
        })
    }
}

fn directory_id_column(row: &Row<'_>, index: usize) -> rusqlite::Result<DirId> {
    parse_uuid_column(text_column(row, index)?, index)
}

/// Move remembered descendants and the folder itself together. Include the
/// separator so a move of /Shelf cannot change paths below /Shelfish.
fn relocate_directory_projection(connection: &Connection, id: &DirId, previous: &str, destination: &str) -> Result<(), DatabaseError> {
    if previous != destination {
        let prefix = format!("{}/", previous.trim_end_matches('/'));
        let replacement = format!("{destination}/");
        let upper = format!("{prefix}\u{10FFFF}");
        connection.native_move_projection_paths(&prefix, &replacement, &upper)?;
        connection.native_move_directory_projection_paths(&prefix, &replacement, &upper)?;
    }
    connection.native_set_directory_projection(&id.to_string(), destination)?;
    Ok(())
}

use crate::native::observations::ObservationsSql;
