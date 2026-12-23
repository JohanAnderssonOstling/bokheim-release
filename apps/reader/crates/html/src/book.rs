//! The reader's HTML-engine adapter for renderer-independent book content.

use book_content::{Book, BookFormat as BookSourceFormat, ReadingBook};
use book_model::{AnnotationAnchor, BookLocation, BookTocEntry, EpubCfi, EpubCfiScope};
use futures_lite::future::{block_on, or};
use html::resources::ImageLoader;
use html::resources::ResourceMetadata;
use html::resources::ResourceProvider;
use html_dom::ImageSource;
use html_resources::ImageLoadCompletion;
use html_resources::ImageResourceContext;
use html_resources::load_image_bytes_async;
#[cfg(test)]
use html_resources::resources::images as image_resources;
use skrift_column_paginator::cfi::PublicationCfi;
use std::future::Future;
use std::io::{self, Read, Seek};
use std::pin::Pin;
use std::sync::Arc;

pub struct BookSource {
    pub provider: Arc<dyn ResourceProvider>,
    pub cfi: PublicationCfi,
    source: Source,
}

enum Source {
    Book(Arc<ReadingBook>),
    Document { documents: Vec<String>, languages: Vec<String>, toc: Vec<BookTocEntry>, weights: Vec<u64> },
}

struct Provider(Arc<ReadingBook>);

impl ResourceProvider for Provider {
    fn read_bytes(&self, uri: &str) -> io::Result<Vec<u8>> {
        self.0.text.resources.read_bytes(uri)
    }
    fn read_bytes_async<'a>(&'a self, uri: &'a str) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
        Box::pin(self.0.read_resource(uri.to_owned()))
    }
    fn metadata(&self, uri: &str) -> io::Result<ResourceMetadata> {
        Ok(ResourceMetadata { media_type: self.0.text.resources.media_type(uri)?, charset: None })
    }

    fn primary_language(&self) -> Option<String> {
        self.0.languages().iter().map(|language| language.trim()).find(|language| !language.is_empty()).map(str::to_owned)
    }
    fn exists(&self, uri: &str) -> bool {
        self.0.text.resources.exists(uri)
    }
    fn resolve(&self, base: &str, href: &str) -> String {
        self.0.text.resources.resolve(base, href)
    }
    fn list_html_candidates(&self, _root: &str) -> io::Result<Vec<String>> {
        Ok(self.0.document_uris().to_vec())
    }
}

type ImageTask = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

struct BookImageLoader {
    provider: Arc<dyn ResourceProvider>,
    spawn: Arc<dyn Fn(ImageTask) + Send + Sync>,
    _cancel: async_channel::Sender<()>,
    cancelled: async_channel::Receiver<()>,
}

struct BookImageResources(Arc<dyn ResourceProvider>);

impl ImageResourceContext for BookImageResources {
    fn resolve(&self, base: &str, href: &str) -> String {
        self.0.resolve(base, href)
    }

    fn metadata(&self, uri: &str) -> io::Result<ResourceMetadata> {
        self.0.metadata(uri)
    }
}

impl ImageLoader for BookImageLoader {
    fn load(&self, source: ImageSource, complete: ImageLoadCompletion) {
        let provider = self.provider.clone();
        let cancelled = self.cancelled.clone();
        (self.spawn)(Box::pin(async move {
            let resources = BookImageResources(provider.clone());
            let load = load_image_bytes_async(&resources, &source, |uri| {
                let provider = provider.clone();
                async move { provider.read_bytes_async(&uri).await }
            });
            let cancel = async move {
                let _ = cancelled.recv().await;
                Err(io::Error::new(io::ErrorKind::Interrupted, "document closed"))
            };
            complete(or(load, cancel).await);
        }));
    }
}

/// Where a library text hit opens, and the passage to mark there.
pub struct TextHit {
    pub open_at: String,
    /// Publication CFI range and text; absent when the passage has no source address.
    pub passage: Option<(String, String)>,
}

impl BookSource {
    pub fn new(content: ReadingBook) -> Self {
        Self::from_shared(Arc::new(content))
    }

    pub fn from_shared(content: Arc<ReadingBook>) -> Self {
        let cfi = PublicationCfi::new(content.publication_cfi_bases());
        Self { source: Source::Book(content.clone()), provider: Arc::new(Provider(content)), cfi }
    }

