//! Declared bibliographic fields shared by every container parser.

pub(crate) use book_model::Scheme;

/// Role evidence extracted from a book format.
///
/// This layer deliberately does not interpret roles. The application import
/// boundary converts this evidence once into a canonical MARC relator code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatorRole(String);

impl CreatorRole {
    pub fn new(value: impl AsRef<str>) -> Self {
        Self(value.as_ref().trim().to_owned())
    }

    pub fn author() -> Self {
        Self("aut".to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetadataIdentifier {
    pub value: String,
    pub scheme: Scheme,
    /// Raw identifier `identifier-type` refinement. Keeping this evidence avoids
    /// losing proprietary or future identifier systems that Bokheim does not
    /// yet understand.
    pub identifier_types: Vec<MetadataIdentifierType>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetadataIdentifierType {
    pub value: String,
    pub scheme: Option<String>,
}

#[derive(Clone, Debug)]
pub struct MetadataCredit {
    pub id: Option<String>,
    pub name: String,            // Display name (from text content)
    pub file_as: Option<String>, // Sort name (from opf:file-as)
    /// Every role the format states, in order; empty when it states none.
    pub roles: Vec<CreatorRole>,
}

impl MetadataCredit {
    pub fn author(name: String) -> Self {
        Self { id: None, name, file_as: None, roles: vec![CreatorRole::author()] }
    }

    pub fn unstated(name: String) -> Self {
        Self { id: None, name, file_as: None, roles: Vec::new() }
    }
}

#[derive(Clone, Debug, Default)]
pub struct DeclaredMetadata {
    /// Container metadata location, when the format has a named document.
    pub source_path: Option<String>,
    pub title: String,
    pub alternate_titles: Vec<MetadataTitle>,
    pub identifiers: Vec<MetadataIdentifier>,
    /// Every credited person. Parsers state each format's roles, including
    /// its default for an author field; the import interprets them once.
    pub credits: Vec<MetadataCredit>,
    pub description: String,
    pub publishers: Vec<String>,
    pub languages: Vec<String>,
    pub dates: Vec<MetadataDate>,
    pub subjects: Vec<MetadataSubject>,
    pub rights: Vec<String>,
    pub sources: Vec<String>,
    pub types: Vec<String>,
    pub formats: Vec<String>,
    pub relations: Vec<String>,
    pub coverage: Vec<String>,
    pub properties: Vec<MetadataProperty>,
}

impl DeclaredMetadata {
    /// Refinements apply only to their collection, never to a title or credit.
    pub fn collections(&self) -> Vec<book_model::BookCollection> {
        let mut collections = Vec::new();
        for (index, property) in self.properties.iter().enumerate() {
            let position_key = match property.property.as_str() {
                "belongs-to-collection" => "group-position",
                "calibre:series" => "calibre:series_index",
                "comicinfo:Series" => "comicinfo:Number",
                "fb2:sequence:name" => "fb2:sequence:number",
                _ => continue,
            };
            let mut parsed = book_model::parse_collection_values(&[property.value.clone()], &format!("file:{}", property.property));
            let target = property.id.as_ref().map(|id| format!("#{id}"));
            let position = if position_key == "fb2:sequence:number" {
                self.properties.get(index + 1).filter(|candidate| candidate.property == position_key)
            } else {
                self.properties.iter().find(|candidate| candidate.property == position_key && (position_key != "group-position" || target.is_some() && candidate.refines == target))
            };
            if let Some(position) = position {
                for collection in &mut parsed {
                    collection.position = Some(position.value.clone());
                    collection.raw.push(position.value.clone());
                }
            }
            collections.extend(parsed);
        }
        book_model::merge_collections(collections)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetadataProperty {
    pub id: Option<String>,
    pub property: String,
    pub value: String,
    pub refines: Option<String>,
    pub scheme: Option<String>,
    pub language: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetadataDate {
    pub source: String,
    pub id: Option<String>,
    pub value: String,
    pub event: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetadataSubject {
    pub id: Option<String>,
    pub value: String,
    /// Exact metadata element or property that declared this value.
    pub source: String,
    pub authority: Option<String>,
    pub code: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetadataTitle {
    pub id: Option<String>,
    pub value: String,
    pub title_type: Option<String>,
    pub sort_as: Option<String>,
}
