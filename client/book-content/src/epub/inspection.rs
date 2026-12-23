//! Synchronous archive access for scanning, import, and thumbnail extraction.
//! Interactive readers use async entry reads and immutable manifest metadata.

use super::*;
use crate::source::Source;
use crate::toc::root_href;
use futures_lite::future::block_on;
use quick_xml::events::Event;
use std::collections::HashSet;
use std::sync::Arc;

/// Sequential EPUB scanning, import, and cover extraction with one owned cursor.
pub(crate) struct EpubSession {
    pub(super) archive: ArchiveReader,
    pub(crate) package: Arc<EpubPackage>,
    toc_cache: Option<Option<Vec<BookTocEntry>>>,
    navigation_complete: bool,
}
impl EpubSession {
    pub(crate) async fn open(source: Source) -> io::Result<Self> {
        let mut archive = ArchiveReader::open(source).await?;
        let package = Arc::new(EpubPackage::open(&mut archive).await?);
        if package.document_uris()?.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "EPUB book contains no readable documents"));
        }
        Ok(Self { archive, package, toc_cache: None, navigation_complete: true })
    }

    pub(crate) fn navigation_complete(&self) -> bool {
        self.navigation_complete
    }

    pub(crate) async fn into_provider(self) -> io::Result<EpubProvider> {
        Ok(EpubProvider { archive: self.archive.into_archive().await?, package: self.package })
    }
    pub(crate) fn read_bytes_bounded_async<'a>(&'a mut self, uri: &'a str, limit: u64) -> impl Future<Output = io::Result<Vec<u8>>> + 'a {
        self.archive.read(uri, limit)
    }

    /// Extract bibliographic metadata for scanning and import. Reader opening
    /// uses the manifest and spine without running this inspection stage.
    pub(crate) fn metadata(&mut self) -> io::Result<DeclaredMetadata> {
        let mut metadata = parse_opf_metadata(&self.package.document);
        metadata.source_path = Some(self.package.opf_path.clone());
        add_metadata_isbns(&mut metadata, self.ncx_property_values());
        Ok(metadata)
    }

    fn ncx_property_values(&mut self) -> Vec<String> {
        if let Some(href) = self.package.manifest.ncx_href.clone() {
            let path = resolve_resource_href(&self.package.opf_path, &href);
            if let Ok(bytes) = block_on(self.archive.read_prefix(&path, 65_536)) {
                let ncx = xml::parse_lenient(&String::from_utf8_lossy(&bytes));
                return ncx.descendants().find(|node| node.name == "head").map(metadata_block_values).unwrap_or_default();
            }
        }
        Vec::new()
    }

    /// Resolves package-declared and cover-named artwork. Callers apply their
    /// own geometry checks before considering reading-order image fallbacks.
    pub(crate) fn declared_cover_image_path(&mut self) -> io::Result<Option<String>> {
        let href = self.find_declared_cover_href();
        Ok(self.resolve_cover_path(href))
    }

    fn resolve_cover_path(&self, href: Option<String>) -> Option<String> {
        let href = href?;
        let direct = normalize_epub_path(&href);
        Some(if self.package.exists(&direct) { direct } else { resolve_resource_href(&self.package.opf_path, &href) })
    }

    /// Returns image resources in reading order for cover fallback heuristics.
    /// Images referenced by spine documents come first, in DOM order, followed
    /// by any remaining manifest images in package order.
    pub(crate) fn image_paths_in_reading_order(&mut self) -> io::Result<Vec<String>> {
        let package = self.package.clone();
        let manifest = &package.manifest;
        let mut paths = Vec::new();
        let mut seen = HashSet::new();

        for idref in &manifest.spine {
            let Some(item) = manifest.items.iter().find(|item| &item.id == idref) else { continue };
            if !is_manifest_item_html(item) {
                if is_manifest_item_image(item) {
                    let path = resolve_resource_href(&self.package.opf_path, &item.href);
                    if seen.insert(path.clone()) {
                        paths.push(path);
                    }
                }
                continue;
            }
            let document_path = resolve_resource_href(&self.package.opf_path, &item.href);
            let document = match self.read_entry_string(&document_path) {
                Ok(document) => document,
                Err(_) => continue,
            };
            for href in parse_image_hrefs_from_html(&document) {
                let path = resolve_toc_href(&document_path, &href);
                if seen.insert(path.clone()) {
                    paths.push(path);
                }
            }
        }

        for item in &manifest.items {
            if !is_manifest_item_image(item) {
                continue;
            }
            let path = resolve_resource_href(&self.package.opf_path, &item.href);
            if seen.insert(path.clone()) {
                paths.push(path);
            }
        }
        Ok(paths)
    }

    pub(crate) fn read_document_prefix<'a>(&'a mut self, uri: &'a str, max_bytes: u64) -> impl Future<Output = io::Result<Vec<u8>>> + 'a {
        self.archive.read_prefix(uri, max_bytes)
    }

    pub(crate) async fn toc(&mut self) -> io::Result<Option<Vec<BookTocEntry>>> {
        if let Some(toc) = &self.toc_cache {
            return Ok(toc.clone());
        }
        let toc = self.read_toc().await?;
        self.toc_cache = Some(toc.clone());
        Ok(toc)
    }

    async fn read_toc(&mut self) -> io::Result<Option<Vec<BookTocEntry>>> {
        let package = self.package.clone();
        let manifest = &package.manifest;

        if let Some(ref nav_href) = manifest.nav_href {
            let nav_path = resolve_resource_href(&self.package.opf_path, nav_href);
            match self.archive.read(&nav_path, MAX_MARKUP_RESOURCE_BYTES).await {
                Ok(nav_bytes) => {
                    if let Some(mut entries) = EpubPackage::parse_nav_toc(&String::from_utf8_lossy(&nav_bytes)) {
                        resolve_toc_links(&nav_path, &mut entries);
                        return Ok(Some(entries));
                    }
                }
                Err(_) => self.navigation_complete = false,
            }
        }

        if let Some(ref ncx_href) = manifest.ncx_href {
            let ncx_path = resolve_resource_href(&self.package.opf_path, ncx_href);
            match self.archive.read(&ncx_path, MAX_MARKUP_RESOURCE_BYTES).await {
                Ok(ncx_bytes) => {
                    if let Some(mut entries) = EpubPackage::parse_ncx_toc(&String::from_utf8_lossy(&ncx_bytes)) {
                        resolve_toc_links(&ncx_path, &mut entries);
                        return Ok(Some(entries));
                    }
                }
                Err(_) => self.navigation_complete = false,
            }
        }

        Ok(None)
    }

    fn read_entry_string(&mut self, name: &str) -> io::Result<String> {
        let bytes = block_on(self.archive.read(name, MAX_MARKUP_RESOURCE_BYTES))?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn find_declared_cover_href(&mut self) -> Option<String> {
        let package = self.package.clone();
        let manifest = &package.manifest;

        // Look for cover-image property
        for item in &manifest.items {
            if let Some(ref props) = item.properties
                && props.contains("cover-image")
            {
                return Some(item.href.clone());
            }
        }

        // Try to find cover by metadata tag in OPF.
        let metadata = package.document.descendants().find(|node| node.name == "metadata");
        if let Some(cover_id) = metadata.and_then(|metadata| metadata.descendants().find(|node| node.name == "meta" && node.attr("name") == Some("cover"))).and_then(|meta| meta.attr("content")) {
            for item in &manifest.items {
                if item.id == cover_id {
                    if is_manifest_item_html(item)
                        && let Some(found) = self.find_cover_from_html(&item.href)
                    {
                        return Some(found);
                    }
                    return Some(item.href.clone());
                }
            }
        }

        // EPUB2 guide reference can point to either image or cover XHTML.
        let guide = package.document.descendants().find(|node| node.name == "guide");
        if let Some(guide_href) = guide.and_then(|guide| guide.descendants().find(|node| node.name == "reference" && node.attr("type").is_some_and(|kind| kind.eq_ignore_ascii_case("cover")))).and_then(|reference| reference.attr("href")) {
            if let Some(found) = self.find_cover_from_html(guide_href) {
                return Some(found);
            }
            if let Some(item) = self.find_manifest_item_by_href(guide_href)
                && is_manifest_item_image(item)
            {
                return Some(item.href.clone());
            }
            return Some(guide_href.to_owned());
        }

        // Fallback: try parsing likely cover HTML pages.
        for item in &manifest.items {
            let lower_href = item.href.to_ascii_lowercase();
            let lower_id = item.id.to_ascii_lowercase();
            if (lower_href.contains("cover") || lower_id.contains("cover"))
                && is_manifest_item_html(item)
                && let Some(found) = self.find_cover_from_html(&item.href)
            {
                return Some(found);
            }
        }

        // Final fallback: find image item by cover-like name.
        for item in &manifest.items {
            let lower_href = item.href.to_ascii_lowercase();
            let lower_id = item.id.to_ascii_lowercase();
            if (lower_href.contains("cover") || lower_id.contains("cover")) && is_manifest_item_image(item) {
                return Some(item.href.clone());
            }
        }

        None
    }

    fn find_cover_from_html(&mut self, html_href: &str) -> Option<String> {
        let html_href = html_href.split('#').next().unwrap_or(html_href);
        let html_href = html_href.split('?').next().unwrap_or(html_href);
        let html_path = resolve_resource_href(&self.package.opf_path, html_href);
        let html = self.read_entry_string(&html_path).ok()?;
        let image_href = parse_first_image_href_from_html(&html)?;
        Some(resolve_toc_href(&html_path, &image_href))
    }

    fn find_manifest_item_by_href(&self, href: &str) -> Option<&ManifestItem> {
        let target = resolve_resource_href(&self.package.opf_path, href);
        self.package.manifest.items.iter().find(|item| {
            let item_path = resolve_resource_href(&self.package.opf_path, &item.href);
            item_path == target
        })
    }
}

