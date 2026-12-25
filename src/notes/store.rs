//! Pluggable storage backends for compaction-surviving [`oms_contracts::SessionNote`] records.
//!
//! Defines [`SessionNotesBackend`] so host runtimes can bridge [`crate::NotesTool`] directly
//! onto `oms-engine`'s `SessionNotesStore` / `SqliteSessionStore`, while shipping pure-Rust
//! [`InMemoryNotesBackend`] and atomic [`ConfinedFileNotesBackend`] implementations out of the box.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::Path,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use oms_contracts::{ContractError, MAX_SESSION_NOTES, SessionId, SessionNote, SessionNoteId};
use oms_platform_fs_safe::{ConfinedRoot, FsSafeError};
use serde::{Deserialize, Serialize};

use crate::{
    error::InteractError,
    notes::{validate_note_body_terminal_non_blank, validate_note_id_terminal_safe},
};

/// Current on-disk schema version for persisted session note snapshots.
pub const NOTES_SCHEMA_VERSION: u32 = 1;

/// Maximum serialized session notes file size accepted on load (`2 MiB`, `CS-37`).
pub const MAX_NOTES_FILE_BYTES: usize = 2 * 1024 * 1024;

/// Async persistence backend bridging [`crate::NotesTool`] to [`SessionNote`] storage.
#[async_trait]
pub trait SessionNotesBackend: Send + Sync {
    /// Insert or replace a validated [`SessionNote`] for `session_id`, enforcing [`MAX_SESSION_NOTES`].
    async fn upsert_note(
        &self,
        session_id: SessionId,
        note: SessionNote,
    ) -> Result<SessionNote, InteractError>;

    /// List all notes for `session_id` in deterministic pinned-first order.
    async fn list_notes(&self, session_id: SessionId) -> Result<Vec<SessionNote>, InteractError>;

    /// Update the `pinned` flag on an existing note identified by `note_id`.
    async fn set_pinned(
        &self,
        session_id: SessionId,
        note_id: &SessionNoteId,
        pinned: bool,
    ) -> Result<SessionNote, InteractError>;

    /// Remove a single note by `note_id`, returning `true` if it existed.
    async fn remove_note(
        &self,
        session_id: SessionId,
        note_id: &SessionNoteId,
    ) -> Result<bool, InteractError>;

    /// Clear notes for `session_id`. When `preserve_pinned` is `true`, pinned notes remain intact.
    async fn clear_notes(
        &self,
        session_id: SessionId,
        preserve_pinned: bool,
    ) -> Result<usize, InteractError>;
}

/// Sort [`SessionNote`] entries deterministically: pinned first, then oldest first, then by ID.
///
/// Mirrors `SqliteSessionStore::list_session_notes` (`pinned DESC, created_at_unix_ms ASC, note_id ASC`).
pub fn sort_session_notes(notes: &mut [SessionNote]) {
    notes.sort_by(|left, right| {
        right
            .pinned
            .cmp(&left.pinned)
            .then_with(|| left.created_at_unix_ms.cmp(&right.created_at_unix_ms))
            .then_with(|| left.id.as_str().cmp(right.id.as_str()))
    });
}

/// Deterministic cross-platform filename for a session's persisted notes JSON file.
pub fn session_notes_file_name(session_id: SessionId) -> String {
    format!("session-{}-notes.json", session_id.as_u64())
}

/// Thread-safe pure in-memory [`SessionNotesBackend`].
#[derive(Default)]
pub struct InMemoryNotesBackend {
    sessions: Mutex<BTreeMap<SessionId, BTreeMap<SessionNoteId, SessionNote>>>,
}

impl fmt::Debug for InMemoryNotesBackend {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.sessions.lock().map_or(0, |guard| guard.len());
        formatter
            .debug_struct("InMemoryNotesBackend")
            .field("session_count", &count)
            .finish()
    }
}

