//! Saved OPDS sources and their pages. Both feed formats use one display model.
use crate::CatalogError;
use book_model::{BookFormat, BookKind};
use client_platform_runtime::file_storage as files;
use content_address::BookId;
use library_model::{BookCardRow, BookDetail, BookSource, BrowseEntry, BrowseLocation, BrowsePageDirection, BrowseRow, BrowseSection, CardKey, LibraryFileTypeFilter, LibraryId};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{path::PathBuf, sync::OnceLock};
use tokio::sync::{Mutex, MutexGuard, OnceCell};

static PATH: OnceLock<PathBuf> = OnceLock::new();
static STORE: OnceCell<Mutex<Store>> = OnceCell::const_new();
const FEED_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub struct SavedCatalog {
    pub key: CardKey,
    pub name: String,
    pub url: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Store {
    feeds: Vec<SavedCatalog>,
    pages: Vec<PageAddress>,
    books: Vec<RemoteBook>,
    imports: Vec<ImportedBook>,
}

#[derive(Clone, Serialize, Deserialize)]
struct PageAddress {
    key: CardKey,
    source: CardKey,
    url: String,
    #[serde(default)]
    group: Vec<usize>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ImportedBook {
    library: LibraryId,
    entry: CardKey,
    book: BookId,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RemoteBook {
    pub key: CardKey,
    source: CardKey,
    pub title: String,
    subtitle: Option<String>,
    author: String,
    description: String,
    pub cover_url: Option<String>,
    pub download_url: Option<String>,
    pub format: Option<BookFormat>,
    external_url: Option<String>,
}

pub fn configure(path: PathBuf) {
    let _ = PATH.set(path);
}

async fn store() -> Result<MutexGuard<'static, Store>, CatalogError> {
    let store = STORE
        .get_or_try_init(|| async {
            let path = PATH.get().ok_or("catalog storage is not ready")?;
            let stored = match files::read(path).await? {
                Some(bytes) => serde_json::from_slice(&bytes)?,
                None => Store::default(),
            };
            Ok::<_, CatalogError>(Mutex::new(stored))
        })
        .await?;
    Ok(store.lock().await)
}

/// Publish a complete change before replacing the in-memory state.
async fn update<T>(change: impl FnOnce(&mut Store) -> Result<T, CatalogError>) -> Result<T, CatalogError> {
    let mut store = store().await?;
    let mut next = store.clone();
    let result = change(&mut next)?;
    files::write_atomic(PATH.get().ok_or("catalog storage is not ready")?, serde_json::to_vec(&next)?).await?;
    *store = next;
    Ok(result)
}

fn key(source: &str, id: &str) -> CardKey {
    let mut hash = blake3::Hasher::new();
    hash.update(b"bokheim:opds:");
    hash.update(source.as_bytes());
    hash.update(&[0]);
    hash.update(id.as_bytes());
    CardKey(*hash.finalize().as_bytes())
}

fn web_url(base: &Url, href: &str) -> Option<String> {
    let url = base.join(href).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.username().is_empty() && url.password().is_none()).then(|| url.to_string())
}

pub async fn saved() -> Result<Vec<SavedCatalog>, CatalogError> {
    Ok(store().await?.feeds.clone())
}

pub async fn add(address: &str) -> Result<SavedCatalog, CatalogError> {
    let mut url = Url::parse(address.trim())?;
    url.set_fragment(None);
    let address = web_url(&url, url.as_str()).ok_or("use an HTTP or HTTPS feed address without credentials")?;
    let source = key("source", &address);
    // Read the feed before saving it, so an invalid address is not retained.
    let name = fetch(source, &address, &[]).await?.title;
    let feed = SavedCatalog { key: source, name, url: address.clone() };
    update(|store| {
        store.feeds.retain(|feed| feed.key != source);
        store.feeds.push(feed.clone());
        store.remember_page(PageAddress { key: source, source, url: address.clone(), group: Vec::new() });
        Ok(feed)
    })
    .await
}

pub async fn remove(source: CardKey) -> Result<(), CatalogError> {
    update(|store| {
        store.feeds.retain(|feed| feed.key != source);
        store.pages.retain(|page| page.source != source);
        store.books.retain(|book| book.source != source);
        Ok(())
    })
    .await
}

pub async fn book(entry: CardKey) -> Result<Option<RemoteBook>, CatalogError> {
    Ok(store().await?.books.iter().find(|book| book.key == entry).cloned())
}

pub async fn imported(library: LibraryId, entry: CardKey) -> Result<Option<BookId>, CatalogError> {
    Ok(store().await?.imports.iter().find(|item| item.library == library && item.entry == entry).map(|item| item.book))
}

pub async fn remember_import(library: LibraryId, entry: CardKey, book: BookId) -> Result<(), CatalogError> {
    update(|store| {
        store.imports.retain(|item| item.library != library || item.entry != entry);
        store.imports.push(ImportedBook { library, entry, book });
        Ok(())
    })
    .await
}

pub async fn browse(location: CardKey) -> Result<Vec<BrowseEntry>, CatalogError> {
    let address = store().await?.pages.iter().find(|page| page.key == location).cloned().ok_or("this catalog page is no longer saved")?;
    let parsed = fetch(address.source, &address.url, &address.group).await?;
    update(|store| {
        // A removed source must not be restored by a pending request.
        if !store.feeds.iter().any(|feed| feed.key == address.source) {
            return Err("this catalog was removed".into());
        }
        Ok(store.install(parsed, address.source, &address.url, &address.group))
    })
    .await
}

impl Store {
    fn remember_page(&mut self, address: PageAddress) {
        if !self.pages.iter().any(|page| page.key == address.key) {
            self.pages.push(address);
        }
    }

    /// Build shared display entries and retain their source data in one pass.
    fn install(&mut self, parsed: ParsedPage, source: CardKey, address: &str, group_path: &[usize]) -> Vec<BrowseEntry> {
        let mut entries = Vec::new();
        for (url, title) in parsed.navigation {
            entries.push(self.navigation(source, url, title));
        }
        for (index, group) in parsed.groups.into_iter().enumerate() {
            let mut path = group_path.to_vec();
            path.push(index);
            let location = key(&source.to_string(), &format!("group:{address}:{path:?}"));
            self.remember_page(PageAddress { key: location, source, url: address.to_owned(), group: path.clone() });
            let shelf = !group.books.is_empty();
            let parent = navigation_row(location, &group.title, group.books.len());
            let mut contents = self.install(group, source, address, &path);
            // A preview shows contents; opening the group supplies its page controls.
            contents.retain(|entry| !matches!(entry, BrowseEntry::Link(row) if row.page_turn.is_some()));
            let section = BrowseSection { parent, entries: contents.into() };
            entries.push(if shelf { BrowseEntry::Shelf(section) } else { BrowseEntry::Container(section) });
        }
        for (url, title, direction) in [(parsed.previous, "Previous page", BrowsePageDirection::Previous), (parsed.next, "Next page", BrowsePageDirection::Next)] {
            if let Some(url) = url {
                let mut entry = self.navigation(source, url, title.into());
                if let BrowseEntry::Link(row) = &mut entry {
                    row.page_turn = Some(direction);
                }
                entries.push(entry);
            }
        }
        for book in parsed.books {
            entries.push(BrowseEntry::Book(book.card()));
            self.books.retain(|previous| previous.key != book.key);
            self.books.push(book);
        }
        entries
    }

    fn navigation(&mut self, source: CardKey, url: String, title: String) -> BrowseEntry {
        let location = key(&source.to_string(), &url);
        self.remember_page(PageAddress { key: location, source, url, group: Vec::new() });
        BrowseEntry::Link(navigation_row(location, &title, 0))
    }
}

impl RemoteBook {
    pub fn card(&self) -> BookCardRow {
        BookCardRow {
            source: BookSource::ExternalCatalog { entry: self.key, downloadable: self.download_url.is_some() },
            title: self.title.clone(),
            subtitle: self.subtitle.clone(),
            author: self.author.clone(),
            progress: 0.0,
            downloaded: false,
            no_cover: self.cover_url.is_none(),
            format_category: match self.format.map(BookFormat::kind) {
                Some(BookKind::Pdf) => LibraryFileTypeFilter::Pdf,
                Some(BookKind::Audio) => LibraryFileTypeFilter::Audiobook,
                _ => LibraryFileTypeFilter::Book,
            },
            audiobook_duration_ms: None,
            size_bytes: None,
            format: self.format,
            added_at: 0,
            source_directory: None,
        }
    }

    pub fn detail(&self) -> BookDetail {
        BookDetail {
            book: self.card(),
            external_url: self.external_url.clone(),
            description: self.description.clone(),
            audiobook_chapter_count: None,
            subjects: Vec::new(),
            year: None,
            source_directory_id: None,
            path: Vec::new(),
            authors: Vec::new(),
            credits: Vec::new(),
            current_entry: None,
            current_target: None,
            chapter_read_status: Default::default(),
            toc: Vec::new(),
        }
    }
}

#[derive(Default)]
struct ParsedPage {
    title: String,
    navigation: Vec<(String, String)>,
    books: Vec<RemoteBook>,
    groups: Vec<ParsedPage>,
    next: Option<String>,
    previous: Option<String>,
}

async fn fetch(source: CardKey, address: &str, group: &[usize]) -> Result<ParsedPage, CatalogError> {
    client_platform_runtime::executor::timeout(std::time::Duration::from_secs(30), async {
        let response = http_response::get(address).await?.error_for_status()?;
        let base = response.url().clone();
        let bytes = http_response::read(response, FEED_LIMIT).await?;
        let text = std::str::from_utf8(&bytes)?.trim_start_matches('\u{feff}').trim_start();
        let mut parsed = if text.starts_with('{') { json_page(source, &base, &serde_json::from_str(text)?)? } else { atom_page(source, &base, text)? };
        for &index in group {
            parsed = parsed.groups.into_iter().nth(index).ok_or("this catalog group is no longer available")?;
        }
        Ok::<_, CatalogError>(parsed)
    })
    .await?
}

fn navigation_row(location: CardKey, title: &str, count: usize) -> BrowseRow {
    BrowseRow { id: BrowseLocation::RemoteCatalog(location), page_turn: None, name: title.to_owned(), path: None, book_count: count, downloaded_book_count: 0, size_bytes: None }
}

fn format(mime: &str) -> Option<BookFormat> {
    BookFormat::from_media_type(mime).filter(|format| format.browser_download())
}

fn relations(value: &Value) -> impl Iterator<Item = &str> {
    value.as_str().into_iter().flat_map(str::split_whitespace).chain(value.as_array().into_iter().flatten().filter_map(Value::as_str))
}

fn acquisition(rel: &str) -> bool {
    matches!(rel, "acquisition" | "download" | "http://opds-spec.org/acquisition" | "http://opds-spec.org/acquisition/open-access")
}

fn json_page(source: CardKey, base: &Url, json: &Value) -> Result<ParsedPage, CatalogError> {
    if !json["navigation"].is_array() && !json["publications"].is_array() && !json["groups"].is_array() {
        return Err("this JSON document is not an OPDS feed".into());
    }
    Ok(json_collection(source, base, json))
}

fn json_collection(source: CardKey, base: &Url, json: &Value) -> ParsedPage {
    let mut parsed = ParsedPage { title: json["metadata"]["title"].as_str().unwrap_or("OPDS catalog").to_owned(), ..Default::default() };
    for link in json["links"].as_array().into_iter().flatten() {
        if relations(&link["rel"]).any(|rel| rel == "next") {
            parsed.next = link["href"].as_str().and_then(|href| web_url(base, href));
        }
        if relations(&link["rel"]).any(|rel| matches!(rel, "previous" | "prev")) {
            parsed.previous = link["href"].as_str().and_then(|href| web_url(base, href));
        }
    }
    for link in json["navigation"].as_array().into_iter().flatten() {
        if let Some(url) = link["href"].as_str().and_then(|href| web_url(base, href)) {
            parsed.navigation.push((url, link["title"].as_str().unwrap_or("Catalog").to_owned()));
        }
    }
    for publication in json["publications"].as_array().into_iter().flatten() {
        let metadata = &publication["metadata"];
        let links = publication["links"].as_array().map(Vec::as_slice).unwrap_or_default();
        let download =
            links.iter().filter(|link| relations(&link["rel"]).any(acquisition)).filter_map(|link| Some((web_url(base, link["href"].as_str()?)?, format(link["type"].as_str()?)?))).min_by_key(|(_, kind)| *kind != BookFormat::Epub);
        let selected = download.as_ref();
        let external_url = links.iter().find(|link| relations(&link["rel"]).any(|rel| rel == "alternate") && link["type"].as_str() == Some("text/html")).and_then(|link| link["href"].as_str()).and_then(|href| web_url(base, href));
        let self_url = links.iter().find(|link| relations(&link["rel"]).any(|rel| rel == "self")).and_then(|link| link["href"].as_str()).and_then(|href| web_url(base, href));
        let id = metadata["identifier"].as_str().or(self_url.as_deref()).or_else(|| selected.map(|(url, _)| url.as_str())).or(external_url.as_deref());
        let Some(id) = id else { continue };
        let authors = metadata["author"].as_array().map(Vec::as_slice).unwrap_or_else(|| std::slice::from_ref(&metadata["author"]));
        let author = authors.iter().filter_map(|author| author.as_str().or_else(|| author["name"].as_str())).collect::<Vec<_>>().join(", ");
        let cover_url = publication["images"].as_array().into_iter().flatten().find_map(|image| image["href"].as_str().and_then(|href| web_url(base, href)));
        parsed.books.push(RemoteBook {
            key: key(&source.to_string(), id),
            source,
            title: metadata["title"].as_str().unwrap_or("Untitled").to_owned(),
            subtitle: metadata["subtitle"].as_str().map(str::to_owned),
            author,
            description: metadata["description"].as_str().unwrap_or_default().to_owned(),
            cover_url,
            download_url: selected.map(|(url, _)| url.clone()),
            format: selected.map(|(_, kind)| *kind),
            external_url,
        });
    }
    parsed.groups = json["groups"].as_array().into_iter().flatten().map(|group| json_collection(source, base, group)).collect();
    parsed
}

fn atom_page(source: CardKey, base: &Url, text: &str) -> Result<ParsedPage, CatalogError> {
    let doc = roxmltree::Document::parse(text)?;
    let root = doc.root_element();
    let atom = |node: roxmltree::Node, name: &str| node.tag_name().namespace() == Some("http://www.w3.org/2005/Atom") && node.tag_name().name() == name;
    if !atom(root, "feed") {
        return Err("this XML document is not an OPDS feed".into());
    }
    let value = |node: roxmltree::Node, name: &str| node.children().find(|child| atom(*child, name)).and_then(|child| child.text()).unwrap_or_default().to_owned();
    let mut parsed = ParsedPage { title: value(root, "title"), ..Default::default() };
    let resolve = |node: roxmltree::Node| {
        let mut bases = node.ancestors().filter_map(|ancestor| ancestor.attribute(("http://www.w3.org/XML/1998/namespace", "base"))).collect::<Vec<_>>();
        bases.reverse();
        let mut base = base.clone();
        for part in bases {
            base = base.join(part).ok()?;
        }
        web_url(&base, node.attribute("href")?)
    };
    for link in root.children().filter(|node| atom(*node, "link")) {
        let rel = link.attribute("rel").unwrap_or_default();
        if rel.split_whitespace().any(|rel| rel == "next") {
            parsed.next = resolve(link);
        }
        if rel.split_whitespace().any(|rel| matches!(rel, "previous" | "prev")) {
            parsed.previous = resolve(link);
        }
    }
    for entry in root.children().filter(|node| atom(*node, "entry")) {
        let links = entry.children().filter(|node| atom(*node, "link")).collect::<Vec<_>>();
        let download = links
            .iter()
            .filter(|link| link.attribute("rel").unwrap_or_default().split_whitespace().any(acquisition))
            .filter_map(|link| Some((resolve(*link)?, format(link.attribute("type")?)?)))
            .min_by_key(|(_, kind)| *kind != BookFormat::Epub);
        let selected = download.as_ref();
        let navigation = links
            .iter()
            .filter(|link| {
                let rel = link.attribute("rel").unwrap_or("alternate");
                !matches!(rel, "self" | "next" | "previous" | "up" | "start") && link.attribute("type").is_some_and(|kind| kind.starts_with("application/atom+xml") || kind.starts_with("application/opds+json"))
            })
            .find_map(|link| resolve(*link));
        let title = value(entry, "title");
        if selected.is_none() {
            if let Some(url) = navigation {
                parsed.navigation.push((url, title));
                continue;
            }
        }
        let external_url = links.iter().find(|link| link.attribute("rel").unwrap_or("alternate") == "alternate" && link.attribute("type") == Some("text/html")).and_then(|link| resolve(*link));
        let id = value(entry, "id");
        let id = if id.is_empty() { selected.map(|(url, _)| url.as_str()).or(external_url.as_deref()).unwrap_or_default() } else { &id };
        if id.is_empty() {
            continue;
        }
        let cover_url = links.iter().find(|link| matches!(link.attribute("rel"), Some("http://opds-spec.org/image" | "http://opds-spec.org/image/thumbnail"))).and_then(|link| resolve(*link));
        let description_node = entry.children().find(|node| atom(*node, "content")).or_else(|| entry.children().find(|node| atom(*node, "summary")));
        let description = description_node
            .map(|node| if node.attribute("type") == Some("xhtml") { node.children().filter(|child| child.is_element()).map(|child| &text[child.range()]).collect::<String>() } else { node.text().unwrap_or_default().to_owned() })
            .unwrap_or_default();
        parsed.books.push(RemoteBook {
            key: key(&source.to_string(), id),
            source,
            title,
            subtitle: None,
            author: entry.children().filter(|node| atom(*node, "author")).map(|author| value(author, "name")).collect::<Vec<_>>().join(", "),
            description,
            cover_url,
            download_url: selected.map(|(url, _)| url.clone()),
            format: selected.map(|(_, kind)| *kind),
            external_url,
        });
    }
    Ok(parsed)
}
