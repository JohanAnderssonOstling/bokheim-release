#![cfg(not(target_arch = "wasm32"))]

use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::any,
    Router,
};
use book_model::{BookDetails, BookFormat, BookRecord, Contributor, Identifier, Scheme, Scope, AUTHOR_MARC_RELATOR_CODE};
use content_address::BookId;
use image::{DynamicImage, ImageFormat, RgbImage};
use library_database::BookRegistration;
use library_model::{PublishedStagedBook, ROOT_DIR_ID};
use std::{
    collections::BTreeMap,
    io::Cursor,
    sync::{Arc, Mutex},
};

use super::{isbn_key, isbns};
use crate::enrichment::{CoverClient, LibraryResources};
use crate::library::LibraryOpenOptions;
use account_client::AccountSession;
use library_model::LibraryId;
use library_registry::LibraryRegistry;
use library_services::account::LibraryAccount;
use metadata_contract::books::{transport, BookEnrichment, BookEnrichmentResponse, BookEnrichmentStatus};

struct Provider {
    origin: String,
    requests: Mutex<Vec<String>>,
    isbn_status: StatusCode,
    isbn_image: Vec<u8>,
    search_docs: Mutex<Vec<serde_json::Value>>,
    fallback_image: Vec<u8>,
}

fn artwork(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
    let mut bytes = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(RgbImage::from_pixel(width, height, image::Rgb(color))).write_to(&mut bytes, ImageFormat::Png).unwrap();
    bytes.into_inner()
}

fn record() -> BookRecord {
    let mut record = BookRecord { metadata: BookDetails { title: "Utilitarianism".into(), ..Default::default() }, description: String::new() };
    record.contributors.push(Contributor::new("John Stuart Mill", AUTHOR_MARC_RELATOR_CODE).unwrap());
    record.book.identifiers.push(Identifier::new("9780306406157", Scheme::Isbn, Scope::Book).unwrap());
    record
}

async fn serve(State(provider): State<Arc<Provider>>, request: Request) -> Response {
    let path = request.uri().path().to_owned();
    provider.requests.lock().unwrap().push(request.uri().to_string());
    match path.as_str() {
        "/metadata/v4/books" => {
            let bytes = axum::body::to_bytes(request.into_body(), 1024 * 1024).await.unwrap();
            let request: metadata_contract::books::BookEnrichmentRequest = transport::decode(&bytes, metadata_contract::books::MAX_BOOKS_REQUEST_BYTES).unwrap();
            assert!(!request.books[0].needs_cover, "the metadata server must not fetch artwork");
            (
                [("content-type", transport::MEDIA_TYPE)],
                transport::encode(&BookEnrichmentResponse {
                    policy: "books_v5".into(),
                    results: vec![BookEnrichment { key: request.books[0].key.clone(), status: BookEnrichmentStatus::NoMatch, record: None, toc: None, cover: None, failure: None, detail: String::new() }],
                })
                .unwrap(),
            )
                .into_response()
        }
        "/ol/b/isbn/9780306406157-L.jpg" => {
            if !provider.isbn_status.is_success() {
                return provider.isbn_status.into_response();
            }
            ([("content-type", "image/png")], provider.isbn_image.clone()).into_response()
        }
        "/ol/search.json" => axum::Json(serde_json::json!({"docs":*provider.search_docs.lock().unwrap()})).into_response(),
        "/ol/b/id/42-L.jpg" => ([("content-type", "image/png")], provider.fallback_image.clone()).into_response(),
        _ => Response::builder().status(404).body(Body::empty()).unwrap(),
    }
}

async fn provider(status: StatusCode, width: u32) -> (CoverClient, Arc<Provider>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let provider = Arc::new(Provider {
        origin: origin.clone(),
        requests: Default::default(),
        isbn_status: status,
        isbn_image: artwork(width, width * 3 / 2, [240, 100, 0]),
        search_docs: Mutex::new(vec![serde_json::json!({"title":"Utilitarianism","author_name":["John Stuart Mill"],"cover_i":42})]),
        fallback_image: artwork(300, 450, [0, 100, 240]),
    });
    let app = Router::new().fallback(any(serve)).with_state(provider.clone());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mut client = CoverClient::default();
    client.openlibrary_origin = format!("{origin}/ol/").parse().unwrap();
    client.openlibrary_covers = client.openlibrary_origin.clone();
    client.interval_ms = 0;
    (client, provider, task)
}