fn infer_identifier_scheme(value: &str) -> Scheme {
    let value = value.trim().to_ascii_lowercase();
    let compact = value.chars().filter(|character| !character.is_ascii_whitespace() && *character != '-').collect::<String>();
    let looks_like_bare_isbn = (compact.len() == 13 && compact.bytes().all(|byte| byte.is_ascii_digit()))
        || (compact.len() == 10 && compact.bytes().take(9).all(|byte| byte.is_ascii_digit()) && (compact.as_bytes()[9].is_ascii_digit() || compact.as_bytes()[9] == b'x'));
    if value.starts_with("urn:isbn:") || value.starts_with("isbn:") || looks_like_bare_isbn {
        Scheme::Isbn
    } else if value.starts_with("urn:uuid:") || value.starts_with("uuid:") {
        Scheme::Uuid
    } else if value.starts_with("urn:asin:") || value.starts_with("asin:") {
        Scheme::Asin
    } else if value.starts_with("doi:") || value.starts_with("https://doi.org/") || value.starts_with("http://dx.doi.org/") {
        Scheme::Doi
    } else if value.starts_with("urn:issn:") || value.starts_with("issn:") {
        Scheme::Issn
    } else if value.starts_with("oclc:") || value.starts_with("urn:oclc:") {
        Scheme::Oclc
    } else if value.starts_with("lccn:") || value.starts_with("urn:lccn:") {
        Scheme::Lccn
    } else if value.starts_with("calibre:") || value.starts_with("urn:calibre:") {
        Scheme::Calibre
    } else {
        Scheme::Unspecified
    }
}

