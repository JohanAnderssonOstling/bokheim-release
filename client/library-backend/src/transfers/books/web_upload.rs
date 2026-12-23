//! Upload a verified OPFS File without copying its bytes into WASM memory.
use crate::LibraryError;
use crate::transfers::error::authentication_required;
use library_files::asset_store::VerifiedBook;
use operation_failure::{Failure, OperationError};
pub async fn upload(book: &VerifiedBook, url: &reqwest::Url, token: &str) -> Result<(), LibraryError> {
    let file = book.upload_file().await?;
    if file.size() != book.length as f64 {
        return Err(LibraryError::from("verified book size changed"));
    }
    let bearer = format!("Bearer {token}");
    let checksum = book.byte_checksum.to_hex();
    let status = client_platform_web::transport::upload::put_blob(&file, url.as_str(), &[("authorization", &bearer), ("x-bokheim-content-hash", &checksum), ("content-type", "application/octet-stream")]).await?;
    let http_error = || {
        let message = format!("asset upload returned HTTP {status}");
        LibraryError::from(match Failure::from_http_status(status) {
            Some(failure) => OperationError::classified(failure, message),
            None => OperationError::new(message),
        })
    };
    match sync_transport::classify_asset_status(status) {
        sync_transport::AssetStatus::Success => Ok(()),
        sync_transport::AssetStatus::AuthenticationRequired => Err(authentication_required()),
        sync_transport::AssetStatus::StorageQuotaExceeded => Err(LibraryError::from(OperationError::classified(Failure::CloudStorageFull, "book storage quota exceeded"))),
        sync_transport::AssetStatus::Retryable => Err(http_error()),
        sync_transport::AssetStatus::Rejected => Err(http_error()),
    }
}
