//! Bounded recording discovery with permanent successful Audnexus responses.

use book_model::AudiobookChapter;
use futures_util::StreamExt;
use metadata_contract::audible::{self as contract, *};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Weak},
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Semaphore};

mod audnexus;
mod cache;
mod covers;
mod parsing;
use cache::ResponseCache;
use contract::selection::Selection;
use parsing::{parse_chapters, parse_product, website_asins};
use rusqlite::Connection;
use std::sync::Mutex as DatabaseMutex;

const RESPONSE_LIMIT: usize = 4 * 1024 * 1024;
const CANDIDATE_LIMIT: usize = 24;
const GROUPS: &str = "product_desc,product_attrs,contributors,product_extended_attrs,product_details";
// Bump when recording selection, parsing or chapter-plan rules change.
const RECORDING_MATCH_POLICY: u32 = 1;

struct CachedResponse {
    cached_at: Instant,
    // None is Audible's explicit redirect for a search with no results.
    bytes: Option<Arc<Vec<u8>>>,
}

#[derive(Clone)]
pub(crate) struct AudibleClient {
    http: reqwest::Client,
    origins: Arc<Vec<(String, String, String)>>,
    audnexus_origin: String,
    cache: Arc<Mutex<HashMap<String, CachedResponse>>>,
    persistent: Option<ResponseCache>,
    requests: Arc<Mutex<HashMap<String, Arc<Mutex<Option<Instant>>>>>>,
    lookups: Arc<Semaphore>,
    matching: Arc<Mutex<HashMap<[u8; 32], Weak<Mutex<()>>>>>,
}

impl AudibleClient {
    /// A service's clones share one client's request pacing and caches.
    pub(crate) fn with_persistent_cache(database: Arc<DatabaseMutex<Connection>>) -> Self {
        Self { persistent: Some(ResponseCache::new(database)), ..Self::new() }
    }

    pub(crate) fn new() -> Self {
        Self {
            http: http_response::client_builder().timeout(Duration::from_secs(8)).redirect(reqwest::redirect::Policy::none()).user_agent("Bokheim metadata enrichment").build().expect("HTTP client"),
            origins: Arc::new(vec![("us".into(), "https://api.audible.com".into(), "https://www.audible.com".into()), ("uk".into(), "https://api.audible.co.uk".into(), "https://www.audible.co.uk".into())]),
            audnexus_origin: "https://api.audnex.us".into(),
            cache: Arc::default(),
            persistent: None,
            requests: Arc::default(),
            lookups: Arc::new(Semaphore::new(2)),
            matching: Arc::default(),
        }
    }

    async fn get(&self, url: reqwest::Url) -> Result<Arc<Vec<u8>>, String> {
        self.get_response(url).await?.ok_or_else(|| "Audiobook provider returned no search results instead of content".into())
    }