#[tokio::test]
async fn openlibrary_isbn_artwork_is_downloaded_directly() {
    let (client, provider, task) = provider(StatusCode::OK, 600).await;
    assert_eq!(client.book_cover(&record()).await.unwrap().unwrap(), provider.isbn_image);
    assert_eq!(*provider.requests.lock().unwrap(), ["/ol/b/isbn/9780306406157-L.jpg?default=false"]);
    task.abort();
}

#[tokio::test]
async fn missing_isbn_artwork_falls_back_to_title_and_author_search() {
    let (client, provider, task) = provider(StatusCode::NOT_FOUND, 600).await;
    assert_eq!(client.book_cover(&record()).await.unwrap().unwrap(), provider.fallback_image);
    let paths = provider.requests.lock().unwrap().clone();
    assert_eq!(paths.len(), 3);
    assert_eq!(paths[0], "/ol/b/isbn/9780306406157-L.jpg?default=false");
    let search = url::Url::parse(&format!("{}{}", provider.origin, paths[1])).unwrap();
    assert_eq!(search.path(), "/ol/search.json");
    let params = search.query_pairs().collect::<BTreeMap<_, _>>();
    assert_eq!(params.get("title").unwrap(), "Utilitarianism");
    assert_eq!(params.get("author").unwrap(), "John Stuart Mill");
    assert_eq!(paths[2], "/ol/b/id/42-L.jpg?default=false");
    task.abort();
}

#[tokio::test]
async fn missing_author_keeps_isbn_lookup() {
    let (client, provider, task) = provider(StatusCode::OK, 600).await;
    let mut book = record();
    book.contributors.clear();
    assert_eq!(client.book_cover(&book).await.unwrap().unwrap(), provider.isbn_image);
    assert_eq!(*provider.requests.lock().unwrap(), ["/ol/b/isbn/9780306406157-L.jpg?default=false"]);
    task.abort();
}

#[tokio::test]
async fn undersized_isbn_artwork_falls_back_to_search() {
    let (client, provider, task) = provider(StatusCode::OK, 50).await;
    assert_eq!(client.book_cover(&record()).await.unwrap().unwrap(), provider.fallback_image);
    assert_eq!(provider.requests.lock().unwrap().len(), 3);
    task.abort();
}

#[tokio::test]
async fn title_search_rejects_unrelated_authors_and_works() {
    let (client, provider, task) = provider(StatusCode::NOT_FOUND, 600).await;
    *provider.search_docs.lock().unwrap() = vec![
        serde_json::json!({"title":"Utilitarianism","author_name":["Other Author"],"cover_i":42}),
        serde_json::json!({"title":"Different Work","author_name":["John Stuart Mill"],"cover_i":42}),
        serde_json::json!({"title":"Utilitarianism: On Liberty and Other Essays","author_name":["John Stuart Mill"],"cover_i":42}),
    ];
    assert!(client.book_cover(&record()).await.unwrap().is_none());
    let paths = provider.requests.lock().unwrap().clone();
    assert_eq!(paths.len(), 2);
    assert!(paths.iter().all(|path| !path.starts_with("/ol/b/id/")));
    task.abort();
}

#[test]
fn isbn_lookup_normalizes_identifiers_and_respects_scope() {
    assert_eq!(isbn_key("0-306-40615-2"), isbn_key("9780306406157"));
    let mut book = record();
    assert_eq!(isbns(&book), ["9780306406157"]);
    book.book.identifiers[0].scope = Scope::Edition;
    assert!(isbns(&book).is_empty());
    book.book.identifiers.push(Identifier::new("B000FC1FIU", Scheme::Asin, Scope::Edition).unwrap());
    assert_eq!(isbns(&book), ["9780306406157"]);
}

