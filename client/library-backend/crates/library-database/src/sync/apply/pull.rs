//! Applying a pull page: preparation is pure; all database decisions share one transaction.

use super::*;
use crate::query_methods::query_rows;
use crate::sync::{unix_millis, write_pull_cursor};
use crate::CommittedChange;
use library_replica::storage;
use std::collections::{BTreeMap, HashMap};
use sync_common::{StateAddress, StateKey};

impl Database {
    /// Acknowledges sent mutations and applies a page atomically. Wire decoding,
    /// batch planning and input-only serialization run before reserving the writer.
    /// Invalid payloads are skipped without replacing existing values. The cursor
    /// commits with the page; file reconciliation uses durable database state.
    pub fn prepare_sync_pull_response(ids: &[ReplicaSeq], page: &PullStateResponse) -> Result<impl FnOnce(&Self) -> Result<(), DatabaseError> + Send + 'static + use<>, DatabaseError> {
        let mut changes = Vec::with_capacity(page.mutations.len());
        for change in &page.mutations {
            match sync_common::state_encoding::decode_known::<LibraryStateEntry>(&change.state) {
                Ok(Some(state)) => {
                    let encoded = storage::encode(&state.value)?;
                    changes.push((state, encoded));
                }
                // Kinds from newer clients are skipped.
                Ok(None) => {}
                Err(error) => log::warn!("Skipping invalid synchronized state kind {} at revision {}: {}", change.state.value.address.kind, change.revision.get(), error),
            }
        }
        let acknowledgements = if ids.is_empty() { None } else { Some(serde_json::to_string(ids)?) };
        let cursor = page.next_cursor;
        let completed_at = if page.has_more { None } else { Some(u64::try_from(unix_millis()?)?) };
        Ok(move |database: &Self| {
            database.write(|tx| {
                tx.pragma_update(None, "defer_foreign_keys", "ON")?;
                write_pull_cursor(tx, &cursor)?;
                if let Some(completed_at) = completed_at {
                    database.set_last_successful_sync_at(completed_at)?;
                    tx.changed(CommittedChange::SyncStatus);
                }
                let mut confirmed = HashMap::new();
                if let Some(payload) = acknowledgements {
                    // An acknowledgement confirms a publication even if its field
                    // is on a later pull page. Capture only still-matching queue
                    // generations: old acknowledgements cannot confirm new edits.
                    let cells = query_rows(|callback| tx.pull_acknowledged_addresses(&(&payload), callback), |r| Ok(StateAddress { kind: r.get(0)?, entity_key: r.get(1)?, entity_subkey: r.get(2)? }))?;
                    for cell in cells {
                        if let Some(version) = read_version(tx, &cell.kind, &cell.entity_key, &cell.entity_subkey)? {
                            confirmed.insert(cell, version);
                        }
                    }
                    tx.outbox_delete_for_ids(&payload)?;
                    tx.changed(CommittedChange::SyncStatus);
                }
                if changes.is_empty() {
                    return Ok(());
                }
                {
                    // The server delivers a book's lifecycle before any of its
                    // fields, so the page's lifecycles are the only book creations.
                    let lifecycles = changes.iter().filter_map(|(state, encoded)| match &state.value {
                        LibraryStateEntry::BookLifecycle { book_id, .. } => Some((state, encoded, book_id)),
                        _ => None,
                    });
                    // A still-existing row may have missed a complete purge/readd.
                    // Remember its lifecycle before merging this page.
                    let mut existing = BTreeMap::new();
                    for (_, _, hash) in lifecycles.clone() {
                        if tx.pull_book_exists(&hash, |r| r.get::<_, bool>(0))? {
                            existing.insert(hash.to_owned(), read_version(tx, "book_lifecycle", &StateKey::Book(*hash), "")?);
                        }
                    }
                    for (state, encoded, _) in lifecycles.clone() {
                        registers::merge_encoded(tx, state, true, encoded)?;
                    }
                    // Apply final lifecycle winners before admitting dependent fields.
                    tx.project()?;
                    {
                        for (_, _, hash) in lifecycles {
                            let Some(winner) = registers::canonical_value(tx, "book_lifecycle", &StateKey::Book(*hash), "")? else { continue };
                            if matches!(winner, LibraryStateEntry::BookLifecycle { value: library_replica::BookLifecycleState::Purged, .. }) {
                                continue;
                            }
                            if tx.pull_ensure_book(&hash, &(book_model::search_title(None, None)))? != 0 {
                                tx.mark_book(*hash);
                            }
                        }
                    }
                    for (state, encoded) in changes.iter().filter(|(state, _)| !matches!(state.value, LibraryStateEntry::BookLifecycle { .. })) {
                        registers::merge_encoded(tx, state, true, encoded)?;
                    }
                    tx.project()?;
                    {
                        for (state, _) in changes {
                            let version = state.version;
                            let address = state.value.address();
                            confirmed
                                .entry(address)
                                .and_modify(|old| {
                                    if version > *old {
                                        *old = version.clone();
                                    }
                                })
                                .or_insert(version);
                        }
                        for (hash, previous) in existing {
                            if read_version(tx, "book_lifecycle", &StateKey::Book(hash), "")? == previous || !tx.pull_book_exists(&(&hash), |r| r.get::<_, bool>(0))? {
                                continue;
                            }
                            for cell in registers::book_fields(tx, &hash)? {
                                let current = read_version(tx, &cell.kind, &cell.entity_key, &cell.entity_subkey)?;
                                if confirmed.get(&cell).is_some_and(|seen| Some(seen) >= current.as_ref()) {
                                    continue;
                                }
                                registers::recover(tx, &cell)?;
                            }
                        }
                    };
                }
                Ok(())
            })
        })
    }
}