    async fn get_response(&self, url: reqwest::Url) -> Result<Option<Arc<Vec<u8>>>, String> {
        let key = url.to_string();
        // Audnexus uses disk after response validation. Do not retain a second
        // expiring copy or temporarily cache malformed/partial responses.
        let memory_cache = self.persistent.is_none() || url.origin() != reqwest::Url::parse(&self.audnexus_origin).map_err(|error| error.to_string())?.origin();
        if memory_cache {
            if let Some(response) = self.cache.lock().await.get(&key) {
                if response.cached_at.elapsed() < Duration::from_secs(6 * 3600) {
                    return Ok(response.bytes.clone());
                }
            }
        }
        {
            // Pace each provider independently: a waiting Audible request must
            // not hold up an Audnexus request or another regional provider.
            let pacing = self.requests.lock().await.entry(url.origin().ascii_serialization()).or_default().clone();
            let mut previous = pacing.lock().await;
            if let Some(at) = *previous {
                tokio::time::sleep(Duration::from_millis(500).saturating_sub(at.elapsed())).await;
            }
            *previous = Some(Instant::now());
        }
        let response = self.http.get(url).send().await.map_err(|e| e.to_string())?;
        // Audible signals an empty search with a same-origin redirect rather
        // than an HTML results page. Do not follow it into a regional redirect,
        // and do not mistake login or other redirects for a definitive miss.
        if response.status() == reqwest::StatusCode::FOUND
            && response.url().path() == "/search"
            && response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|location| location.to_str().ok())
                .and_then(|location| response.url().join(location).ok())
                .is_some_and(|target| target.origin() == response.url().origin() && target.path() == "/no-search-results")
        {
            let mut cache = self.cache.lock().await;
            if cache.len() >= 256 {
                cache.clear();
            }
            cache.insert(key, CachedResponse { cached_at: Instant::now(), bytes: None });
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(format!("{} HTTP {}", response.url().host_str().unwrap_or("audiobook provider"), response.status()));
        }
        if response.content_length().is_some_and(|n| n > RESPONSE_LIMIT as u64) {
            return Err("Audible response too large".into());
        }
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| e.to_string())?;
            if bytes.len() + chunk.len() > RESPONSE_LIMIT {
                return Err("Audible response too large".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        let bytes = Arc::new(bytes);
        // Website challenge pages must never poison the success cache.
        let lower = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
        if lower.contains("captcha") || lower.contains("<title>robot check") {
            return Err("Audible website challenge; retry later".into());
        }
        if memory_cache {
            let mut cache = self.cache.lock().await;
            if cache.len() >= 256 || cache.values().filter_map(|response| response.bytes.as_ref()).map(|bytes| bytes.len()).sum::<usize>() + bytes.len() > 16 * 1024 * 1024 {
                cache.clear();
            }
            cache.insert(key, CachedResponse { cached_at: Instant::now(), bytes: Some(bytes.clone()) });
        }
        Ok(Some(bytes))
    }

    async fn json(&self, origin: &str, path: &str, query: &[(&str, &str)]) -> Result<Value, String> {
        let mut url = reqwest::Url::parse(&format!("{origin}{path}")).map_err(|e| e.to_string())?;
        url.query_pairs_mut().extend_pairs(query.iter().copied());
        serde_json::from_slice(&self.get(url).await?).map_err(|e| format!("Invalid Audible response: {e}"))
    }

    async fn product(&self, region: &str, origin: &str, asin: &str, source: DiscoverySource) -> Result<Candidate, String> {
        if let Ok(candidate) = self.audnexus_product(region, asin, source).await {
            return Ok(candidate);
        }
        let value = self.json(origin, &format!("/1.0/catalog/products/{asin}"), &[("response_groups", GROUPS)]).await?;
        parse_product(value.get("product").ok_or("Audible product missing")?, region, source)
    }

    async fn chapters(&self, origin: &str, candidate: &mut Candidate) -> Result<(), String> {
        if let Ok((chapters, duration)) = self.audnexus_chapters(candidate).await {
            candidate.chapters = chapters;
            candidate.duration_ms = Some(duration);
            candidate.chapter_provider = Some("audnexus".into());
            return Ok(());
        }
        let value = self.json(origin, &format!("/1.0/content/{}/metadata", candidate.asin), &[("response_groups", "chapter_info"), ("chapter_titles_type", "Tree")]).await?;
        let (chapters, duration) = parse_chapters(&value)?;
        candidate.chapters = chapters;
        candidate.duration_ms = Some(duration);
        candidate.chapter_provider = Some("audible".into());
        Ok(())
    }

    pub(crate) async fn lookup(&self, request: LookupRequest) -> LookupResponse {
        if let Err(detail) = validate(&request) {
            return response(LookupStatus::NoMatch, Vec::new(), false, detail);
        }
        self.lookup_recording(&request).await
    }

    async fn lookup_recording(&self, request: &LookupRequest) -> LookupResponse {
        let Some(cache) = &self.persistent else { return self.discover_queued(request).await };
        let input = match serde_json::to_vec(&(RECORDING_MATCH_POLICY, &*self.origins, &self.audnexus_origin, request)) {
            Ok(input) => Arc::new(input),
            Err(error) => {
                tracing::warn!(%error, "could not key recording decision");
                return self.discover_queued(request).await;
            }
        };
        let key = *blake3::hash(input.as_slice()).as_bytes();
        if let Some(result) = self.cached_match(cache, key, input.clone()).await {
            return result;
        }
        let lock = {
            let mut matching = self.matching.lock().await;
            if let Some(lock) = matching.get(&key).and_then(Weak::upgrade) {
                lock
            } else {
                matching.retain(|_, lock| lock.strong_count() > 0);
                let lock = Arc::new(Mutex::new(()));
                matching.insert(key, Arc::downgrade(&lock));
                lock
            }
        };
        let _matching = lock.lock().await;
        if let Some(result) = self.cached_match(cache, key, input.clone()).await {
            return result;
        }
        let result = self.discover_queued(request).await;
        if result.status == LookupStatus::Supported {
            if let Err(error) = cache.put_match(key, input, result.clone()).await {
                tracing::warn!(%error, "could not persist recording decision");
            }
        }
        result
    }

    async fn cached_match(&self, cache: &ResponseCache, key: [u8; 32], input: Arc<Vec<u8>>) -> Option<LookupResponse> {
        match cache.get_match(key, input).await {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(%error, "could not read recording decision");
                None
            }
        }
    }

    async fn discover_queued(&self, request: &LookupRequest) -> LookupResponse {
        let Ok(_permit) = self.lookups.acquire().await else {
            return response(LookupStatus::Unavailable, Vec::new(), false, "Audible lookup capacity is unavailable; retry later".into());
        };
        // The server owns outbound capacity. Waiting for a slot must not use
        // up the provider's discovery deadline before any request starts.
        match tokio::time::timeout(Duration::from_secs(45), self.discover(request)).await {
            Ok(result) => result,
            Err(_) => response(LookupStatus::Unavailable, Vec::new(), false, "Audible discovery timed out; retry later".into()),
        }
    }

    async fn discover(&self, request: &LookupRequest) -> LookupResponse {
        let mut candidates = Vec::new();
        let mut errors = Vec::new();
        let mut chapter_requests = HashSet::new();
        for stage in [DiscoverySource::EmbeddedAsin, DiscoverySource::Api, DiscoverySource::Website] {
            match stage {
                DiscoverySource::EmbeddedAsin => {
                    for (region, api, _) in self.origins.iter() {
                        for asin in request.recording.asins.iter().take(2) {
                            match self.product(region, api, asin, DiscoverySource::EmbeddedAsin).await {
                                Ok(candidate) => candidates.push(candidate),
                                Err(error) => errors.push(error),
                            }
                        }
                    }
                }
                DiscoverySource::Api => {
                    let queries = queries(request);
                    for (region, api, _) in self.origins.iter() {
                        for query in &queries {
                            match self.json(api, "/1.0/catalog/products", &[(query.0, query.1.as_str()), ("num_results", "10"), ("products_sort_by", "Relevance"), ("response_groups", GROUPS)]).await {
                                Ok(value) => {
                                    if let Some(products) = value.get("products").and_then(Value::as_array) {
                                        for product in products.iter().take(10) {
                                            if let Ok(candidate) = parse_product(product, region, DiscoverySource::Api) {
                                                push_candidate(request, &mut candidates, candidate);
                                            }
                                        }
                                    } else {
                                        errors.push("Audible search omitted products".into());
                                    }
                                }
                                Err(error) => errors.push(error),
                            }
                        }
                    }
                }
                DiscoverySource::Website => {
                    // A nonempty API response does not suppress fallback when its candidates
                    // are unsuitable or ambiguous for this recording.
                    for (region, api, web) in self.origins.iter() {
                        for query in &website_queries(request) {
                            let mut url = reqwest::Url::parse(&format!("{web}/search")).expect("configured origin");
                            url.query_pairs_mut().append_pair("keywords", &query.1).append_pair("ipRedirectOverride", "true");
                            match self.get_response(url).await {
                                Ok(Some(html)) => match website_asins(&String::from_utf8_lossy(&html)) {
                                    Ok(asins) => {
                                        for asin in asins.into_iter().take(8) {
                                            if candidates.iter().any(|c| c.region == *region && c.asin == asin) {
                                                continue;
                                            }
                                            match self.product(region, api, &asin, DiscoverySource::Website).await {
                                                Ok(candidate) => push_candidate(request, &mut candidates, candidate),
                                                Err(error) => errors.push(error),
                                            }
                                        }
                                    }
                                    Err(error) => errors.push(error),
                                },
                                Ok(None) => {}
                                Err(error) => errors.push(error),
                            }
                        }
                    }
                }
            }
            self.hydrate(request, &mut candidates, &mut errors, &mut chapter_requests).await;
            let selection = select_offthread(request, &candidates).await;
            let fallback = matches!(stage, DiscoverySource::Website);
            if fallback || matches!(selection, Selection::Supported(_)) {
                return finish(request, candidates, fallback, errors, selection).await;
            }
        }
        unreachable!("the final website stage always completes discovery")
    }

    async fn hydrate(&self, request: &LookupRequest, candidates: &mut [Candidate], errors: &mut Vec<String>, chapter_requests: &mut HashSet<(String, String)>) {
        for candidate in candidates {
            if candidate.duration_ms.is_some() || contract::selection::title_score(request, candidate) < 950 {
                continue;
            }
            if !chapter_requests.insert((candidate.region.clone(), candidate.asin.clone())) {
                continue;
            }
            let Some((_, origin, _)) = self.origins.iter().find(|(region, _, _)| *region == candidate.region) else {
                continue;
            };
            if candidate.metadata_provider != "audnexus" {
                if let Ok(enriched) = self.audnexus_product(&candidate.region, &candidate.asin, candidate.source).await {
                    // Replace the candidate as a whole, then revalidate its title.
                    // Never attach another recording's timing to Audible metadata.
                    if contract::selection::title_score(request, &enriched) >= 950 {
                        *candidate = enriched;
                    }
                }
            }
            if let Err(error) = self.chapters(origin, candidate).await {
                errors.push(error);
            }
        }
    }
}