    /// A standalone document shares the reader without library persistence.
    pub fn from_document(provider: Arc<dyn ResourceProvider>, uri: String, toc: Vec<BookTocEntry>, weight: u64) -> Self {
        let languages = provider.primary_language().into_iter().collect();
        Self { provider, cfi: PublicationCfi::new(None), source: Source::Document { documents: vec![uri], languages, toc, weights: vec![weight] } }
    }

    pub fn is_transient(&self) -> bool {
        matches!(self.source, Source::Document { .. })
    }

    /// Decode the stored publication address for an EPUB reading position.
    pub fn resolve_cfi(&self, stored: &BookLocation) -> Option<String> {
        let BookLocation::Epub(cfi) = stored else { return None };
        if self.cfi.is_epub() {
            if cfi.scope() != EpubCfiScope::Publication {
                return None;
            }
            self.cfi.document_index(cfi.as_str())?;
        }
        Some(cfi.as_str().to_owned())
    }

    pub fn location_for_cfi(&self, cfi: String) -> BookLocation {
        let scope = if self.cfi.is_epub() { EpubCfiScope::Publication } else { EpubCfiScope::Document };
        BookLocation::Epub(EpubCfi::new(cfi, scope))
    }

    /// Where to open a library text hit, and the passage to mark there. The
    /// document is read once, and every position is found from an interval
    /// rather than a single character, because inserted block-boundary spaces
    /// have no source address while any interval of real text does.
    pub fn text_hit(&self, target: &book_model::BookTextTarget, lead_in: usize) -> Option<TextHit> {
        let document = self.document_uris().iter().position(|uri| uri == &target.document)?;
        let (source, syntax) = html_parse::read_document_source(self.provider.as_ref(), &target.document).ok()?;
        let parsed = html_parse::parse_document(&source, syntax).ok()?;
        let index = html_parse::DocumentTextIndex::from_parsed(&parsed).ok()?;
        let end = target.highlight.end.min(index.character_count());
        let start = target.highlight.start.min(end);
        let open = index.source_position_in(start.saturating_sub(lead_in)..end)?;
        let open_at = self.cfi.to_publication(&skrift_column_paginator::cfi::generate_cfi_from_source_position(document, &open))?;
        Some(TextHit { open_at, passage: self.passage_range(document, &index, start, end) })
    }

    /// The publication CFI range and text of `start..end` in the document text.
    fn passage_range(&self, document: usize, index: &html_parse::DocumentTextIndex, start: usize, end: usize) -> Option<(String, String)> {
        let first = index.source_position_in(start..end)?;
        // Inserted block-boundary spaces have no source address; end at the last character that has one.
        let (end, last) = (start + 1..=end).rev().take(16).find_map(|end| Some((end, index.source_position_in(end - 1..end)?)))?;
        let from = skrift_column_paginator::cfi::generate_cfi_from_source_position(document, &first);
        let last_path = last.element_steps().iter().map(|step| format!("/{step}")).collect::<String>();
        let last_character = index.text_range(end - 1..end)?.chars().next()?;
        let to = format!("{last_path}/{}:{}", last.text_step(), last.utf16_offset() + last_character.len_utf16());
        // Share the path to the common ancestor: `epubcfi(prefix!base,/from,/to)`.
        let (prefix, from) = from.strip_suffix(')')?.split_once('!')?;
        let from_parts = from.split('/').filter(|part| !part.is_empty()).collect::<Vec<_>>();
        let to_parts = to.split('/').filter(|part| !part.is_empty()).collect::<Vec<_>>();
        let common = from_parts.iter().zip(&to_parts).take(from_parts.len().min(to_parts.len()).saturating_sub(1)).take_while(|(left, right)| left == right).count();
        let base = if common == 0 { String::new() } else { format!("/{}", from_parts[..common].join("/")) };
        let range = format!("{prefix}!{base},/{},/{})", from_parts[common..].join("/"), to_parts[common..].join("/"));
        Some((self.cfi.to_publication(&range)?, index.text_range(start..end)?.to_owned()))
    }

    pub fn annotation_anchor(&self, cfi: String) -> AnnotationAnchor {
        if self.cfi.is_epub() { AnnotationAnchor::epub_publication_cfi(cfi) } else { AnnotationAnchor::epub_cfi(cfi) }
    }