fn identifier_scheme_from_type(identifier_type: &MetadataIdentifierType) -> Option<Scheme> {
    let type_scheme = identifier_type.scheme.as_deref().unwrap_or_default().to_ascii_lowercase();
    if type_scheme.contains("onix") && type_scheme.contains("codelist5") {
        return match identifier_type.value.trim() {
            "02" | "15" | "24" => Some(Scheme::Isbn),
            "06" => Some(Scheme::Doi),
            "13" => Some(Scheme::Lccn),
            "23" => Some(Scheme::Oclc),
            _ => None,
        };
    }
    let parsed = Scheme::from_label(Some(&identifier_type.value));
    (!matches!(parsed, Scheme::Unspecified | Scheme::Other(_))).then_some(parsed)
}

/// Reads the first `<metadata>` element, which precedes any EPUB 3 collection
/// metadata. Nested legacy wrappers such as OEB `<dc-metadata>` are included.
pub(super) fn parse_opf_metadata(document: &Node) -> DeclaredMetadata {
    let mut metadata = DeclaredMetadata::default();
    // OEB 1 packages capitalise Dublin Core elements (`dc:Creator`).
    let Some(block) = document.descendants().find(|node| node.name.eq_ignore_ascii_case("metadata")) else { return metadata };
    let mut parsed_identifiers = Vec::<(Option<String>, MetadataIdentifier)>::new();
    let mut identifier_type_refinements = Vec::<(String, MetadataIdentifierType)>::new();
    // Each credit with whether it is a `dc:creator` rather than a `dc:contributor`.
    let mut credits = Vec::<(bool, MetadataCredit)>::new();

    for node in block.descendants() {
        let attr = |name| node.attr(name).map(str::to_owned);
        let text = node.text();
        let text = text.trim();
        let element = node.name.to_ascii_lowercase();
        match element.as_str() {
            "meta" => {
                // EPUB 3 refinements carry text; EPUB 2 metas use name/content.
                let Some(property) = node.attr("property").or_else(|| node.attr("name")) else { continue };
                let value = if text.is_empty() { node.attr("content").unwrap_or_default().trim() } else { text };
                if value.is_empty() {
                    continue;
                }
                if property.rsplit(':').next() == Some("identifier-type") {
                    if let Some(target) = node.attr("refines").and_then(|target| target.strip_prefix('#')) {
                        identifier_type_refinements.push((target.to_owned(), MetadataIdentifierType { value: value.to_owned(), scheme: attr("scheme") }));
                    }
                } else {
                    metadata.properties.push(MetadataProperty { id: attr("id"), property: property.to_owned(), value: value.to_owned(), refines: attr("refines"), scheme: attr("scheme"), language: attr("lang") });
                }
            }
            _ if text.is_empty() => {}
            "title" if metadata.title.is_empty() => metadata.title = text.to_owned(),
            "title" => metadata.alternate_titles.push(MetadataTitle { id: attr("id"), value: text.to_owned(), title_type: None, sort_as: None }),
            "identifier" => {
                let scheme = match Scheme::from_label(node.attr("scheme")) {
                    Scheme::Unspecified => infer_identifier_scheme(text),
                    scheme => scheme,
                };
                parsed_identifiers.push((attr("id"), MetadataIdentifier { value: text.to_owned(), scheme, identifier_types: Vec::new() }));
            }
            "creator" | "contributor" => {
                let roles = node.attr("role").filter(|role| !role.trim().is_empty()).map(CreatorRole::new).into_iter().collect();
                credits.push((element == "creator", MetadataCredit { id: attr("id"), name: text.to_owned(), file_as: attr("file-as"), roles }));
            }
            "description" if metadata.description.is_empty() => metadata.description = text.to_owned(),
            "publisher" => metadata.publishers.push(text.to_owned()),
            "language" => metadata.languages.push(text.to_owned()),
            "date" => metadata.dates.push(MetadataDate { source: "epub:package:date".to_owned(), id: attr("id"), value: text.to_owned(), event: attr("event") }),
            "subject" => {
                let authority = attr("scheme");
                let code = authority.as_deref().filter(|authority| authority.eq_ignore_ascii_case("bisac")).filter(|_| looks_like_bisac_code(text)).map(|_| text.to_ascii_uppercase());
                metadata.subjects.push(MetadataSubject { id: attr("id"), value: text.to_owned(), source: "dc:subject".to_owned(), authority, code });
            }
            "rights" => metadata.rights.push(text.to_owned()),
            "source" => metadata.sources.push(text.to_owned()),
            "type" => metadata.types.push(text.to_owned()),
            "format" => metadata.formats.push(text.to_owned()),
            "relation" => metadata.relations.push(text.to_owned()),
            "coverage" => metadata.coverage.push(text.to_owned()),
            _ => {}
        }
    }

    for (source_id, mut identifier) in parsed_identifiers {
        if let Some(source_id) = source_id {
            identifier.identifier_types.extend(identifier_type_refinements.iter().filter(|(target, _)| target == &source_id).map(|(_, identifier_type)| identifier_type.clone()));
        }
        if matches!(identifier.scheme, Scheme::Unspecified)
            && let Some(scheme) = identifier.identifier_types.iter().find_map(identifier_scheme_from_type)
        {
            identifier.scheme = scheme;
        }
        // A checksum-valid whole value outranks the producer's scheme,
        // including EPUB 3 identifier-type refinements.
        if let Some(isbn) = book_model::from_metadata_value(&identifier.value) {
            identifier.value = isbn;
            identifier.scheme = Scheme::Isbn;
        } else if matches!(identifier.scheme, Scheme::Isbn) {
            identifier.scheme = Scheme::Unspecified;
        }
        metadata.identifiers.push(identifier);
    }

    // A credit may carry several roles, e.g. author and annotator; keep each.
    for property in &metadata.properties {
        if property.property.rsplit(':').next() != Some("role") {
            continue;
        }
        let Some(target) = property.refines.as_deref().and_then(|target| target.strip_prefix('#')) else {
            continue;
        };
        if let Some((_, credit)) = credits.iter_mut().find(|(_, credit)| credit.id.as_deref() == Some(target)) {
            credit.roles.push(CreatorRole::new(&property.value));
        }
    }
    // A `dc:creator` that states no role is the publication's author.
    metadata.credits = credits
        .into_iter()
        .map(|(creator, mut credit)| {
            if creator && credit.roles.is_empty() {
                credit.roles.push(CreatorRole::author());
            }
            credit
        })
        .collect();

    let refinement = |id: &Option<String>, property_name: &str| {
        let target = id.as_deref().map(|id| format!("#{id}"));
        metadata.properties.iter().find(|property| property.refines == target && property.property.rsplit(':').next() == Some(property_name)).map(|property| property.value.clone())
    };
    for title in &mut metadata.alternate_titles {
        title.title_type = refinement(&title.id, "title-type");
        title.sort_as = refinement(&title.id, "file-as");
    }
    for subject in &mut metadata.subjects {
        subject.authority = refinement(&subject.id, "authority").or_else(|| subject.authority.take());
        subject.code = refinement(&subject.id, "term").or_else(|| subject.code.take());
        if subject.code.is_none() && subject.authority.as_deref().is_some_and(|authority| authority.eq_ignore_ascii_case("bisac")) && looks_like_bisac_code(&subject.value) {
            subject.code = Some(subject.value.trim().to_ascii_uppercase());
        }
    }

    let property_subjects = metadata.properties.iter().flat_map(subjects_from_property).collect::<Vec<_>>();
    metadata.subjects.extend(property_subjects);

    add_metadata_isbns(&mut metadata, metadata_block_values(block));
    metadata
}

