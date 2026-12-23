//! CPU execution for library book and thumbnail work.
//! Portable messages and host interfaces are owned by `cpu-contract`.
pub use cpu_contract::*;

use content_address::ContentHash;
#[cfg(test)]
use std::io::Cursor;
use std::io::{Read, Seek};
use std::path::Path;
#[cfg(not(target_arch = "wasm32"))]
mod native;
mod text_search;
#[cfg(not(target_arch = "wasm32"))]
pub use native::NativeHost;

pub fn execute(request: CpuRequest) -> Result<CpuResponse, CpuError> {
    match request {
        CpuRequest::Book { .. } => Err("book request requires a range source".into()),
        CpuRequest::Cover { bytes } => Ok(CpuResponse::Thumbnail(Some(thumbnail::thumbnail_from_bytes(&bytes)?))),
    }
}

pub fn execute_book_with_mobi<R: Read + Seek + Send + Sync + 'static>(task: BookTask, reader: R, mobi_pages: fn(&book_model::BookRecord, &str) -> Result<book_model::BookMetadata, CpuError>) -> Result<CpuResponse, CpuError> {
    match task {
        BookTask::HashAudiobookContent {} => book_inspection::audiobook_content_hash(reader).map(|hash| CpuResponse::Hash(ContentHash::from(hash))).map_err(Into::into),
        BookTask::TextMatches { format, locations, query } => text_search::previews(format, Box::new(reader), locations, &query).map(CpuResponse::TextMatches),
        BookTask::IndexText { format } => text_search::index(format, Box::new(reader)).map(CpuResponse::TextIndex),
        BookTask::Inspect { source_name, format, book_id, cached_pdf, declared_pdf } => {
            let path = Path::new(&source_name);
            if format != book_model::BookFormat::Mobi {
                return book_inspection::inspect_book_reader_with_pdf_metadata(path, format, reader, book_id, cached_pdf, declared_pdf).map(CpuResponse::Inspection);
            }
            book_inspection::inspect_mobi_with_frontmatter(path, reader, |book, text| mobi_pages(book, text).ok()).map(CpuResponse::Inspection)
        }
        BookTask::Thumbnail { format } => thumbnail::generate_thumbnail(format, reader).map(CpuResponse::Thumbnail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(request: CpuRequest) -> CpuResponse {
        let bytes = rmp_serde::to_vec_named(&request).unwrap();
        let response = execute(rmp_serde::from_slice(&bytes).unwrap()).unwrap();
        rmp_serde::from_slice(&rmp_serde::to_vec_named(&response).unwrap()).unwrap()
    }

    #[test]
    fn cover_worker_transports_one_adjusted_image() {
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(400, 400, image::Rgb([120, 40, 20]))).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let CpuResponse::Thumbnail(Some(versions)) = roundtrip(CpuRequest::Cover { bytes: png.into_inner() }) else { panic!("expected thumbnail versions") };
        assert_eq!(image::load_from_memory(&versions).unwrap().to_rgb8().dimensions(), (300, 387));
    }
}
