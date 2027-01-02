//! What the local index knows about the files of a store without opening them.
//!
//! On a cloud mount opening a file can take a quarter of a second, listing a
//! whole store less than one. `hm doctor` therefore asks here first and opens
//! only what changed since the index read it.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::{
    CanonicalScan, IndexEntry, IndexError, PreviousGeneration, RowFiles, RowOrigin,
    UNKNOWN_IDENTITY, event_path_of, header_generation_valid, header_rows_identified, identity_key,
    row_identity, scan_canonical, scoped_index_path, wait_for_rebuild_lock, write_generation,
};
use crate::event::{self, MemoryEvent};
use crate::note::NoteFrontMatter;
use crate::write;

/// The rows of one index whose note and event are still the files the row was
/// read from, by path, size, and mtime: the rule by which [`super::update_index`]
/// keeps a row.
///
/// An edit that keeps both size and mtime is not noticed; only reading the file
/// can tell. Files that the listing cannot tell apart, or that are no regular
/// files, are never known.
#[derive(Debug)]
pub struct KnownFiles {
    store_root: PathBuf,
    index_path: PathBuf,
    /// The listing that the rows were compared with.
    scan: CanonicalScan,
    /// By the key of the note's path.
    notes: HashMap<String, KnownNote>,
    /// Key of the note, by the absolute path of its event.
    events: HashMap<PathBuf, String>,
}

/// A note that has not changed since the index read it.
#[derive(Debug)]
pub struct KnownNote {
    /// The row made from the note and its event.
    pub entry: IndexEntry,
    /// Absolute path of the event, when the note has one.
    pub event_path: Option<PathBuf>,
    /// Whether note and event name only each other, see [`pair_is_intact`].
    pub pair_intact: bool,
}

/// What a caller found out by reading both files of known notes.
#[derive(Debug, Default)]
pub struct ReadPairs {
    /// Notes that name, together with their event, only each other.
    pub intact: HashSet<PathBuf>,
    /// Notes whose files do not hold what their row says, although size and
    /// mtime are the same.
    pub outdated: HashSet<PathBuf>,
}

impl KnownFiles {
    /// Compare the index with a listing of the store. `None` when there is no
    /// index that says what its rows were read from.
    pub fn load(cache_dir: &Path, store_name: &str, store_root: &Path) -> Option<Self> {
        let index_path = scoped_index_path(cache_dir, store_name, store_root);
        let previous = identified_generation(&index_path, store_root)?;
        let scan = scan_canonical(store_root).ok()?;
        let mut notes = HashMap::new();
        let mut events = HashMap::new();
        for (entry, files) in previous
            .entries
            .into_iter()
            .zip(previous.header.row_files())
        {
            if files.identity == UNKNOWN_IDENTITY
                || files.identity != current_identity(&scan, &entry)
            {
                continue;
            }
            let event_path = match &entry.event_path {
                None => None,
                Some(_) => match real_event_path(store_root, &entry) {
                    Some(event_path) => Some(event_path),
                    // There is an event, but the row does not say where.
                    None => continue,
                },
            };
            let key = identity_key(&entry.note_path);
            if let Some(event_path) = &event_path {
                events.insert(event_path.clone(), key.clone());
            }
            let note = KnownNote {
                entry,
                event_path,
                pair_intact: files.pair_intact,
            };
            notes.insert(key, note);
        }
        Some(Self {
            store_root: store_root.to_owned(),
            index_path,
            scan,
            notes,
            events,
        })
    }

    /// The note at this path, if neither it nor its event has changed.
    pub fn note(&self, path: &Path) -> Option<&KnownNote> {
        self.notes.get(&self.key(path))
    }

    /// The note of the event at this path, if neither has changed.
    pub fn note_of_event(&self, path: &Path) -> Option<&KnownNote> {
        self.notes.get(self.events.get(path)?)
    }

