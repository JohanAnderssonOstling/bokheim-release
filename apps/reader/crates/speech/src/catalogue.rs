//! Reviewed voice downloads shipped with the application.
use crate::{NarrationVoice, language_base};
use serde::Deserialize;
use std::sync::OnceLock;

#[derive(Debug, PartialEq, Deserialize)]
pub struct CatalogVoice {
    pub id: String,
    pub name: String,
    pub language: String,
    pub gender: String,
    pub accent: String,
    pub model_file: String,
    pub version: String,
    pub download_url: String,
    pub bytes: u64,
    pub sha256: String,
    pub unpacked_bytes_limit: u64,
    pub ort_version: String,
    pub attribution: String,
    pub source_url: String,
    pub license: String,
    pub license_url: String,
    pub changes: String,
    pub phonemizer: String,
    pub noise_scale: f32,
    pub noise_scale_w: f32,
}

pub fn model_catalogue() -> &'static [CatalogVoice] {
    static CATALOGUE: OnceLock<Vec<CatalogVoice>> = OnceLock::new();
    CATALOGUE.get_or_init(|| serde_json::from_str(include_str!("../data/voices.json")).expect("Invalid bundled voice catalogue"))
}

pub fn find_model(id: &str) -> Option<&'static CatalogVoice> {
    model_catalogue().iter().find(|model| model.id == id)
}

impl CatalogVoice {
    pub fn choice(&self) -> NarrationVoice {
        NarrationVoice::Model(self.id.clone())
    }

    pub fn matches_languages(&self, languages: &[String]) -> bool {
        let declared: Vec<_> = languages.iter().map(|language| language_base(language)).filter(|language| !language.is_empty()).collect();
        declared.is_empty() || declared.contains(&language_base(&self.language))
    }
}