fn push_candidate(request: &LookupRequest, candidates: &mut Vec<Candidate>, candidate: Candidate) {
    if (candidates.len() < CANDIDATE_LIMIT || (candidate.source == DiscoverySource::Website && candidates.len() < 2 * CANDIDATE_LIMIT))
        && contract::selection::title_score(request, &candidate) >= 850
        && !candidates.iter().any(|c| c.region == candidate.region && c.asin == candidate.asin)
    {
        candidates.push(candidate);
    }
}

fn queries(request: &LookupRequest) -> Vec<(&'static str, String)> {
    let full = match request.recording.subtitle.as_deref().filter(|s| !request.title.contains(*s)) {
        Some(subtitle) => format!("{}: {subtitle}", request.title),
        None => request.title.clone(),
    };
    let author = request.authors.iter().flat_map(|name| metadata_contract::matching::author_match_tokens(name)).filter(|token| !matches!(token.as_str(), "dr" | "md" | "phd" | "prof")).collect::<Vec<_>>().join(" ");
    let mut queries = narrator_queries(request, &full, &author);
    queries.push(("title", full.clone()));
    if let Some((_, title)) = contract::selection::split_title_search_hint(&full) {
        queries.push(("title", title));
    }
    if !author.is_empty() {
        queries.push(("keywords", format!("{full} {author}")));
    }
    let primary = full.split(':').next().unwrap_or(&full).trim().to_owned();
    if primary != full {
        queries.push(("title", primary));
    }
    normalize_queries(queries)
}