    /// Note in the index what reading these pairs has shown: an intact one need
    /// not be opened by the next caller, and an outdated one is read again by
    /// the next update and by every caller until then.
    ///
    /// Changes no row. Gives up when another process keeps writing the index,
    /// and says whether the index has it now.
    pub fn record(
        &self,
        pairs: &ReadPairs,
        cache_dir: &Path,
        store_name: &str,
        options: &write::AtomicWriteOptions,
    ) -> Result<bool, IndexError> {
        let Some(_lock) = wait_for_rebuild_lock(cache_dir, store_name, &self.store_root)? else {
            return Ok(false);
        };
        let Some(current) = identified_generation(&self.index_path, &self.store_root) else {
            return Ok(false);
        };
        let keys = |notes: &HashSet<PathBuf>| {
            notes
                .iter()
                .map(|note| self.key(note))
                .collect::<HashSet<_>>()
        };
        let (intact, outdated) = (keys(&pairs.intact), keys(&pairs.outdated));
        let before = current.header.row_files();
        let mut files = before.clone();
        for (entry, files) in current.entries.iter().zip(&mut files) {
            // The row can be newer than the files this caller saw.
            if files.identity == UNKNOWN_IDENTITY
                || files.identity != current_identity(&self.scan, entry)
            {
                continue;
            }
            let key = identity_key(&entry.note_path);
            if outdated.contains(&key) {
                *files = RowFiles::default();
            } else if intact.contains(&key) {
                files.pair_intact = true;
            }
        }
        if files == before {
            return Ok(true);
        }
        // The time of the index file tells agents how old its memories are, and
        // rendered context is kept by it. Neither changes here.
        let modified = std::fs::metadata(&self.index_path).and_then(|index| index.modified());
        write_generation(
            &self.index_path,
            &current.header.fingerprint,
            &current.projection,
            &current.entries,
            RowOrigin {
                version: current.header.row_version,
                files,
            },
            options,
        )?;
        if let Ok(modified) = modified {
            let _ = std::fs::File::options()
                .write(true)
                .open(&self.index_path)
                .and_then(|index| index.set_modified(modified));
        }
        Ok(true)
    }

    fn key(&self, path: &Path) -> String {
        let relative = path.strip_prefix(&self.store_root).unwrap_or(path);
        identity_key(&relative.to_string_lossy())
    }
}

/// The published index, if it says what each of its rows was read from.
fn identified_generation(path: &Path, store_root: &Path) -> Option<PreviousGeneration> {
    PreviousGeneration::read(path, store_root).filter(|index| {
        header_generation_valid(&index.header, &index.entries)
            && header_rows_identified(&index.header, &index.entries)
    })
}

/// Identity that the files of this row have in `scan`, or [`UNKNOWN_IDENTITY`]
/// when the listing does not show exactly these files: it folds two names into
/// one, or leaves out an event that is a symbolic link, whose end it would not
/// notice either.
fn current_identity(scan: &CanonicalScan, entry: &IndexEntry) -> u64 {
    let Some(event_path) = event_path_of(entry) else {
        return UNKNOWN_IDENTITY;
    };
    let (note_key, event_key) = (identity_key(&entry.note_path), identity_key(&event_path));
    let event_hidden = entry.event_path.is_some() && !scan.identities.contains_key(&event_key);
    if event_hidden
        || [&note_key, &event_key]
            .iter()
            .any(|key| scan.shared_keys.contains(*key))
    {
        return UNKNOWN_IDENTITY;
    }
    row_identity(&scan.identities, &entry.note_path, &event_path)
}

/// Where the event of this row lies, in the spelling of its writer. Rows of a
/// case-insensitive store have only the folded one. `None` when the event gives
/// another day than the folder that it lies in: then that spelling is not known.
fn real_event_path(store_root: &Path, entry: &IndexEntry) -> Option<PathBuf> {
    let created_at = OffsetDateTime::parse(&entry.created_at, &Rfc3339).ok()?;
    let path = event::event_relative_path(&entry.id, created_at);
    let recorded = entry.event_path.as_deref()?;
    (identity_key(&path.to_string_lossy()) == identity_key(recorded)).then(|| store_root.join(path))
}

/// Whether a note and its event, as read, name only each other. As long as both
/// files stay as they are, nothing can be wrong with such a pair.
///
/// `note_path` is the store-relative path in its real spelling, `event` the one
/// found at the place that belongs to the note, with the note's id.
pub fn pair_is_intact(
    note: &NoteFrontMatter,
    note_path: &Path,
    event: Option<&MemoryEvent>,
) -> bool {
    let event_is_there = note
        .related_event_id
        .as_deref()
        .is_none_or(|id| id == note.id && event.is_some());
    let names_this_note = event.is_none_or(|event| {
        event.id == note.id
            && event
                .note_path
                .as_deref()
                .is_none_or(|named| Path::new(named) == note_path)
    });
    event_is_there && names_this_note
}
