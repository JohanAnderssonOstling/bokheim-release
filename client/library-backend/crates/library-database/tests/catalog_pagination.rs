//! A separate process owns this fixture's single catalog activation.
use library_database::{
    Database, catalog,
    rusqlite::{Connection, OptionalExtension, params},
};
use library_model::{BrowseBookSort, BrowseChipSort, BrowseEntry, BrowseLocation, LibraryBrowseQuery, LibraryFileTypeFilter};
use std::path::{Path, PathBuf};

#[test]
fn catalog_complete_sections_preserve_filters_and_revisions() {
    let taxonomy = Connection::open_with_flags(subject_projection::bundled::path().unwrap(), library_database::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let concepts =
        taxonomy.prepare("SELECT concept_id FROM unified_concept_route WHERE parent_route_id=0 AND route_id!=0 ORDER BY route_id LIMIT 2").unwrap().query_map([], |row| row.get::<_, i64>(0)).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(concepts.len(), 2);
    let content: Option<String> = taxonomy.query_row("SELECT value FROM taxonomy_meta WHERE key='client_revision'", [], |row| row.get(0)).optional().unwrap();
    let revision = format!("{}:{}", content.as_deref().unwrap_or(subject_projection::BUNDLED_UNIFIED_TAXONOMY_REVISION_ID), subject_projection::UNIFIED_PROJECTION_VERSION);
    let source = Connection::open_in_memory().unwrap();
    source.execute_batch(metadata_contract::catalog::SCHEMA).unwrap();
    source.execute_batch("INSERT INTO taxonomy_requirement VALUES(1,1);").unwrap();
    source.execute("INSERT INTO snapshot VALUES(1,?1,1)", [catalog::FORMAT_VERSION]).unwrap();
    source.execute_batch("INSERT INTO description VALUES(1,'Description unused by cards'); INSERT INTO source VALUES(1,'publicdomainlibrary.org'),(2,'gutenberg.org');").unwrap();
    source.execute("INSERT INTO subject_projection VALUES(1,?1)", [&revision]).unwrap();
    let author = |id: i64| {
        source.execute("INSERT INTO author_identity(id,stable_id,name,is_provisional) VALUES(?1,?2,?3,0)", params![id, uuid::Uuid::from_u128(id as u128).to_string(), format!("Writer {id}")]).unwrap();
    };
    let credit = |book: i64, position: i64, author: i64| {
        source.execute("INSERT INTO book_contributor(book_row_id,position,author_identity_id,name,role) VALUES(?1,?2,?3,?4,X'617574')", params![book, position, author, format!("Writer {author}")]).unwrap();
    };
    for id in 1_i64..=2 {
        author(id);
    }
    for id in 1..=14 {
        let external = id % 3 == 0;
        let format = if external { 16 } else { 1 };
        let source_id = if id % 4 == 0 { 1 } else { 2 };
        source
            .execute(
                "INSERT INTO book(row_id,content_hash,external,title,subtitle,description_id,source_id,entry_url,download_url,format) VALUES(?1,?2,?3,?4,?5,1,?6,'https://example.org/book','https://example.org/audio.zip',?7)",
                params![id, [id as u8; 32].as_slice(), external, format!("Title {:02}", 15 - id), format!("Subtitle {id}"), source_id, format],
            )
            .unwrap();
        credit(id, 0, if id <= 7 { 1 } else { 2 });
        if id == 7 {
            credit(7, 1, 2);
        }
        source.execute("INSERT INTO book_language VALUES(?1,?2)", params![id, if id % 2 == 0 { "sv" } else { "en" }]).unwrap();
        source.execute("INSERT INTO book_source VALUES(?1,?2)", params![id, source_id]).unwrap();
        source.execute("INSERT INTO book_concept VALUES(?1,?2)", params![id, concepts[usize::from(id > 7)]]).unwrap();
    }
    // Catalog snapshots store base language codes (en-US and en-GB become en).
    source.execute_batch("INSERT INTO book_language VALUES(4,'en'),(6,'en'),(10,'en'),(10,'de');").unwrap();
    source.execute_batch("UPDATE book SET duration_ms=27789000 WHERE row_id=3;").unwrap();
    // A coauthored book gives the index more headings than its first window.
    for id in 3_i64..=38 {
        author(id);
        credit(14, id - 2, id);
    }
    // Format 16 stores each book's metadata and denormalized card text.
    for id in 1_i64..=14 {
        let mut authors = vec![if id <= 7 { 1 } else { 2 }];
        if id == 7 {
            authors.push(2);
        }
        if id == 14 {
            authors.extend(3..=38);
        }
        let title = format!("Title {:02}", 15 - id);
        let contributors = authors.iter().map(|author| book_model::Contributor::with_id(uuid::Uuid::from_u128(*author as u128), format!("Writer {author}"), book_model::AUTHOR_MARC_RELATOR_CODE).unwrap()).collect();
        let details = book_model::BookDetails { title: title.clone(), subtitle: Some(format!("Subtitle {id}")), contributors, book: Default::default() };
        source.execute("INSERT INTO book_metadata VALUES(?1,?2)", params![id, metadata_contract::record_transport::encode_details_bytes(&details).unwrap()]).unwrap();
        let names = authors.iter().map(|author| format!("Writer {author}")).collect::<Vec<_>>().join(", ");
        source.execute("UPDATE book SET author=?2,search_title=?3,search_author=?4 WHERE row_id=?1", params![id, names, title.to_lowercase(), names.to_lowercase()]).unwrap();
    }
    let catalog_path = std::env::temp_dir().join(format!("catalog-result-{}.sqlite3", uuid::Uuid::new_v4()));
    std::fs::write(&catalog_path, source.serialize("main").unwrap().to_vec()).unwrap();
    assert_eq!(catalog::activate_path(&catalog_path).unwrap(), Some(1));
    let path: PathBuf = std::env::temp_dir().join(format!("catalog-pagination-{}.sqlite3", uuid::Uuid::new_v4()));
    {
        let db = Database::open(&path).unwrap();
        db.initialize_library().unwrap();
        let audio_key = library_model::CardKey([3; 32]);
        assert_eq!(db.external_catalog_detail(audio_key).unwrap().book.audiobook_duration_ms, Some(27_789_000));
        let writer = library_writer(&path);
        writer.execute("INSERT INTO book(row_id,content_hash,title,format) VALUES(1,?1,'Held',1)", [[2_u8; 32].as_slice()]).unwrap();
        writer.execute("INSERT INTO book_dir(dir_id,book_row_id,file_name,local_hash,is_downloaded) VALUES(?1,1,'held.epub',NULL,1)", [library_model::ROOT_DIR_ID.to_string()]).unwrap();
        drop(writer);
        let mut heading_query = LibraryBrowseQuery {
            location: BrowseLocation::CatalogAuthor(None),
            search: String::new(),
            file_types: vec![],
            languages: vec![],
            chip_sort: BrowseChipSort::Alphabetical,
            book_sort: BrowseBookSort::Alphabetical,
            hide_finished: false,
            downloaded_only: false,
        };
        let initial_headings = db.browse(&heading_query).unwrap();
        assert_eq!(initial_headings.entries.len(), 38);
        // A multilingual edition requires every one of its languages to be
        // selected. Additional selected languages still allow monolingual books.
        for location in [BrowseLocation::Catalog(0), BrowseLocation::CatalogAuthor(None)] {
            for (languages, expected) in [
                (vec![], vec![1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14]),
                (vec!["en"], vec![1, 3, 5, 7, 9, 11, 13]),
                (vec!["sv"], vec![8, 12, 14]),
                (vec!["en", "sv"], vec![1, 3, 4, 5, 6, 7, 8, 9, 11, 12, 13, 14]),
                (vec!["en", "eng", "sv", "swe"], vec![1, 3, 4, 5, 6, 7, 8, 9, 11, 12, 13, 14]),
                (vec!["en", "eng", "sv", "swe", "de"], vec![1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14]),
                (vec!["fr"], vec![]),
            ] {
                let query = LibraryBrowseQuery { location, languages: languages.into_iter().map(str::to_owned).collect(), ..heading_query.clone() };
                let mut actual = db.catalog_selection_books(&[query.clone()]).unwrap().into_iter().map(|card| card.key().0[0]).collect::<Vec<_>>();
                actual.sort_unstable();
                actual.dedup();
                assert_eq!(actual, expected, "{location:?}: {:?}", query.languages);
            }
        }
        heading_query.search.clear();
        let before = db.browse(&heading_query).unwrap();
        let writer = library_writer(&path);
        writer.execute("UPDATE book SET title='Library metadata',read_progress=1 WHERE row_id=1", []).unwrap();
        writer.execute("UPDATE book_dir SET is_downloaded=0 WHERE book_row_id=1", []).unwrap();
        writer.execute("UPDATE sync_metadata SET scan_seq=scan_seq+1", []).unwrap();
        assert_eq!(db.browse(&heading_query).unwrap().entries, before.entries, "library metadata and availability do not change catalog eligibility");
        writer.execute("UPDATE book_dir SET deleted_at=1 WHERE book_row_id=1", []).unwrap();
        assert_ne!(db.browse(&heading_query).unwrap().entries, before.entries, "removing a held book changes catalog eligibility");
        writer.execute("UPDATE book_dir SET deleted_at=NULL WHERE book_row_id=1", []).unwrap();
        drop(writer);
        let before = db.browse(&heading_query).unwrap();
        // A newer release replaces the pages attached readers see.
        let attached = Connection::open_in_memory().unwrap();
        attached.execute("ATTACH DATABASE ?1 AS catalog", [catalog_path.to_str().unwrap()]).unwrap();
        let stable_id: i64 = attached.query_row("SELECT row_id FROM catalog.book WHERE content_hash=?1", [[1_u8; 32].as_slice()], |row| row.get(0)).unwrap();
        // A snapshot may leave a book's duration out.
        source.execute_batch("UPDATE book SET duration_ms=NULL").unwrap();
        source.execute("UPDATE book SET title='Retitled' WHERE row_id=1", []).unwrap();
        source.execute("UPDATE snapshot SET release_id=2", []).unwrap();
        assert!(catalog::stage(&source.serialize("main").unwrap(), &catalog_path, (2, catalog::FORMAT_VERSION)).unwrap());
        assert_eq!(db.external_catalog_detail(audio_key).unwrap().book.audiobook_duration_ms, None);
        let published: (i64, String) = attached
            .query_row("SELECT row_id,title FROM catalog.book WHERE content_hash=?1", [[1_u8; 32].as_slice()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(published, (stable_id, "Retitled".into()), "existing attached readers must see the complete replacement with stable IDs");
        let fresh = db.browse(&heading_query).unwrap();
        assert_ne!(fresh.entries, before.entries);
        assert_eq!(fresh.entries.len(), before.entries.len());
        assert!(
            fresh
                .entries
                .iter()
                .filter_map(|entry| match entry {
                    BrowseEntry::Shelf(section) => Some(section),
                    _ => None,
                })
                .flat_map(|section| section.entries.iter().filter_map(BrowseEntry::book))
                .any(|book| book.key().0 == [1; 32] && book.title == "Retitled")
        );
    }
    std::fs::remove_file(path).unwrap();
}

fn library_writer(path: &Path) -> Connection {
    let writer = Connection::open(path).unwrap();
    writer
        .create_scalar_function("portable_name_key", 1, library_database::rusqlite::functions::FunctionFlags::SQLITE_UTF8 | library_database::rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC, |context| {
            Ok(library_model::portable_name_key(&context.get::<String>(0)?))
        })
        .unwrap();
    writer
}