#[tokio::test]
async fn title_search_prioritizes_strict_coauthor_matches_and_preserves_provider_order() {
    let (client, provider, task) = provider(StatusCode::NOT_FOUND, 600).await;
    let mut book = record();
    book.contributors = vec![Contributor::new("John Stuart Mill and Harriet Taylor", AUTHOR_MARC_RELATOR_CODE).unwrap()];
    for (strict_id, expected) in [(40, vec![40, 41, 42]), (42, vec![42])] {
        *provider.search_docs.lock().unwrap() = vec![
            serde_json::json!({"title":"Utilitarianism","author_name":["J. S. Mill"],"cover_i":42}),
            serde_json::json!({"title":"Utilitarianism","author_name":["Mill, John Stuart"],"cover_i":strict_id}),
            serde_json::json!({"title":"Utilitarianism","author_name":["Other Author and Harriét Taylor"],"cover_i":41}),
        ];
        provider.requests.lock().unwrap().clear();
        assert_eq!(client.book_cover(&book).await.unwrap().unwrap(), provider.fallback_image);
        let paths = provider.requests.lock().unwrap();
        let covers = paths.iter().filter(|path| path.starts_with("/ol/b/id/")).cloned().collect::<Vec<_>>();
        assert_eq!(covers, expected.iter().map(|id| format!("/ol/b/id/{id}-L.jpg?default=false")).collect::<Vec<_>>());
    }
    task.abort();
}

#[tokio::test]
async fn metadata_miss_still_downloads_direct_artwork_and_preserves_newer_local_cover() {
    let (covers, provider, task) = provider(StatusCode::OK, 600).await;
    let temporary = tempfile::tempdir().unwrap();
    let registry = LibraryRegistry::open(temporary.path().join(".bokheim/account").to_string_lossy()).unwrap();
    let account = AccountSession::load(registry, "https://example.com".parse().unwrap()).unwrap();
    let id = LibraryId::new_v4();
    let mut lane = LibraryResources::open(LibraryOpenOptions {
        id,
        remote_id: id,
        root: temporary.path().to_string_lossy().into_owned(),
        database_locator: temporary.path().join("library.sqlite3").to_string_lossy().into_owned(),
        assets_locator: temporary.path().join(".bokheim/private-assets").to_string_lossy().into_owned(),
        storage_identity: None,
        default_sync_server_url: "https://example.com".parse().unwrap(),
        metadata_server_url: format!("{}/metadata/", provider.origin),
        asset_storage_enabled: false,
        reset_remote: false,
        reset_local_presence: false,
        account: LibraryAccount::new(&account),
        cpu: Arc::new(cpu_host::NativeHost),
        root_failures: None,
    })
    .await
    .unwrap();
    lane.cover_client = covers;
    let assets = lane.storage.clone();
    let db = lane.database.clone();
    let hash = BookId::from_bytes([0xaa; 32]);
    let owned_import = BookRegistration {
        source_identity: None,
        content: library_model::ObservedBookContent::File(content_address::ContentHash::try_from(hash.as_bytes()).unwrap()),
        parent_id: ROOT_DIR_ID,
        format: BookFormat::Epub,
        book_id: hash,
        size_bytes: 10,
        metadata: Some(library_database::prepare_book_addition(&hash, BookFormat::Epub, book_inspection::InspectedBook { metadata: record(), pdf: None, audiobook: None, toc: Vec::new() }).unwrap()),
        published: PublishedStagedBook { physical_size_bytes: None, name: "book.epub".into(), relative_path: "/book.epub".into(), published: false, fingerprint: None },
    };
    db.run(move |database| database.register_book(owned_import, false, None)).await.unwrap();
    db.run(move |database| database.thumbnail_without_cover(&hash)).await.unwrap();

    lane.enrich_books(None).await.unwrap();
    lane.fill_covers(None).await.unwrap();
    let original = assets.read_thumbnail(&hash).await.unwrap().unwrap();
    assert!(!original.is_empty());
    assert!(db
        .run({
            let after = None;
            move |database| database.enrichment_candidates(0, after.as_ref(), None)
        })
        .await
        .unwrap()
        .0
        .is_empty());
    assert!(provider.requests.lock().unwrap().iter().all(|path| !path.contains("v3/covers")));
    let other = cpu_contract::cover(&*lane.cpu, provider.fallback_image.clone()).await.unwrap();
    assets.write_thumbnail(&hash, other, false).await.unwrap();
    assert_eq!(assets.read_thumbnail(&hash).await.unwrap().unwrap(), original);
    task.abort();
}

