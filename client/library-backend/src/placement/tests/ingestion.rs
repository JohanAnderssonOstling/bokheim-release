#![cfg(not(target_arch = "wasm32"))]

use crate::placement as asset_workflow;
use std::io::Cursor;
use std::sync::Arc;

use crate::database::LibraryDatabase;
use crate::ingestion::reader_import::test_importer;
use client_platform_runtime::executor::BoxedBackendFuture;
use content_address::BookId;
use cpu_contract::{BookTask, BoxedCpuReader, CpuHost, CpuRequest, CpuResponse};
use library_database::ScanSnapshot;
use library_files::AssetStore;
use library_model::ROOT_DIR_ID;

struct InspectHost;

impl CpuHost for InspectHost {
    fn book(&self, task: BookTask, mut reader: BoxedCpuReader) -> BoxedBackendFuture<'_, Result<CpuResponse, cpu_contract::CpuError>> {
        Box::pin(async move {
            use std::io::{Read as _, Seek as _};
            let BookTask::Inspect { book_id, .. } = &task else { panic!("unexpected task") };
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            assert_eq!(*book_id, Some(BookId::from_initial_content((blake3::hash(&bytes)).into())));
            reader.rewind().unwrap();
            cpu_host::execute_book_with_mobi(task, reader, |_, _| Err("subject page inspection is not supported for this format".into()))
        })
    }

    fn request(&self, _: CpuRequest) -> BoxedBackendFuture<'_, Result<CpuResponse, cpu_contract::CpuError>> {
        Box::pin(async { panic!("unexpected request") })
    }
}

fn empty_snapshot() -> ScanSnapshot {
    ScanSnapshot { placements: vec![], work_revision: 0, scan_id: 1, excluded_paths: vec![], directories: vec![], tombstoned_files: vec![], books: vec![] }
}

fn inspection_facts(inspection: &library_replica::BookAddition) -> serde_json::Value {
    let mut value = serde_json::to_value(inspection).unwrap();
    // Inspection assigns fresh database IDs; compare the extracted facts.
    fn remove_generated_ids(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(fields) => {
                fields.remove("contributor_id");
                fields.remove("added_at");
                for value in fields.values_mut() {
                    remove_generated_ids(value);
                }
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    remove_generated_ids(value);
                }
            }
            _ => {}
        }
    }
    remove_generated_ids(&mut value);
    value
}

fn pdf_bytes() -> Vec<u8> {
    use lopdf::{dictionary, Document, Object};
    let mut document = Document::with_version("1.5");
    let pages = document.new_object_id();
    let page = document.add_object(dictionary! { "Type" => "Page", "Parent" => pages, "MediaBox" => vec![0.into(), 0.into(), 300.into(), 400.into()] });
    document.objects.insert(pages, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![Object::Reference(page)], "Count" => 1 }));
    let catalog = document.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    document.trailer.set("Root", catalog);
    let mut bytes = Vec::new();
    document.save_to(&mut bytes).unwrap();
    bytes
}

#[tokio::test]
async fn copied_imports_and_scanned_files_have_identical_ingestion_results() {
    let fixtures: Vec<(&str, &[u8])> =
        vec![("book.epub", include_bytes!("../../../crates/book-inspection/tests/fixtures/back-matter-evidence.epub")), ("book.m4b", include_bytes!("../../../crates/library-files/tests/fixtures/embedded-cover.m4b"))];
    let pdf = pdf_bytes();
    for (name, bytes) in fixtures.into_iter().chain(std::iter::once(("book.pdf", pdf.as_slice()))) {
        let root = tempfile::tempdir().unwrap();
        let importer = test_importer(root.path()).await;
        let db = &importer.database;
        let store = &importer.storage;
        let host: Arc<dyn CpuHost> = Arc::new(InspectHost);
        let copied = asset_workflow::stage_import(&store, &db, ROOT_DIR_ID, name, Box::new(Cursor::new(bytes.to_vec()))).await.unwrap();
        assert_eq!(std::fs::read(copied.path()).unwrap(), bytes, "copy must leave ingestion to the shared function");
        let verified = filesystem_scanner::ingestion::verify_file(copied.path().to_owned(), name.to_owned(), None).await.unwrap();
        let expected_size = verified.size_bytes;
        let observation = verified.observation;
        let plan = db.query(move |database| database.plan_book_inspections(&[observation])).await.unwrap().remove(0);
        let expected_hash = plan.book_id;
        let inspection = verified.inspect(&*host, plan).await.unwrap().unwrap();
        let expected_metadata = inspection_facts(&library_database::prepare_book_addition(&expected_hash, observation.format, inspection).unwrap());
        importer.import_stored_book(ROOT_DIR_ID, name.to_owned(), copied.path().to_owned()).await.unwrap();
        drop(copied);
        let published = db.query(move |database| database.book_paths(&expected_hash)).await.unwrap().remove(0);
        let published_bytes = std::fs::read(root.path().join(published.as_str().trim_start_matches('/'))).unwrap();
        assert_eq!(expected_hash, BookId::from_initial_content((blake3::hash(&published_bytes)).into()));
        assert_eq!(expected_size, published_bytes.len() as u64);
        let snapshot = empty_snapshot();
        let scan = filesystem_scanner::filesystem_scan::discover(root.path(), &snapshot);
        let (inspected, failures) = filesystem_scanner::filesystem_scan::inspect_files(root.path(), &scan.files, &snapshot, &filesystem_scanner::filesystem_scan::ScanBookIndex::new(&snapshot), &host, async |observations| {
            let database = library_database::Database::open(":memory:")?;
            database.initialize_library()?;
            database.plan_book_inspections(&observations)
        })
        .await
        .unwrap();
        assert!(failures.is_empty());
        assert_eq!(inspected.len(), 1);
        let scanned = &inspected[0];
        assert_eq!(scanned.book_id, expected_hash);
        assert_eq!(scanned.size_bytes, expected_size);
        assert_eq!(inspection_facts(scanned.metadata.as_ref().unwrap()), expected_metadata);
        assert_eq!(std::fs::read(root.path().join(published.as_str().trim_start_matches('/'))).unwrap(), published_bytes);
    }
}

#[tokio::test]
async fn failed_ingestion_cleans_up_copied_files() {
    let root = tempfile::tempdir().unwrap();
    let db = LibraryDatabase::open(root.path().join("library.db")).await.unwrap();
    db.run(move |database| database.initialize_library()).await.unwrap();
    let store = AssetStore::open(root.path().to_str().unwrap(), &root.path().join(".bokheim/private-assets"), None).unwrap();
    let copied = asset_workflow::stage_import(&store, &db, ROOT_DIR_ID, "invalid.epub", Box::new(Cursor::new(b"invalid epub"))).await.unwrap();
    let path = copied.path().to_owned();
    let verified = filesystem_scanner::ingestion::verify_file(path.clone(), "invalid.epub".into(), None).await.unwrap();
    let observation = verified.observation;
    let plan = db.query(move |database| database.plan_book_inspections(&[observation])).await.unwrap().remove(0);
    assert!(verified.inspect(&InspectHost, plan).await.is_err());
    drop(copied);
    assert!(!path.exists());
}