// Narrator tags are discovery hints, never proof of a recording match. Keep
// broader queries as fallbacks for incomplete or inaccurate contributor tags.
fn narrator_queries(request: &LookupRequest, full: &str, author: &str) -> Vec<(&'static str, String)> {
    let narrators =
        request.recording.narrators.iter().map(|name| name.trim()).filter(|name| !name.is_empty() && name.len() <= 256 && !name.contains("www.") && !name.contains("://") && !name.contains('@')).take(2).collect::<Vec<_>>().join(" ");
    if narrators.is_empty() {
        return Vec::new();
    }
    let primary = full.split(':').next().unwrap_or(full).trim();
    let mut queries = vec![("keywords", format!("{primary} {author} {narrators}"))];
    if primary != full {
        queries.push(("keywords", format!("{full} {author} {narrators}")));
    }
    queries
}

fn normalize_queries(queries: Vec<(&'static str, String)>) -> Vec<(&'static str, String)> {
    let mut result = Vec::new();
    for (field, query) in queries {
        let query = (field, normalize_search_query(&query));
        if !result.contains(&query) {
            result.push(query);
        }
    }
    result
}

fn website_queries(request: &LookupRequest) -> Vec<(&'static str, String)> {
    // The website only receives keywords, so title/keywords variants that
    // normalize to the same text must not consume the lookup budget twice.
    normalize_queries(queries(request).into_iter().map(|(_, query)| ("keywords", query)).collect())
}

fn normalize_search_query(value: &str) -> String {
    value.replace(['_', '-', '–', '—'], " ").split_whitespace().collect::<Vec<_>>().join(" ")
}

fn validate(request: &LookupRequest) -> Result<(), String> {
    if request.title.trim().is_empty()
        || request.title.len() > 4096
        || request.authors.len() > 32
        || request.chapters.len() > 10_000
        || request.recording.asins.len() > 8
        || request.duration_ms == 0
        || request.duration_ms > 365 * 24 * 3600 * 1000
    {
        return Err("Invalid audiobook lookup evidence".into());
    }
    if request.recording.asins.iter().any(|asin| !parsing::valid_asin(asin)) {
        return Err("Invalid embedded ASIN".into());
    }
    Ok(())
}

fn response(status: LookupStatus, candidates: Vec<Candidate>, fallback: bool, detail: String) -> LookupResponse {
    LookupResponse { status, candidates, selected_asin: None, selected_region: None, chapter_plan: None, used_website_fallback: fallback, detail }
}

async fn finish(request: &LookupRequest, candidates: Vec<Candidate>, fallback: bool, errors: Vec<String>, selection: Selection) -> LookupResponse {
    let (status, selected, detail) = match selection {
        Selection::Supported(index) => (LookupStatus::Supported, Some(index), "Recording supported by title and recording evidence".to_owned()),
        Selection::Unavailable => (LookupStatus::Unavailable, None, "A plausible recording still needs its chapter lookup; retry later".to_owned()),
        Selection::Ambiguous => (LookupStatus::Ambiguous, None, "Several recording candidates remain plausible".to_owned()),
        Selection::NoMatch if !errors.is_empty() => (LookupStatus::Unavailable, None, errors.join("; ").chars().take(1024).collect()),
        _ => (LookupStatus::NoMatch, None, "No suitable Audible recording found".to_owned()),
    };
    let mut result = response(status, candidates, fallback, detail);
    if let Some(index) = selected {
        result.selected_asin = Some(result.candidates[index].asin.clone());
        result.selected_region = Some(result.candidates[index].region.clone());
        result.detail = format!("Recording supported by title and recording evidence; metadata: {}; chapters: {}", result.candidates[index].metadata_provider, result.candidates[index].chapter_provider.as_deref().unwrap_or("unknown"));
        let request = request.clone();
        let candidate = result.candidates[index].clone();
        result.chapter_plan = tokio::task::spawn_blocking(move || contract::chapters::plan(&request, &candidate)).await.ok().flatten();
    }
    for (index, candidate) in result.candidates.iter_mut().enumerate() {
        if Some(index) != selected {
            candidate.chapters.clear();
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn website_credit_is_not_searched_as_a_narrator() {
        let mut r = request();
        r.recording.narrators = vec!["www.MyAnonamouse.Net".into(), "https://example.org".into()];
        assert!(!queries(&r).iter().any(|(_, q)| q.contains("www.") || q.contains("example.org")));
        assert_eq!(queries(&r)[0].0, "title");
    }

    use axum::http::{header::LOCATION, StatusCode};
    use axum::{extract::Path, response::IntoResponse, routing::get, Router};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn request() -> LookupRequest {
        LookupRequest {
            title: "A Specific Book".into(),
            authors: vec!["John Q. Smith".into()],
            duration_ms: 600_000,
            recording: RecordingEvidence::default(),
            chapters: vec![AudiobookChapter { title: "Full audiobook".into(), start_ms: 0, end_ms: 600_000 }],
        }
    }
    fn product(asin: &str) -> Value {
        json!({"asin":asin,"title":"A Specific Book","authors":[{"name":"John Smith"}],"narrators":[{"name":"Narrator One"}],
            "runtime_length_min":99,"isbn":"9780306406157"})
    }

    async fn redirect_fixture(location: &'static str) -> (AudibleClient, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let websites = Arc::new(AtomicUsize::new(0));
        let count = websites.clone();
        let router = Router::new().route("/1.0/catalog/products", get(|| async { axum::Json(json!({"products":[]})) })).route(
            "/search",
            get(move || {
                count.fetch_add(1, Ordering::SeqCst);
                async move { (StatusCode::FOUND, [(LOCATION, location)]) }
            }),
        );
        // There is deliberately no redirect destination: an empty search
        // must be recognized from the redirect, without another request.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let mut client = AudibleClient::new();
        client.audnexus_origin = origin.clone();
        client.origins = Arc::new(vec![("us".into(), origin.clone(), origin)]);
        (client, websites, task)
    }

    #[tokio::test]
    async fn empty_search_redirect_is_a_cached_miss() {
        let (client, websites, server) = redirect_fixture("/no-search-results?keywords=A+Specific+Book").await;
        let result = client.lookup(request()).await;
        assert_eq!(result.status, LookupStatus::NoMatch, "{}", result.detail);
        assert!(result.candidates.is_empty());
        assert!(result.chapter_plan.is_none());
        assert!(result.used_website_fallback);
        let before = websites.load(Ordering::SeqCst);
        assert!(before > 0);
        assert_eq!(client.lookup(request()).await.status, LookupStatus::NoMatch);
        assert_eq!(websites.load(Ordering::SeqCst), before, "cache must retain an explicit empty search");
        server.abort();
    }

    #[tokio::test]
    async fn other_redirects_remain_retryable_failures() {
        for location in ["/signin", "https://another-provider.example/no-search-results"] {
            let (client, _, server) = redirect_fixture(location).await;
            let result = client.lookup(request()).await;
            assert_eq!(result.status, LookupStatus::Unavailable, "{location}: {}", result.detail);
            assert!(result.detail.contains("302"));
            assert!(result.chapter_plan.is_none());
            server.abort();
        }
    }

    async fn fixture(api_correct: bool, unavailable: bool) -> (AudibleClient, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let websites = Arc::new(AtomicUsize::new(0));
        let count = websites.clone();
        let router = Router::new()
            .route(
                "/1.0/catalog/products",
                get(move || async move {
                    if unavailable {
                        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({})));
                    }
                    let asin = if api_correct { "B000000002" } else { "B000000001" };
                    (axum::http::StatusCode::OK, axum::Json(json!({"products":[product(asin)]})))
                }),
            )
            .route("/1.0/catalog/products/:asin", get(|Path(asin): Path<String>| async move { axum::Json(json!({"product":product(&asin)})) }))
            .route(
                "/1.0/content/:asin/metadata",
                get(|Path(asin): Path<String>| async move {
                    let length = if asin == "B000000002" { 300_000 } else { 600_000 };
                    axum::Json(json!({"content_metadata":{"chapter_info":{"chapters":[
                        {"title":"Origins of the project","start_offset_ms":0,"length_ms":length},
                        {"title":"The turning point","start_offset_ms":length,"length_ms":length}
                    ]}}}))
                }),
            )
            .route(
                "/search",
                get(move |axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>| {
                    assert_eq!(query.get("ipRedirectOverride").map(String::as_str), Some("true"), "website search must preserve the selected region");
                    count.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if unavailable {
                            return (axum::http::StatusCode::SERVICE_UNAVAILABLE, "unavailable").into_response();
                        }
                        "<html><title>Search</title><a href='/pd/Book/B000000002'>A Specific Book</a></html>".into_response()
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let mut client = AudibleClient::new();
        client.audnexus_origin = origin.clone();
        client.origins = Arc::new(vec![("us".into(), origin.clone(), origin)]);
        (client, websites, task)
    }

    #[tokio::test]
    async fn unsuitable_api_hit_uses_website_and_precise_runtime_then_reuses_cache() {
        let (client, websites, server) = fixture(false, false).await;
        let result = client.lookup(request()).await;
        assert_eq!(result.status, LookupStatus::Supported, "{}", result.detail);
        assert_eq!(result.selected_asin.as_deref(), Some("B000000002"));
        assert!(result.used_website_fallback);
        assert!(websites.load(Ordering::SeqCst) > 0);
        let before = websites.load(Ordering::SeqCst);
        assert_eq!(client.lookup(request()).await.status, LookupStatus::Supported);
        assert_eq!(websites.load(Ordering::SeqCst), before, "cached discovery must not repeat website requests");
        server.abort();
    }

    #[tokio::test]
    async fn narrator_website_query_discovers_recording_missing_from_api() {
        let (mut client, _, api_server) = fixture(false, false).await;
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let router = Router::new().route(
            "/search",
            get(move |axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>| {
                let matched = query.get("keywords").is_some_and(|q| q == "A Specific Book john smith Narrator One");
                if matched {
                    count.fetch_add(1, Ordering::SeqCst);
                }
                async move {
                    if matched {
                        "<html><title>Search</title><a href='/pd/Book/B000000002'>A Specific Book</a></html>"
                    } else {
                        "<html><title>Search</title>No results</html>"
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let web = format!("http://{}", listener.local_addr().unwrap());
        let web_server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let (region, api, _) = client.origins[0].clone();
        client.origins = Arc::new(vec![(region, api, web)]);
        let mut r = request();
        r.recording.narrators = vec!["Narrator One".into()];
        let result = client.lookup(r).await;
        assert_eq!(result.status, LookupStatus::Supported, "{}", result.detail);
        assert_eq!(result.selected_asin.as_deref(), Some("B000000002"));
        assert!(result.used_website_fallback);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        api_server.abort();
        web_server.abort();
    }

    #[tokio::test]
    async fn audnexus_supplies_recording_metadata_and_chapters_with_audible_discovery() {
        let (mut client, websites, server) = fixture(true, false).await;
        let router = Router::new()
            .route(
                "/books/:asin",
                get(|Path(asin): Path<String>| async move {
                    axum::Json(json!({"asin":asin,"region":"us","title":"A Specific Book",
                    "authors":[{"name":"John Smith"}],"publisherName":"Audnexus publisher"}))
                }),
            )
            .route(
                "/books/:asin/chapters",
                get(|Path(asin): Path<String>| async move {
                    axum::Json(json!({"asin":asin,"region":"us","isAccurate":true,"runtimeLengthMs":600000,
                    "chapters":[{"title":"Origins of the project","startOffsetMs":0,"lengthMs":300000},
                        {"title":"The turning point","startOffsetMs":300000,"lengthMs":300000}]}))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        client.audnexus_origin = format!("http://{}", listener.local_addr().unwrap());
        let audnexus = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let mut request = request();
        request.chapters = vec![AudiobookChapter { title: "Chapter 1".into(), start_ms: 0, end_ms: 300000 }, AudiobookChapter { title: "Chapter 2".into(), start_ms: 300000, end_ms: 600000 }];
        let result = client.lookup(request).await;
        assert_eq!(result.status, LookupStatus::Supported, "{}", result.detail);
        let candidate = &result.candidates[0];
        assert_eq!(candidate.metadata_provider, "audnexus");
        assert_eq!(candidate.chapter_provider.as_deref(), Some("audnexus"));
        assert_eq!(candidate.publisher.as_deref(), Some("Audnexus publisher"));
        assert!(result.chapter_plan.is_some());
        assert_eq!(websites.load(Ordering::SeqCst), 0);
        audnexus.abort();
        server.abort();
    }

    #[tokio::test]
    async fn unavailable_providers_are_retryable() {
        let (client, _, server) = fixture(false, true).await;
        assert_eq!(client.lookup(request()).await.status, LookupStatus::Unavailable);
        server.abort();
    }
}

async fn select_offthread(request: &LookupRequest, candidates: &[Candidate]) -> Selection {
    let request = request.clone();
    let candidates = candidates.to_vec();
    tokio::task::spawn_blocking(move || contract::selection::select(&request, &candidates)).await.unwrap_or(Selection::Ambiguous)
}

#[cfg(test)]
mod unresolved_candidate_regressions {
    use super::*;
    #[tokio::test]
    async fn failed_competing_chapter_lookup_never_returns_a_write_plan() {
        let request = LookupRequest {
            title: "A Specific Book".into(),
            authors: vec!["John Smith".into()],
            duration_ms: 600_000,
            recording: RecordingEvidence::default(),
            chapters: vec![AudiobookChapter { title: "Full audiobook".into(), start_ms: 0, end_ms: 600_000 }],
        };
        let product = serde_json::json!({"asin":"B000000001","title":"A Specific Book","authors":[{"name":"John Smith"}]});
        let missing = parse_product(&product, "us", DiscoverySource::Api).unwrap();
        let mut complete = missing.clone();
        complete.asin = "B000000002".into();
        complete.duration_ms = Some(600_000);
        complete.chapters = vec![AudiobookChapter { title: "A descriptive chapter".into(), start_ms: 0, end_ms: 600_000 }];
        let result = finish(&request, vec![missing.clone(), complete.clone()], true, vec!["Audible HTTP 503".into()], contract::selection::select(&request, &[missing, complete])).await;
        assert_eq!(result.status, LookupStatus::Unavailable);
        assert!(result.selected_asin.is_none());
        assert!(result.chapter_plan.is_none());
        assert_eq!(result.candidates.len(), 2);
    }
}
