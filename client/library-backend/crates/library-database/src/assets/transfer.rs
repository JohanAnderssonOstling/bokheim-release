use super::TransfersSql;
use crate::shared_sql::SharedSql;
use crate::CommittedChange;
use crate::books::audiobook::{chapters_from_navigation, track_title_hints};
use crate::placements::{directory_exists_in, live_book_placements_in, live_file_name, occupied_file_names_in, parse_dir_id};
use crate::query_methods::{blob_column, optional_blob_column, query_rows, try_for_each_row};
use crate::{Database, DatabaseError, NativeBookSnapshot};
use book_model::{BookFormat, BookTocEntry};
use content_address::BookId;
use library_model::{DirId, ROOT_DIR_ID, portable_name_key};
use rusqlite::Connection;

impl Database {
    /// Select one live destination, or recheck a planned directory, under one
    /// read snapshot. Publication compares its path and byte layout afterward.
    pub fn book_download_snapshot(&self, hash: &BookId, directory: Option<DirId>) -> Result<Option<NativeBookSnapshot>, DatabaseError> {
        self.with_read_snapshot(|| Self::book_download_snapshot_in(&self.connection, hash, directory))
    }

    pub(crate) fn book_download_snapshot_in(connection: &Connection, hash: &BookId, directory: Option<DirId>) -> Result<Option<NativeBookSnapshot>, DatabaseError> {
        let destinations = live_book_placements_in(connection, hash)?;
        let directory = directory.map(|id| id.to_string());
        let Some((directory, _, relative_path, _)) = destinations.into_iter().find(|(id, _, _, _)| directory.as_ref().is_none_or(|directory| id == directory)) else { return Ok(None) };
        if !directory_exists_in(connection, &ROOT_DIR_ID.to_string())? {
            return Ok(None);
        }
        let mut metadata = None;
        try_for_each_row(
            |read| connection.transfer_download_metadata(hash, read),
            |row| {
                let format = row.get::<_, Option<i64>>(0)?.and_then(BookFormat::from_code).ok_or_else(|| DatabaseError::from("book has no known format"))?;
                let mut track_titles = Vec::new();
                if format == BookFormat::Mp3Folder
                    && let Some(duration) = row.get::<_, Option<i64>>(1)?.filter(|duration| *duration > 0)
                {
                    let entries: Vec<BookTocEntry> = crate::stored_document::decode(blob_column(row, 2)?)?;
                    let tracks = optional_blob_column(row, 3)?.map(crate::stored_document::decode).transpose()?;
                    let chapters = chapters_from_navigation(&entries, duration as u64).collect::<Vec<_>>();
                    track_titles = track_title_hints(*hash, &chapters, tracks);
                }
                metadata = Some((format, track_titles));
                Ok(())
            },
        )?;
        let Some((format, audiobook_track_titles)) = metadata else { return Ok(None) };
        let mut occupied_names = occupied_file_names_in(connection, &directory)?;
        if let Some(name) = live_file_name(connection, &parse_dir_id(&directory)?, hash)? {
            occupied_names.retain(|other| portable_name_key(other) != portable_name_key(&name));
        }
        let book = NativeBookSnapshot { book_id: *hash, directory: parse_dir_id(&directory)?, relative_path, occupied_names, format, audiobook_track_titles };
        Ok(Some(book))
    }

    /// One page of covers to fetch by book ID, independent of book file paths.
    pub fn pending_thumbnail_downloads(&self, after: Option<&BookId>, limit: i64) -> Result<Vec<BookId>, DatabaseError> {
        query_rows(|read| self.connection.pending_thumbnail_downloads(after, limit, read), |row| row.get(0)).map_err(Into::into)
    }

    /// Covers the server holds, in one statement whatever their number.
    pub fn record_server_covers(&self, hashes: &[BookId]) -> Result<(), DatabaseError> {
        let hashes = serde_json::to_string(hashes)?;
        self.write(|transaction| {
            transaction.record_cover_presence_present(hashes.as_str())?;
            Ok(())
        })
    }

    /// One cover download batch: covers now ready here, and the ones among
    /// them that came from the server.
    pub fn complete_cover_downloads(&self, ready: &[BookId], received: &[BookId]) -> Result<(), DatabaseError> {
        let ready_json = serde_json::to_string(ready)?;
        let received = serde_json::to_string(received)?;
        self.write(|transaction| {
            transaction.record_cover_presence_present(received.as_str())?;
            transaction.shared_record_covers_ready(ready_json.as_str())?;
            for book in ready {
                transaction.changed(CommittedChange::Cover(*book));
            }
            Ok(())
        })
    }
}
