//! Persistent cover files addressed by origin and book identity.
use client_platform_runtime::executor::submit;
use client_platform_runtime::file_storage as files;
use library_model::CardKey;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Mutex as AsyncMutex;

use super::COVER_GENERATION;

const MAX_MISSING_COVERS: usize = 1024;

pub(super) type Address = (String, CardKey);

#[derive(Default)]
pub(super) struct CoverCache {
    // Bumped by `clear`; the state forgets its missing covers when it next sees a new value.
    cleared: AtomicU64,
    // Serialize file reads, publication and artwork replacement.
    state: AsyncMutex<State>,
}

#[derive(Default)]
struct State {
    directory: Option<PathBuf>,
    missing: HashSet<Address>,
    cleared: u64,
}

impl State {
    fn missing(&mut self, cleared: u64) -> &mut HashSet<Address> {
        if self.cleared != cleared {
            self.missing.clear();
            self.cleared = cleared;
        }
        &mut self.missing
    }
}

impl CoverCache {
    pub(super) async fn configure(&self, path: &Path) {
        let mut state = self.state.lock().await;
        state.missing(self.cleared.fetch_add(1, Ordering::SeqCst) + 1);
        state.directory = Some(path.to_owned());
    }

    pub(super) fn clear(&self) {
        self.cleared.fetch_add(1, Ordering::SeqCst);
    }

    pub(super) async fn get(&self, address: &Address) -> Option<Option<Vec<u8>>> {
        let mut state = self.state.lock().await;
        if state.missing(self.cleared.load(Ordering::SeqCst)).contains(address) {
            return Some(None);
        }
        let path = state.directory.as_ref()?.join(Self::name(address));
        match files::read(&path).await {
            Ok(cover) => cover.map(Some),
            Err(error) => {
                log::warn!("Catalog cover disk cache disabled: {error}");
                state.directory = None;
                None
            }
        }
    }

    pub(super) async fn insert(&'static self, address: Address, cover: Option<Vec<u8>>, generation: u64) {
        self.store(address, cover, generation, false).await;
    }

    pub(super) async fn replace(&'static self, address: Address, cover: Option<Vec<u8>>, generation: u64) {
        self.store(address, cover, generation, true).await;
    }

    async fn store(&'static self, address: Address, cover: Option<Vec<u8>>, generation: u64, replace: bool) {
        // An admitted write retains its lock until the file is complete,
        // even if the requesting view is closed in the meantime.
        let _ = submit(self, async move {
            let mut state = self.state.lock().await;
            let generation = {
                if COVER_GENERATION.load(Ordering::SeqCst) != generation {
                    return;
                }
                let missing = state.missing(self.cleared.load(Ordering::SeqCst));
                missing.remove(&address);
                if cover.is_none() {
                    if missing.len() >= MAX_MISSING_COVERS {
                        missing.clear();
                    }
                    missing.insert(address);
                    return;
                }
                if replace { COVER_GENERATION.fetch_add(1, Ordering::SeqCst).wrapping_add(1) } else { generation }
            };
            let (Some(root), Some(bytes)) = (state.directory.as_ref(), cover) else { return };
            let path = root.join(Self::name(&address));
            if replace {
                if let Err(error) = files::remove_file(&path).await {
                    log::warn!("Catalog cover disk cache disabled after invalidation failed: {error}");
                    state.directory = None;
                    return;
                }
            }
            if COVER_GENERATION.load(Ordering::SeqCst) != generation {
                return;
            }
            if let Err(error) = files::write_atomic(&path, bytes).await {
                log::warn!("Catalog cover disk cache write failed: {error}");
            }
        })
        .await;
    }

    fn name((origin, key): &Address) -> String {
        format!("{}-{key}.jpg", blake3::hash(origin.as_bytes()).to_hex())
    }
}
