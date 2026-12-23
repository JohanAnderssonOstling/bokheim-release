use content_address::BookId;
use library_database::{BookRegistration, Database};
use library_model::ROOT_DIR_ID;

fn database() -> Database {
    let db = Database::open(":memory:").unwrap();
    db.initialize_library().unwrap();
    db
}

fn import() -> BookRegistration {
    let hash = BookId::from_bytes([0x99; 32]);
    BookRegistration {
        source_identity: None,
        content: library_model::ObservedBookContent::File(content_address::ContentHash::try_from(hash.as_bytes()).unwrap()),
        parent_id: ROOT_DIR_ID,
        format: book_model::BookFormat::Epub,
        book_id: hash,
        size_bytes: 10,
        metadata: Some(
            library_database::prepare_book_addition(
                &hash,
                book_model::BookFormat::Epub,
                book_inspection_contract::InspectedBook {
                    pdf: None,
                    audiobook: None,
                    metadata: book_model::BookRecord {
                        metadata: book_model::BookDetails {
                            title: "Original".into(),
                            subtitle: None,
                            contributors: vec![book_model::Contributor::new("Original Author", book_model::MarcRelatorCode(*b"aut")).unwrap()],
                            book: Default::default(),
                        },
                        description: String::new(),
                    },
                    toc: vec![book_model::BookTocEntry { title: "Chapter".into(), target: "ch1".into(), children: vec![] }],
                },
            )
            .unwrap(),
        ),
        published: library_model::PublishedStagedBook { physical_size_bytes: None, name: "book.epub".into(), relative_path: "/book.epub".into(), published: false, fingerprint: None },
    }
}

/// A library holding one downloaded book, through the same calls production
/// uses to request and complete a download.
fn downloaded_book() -> (Database, BookId) {
    let db = database();
    let commit = import();
    let hash = commit.book_id;
    db.register_book(commit, false, None).unwrap();
    assert!(db.is_book_downloaded(&hash).unwrap(), "setup must leave the book downloaded");
    (db, hash)
}

#[test]
fn evicting_a_downloaded_book_without_a_server_copy_is_refused() {
    let (db, hash) = downloaded_book();
    let error = db.evict_local_book(&hash).unwrap_err();
    assert!(error.to_string().contains("only stored on this device"), "unexpected error: {error}");
    assert!(db.is_book_downloaded(&hash).unwrap(), "a refused eviction must keep the download");
}

#[test]
fn evicting_a_downloaded_book_with_a_server_copy_keeps_the_entry() {
    let (db, hash) = downloaded_book();
    db.record_remote_book(&hash).unwrap();
    assert!(db.evict_local_book(&hash).unwrap(), "a server-backed download must evict");
    assert!(!db.is_book_downloaded(&hash).unwrap(), "eviction must clear the download");
    assert!(!db.book_paths(&hash).unwrap().is_empty(), "eviction must keep the book's placements");
    assert!(!db.evict_local_book(&hash).unwrap(), "evicting a non-download is a no-op");
}

#[test]
fn eviction_requires_current_book_presence_and_a_cover_cannot_authorize_it() {
    let (db, hash) = downloaded_book();
    db.record_server_covers(&[hash]).unwrap();
    assert!(db.check_local_book_eviction(&hash).is_err());
    assert!(db.is_book_downloaded(&hash).unwrap());
    db.record_remote_book(&hash).unwrap();
    assert!(db.check_local_book_eviction(&hash).unwrap());
    db.forget_remote_book(&hash).unwrap();
    assert!(db.check_local_book_eviction(&hash).is_err());
    assert!(db.is_book_downloaded(&hash).unwrap());
    assert!(!db.check_local_book_eviction(&BookId::from_bytes([1; 32])).unwrap());
}