impl InMemoryNotesBackend {
    /// Construct an empty in-memory session notes backend.
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl SessionNotesBackend for InMemoryNotesBackend {
    async fn upsert_note(
        &self,
        session_id: SessionId,
        note: SessionNote,
    ) -> Result<SessionNote, InteractError> {
        validate_session_note(&note)?;
        let mut guard = self.sessions.lock().map_err(|_| InteractError::Storage {
            context: "lock in-memory notes store",
            reason: "store mutex poisoned".to_owned(),
        })?;
        let bucket = guard.entry(session_id).or_default();
        if !bucket.contains_key(&note.id) && bucket.len() >= MAX_SESSION_NOTES {
            return Err(InteractError::Contract(
                ContractError::SchemaLimitExceeded {
                    field: "session_notes",
                    max: MAX_SESSION_NOTES,
                    actual: bucket.len().saturating_add(1),
                },
            ));
        }
        bucket.insert(note.id.clone(), note.clone());
        Ok(note)
    }

    async fn list_notes(&self, session_id: SessionId) -> Result<Vec<SessionNote>, InteractError> {
        let guard = self.sessions.lock().map_err(|_| InteractError::Storage {
            context: "lock in-memory notes store",
            reason: "store mutex poisoned".to_owned(),
        })?;
        let mut notes: Vec<SessionNote> = guard
            .get(&session_id)
            .map_or_default(|bucket| bucket.values().cloned().collect());
        sort_session_notes(&mut notes);
        Ok(notes)
    }

    async fn set_pinned(
        &self,
        session_id: SessionId,
        note_id: &SessionNoteId,
        pinned: bool,
    ) -> Result<SessionNote, InteractError> {
        let mut guard = self.sessions.lock().map_err(|_| InteractError::Storage {
            context: "lock in-memory notes store",
            reason: "store mutex poisoned".to_owned(),
        })?;
        let Some(bucket) = guard.get_mut(&session_id) else {
            return Err(InteractError::NotFound {
                entity: "session_note",
                id: note_id.to_string(),
            });
        };
        let Some(existing) = bucket.get_mut(note_id) else {
            return Err(InteractError::NotFound {
                entity: "session_note",
                id: note_id.to_string(),
            });
        };
        existing.pinned = pinned;
        Ok(existing.clone())
    }

    async fn remove_note(
        &self,
        session_id: SessionId,
        note_id: &SessionNoteId,
    ) -> Result<bool, InteractError> {
        let mut guard = self.sessions.lock().map_err(|_| InteractError::Storage {
            context: "lock in-memory notes store",
            reason: "store mutex poisoned".to_owned(),
        })?;
        Ok(guard
            .get_mut(&session_id)
            .is_some_and(|bucket| bucket.remove(note_id).is_some()))
    }

    async fn clear_notes(
        &self,
        session_id: SessionId,
        preserve_pinned: bool,
    ) -> Result<usize, InteractError> {
        let mut guard = self.sessions.lock().map_err(|_| InteractError::Storage {
            context: "lock in-memory notes store",
            reason: "store mutex poisoned".to_owned(),
        })?;
        let Some(bucket) = guard.get_mut(&session_id) else {
            return Ok(0);
        };
        let before = bucket.len();
        if preserve_pinned {
            bucket.retain(|_, note| note.pinned);
        } else {
            bucket.clear();
        }
        Ok(before.saturating_sub(bucket.len()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedNotesFile {
    schema_version: u32,
    session_id: SessionId,
    notes: Vec<SessionNote>,
}

/// Symlink-safe atomic file [`SessionNotesBackend`] backed by [`ConfinedRoot`].
pub struct ConfinedFileNotesBackend {
    root: Arc<ConfinedRoot>,
    write_lock: Mutex<()>,
}

impl fmt::Debug for ConfinedFileNotesBackend {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConfinedFileNotesBackend")
            .finish_non_exhaustive()
    }
}

impl ConfinedFileNotesBackend {
    /// Open `root_dir` as a confined root directory for per-session note snapshots.
    pub fn open(root_dir: &Path) -> Result<Self, InteractError> {
        let root = ConfinedRoot::open(root_dir).map_err(|error| InteractError::Storage {
            context: "open confined notes root",
            reason: error.to_string(),
        })?;
        Ok(Self::from_confined_root(Arc::new(root)))
    }

    /// Wrap an already-opened [`ConfinedRoot`].
    pub fn from_confined_root(root: Arc<ConfinedRoot>) -> Self {
        Self {
            root,
            write_lock: Mutex::new(()),
        }
    }

    fn read_unlocked(&self, session_id: SessionId) -> Result<Vec<SessionNote>, InteractError> {
        let file_name = session_notes_file_name(session_id);
        let bounded = match self
            .root
            .read_file_bounded(&file_name, MAX_NOTES_FILE_BYTES)
        {
            Ok(read) => read,
            Err(FsSafeError::NotFound { .. }) => return Ok(Vec::new()),
            Err(error) => {
                return Err(InteractError::Storage {
                    context: "read session notes",
                    reason: error.to_string(),
                });
            }
        };
        if bounded.truncated {
            return Err(InteractError::LimitExceeded {
                field: "session_notes.file_bytes",
                max: MAX_NOTES_FILE_BYTES,
                actual: usize::try_from(bounded.total_size_bytes).unwrap_or(usize::MAX),
            });
        }
        let parsed: PersistedNotesFile =
            serde_json::from_slice(&bounded.bytes).map_err(|error| InteractError::Storage {
                context: "parse session notes JSON",
                reason: error.to_string(),
            })?;
        if parsed.schema_version != NOTES_SCHEMA_VERSION {
            return Err(InteractError::Storage {
                context: "verify session notes schema",
                reason: format!(
                    "unsupported notes schema version {} (expected {NOTES_SCHEMA_VERSION})",
                    parsed.schema_version
                ),
            });
        }
        if parsed.session_id != session_id {
            return Err(InteractError::Storage {
                context: "verify session notes owner",
                reason: format!(
                    "persisted notes belong to session {}, expected {}",
                    parsed.session_id.as_u64(),
                    session_id.as_u64()
                ),
            });
        }
        validate_note_collection(&parsed.notes)?;
        let mut notes = parsed.notes;
        sort_session_notes(&mut notes);
        Ok(notes)
    }

    fn write_unlocked(
        &self,
        session_id: SessionId,
        notes: &mut [SessionNote],
    ) -> Result<(), InteractError> {
        validate_note_collection(notes)?;
        sort_session_notes(notes);
        let payload = PersistedNotesFile {
            schema_version: NOTES_SCHEMA_VERSION,
            session_id,
            notes: notes.to_vec(),
        };
        let bytes =
            serde_json::to_vec_pretty(&payload).map_err(|error| InteractError::Storage {
                context: "serialize session notes JSON",
                reason: error.to_string(),
            })?;
        if bytes.len() > MAX_NOTES_FILE_BYTES {
            return Err(InteractError::LimitExceeded {
                field: "session_notes.file_bytes",
                max: MAX_NOTES_FILE_BYTES,
                actual: bytes.len(),
            });
        }
        let file_name = session_notes_file_name(session_id);
        self.root
            .write_file_atomic(&file_name, &bytes, false, true)
            .map_err(|error| InteractError::Storage {
                context: "atomic write session notes",
                reason: error.to_string(),
            })
    }
}

#[async_trait]
impl SessionNotesBackend for ConfinedFileNotesBackend {
    async fn upsert_note(
        &self,
        session_id: SessionId,
        note: SessionNote,
    ) -> Result<SessionNote, InteractError> {
        validate_session_note(&note)?;
        let _guard = self.write_lock.lock().map_err(|_| InteractError::Storage {
            context: "lock file notes store",
            reason: "store mutex poisoned".to_owned(),
        })?;
        let mut notes = self.read_unlocked(session_id)?;
        if let Some(existing) = notes.iter_mut().find(|entry| entry.id == note.id) {
            *existing = note.clone();
        } else {
            if notes.len() >= MAX_SESSION_NOTES {
                return Err(InteractError::Contract(
                    ContractError::SchemaLimitExceeded {
                        field: "session_notes",
                        max: MAX_SESSION_NOTES,
                        actual: notes.len().saturating_add(1),
                    },
                ));
            }
            notes.push(note.clone());
        }
        self.write_unlocked(session_id, &mut notes)?;
        Ok(note)
    }

    async fn list_notes(&self, session_id: SessionId) -> Result<Vec<SessionNote>, InteractError> {
        let _guard = self.write_lock.lock().map_err(|_| InteractError::Storage {
            context: "lock file notes store",
            reason: "store mutex poisoned".to_owned(),
        })?;
        self.read_unlocked(session_id)
    }

    async fn set_pinned(
        &self,
        session_id: SessionId,
        note_id: &SessionNoteId,
        pinned: bool,
    ) -> Result<SessionNote, InteractError> {
        let _guard = self.write_lock.lock().map_err(|_| InteractError::Storage {
            context: "lock file notes store",
            reason: "store mutex poisoned".to_owned(),
        })?;
        let mut notes = self.read_unlocked(session_id)?;
        let Some(existing) = notes.iter_mut().find(|entry| &entry.id == note_id) else {
            return Err(InteractError::NotFound {
                entity: "session_note",
                id: note_id.to_string(),
            });
        };
        existing.pinned = pinned;
        let updated = existing.clone();
        self.write_unlocked(session_id, &mut notes)?;
        Ok(updated)
    }

    async fn remove_note(
        &self,
        session_id: SessionId,
        note_id: &SessionNoteId,
    ) -> Result<bool, InteractError> {
        let _guard = self.write_lock.lock().map_err(|_| InteractError::Storage {
            context: "lock file notes store",
            reason: "store mutex poisoned".to_owned(),
        })?;
        let mut notes = self.read_unlocked(session_id)?;
        let before = notes.len();
        notes.retain(|entry| &entry.id != note_id);
        let removed = notes.len().cmp(&before) == Ordering::Less;
        if removed {
            self.write_unlocked(session_id, &mut notes)?;
        }
        Ok(removed)
    }

    async fn clear_notes(
        &self,
        session_id: SessionId,
        preserve_pinned: bool,
    ) -> Result<usize, InteractError> {
        let _guard = self.write_lock.lock().map_err(|_| InteractError::Storage {
            context: "lock file notes store",
            reason: "store mutex poisoned".to_owned(),
        })?;
        let mut notes = self.read_unlocked(session_id)?;
        let before = notes.len();
        if preserve_pinned {
            notes.retain(|entry| entry.pinned);
        } else {
            notes.clear();
        }
        let removed = before.saturating_sub(notes.len());
        if removed > 0 {
            self.write_unlocked(session_id, &mut notes)?;
        }
        Ok(removed)
    }
}

fn validate_session_note(note: &SessionNote) -> Result<(), InteractError> {
    note.validate()?;
    validate_note_id_terminal_safe(&note.id)?;
    validate_note_body_terminal_non_blank(&note.body)?;
    Ok(())
}

fn validate_note_collection(notes: &[SessionNote]) -> Result<(), InteractError> {
    if notes.len() > MAX_SESSION_NOTES {
        return Err(InteractError::Contract(
            ContractError::SchemaLimitExceeded {
                field: "session_notes",
                max: MAX_SESSION_NOTES,
                actual: notes.len(),
            },
        ));
    }
    let mut seen_ids = BTreeSet::new();
    for note in notes {
        validate_session_note(note)?;
        if !seen_ids.insert(note.id.as_str()) {
            return Err(InteractError::DuplicateId {
                entity: "session_note",
                id: note.id.to_string(),
            });
        }
    }
    Ok(())
}
