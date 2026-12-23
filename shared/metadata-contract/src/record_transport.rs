//! Typed book-record transport shared by synchronization and enrichment.
use book_model::{BookCollection, BookDetails, BookMetadata, BookRecord, BookSubject, Contributor, ContributorId, Identifier, LanguageTag, MarcRelatorCode, Scheme, Scope};
use prost::Message;
use protobuf_wire::typed::encoding::Encoder;
use protobuf_wire::typed::{Field, Kind, Schema, WireError, invalid, required, validate_message};

mod generated;
use generated::{DetailsProto, RecordProto};

trait Codec: Sized {
    type Proto: Message + Default + Schema;
    fn encode_fields(&self, encoder: &mut Encoder<'_>) -> Result<(), WireError>;
    fn from_proto(value: Self::Proto) -> Result<Self, WireError>;
}

pub fn decode(bytes: &[u8]) -> Result<BookRecord, WireError> {
    decode_value(bytes)
}

pub fn decode_details(bytes: &[u8]) -> Result<BookDetails, WireError> {
    decode_value(bytes)
}

fn decode_value<T: Codec>(bytes: &[u8]) -> Result<T, WireError> {
    validate_message::<T::Proto>(bytes, protobuf_wire::MAX_DECODED_REQUEST_BYTES)?;
    T::from_proto(T::Proto::decode(bytes).map_err(invalid)?)
}

pub fn encode_details(details: &BookDetails, encoder: &mut Encoder<'_>) -> Result<(), WireError> {
    details.encode_fields(encoder)
}

/// Standalone metadata uses the same fields as the synchronized record.
pub fn encode_details_bytes(details: &BookDetails) -> Result<Vec<u8>, WireError> {
    let mut bounds = Encoder::with_limits(DetailsProto::fields(), DetailsProto::MAX_DEPTH, DetailsProto::MAX_FIELDS, protobuf_wire::MAX_DECODED_REQUEST_BYTES)?;
    details.encode_fields(&mut bounds)?;
    let mut bytes = Vec::with_capacity(bounds.len());
    details.encode_fields(&mut Encoder::new(&mut bytes))?;
    Ok(bytes)
}

pub fn details_schema() -> &'static [Field] {
    DetailsProto::fields()
}

pub fn encode_fields(record: &BookRecord, encoder: &mut Encoder<'_>) -> Result<(), WireError> {
    record.encode_fields(encoder)
}

pub fn schema() -> &'static [Field] {
    RecordProto::fields()
}

fn decode_scheme(label: String, custom: bool) -> Result<Scheme, WireError> {
    if custom {
        return Ok(Scheme::Other(label));
    }
    let scheme = Scheme::from_label(Some(&label));
    if matches!(scheme, Scheme::Other(_)) || scheme.label().unwrap_or_default() != label {
        return Err(invalid("invalid built-in identifier scheme"));
    }
    Ok(scheme)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Compact {
        record: BookRecord,
    }
    #[derive(Serialize)]
    struct Previous<'a> {
        record: &'a BookRecord,
    }

    fn record() -> BookRecord {
        BookRecord {
            metadata: BookDetails {
                title: "Återkomsten 📚".into(),
                subtitle: Some(String::new()),
                contributors: vec![Contributor::with_id(ContributorId::from_u128(42), "Test Author", MarcRelatorCode([0, 128, 255])).unwrap()],
                book: BookMetadata {
                    collections: Vec::new(),
                    identifiers: [
                        Scheme::Unspecified,
                        Scheme::Isbn,
                        Scheme::Asin,
                        Scheme::Doi,
                        Scheme::Issn,
                        Scheme::Oclc,
                        Scheme::Lccn,
                        Scheme::Uuid,
                        Scheme::Calibre,
                        Scheme::Google,
                        Scheme::Goodreads,
                        Scheme::Kobo,
                        Scheme::Other("isbn".into()),
                        Scheme::Other(String::new()),
                        Scheme::Other("Custom:Case".into()),
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(index, scheme)| Identifier::new("source value", scheme, [Scope::Book, Scope::Edition, Scope::Work][index % 3]).unwrap())
                    .collect(),
                    publishers: vec!["Publisher".into(), String::new()],
                    languages: vec![LanguageTag::parse("sv-SE").unwrap(), LanguageTag::parse("zh-Hant").unwrap()],
                    year: Some(i32::MIN),
                    first_publication_year: None,
                    subjects: vec![BookSubject::with_details(Some("subject-id".into()), "Fiction", Some("Fiction, historical".into()), "provider", Some("bisac".into()), Some("FIC000000".into())).unwrap()],
                },
            },
            description: "A description\nwith formatting and Unicode: é.".into(),
        }
    }

    #[test]
    fn records_preserve_every_value_in_json() {
        let mut no_optionals = record();
        no_optionals.subtitle = None;
        no_optionals.book.year = None;
        no_optionals.book.subjects = vec![BookSubject::new(None, "Subject", "file", None, None).unwrap()];
        let mut max_year = record();
        max_year.book.year = Some(i32::MAX);
        for record in [BookRecord { metadata: BookDetails::default(), description: String::new() }, record(), no_optionals, max_year] {
            let previous = Previous { record: &record };
            let value = Compact { record: record.clone() };
            let json = serde_json::to_vec(&previous).unwrap();
            assert_eq!(json, serde_json::to_vec(&value).unwrap());
            assert_eq!(serde_json::from_slice::<Compact>(&json).unwrap(), value);
        }
    }

    #[test]
    fn optional_records_preserve_missing_null_and_present_values_in_json() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Optional {
            #[serde(default)]
            record: Option<BookRecord>,
        }
        assert_eq!(serde_json::from_str::<Optional>("{}").unwrap(), Optional { record: None });
        for record in [None, Some(record())] {
            let value = Optional { record };
            let json = serde_json::to_vec(&value).unwrap();
            assert_eq!(serde_json::from_slice::<Optional>(&json).unwrap(), value);
        }
    }

    #[test]
    fn malformed_records_are_rejected() {
        assert!(decode(&[0xff]).is_err());
        assert!(decode(&vec![0; protobuf_wire::MAX_DECODED_REQUEST_BYTES + 1]).is_err());
    }
}