fn add_metadata_isbns(metadata: &mut DeclaredMetadata, values: impl IntoIterator<Item = String>) {
    for value in values {
        let Some(isbn) = book_model::from_metadata_value(&value) else { continue };
        if metadata.identifiers.iter().any(|id| matches!(id.scheme, Scheme::Isbn) && book_model::from_metadata_value(&id.value).as_ref() == Some(&isbn)) {
            continue;
        }
        metadata.identifiers.push(MetadataIdentifier { value: isbn, scheme: Scheme::Isbn, identifier_types: Vec::new() });
    }
}

fn looks_like_bisac_code(value: &str) -> bool {
    let value = value.trim().as_bytes();
    value.len() == 9 && value[..3].iter().all(u8::is_ascii_alphabetic) && value[3..].iter().all(u8::is_ascii_digit)
}

fn subjects_from_property(property: &MetadataProperty) -> Vec<MetadataSubject> {
    let local_name = property.property.rsplit(':').next().unwrap_or(&property.property);
    if property.property.eq_ignore_ascii_case("calibre:user_metadata") {
        return calibre_user_metadata_subjects(&property.property, &property.value);
    }
    if !matches_subject_property(local_name) {
        return Vec::new();
    }
    if local_name.eq_ignore_ascii_case("subject") {
        return subject_values(&property.property, &serde_json::Value::String(property.value.clone()));
    }
    match serde_json::from_str::<serde_json::Value>(&property.value) {
        Ok(serde_json::Value::Object(object)) => object.get("#value#").map(|value| subject_values(&property.property, value)).unwrap_or_default(),
        Ok(value @ serde_json::Value::Array(_)) | Ok(value @ serde_json::Value::String(_)) => subject_values(&property.property, &value),
        _ => subject_values(&property.property, &serde_json::Value::String(property.value.clone())),
    }
}