    pub fn annotation_cfi(&self, anchor: &AnnotationAnchor) -> Option<String> {
        if self.cfi.is_epub() && !anchor.is_epub_publication_cfi() {
            return None;
        }
        anchor.epub_cfi_value().map(str::to_owned)
    }
    pub fn publication_cfi_bases(&self) -> Option<Vec<Option<String>>> {
        match &self.source {
            Source::Book(content) => content.publication_cfi_bases(),
            Source::Document { .. } => None,
        }
    }
    pub fn languages(&self) -> &[String] {
        match &self.source {
            Source::Book(content) => content.languages(),
            Source::Document { languages, .. } => languages,
        }
    }
    pub fn document_uris(&self) -> &[String] {
        match &self.source {
            Source::Book(content) => content.document_uris(),
            Source::Document { documents, .. } => documents,
        }
    }
    pub fn toc(&self) -> &[BookTocEntry] {
        match &self.source {
            Source::Book(content) => &content.text.toc,
            Source::Document { toc, .. } => toc,
        }
    }
    pub fn document_weights(&self) -> &[u64] {
        match &self.source {
            Source::Book(content) => &content.text.document_weights,
            Source::Document { weights, .. } => weights,
        }
    }
    pub fn from_reader<R: Read + Seek + Send + 'static>(format: BookSourceFormat, reader: R) -> io::Result<Self> {
        let book = Book::open_reader(format, reader)?;
        block_on(book.prepare_reading()).map(Self::new)
    }
    pub fn image_loader(&self, spawn: impl Fn(ImageTask) + Send + Sync + 'static) -> Arc<dyn ImageLoader> {
        let (cancel, cancelled) = async_channel::unbounded();
        Arc::new(BookImageLoader { provider: self.provider.clone(), spawn: Arc::new(spawn), _cancel: cancel, cancelled })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use html::resources::{ImageService, InlineJobSpawner};
    use html_dom as dom_values;
    use html_pipeline::{DocumentFactory, ResourceContext};
    use html_resources::ImagePipeline;
    use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
    use std::collections::HashSet;
    use std::io::{Cursor, Write};
    use std::time::{Duration, Instant};

    #[test]
    fn epub_primary_language_uses_metadata_order_for_multilingual_books() {
        for languages in [vec![], vec!["sv"], vec!["fr", "en-US"], vec!["en-US", "fr"]] {
            let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
            let metadata = languages.iter().map(|language| format!("<dc:language>{language}</dc:language>")).collect::<String>();
            let package = format!(
                "<package xmlns:dc='http://purl.org/dc/elements/1.1/'><metadata>{metadata}</metadata><manifest><item id='chapter' href='chapter.xhtml' media-type='application/xhtml+xml'/></manifest><spine><itemref idref='chapter'/></spine></package>"
            );
            for (name, source) in [("META-INF/container.xml", "<container><rootfiles><rootfile full-path='book.opf'/></rootfiles></container>"), ("book.opf", package.as_str()), ("chapter.xhtml", "<html lang='sv'><body>Text</body></html>")]
            {
                archive.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
                archive.write_all(source.as_bytes()).unwrap();
            }
            let book = BookSource::from_reader(BookSourceFormat::Epub, archive.finish().unwrap()).unwrap();
            assert_eq!(book.provider.primary_language().as_deref(), languages.first().copied());
            assert!(book.provider.read_string("chapter.xhtml").unwrap().contains("lang='sv'"), "publication fallback must not rewrite explicit content language");
        }
    }

    #[test]
    fn epub_publication_fonts_load_on_demand_without_eager_text_reads() {
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        for (name, bytes) in [
            ("META-INF/container.xml", r#"<container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#),
            (
                "OEBPS/content.opf",
                r#"<package><manifest><item id="chapter" href="chapter.xhtml" media-type="application/xhtml+xml"/><item id="font" href="book.ttf" media-type="font/ttf"/></manifest><spine><itemref idref="chapter"/></spine></package>"#,
            ),
            ("OEBPS/chapter.xhtml", "<html><body>Mixed Latin and CJK</body></html>"),
            ("OEBPS/book.ttf", "deferred publication font bytes"),
        ] {
            archive.start_file(name, options).unwrap();
            archive.write_all(bytes.as_bytes()).unwrap();
        }
        let book = BookSource::from_reader(BookSourceFormat::Epub, archive.finish().unwrap()).unwrap();
        assert_eq!(book.provider.read_bytes("OEBPS/book.ttf").unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(block_on(book.provider.read_bytes_async("OEBPS/book.ttf")).unwrap(), b"deferred publication font bytes");
        assert_eq!(book.provider.read_bytes("OEBPS/book.ttf").unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn epub_adapter_resolves_inline_svg_image_resources() {
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        archive.start_file("mimetype", stored).unwrap();
        archive.write_all(b"application/epub+zip").unwrap();
        archive.start_file("META-INF/container.xml", stored).unwrap();
        archive.write_all(br#"<container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#).unwrap();
        archive.start_file("OEBPS/content.opf", stored).unwrap();
        archive
            .write_all(br#"<package><manifest><item id="cover" href="Text/titlepage.xhtml" media-type="application/xhtml+xml"/><item id="image" href="Images/cover.jpeg" media-type="image/jpeg"/></manifest><spine><itemref idref="cover"/></spine></package>"#)
            .unwrap();
        archive.start_file("OEBPS/Text/titlepage.xhtml", stored).unwrap();
        archive
            .write_all(br#"<html xmlns="http://www.w3.org/1999/xhtml"><body><svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 1 1"><image width="1" height="1" xlink:href="../Images/cover.jpeg"/></svg></body></html>"#)
            .unwrap();
        archive.start_file("OEBPS/Images/cover.jpeg", stored).unwrap();
        archive.write_all(&[0xff, 0xd8, 0xff, 0xd9]).unwrap();

        let book = BookSource::from_reader(BookSourceFormat::Epub, archive.finish().unwrap()).unwrap();
        let provider = book.provider.clone();
        let document_uri = "OEBPS/Text/titlepage.xhtml";
        assert_eq!(provider.metadata(document_uri).unwrap().media_type.as_deref(), Some("application/xhtml+xml"));
        let source = provider.read_string(document_uri).unwrap();
        assert!(source.contains(r#"xlink:href="../Images/cover.jpeg""#), "adapter must return unmodified book bytes");

        let mut factory = DocumentFactory::new();
        let document = factory.with_resources(ResourceContext::new(provider.as_ref(), document_uri)).parse_to_dom(&source);
        let (image_idx, image) = document.images().iter().enumerate().find(|(_, image)| matches!(&image.source, html_dom::ImageSource::InlineSvg { .. })).expect("inline SVG image resource");
        assert!(matches!(&image.source, html_dom::ImageSource::InlineSvg { base_uri, .. } if base_uri == document_uri));

        let loader = book.image_loader(|task| {
            std::thread::spawn(move || block_on(task));
        });
        let service = ImageService::with_loader(loader, Arc::new(InlineJobSpawner), ImageService::DEFAULT_BYTE_BUDGET);
        let mut pipeline = ImagePipeline::with_service(service);
        let image = dom_values::image_id_new(image_idx as u32);
        pipeline.ensure_window(document.images(), &HashSet::from([image]));
        let deadline = Instant::now() + Duration::from_secs(2);
        while image_resources::decoded_images_get(pipeline.decoded_images(), image).is_none() && Instant::now() < deadline {
            pipeline.poll(document.images());
            std::thread::yield_now();
        }
        let html_resources::DecodedImage::Svg { bytes, .. } = image_resources::decoded_images_get(pipeline.decoded_images(), image).expect("decoded inline SVG") else { panic!("inline SVG must remain a vector resource") };
        let svg = std::str::from_utf8(bytes).expect("hydrated SVG remains UTF-8");
        assert!(svg.contains(r#"xlink:href="data:image/jpeg;base64,/9j/2Q==""#));
    }

    #[test]
    fn epub_adapter_exposes_xhtml_manifest_type_for_html_named_chapter() {
        use html_pipeline::MarkupSyntax;
        use html_pipeline::markup_syntax_for_resource;
        use html_pipeline::parse_document;

        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        for (name, bytes) in [
            ("META-INF/container.xml", r#"<container><rootfiles><rootfile full-path="OEBPS/content.opf"/></rootfiles></container>"#),
            ("OEBPS/content.opf", r#"<package><manifest><item id="chapter" href="chapter.html" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="chapter"/></spine></package>"#),
            ("OEBPS/chapter.html", r#"<html xmlns="http://www.w3.org/1999/xhtml"><body><p><a id="page1"/>Text</p></body></html>"#),
        ] {
            archive.start_file(name, options).unwrap();
            archive.write_all(bytes.as_bytes()).unwrap();
        }
        let book = BookSource::from_reader(BookSourceFormat::Epub, archive.finish().unwrap()).unwrap();
        let uri = &book.document_uris()[0];
        assert_eq!(uri, "OEBPS/chapter.html");
        assert_eq!(book.provider.clone().metadata(uri).unwrap().media_type.as_deref(), Some("application/xhtml+xml"));
        let syntax = markup_syntax_for_resource(book.provider.as_ref(), uri);
        assert_eq!(syntax, MarkupSyntax::Xhtml);
        parse_document(&book.provider.read_string(uri).unwrap(), syntax).unwrap();
    }

    #[test]
    fn epub_adapter_recovers_html_markup_declared_as_xhtml() {
        use html_pipeline::MarkupSyntax;
        use html_pipeline::markup_syntax_for_resource;
        use html_pipeline::parse_document;

        let cover = r#"<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Romeo y Julieta</title><link rel="stylesheet" href="style.css"></head><body><img src="cover.png"><p>Romeo<br>Julieta &amp; friends</p></body></html>"#;
        for name in ["cover.html", "cover.xhtml"] {
            let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
            let package = format!("<package><manifest><item id='cover' href='{name}' media-type='application/xhtml+xml'/></manifest><spine><itemref idref='cover'/></spine></package>");
            for (uri, source) in [("META-INF/container.xml", "<container><rootfiles><rootfile full-path='book.opf'/></rootfiles></container>"), ("book.opf", package.as_str()), (name, cover)] {
                archive.start_file(uri, zip::write::SimpleFileOptions::default()).unwrap();
                archive.write_all(source.as_bytes()).unwrap();
            }
            let book = BookSource::from_reader(BookSourceFormat::Epub, archive.finish().unwrap()).unwrap();
            let provider = book.provider.as_ref();
            // Rendering and search use the same recovery while retaining the manifest type.
            for _ in 0..2 {
                assert_eq!(provider.metadata(name).unwrap().media_type.as_deref(), Some("application/xhtml+xml"));
                let syntax = markup_syntax_for_resource(provider, name);
                assert_eq!(syntax, MarkupSyntax::Xhtml);
                let parsed = parse_document(cover, syntax).unwrap();
                assert_eq!(parsed.title().as_deref(), Some("Romeo y Julieta"));
                assert_eq!(parsed.into_dom_checked().unwrap().images().len(), 1);
                let text = html::search::SearchIndex::load(provider, name).unwrap();
                assert!(text.text().contains("Julieta & friends"));
                assert_eq!(provider.read_string(name).unwrap(), cover, "recovery must preserve publication bytes");
            }
        }
    }
    #[test]
    fn fb2_adapter_loads_embedded_images_through_the_html_pipeline() {
        let mut png = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(RgbImage::from_pixel(2, 3, Rgb([20, 100, 180]))).write_to(&mut png, ImageFormat::Png).unwrap();
        let xml = format!(
            r##"<FictionBook xmlns="http://www.gribuser.ru/xml/fictionbook/2.0" xmlns:l="http://www.w3.org/1999/xlink"><description><title-info><book-title>Test book</book-title></title-info></description><body><section><title><p>Chapter</p></title><p>Reading text.</p><image l:href="#picture"/></section></body><binary id="picture" content-type="image/png">{}</binary></FictionBook>"##,
            STANDARD.encode(png.into_inner())
        );
        let book = BookSource::from_reader(BookSourceFormat::Fb2, Cursor::new(xml.into_bytes())).unwrap();
        let uri = &book.document_uris()[0];
        let source = String::from_utf8(book.provider.read_bytes(uri).unwrap()).unwrap();
        let mut factory = DocumentFactory::new();
        let document = factory.with_resources(ResourceContext::new(book.provider.as_ref(), uri)).parse_to_dom(&source);
        assert_eq!(document.images().len(), 1);
        let loader = book.image_loader(|task| {
            std::thread::spawn(move || block_on(task));
        });
        let service = ImageService::with_loader(loader, Arc::new(InlineJobSpawner), ImageService::DEFAULT_BYTE_BUDGET);
        let mut pipeline = ImagePipeline::with_service(service);
        let image = dom_values::image_id_new(0);
        pipeline.ensure_window(document.images(), &HashSet::from([image]));
        let deadline = Instant::now() + Duration::from_secs(2);
        while image_resources::decoded_images_get(pipeline.decoded_images(), image).is_none() && Instant::now() < deadline {
            pipeline.poll(document.images());
            std::thread::yield_now();
        }
        assert_eq!(image_resources::decoded_image_dimensions(&image_resources::decoded_images_get(pipeline.decoded_images(), image).expect("FB2 image must load through the real HTML resource pipeline")), (2, 3));
    }
}