#[tokio::test]
async fn enrichment_batches_preserve_inputs_and_correlate_reordered_missing_failed_and_duplicate_answers() {
    use axum::{body::Bytes, routing::post};
    use book_inspection::{AudiobookMetadata, InspectedBook};
    use book_model::ChapterOrigin;
    use metadata_contract::books::{BookEnrichment, BookEnrichmentRequest, BookEnrichmentResponse, BookEnrichmentStatus, MAX_BOOKS_PER_REQUEST};

    type Requests = Arc<Mutex<Vec<BookEnrichmentRequest>>>;
    async fn answer(State((requests, fail_first)): State<(Requests, bool)>, body: Bytes) -> Response {
        let request: BookEnrichmentRequest = transport::decode(&body, metadata_contract::books::MAX_BOOKS_REQUEST_BYTES).unwrap();
        let batch = {
            let mut requests = requests.lock().unwrap();
            let batch = requests.len();
            requests.push(request.clone());
            batch
        };
        if fail_first && batch == 0 {
            return StatusCode::BAD_GATEWAY.into_response();
        }
        let mut results: Vec<_> = request
            .books
            .into_iter()
            .enumerate()
            .rev()
            .filter_map(|(index, facts)| {
                if batch == 0 && index == 2 {
                    return None;
                }
                let status = if batch == 0 && index == 1 { BookEnrichmentStatus::Failed } else { BookEnrichmentStatus::Found };
                let mut record = BookRecord { metadata: facts.record, description: String::new() };
                record.book.year = Some(2000 + record.title.strip_prefix("Story ").unwrap().parse::<i32>().unwrap());
                Some(BookEnrichment { key: facts.key, status, record: (status == BookEnrichmentStatus::Found).then_some(record), toc: None, cover: None, failure: None, detail: String::new() })
            })
            .collect();
        // A consumed early answer must not move the later duplicate ahead of
        // the original answer for that key.
        let first = results.pop().unwrap();
        results.insert(0, first);
        let mut duplicate = results.get(1).unwrap_or(&results[0]).clone();
        duplicate.record.as_mut().unwrap().book.year = Some(9999);
        results.push(BookEnrichment { key: "unrequested".into(), status: BookEnrichmentStatus::Found, record: None, toc: None, cover: None, failure: None, detail: String::new() });
        results.push(duplicate);
        ([("content-type", transport::MEDIA_TYPE)], transport::encode(&BookEnrichmentResponse { policy: "batch fixture".into(), results }).unwrap()).into_response()
    }

    for fail_first in [false, true] {
        let requests: Requests = Arc::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}/", listener.local_addr().unwrap());
        let app = Router::new().route("/v4/books", post(answer)).with_state((requests.clone(), fail_first));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        let registry = LibraryRegistry::open(root.path().join(".bokheim/account").to_string_lossy()).unwrap();
        let account = AccountSession::load(registry, "https://example.com".parse().unwrap()).unwrap();
        let id = LibraryId::new_v4();
        let lane = LibraryResources::open(LibraryOpenOptions {
            id,
            remote_id: id,
            root: root.path().to_string_lossy().into_owned(),
            database_locator: root.path().join("library.sqlite3").to_string_lossy().into_owned(),
            assets_locator: root.path().join(".bokheim/private-assets").to_string_lossy().into_owned(),
            storage_identity: None,
            default_sync_server_url: "https://example.com".parse().unwrap(),
            metadata_server_url: origin,
            asset_storage_enabled: false,
            reset_remote: false,
            reset_local_presence: false,
            account: LibraryAccount::new(&account),
            cpu: Arc::new(cpu_host::NativeHost),
            root_failures: None,
        })
        .await
        .unwrap();
        let database = lane.database.clone();
        let mut hashes = Vec::new();
        for index in 0..MAX_BOOKS_PER_REQUEST + 2 {
            let hash = BookId::from_bytes([index as u8 + 1; 32]);
            let audio = index == 0;
            let format = if audio { BookFormat::M4b } else { BookFormat::Epub };
            let name = format!("Writer - Story {index}.{}", format.canonical_extension());
            let mut metadata = record();
            metadata.title = format!("Story {index}");
            metadata.description = "the file's description".into();
            let audiobook = audio.then(|| AudiobookMetadata {
                lookup: metadata_contract::audible::LookupRequest {
                    title: metadata.title.clone(),
                    authors: metadata.authors().map(|author| author.name().to_owned()).collect(),
                    duration_ms: 1000,
                    chapters: vec![],
                    recording: Default::default(),
                },
                tracks: vec![],
                chapter_origin: ChapterOrigin::FullAudiobookFallback,
            });
            let owned_import = BookRegistration {
                source_identity: None,
                content: library_model::ObservedBookContent::File(content_address::ContentHash::try_from(hash.as_bytes()).unwrap()),
                parent_id: ROOT_DIR_ID,
                format,
                book_id: hash,
                size_bytes: 10,
                metadata: Some(library_database::prepare_book_addition(&hash, format, InspectedBook { metadata, pdf: None, audiobook, toc: vec![] }).unwrap()),
                published: PublishedStagedBook { physical_size_bytes: None, name: name.clone(), relative_path: format!("/{name}"), published: false, fingerprint: None },
            };
            database.run(move |database| database.register_book(owned_import, false, None)).await.unwrap();
            hashes.push(hash);
        }
        let owned_after = None;
        let original = database.run(move |database| database.enrichment_candidates(0, owned_after.as_ref(), None)).await.unwrap().0;
        lane.enrich_books(None).await.unwrap();
        server.abort();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.iter().map(|request| request.books.len()).collect::<Vec<_>>(), [MAX_BOOKS_PER_REQUEST, 1, 1]);
        for (batch, request) in requests.iter().enumerate() {
            for (position, facts) in request.books.iter().enumerate() {
                let index = facts.record.title.strip_prefix("Story ").unwrap().parse::<usize>().unwrap();
                let expected = original.iter().find(|candidate| candidate.record.title == facts.record.title).unwrap();
                assert_eq!(facts.key, position.to_string());
                assert_eq!(serde_json::to_value(&facts.record).unwrap(), serde_json::to_value(&expected.record).unwrap());
                assert_eq!(facts.audiobook, expected.audiobook);
                assert!(!facts.needs_cover);
                assert_eq!(serde_json::to_value(&facts.recording).unwrap(), serde_json::to_value(&expected.recording).unwrap());
                assert_eq!(serde_json::to_value(&facts.readings).unwrap(), serde_json::to_value(book_normalization::title_readings(&expected.record, &expected.filenames)).unwrap());
                let failed = batch == 0 && (fail_first || position == 1 || position == 2);
                let owned_book_id = expected.book_id;
                let title = database.run(move |database| database.browse_book_detail(&owned_book_id)).await.unwrap().book.title;
                assert_eq!(title, format!("Story {index}"), "the file's title is immutable");
                let owned_hash = expected.book_id;
                let mut resolved = database.run(move |database| database.local_book_metadata(owned_hash).map(|metadata| metadata.state.addition.record)).await.unwrap();
                resolved.description.clear();
                if failed {
                    assert_eq!(resolved.metadata, expected.record);
                } else {
                    assert_eq!(resolved.book.year, Some(2000 + index as i32));
                }
            }
        }
        let owned_after = None;
        let retry = database.run(move |database| database.enrichment_candidates(i64::MAX, owned_after.as_ref(), None)).await.unwrap().0;
        let expected = if fail_first { hashes[1..=MAX_BOOKS_PER_REQUEST].to_vec() } else { vec![hashes[2], hashes[3]] };
        assert_eq!(retry.iter().map(|candidate| candidate.book_id).collect::<Vec<_>>(), expected);
        for candidate in retry {
            let expected = original.iter().find(|original| original.book_id == candidate.book_id).unwrap();
            assert_eq!(candidate.source, expected.source);
        }
    }
}