fn calibre_user_metadata_subjects(source: &str, raw: &str) -> Vec<MetadataSubject> {
    let Ok(serde_json::Value::Object(properties)) = serde_json::from_str(raw) else { return Vec::new() };
    let mut subjects = Vec::new();
    for (key, value) in properties {
        let serde_json::Value::Object(property) = value else { continue };
        let identity = format!("{} {} {}", key, property.get("name").and_then(serde_json::Value::as_str).unwrap_or_default(), property.get("label").and_then(serde_json::Value::as_str).unwrap_or_default());
        if !identity.split(|character: char| !character.is_alphanumeric()).any(matches_subject_property) {
            continue;
        }
        if let Some(value) = property.get("#value#") {
            subjects.extend(subject_values(&format!("{source}/{key}"), value));
        }
    }
    subjects
}

fn matches_subject_property(value: &str) -> bool {
    value.eq_ignore_ascii_case("subject") || value.eq_ignore_ascii_case("genre") || value.eq_ignore_ascii_case("tag") || value.eq_ignore_ascii_case("tags")
}

fn subject_values(source: &str, value: &serde_json::Value) -> Vec<MetadataSubject> {
    match value {
        serde_json::Value::String(value) => {
            let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
            if value.is_empty() { Vec::new() } else { vec![MetadataSubject { id: None, value, source: source.to_owned(), authority: None, code: None }] }
        }
        serde_json::Value::Array(values) => values.iter().flat_map(|value| subject_values(source, value)).collect(),
        _ => Vec::new(),
    }
}

fn parse_first_image_href_from_html(html: &str) -> Option<String> {
    parse_image_hrefs_from_html(html).into_iter().next()
}

fn parse_image_hrefs_from_html(html: &str) -> Vec<String> {
    let mut reader = quick_xml::Reader::from_str(html);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut images = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let tag = e.name();
                if tag.as_ref().ends_with(b"img") {
                    if let Some(src) = read_xml_attr(e.attributes(), b"src") {
                        images.push(src);
                    }
                } else if tag.as_ref().ends_with(b"image")
                    && let Some(href) = read_xml_attr(e.attributes(), b"href").or_else(|| read_xml_attr(e.attributes(), b"xlink:href"))
                {
                    images.push(href);
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    images
}

fn is_manifest_item_html(item: &ManifestItem) -> bool {
    if let Some(media_type) = item.media_type.as_deref() {
        let media = media_type.to_ascii_lowercase();
        if media == "application/xhtml+xml" || media == "text/html" {
            return true;
        }
    }
    let href = item.href.to_ascii_lowercase();
    href.ends_with(".xhtml") || href.ends_with(".html") || href.ends_with(".htm")
}

fn is_manifest_item_image(item: &ManifestItem) -> bool {
    if let Some(media_type) = item.media_type.as_deref() {
        let media = media_type.to_ascii_lowercase();
        if media.starts_with("image/") {
            return true;
        }
    }
    let href = item.href.to_ascii_lowercase();
    href.ends_with(".jpg") || href.ends_with(".jpeg") || href.ends_with(".png") || href.ends_with(".webp") || href.ends_with(".gif")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opf_metadata_applies_epub3_role_refinements_and_keeps_untyped_contributors() {
        let metadata = parse_opf_metadata(&xml::parse_lenient(
            r##"<package xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:opf="http://www.idpf.org/2007/opf">
                <metadata>
                    <dc:title>Credits</dc:title>
                    <dc:creator id="translator">A Translator</dc:creator>
                    <meta refines="#translator" property="role" scheme="marc:relators">trl</meta>
                    <dc:creator opf:role="aut">An Author</dc:creator>
                    <dc:creator id="classic">A Classic Author</dc:creator>
                    <meta refines="#classic" property="role" scheme="marc:relators">ann</meta>
                    <meta refines="#classic" property="role" scheme="marc:relators">aut</meta>
                    <meta refines="#classic" property="role" scheme="marc:relators">dto</meta>
                    <dc:creator>A Plain Author</dc:creator>
                    <dc:contributor id="editor">An Editor</dc:contributor>
                    <meta refines="#editor" property="role" scheme="marc:relators" content="edt"/>
                    <dc:contributor>Untyped Credit</dc:contributor>
                    <dc:Creator>An OEB Author</dc:Creator>
                </metadata>
            </package>"##,
        ));

        assert_eq!(metadata.credits[0].id.as_deref(), Some("translator"));
        let roles = metadata.credits.iter().map(|credit| credit.roles.iter().map(CreatorRole::as_str).collect::<Vec<_>>()).collect::<Vec<_>>();
        // A role-less creator defaults to author only after refinements apply.
        assert_eq!(roles, [vec!["trl"], vec!["aut"], vec!["ann", "aut", "dto"], vec!["aut"], vec!["edt"], vec![], vec!["aut"]]);
        assert_eq!(metadata.credits[6].name, "An OEB Author");
    }
}

/// Whole attribute values and element texts below `block`, so a valid
/// substring in a larger value cannot masquerade as a complete ISBN.
fn metadata_block_values(block: &Node) -> Vec<String> {
    fn collect(node: &Node, values: &mut Vec<String>) {
        for child in node.children() {
            values.extend(child.attrs.values().cloned());
            collect(child, values);
            values.push(child.text());
        }
    }
    let mut values = Vec::new();
    collect(block, &mut values);
    values
}

#[cfg(test)]
mod bibliographic_property_tests {
    use super::*;
    #[test]
    fn scans_values_not_digit_fragments_and_stops_at_head_end() {
        let ncx = xml::parse_lenient(r#"<ncx><head><meta name="dtb:uid" content="978-1-934356-55-5"/><meta name="other">prefix<![CDATA[9781934356555]]>suffix</meta></head><navMap><meta content="9780191507052"/></navMap></ncx>"#);
        let values = metadata_block_values(ncx.descendants().find(|node| node.name == "head").unwrap());
        assert!(values.iter().any(|v| v == "978-1-934356-55-5"));
        assert!(values.iter().any(|v| v == "prefix9781934356555suffix"));
        assert!(!values.iter().any(|v| v == "9781934356555" || v == "9780191507052"));
    }
}

#[cfg(test)]
mod mislabeled_isbn_tests {
    use super::*;
    #[test]
    fn whole_values_override_schemes_and_include_arbitrary_properties() {
        let metadata = parse_opf_metadata(&xml::parse_lenient(
            r#"<package><metadata>
          <identifier scheme="ASIN">978-1-934356-55-5</identifier>
          <identifier scheme="ASIN">B005E835K0</identifier>
          <meta name="unknown" content="9780191507052"/>
          <source>9780191085048</source>
          <meta name="uuid" content="7872d3e9-8394-4530-8a39-773505e19c9b"/>
          <meta name="cover" content="9780199588503.jpg"/>
          <identifier scheme="ISBN">0000000000</identifier>
        </metadata></package>"#,
        ));
        let isbns: Vec<_> = metadata.identifiers.iter().filter(|id| matches!(id.scheme, Scheme::Isbn)).map(|id| id.value.as_str()).collect();
        assert_eq!(isbns, ["9781934356555", "9780191507052", "9780191085048"]);
        assert!(metadata.identifiers.iter().any(|id| id.value == "B005E835K0" && matches!(id.scheme, Scheme::Asin)));
    }
}

impl EpubPackage {
    fn parse_nav_toc(nav_xml: &str) -> Option<Vec<BookTocEntry>> {
        let html = scraper::Html::parse_document(nav_xml);
        let toc = html
            .root_element()
            .descendants()
            .filter_map(scraper::ElementRef::wrap)
            .filter(|element| element.value().name() == "nav")
            .find(|element| element.value().attr("epub:type").or_else(|| element.value().attr("type")).is_some_and(|kind| kind.split_whitespace().any(|kind| kind == "toc")))?;
        let entries = crate::toc::html_entries(toc, |element| element.value().attr("href").map(str::to_owned));
        (!entries.is_empty()).then_some(entries)
    }

    fn parse_ncx_toc(ncx_xml: &str) -> Option<Vec<BookTocEntry>> {
        fn entries(parent: &Node) -> Vec<BookTocEntry> {
            parent
                .children()
                .filter(|node| node.name == "navPoint")
                .map(|point| BookTocEntry {
                    title: point.child("navLabel").and_then(|label| label.child("text")).map(|text| text.text().trim().to_owned()).unwrap_or_default(),
                    target: point.child("content").and_then(|content| content.attr("src")).unwrap_or_default().into(),
                    children: entries(point),
                })
                .collect()
        }
        let ncx = xml::parse_lenient(ncx_xml);
        let root = entries(ncx.descendants().find(|node| node.name == "navMap")?);
        (!root.is_empty()).then_some(root)
    }
}

fn resolve_toc_links(base_path: &str, entries: &mut [BookTocEntry]) {
    for entry in entries {
        if let Some(href) = entry.target.document() { entry.target = root_href(resolve_toc_href(base_path, href)).into(); }
        resolve_toc_links(base_path, &mut entry.children);
    }
}

fn resolve_toc_href(base_path: &str, href: &str) -> String {
    if href.is_empty() {
        return href.to_string();
    }
    if href.starts_with("http:") || href.starts_with("https:") {
        return href.to_string();
    }
    let (path_part, fragment) = href.split_once('#').unwrap_or((href, ""));
    let path_part = path_part.trim();
    let resolved_path = if path_part.is_empty() {
        base_path.to_string()
    } else if !is_container_resource(path_part) {
        return href.to_string();
    } else {
        resolve_resource_href(base_path, path_part)
    };
    if fragment.is_empty() { resolved_path } else { format!("{}#{}", resolved_path, fragment) }
}
