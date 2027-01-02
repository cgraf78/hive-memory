//! Rebuildable local triage index.
//!
//! The index is a cache, not canonical memory. It stores one compact JSON line
//! per inbox note so search/context can filter by metadata before reading note
//! bodies. If it is deleted or stale, it can always be rebuilt from notes and
//! paired JSON events in the store root.

use crate::{curated, entity, note, project};
use crate::{event, path as memory_path, write};
use fs4::{FileExt, TryLockError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::fmt::{self, Display};
use std::fs::{self, File, OpenOptions};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use time::OffsetDateTime;

mod known;

pub use known::{KnownFiles, KnownNote, ReadPairs, pair_is_intact};

// Bumped to 9 when the freshness fingerprint started folding canonical file
// count and max file mtime alongside directory mtime, AND the JSONL index began
// carrying its fingerprint in an embedded header line. Older sidecar-based
// caches (schema 8 and earlier, header-less) are treated as stale and rebuilt.
// Bumped to 10 when the fingerprint added an order-independent XOR of per-file
// name hashes, so a delete+add netting the same file count under an
// mtime-preserving cloud sync still invalidates the cache. Schema-9 caches are
// treated as stale and rebuilt cleanly on first read. Bumped to 11 when the
// atomic header gained curated records, project aliases, and entity aliases for
// canonical-free lifecycle hook reads. Bumped to 12 when the header began
// authenticating the entry-row count, row content, and header-resident local
// projection so damage cannot be silently accepted as a complete generation.
//
// Deliberately NOT bumped when the per-file combine widened from names to
// (path, size, mtime): the combined value changes for every non-empty store,
// so every older cache already fails the freshness comparison and is rebuilt
// once. Keeping 12 lets an older and a newer `hm` on the same host (mid
// auto-update) keep serving each other's generation as a stale-while-
// revalidate hook view instead of treating it as unreadable. While both run,
// each still rebuilds whenever it reads the other's generation; that costs
// one canonical parse per alternation and ends when the old binary is gone.
const INDEX_FINGERPRINT_SCHEMA_VERSION: u32 = 12;

/// Store-relative trees the freshness fingerprint walks: every canonical
/// record recall can serve lives under one of these.
///
/// Shared with `hm sync-status`, whose bounded reachability probe lists the top
/// level of exactly these trees, so "reachable" tracks what recall reads. Every
/// non-generated directory of [`crate::store::CANONICAL_DIRS`] sits under one.
pub const FINGERPRINT_ROOTS: [&str; 5] =
    ["inbox/notes", "inbox/events", "rules", "people", "memories"];

/// Format version for the embedded index header line.
///
/// The header is the first physical line of `cache/indexes/<key>.jsonl`. It
/// publishes the freshness fingerprint INSIDE the data file so a single atomic
/// rename makes data and fingerprint visible together; a reader can no longer
/// validate a fingerprint against entries from a different rebuild run.
const INDEX_HEADER_FORMAT_VERSION: u32 = 1;

/// Version of the rules that turn a note and its event into an index row.
///
/// An update keeps the rows of unchanged files without reading those files, so
/// a change to what a row holds (parsing, entity extraction) must bump this.
/// Unlike the schema version above, a bump leaves the published index readable
/// for hooks while the rows are read again.
const INDEX_ROW_VERSION: u32 = 1;

/// Rules behind the rows of an index that names none, written by an `hm` from
/// before [`INDEX_ROW_VERSION`]. Never changes.
const UNNAMED_ROW_VERSION: u32 = 1;

/// How often one update starts over because files changed while it ran.
///
/// Rows read in an earlier round are kept, so a further round reads only what
/// changed meanwhile.
const MAX_UPDATE_ROUNDS: usize = 4;

/// How many notes an update may read after its deadline to gain one row.
const MAX_LATE_READS: usize = 16;

/// Cap on how many bytes a cached index file may be before a read declines it.
///
/// A torn or pathologically large synced file must not OOM the prompt hot path.
/// Real stores stay far under this: ~1 KiB per entry, so 256 MiB tolerates well
/// over 100k notes while still bounding a runaway/corrupt file. A file over the
/// cap is treated as a cache miss (rebuild), never a hard error.
const MAX_CACHED_INDEX_BYTES: u64 = 256 * 1024 * 1024;

/// One line in `cache/indexes/<store-alias>.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexEntry {
    /// Shared note/event id.
    pub id: String,
    /// Stable store manifest id.
    pub store_id: String,
    /// Note entry kind.
    pub entry_kind: note::EntryKind,
    /// Memory scope.
    pub scope: String,
    /// Optional project identity.
    pub project_id: Option<String>,
    /// Explicit agent-private audience.
    pub audience: Vec<String>,
    /// Tags used for filtering.
    pub tags: Vec<String>,
    /// Optional subject.
    pub subject: Option<String>,
    /// Writer confidence.
    pub confidence: note::Confidence,
    /// Optional RFC3339 timestamp when this fact starts being valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<String>,
    /// Optional RFC3339 timestamp when this fact stops being current.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_to: Option<String>,
    /// Explicit records superseded by this entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supersedes: Vec<String>,
    /// Optional explicit memory kind, used by inject classification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<note::MemoryKind>,
    /// Canonical entity ids extracted from subject, tags, kind, and body.
    ///
    /// This is cache metadata, not canonical user-authored memory. Rebuilds can
    /// recompute it from durable note/event fields whenever extraction rules
    /// change, and search can use it as one ranking signal without reparsing
    /// Markdown on the hot hook path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entities: Vec<entity::EntityId>,
    /// Classification provenance; used to derive pending LLM review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classified: Option<note::ClassifiedBy>,
    /// Agent that wrote the record.
    pub agent_id: String,
    /// Host that wrote the record.
    ///
    /// Carried so diagnostics can report per-host last-seen activity from the
    /// index alone — the cheap way to notice that another machine's writes
    /// have stopped arriving through cloud sync. Empty only for entries from
    /// an older cache schema, which the fingerprint bump rebuilds.
    #[serde(default)]
    pub host_id: String,
    /// RFC3339 creation timestamp.
    pub created_at: String,
    /// Parsed note body cached for warm search.
    ///
    /// The Markdown note remains canonical. This field is populated only by
    /// index rebuilds and is safe to discard; changing the cache schema bumps
    /// the fingerprint so existing caches are rebuilt before search trusts it.
    #[serde(default)]
    pub body: String,
    /// Store-relative Markdown note path.
    pub note_path: String,
    /// Store-relative JSON event path when present.
    pub event_path: Option<String>,
}

/// Input for rebuilding one store's local index.
#[derive(Debug, Clone)]
pub struct RebuildIndexInput<'a> {
    /// Local store alias used as the index filename.
    pub store_name: &'a str,
    /// Canonical store root.
    pub store_root: &'a Path,
    /// Configured cache directory.
    pub cache_dir: &'a Path,
    /// Atomic writer options for publishing the JSONL file.
    pub options: write::AtomicWriteOptions,
    /// Case behavior for store-relative metadata paths.
    pub path_case: memory_path::PathCase,
}

/// Input for reading an index with lazy freshness validation.
#[derive(Debug, Clone)]
pub struct LoadIndexInput<'a> {
    /// Local store alias used as the index filename.
    pub store_name: &'a str,
    /// Canonical store root.
    pub store_root: &'a Path,
    /// Configured cache directory.
    pub cache_dir: &'a Path,
    /// Atomic writer options for publishing rebuilt cache files.
    pub options: write::AtomicWriteOptions,
    /// Case behavior for store-relative metadata paths.
    pub path_case: memory_path::PathCase,
}

/// Result of rebuilding one store index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebuildIndexReport {
    /// Final index file path.
    pub path: PathBuf,
    /// Entries written to the index.
    pub entries: Vec<IndexEntry>,
    /// Best-available local hook projection, including curated records.
    pub projection: LocalIndexProjection,
    /// Non-fatal parse warnings.
    pub warnings: Vec<IndexWarning>,
    /// Whether this rebuild published a new cache generation.
    pub published: bool,
    /// Whether the returned generation represents the current canonical view.
    ///
    /// This remains true for an unchanged no-op rebuild and false when safety
    /// checks retain a previous generation after observing an unstable or
    /// regressing canonical snapshot.
    pub current: bool,
    /// New or changed notes that the deadline left unread. The published
    /// generation then holds everything read so far and the next update goes on
    /// from there.
    pub unread: usize,
    /// First reason why the index misses something that is in the store.
    ///
    /// Rows kept after their files vanished are no such reason: nothing is
    /// missing then, although `current` is false.
    pub shortfall: Option<IndexWarning>,
}

/// Result of loading or rebuilding one store index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadIndexReport {
    /// Final index file path.
    pub path: PathBuf,
    /// Entries read from or written to the index.
    pub entries: Vec<IndexEntry>,
    /// Best-available local hook projection, including curated records.
    pub projection: LocalIndexProjection,
    /// Non-fatal parse warnings from a rebuild.
    pub warnings: Vec<IndexWarning>,
    /// Whether the canonical store was parsed to refresh the cache.
    pub rebuilt: bool,
    /// Whether the next update can keep the rows of unchanged files.
    pub reusable: bool,
    /// New or changed notes that a deadline left unread.
    pub unread: usize,
}

/// Canonical-free read model consumed by latency-sensitive lifecycle hooks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalIndexProjection {
    /// Whether every observed eligible record was represented without warning.
    pub complete: bool,
    /// Remembered/raw and curated entries with project aliases normalized.
    pub entries: Vec<IndexEntry>,
    /// Every known project id mapped to a deterministic alias-family key.
    pub project_aliases: BTreeMap<String, String>,
    /// Built-in plus store-defined entity aliases used for prompt recall.
    pub entity_registry: entity::EntityRegistry,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct IndexFingerprint {
    // This is intentionally a cache schema, not a store schema. Bump it when
    // freshness semantics change so stale sidecars are rebuilt instead of being
    // silently trusted across releases. A change that already alters a field's
    // value for every non-empty store (see the v12 note on the constant) may
    // skip the bump, since no older cache can compare equal anyway.
    schema_version: u32,
    // Local cache directories can be shared by tests, alternate configs, and
    // renamed store aliases. Keep the root in the fingerprint as a second guard
    // against reading a same-named index from a different physical store.
    store_root: String,
    canonical_dirs: usize,
    latest_directory_modified_nanos: u128,
    // Canonical note/event FILE count and the newest file mtime are folded in
    // alongside directory mtime so adds/replaces that preserve a parent
    // directory's mtime — some cloud-sync arrivals land files with an older
    // mtime under an unchanged date dir — still invalidate the cache. Both are
    // computed during the same single walk that enumerates directories, so this
    // adds no extra directory traversal on the hot path (one extra `stat` per
    // file, which the OS dirent cache already warms during enumeration).
    canonical_files: usize,
    latest_file_modified_nanos: u128,
    // Order-independent combine of a hash of each canonical file's
    // (store-relative path, size, mtime). Count + newest mtime are aggregates
    // that cloud sync slips past: rclone/Drive preserve the writer's mtime and
    // Drive folder mtimes never move, so a delete+add netting the same count,
    // or an in-place rewrite (retag, classifier) whose mtime is older than some
    // other file, left every aggregate unchanged and the cache served the old
    // record until `hm refresh`. Per-file mtime catches any rewrite that carries
    // the writer's fresh mtime; size additionally catches one whose mtime looks
    // untouched. Path, size, and mtime all come from the stat the walk already
    // does, so this adds no syscall and no file read.
    //
    // The serialized key keeps its pre-widening name so older and newer `hm`
    // binaries can still parse each other's headers (see the schema comment).
    #[serde(rename = "canonical_names_combined")]
    canonical_files_combined: u64,
    entity_registry_modified_nanos: u128,
}

/// First physical line of a JSONL index file: the embedded freshness header.
///
/// Embedding the fingerprint in the data file is the atomicity fix: `rebuild_index`
/// publishes header + entries with one atomic rename, so a reader cannot pair a
/// "fresh" fingerprint with stale/partial entries from a different rebuild. The
/// distinctive `hm_index_format` key lets readers tell a header line apart from
/// an [`IndexEntry`] line (entries never carry that field).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct IndexHeader {
    /// Header line format version; gates header parsing independent of the
    /// freshness schema so the two can evolve separately.
    hm_index_format: u32,
    /// Freshness fingerprint this index was built against.
    fingerprint: IndexFingerprint,
    /// Number of JSONL entry rows published after this header.
    #[serde(default)]
    entry_count: usize,
    /// SHA-256 of the deterministically serialized entry rows.
    #[serde(default)]
    entries_sha256: String,
    /// SHA-256 of the serialized header-resident local projection.
    #[serde(default)]
    projection_sha256: String,
    /// Canonical-free hook read model published with the index generation.
    #[serde(default)]
    projection: Option<LocalIndexProjection>,
    /// Rules the rows were built with; 0 in files of an older `hm`.
    #[serde(default)]
    row_version: u32,
    /// For each row, in row order, the identity of the files it was read from
    /// (see [`row_identity`]), or [`UNKNOWN_IDENTITY`] when the row has to be
    /// read again. Empty in files of an older `hm`.
    #[serde(default)]
    row_identities: Vec<u64>,
    /// For each row, in row order, whether its note and event are known to name
    /// only each other (see [`pair_is_intact`]). Empty in files of an older
    /// `hm`, which drops it again when it writes the index.
    ///
    /// Not in the rows: an older `hm` takes a row with a field that it does not
    /// know for a damaged one.
    #[serde(default)]
    row_pairs_intact: Vec<bool>,
}

impl IndexHeader {
    fn row_files(&self) -> Vec<RowFiles> {
        let intact = self.row_pairs_intact.iter().copied();
        self.row_identities
            .iter()
            .zip(intact.chain(std::iter::repeat(false)))
            .map(|(identity, pair_intact)| RowFiles {
                identity: *identity,
                pair_intact,
            })
            .collect()
    }
}

/// What an index says about the files that one of its rows was read from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RowFiles {
    identity: u64,
    pair_intact: bool,
}

/// Identity of a row whose files have to be read again; the default.
const UNKNOWN_IDENTITY: u64 = 0;

/// Non-fatal index rebuild warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexWarning {
    /// Path that caused the warning.
    pub path: PathBuf,
    /// Human-readable warning.
    pub message: String,
}

/// Index rebuild/read failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexError {
    /// Filesystem operation failed.
    Io {
        /// Operation that failed.
        action: &'static str,
        /// Path involved in the failure.
        path: PathBuf,
        /// Original error rendered for CLI diagnostics.
        message: String,
    },
    /// JSONL serialization or parsing failed.
    Json(String),
    /// Timestamp in note metadata was invalid.
    InvalidTimestamp {
        /// Path containing the bad timestamp.
        path: PathBuf,
        /// Invalid timestamp value.
        value: String,
    },
    /// Entity registry could not be loaded.
    EntityRegistry(String),
    /// Curated or project-alias projection could not be built.
    Projection(String),
}

impl Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                action,
                path,
                message,
            } => write!(f, "failed to {action} {}: {message}", path.display()),
            Self::Json(message) => write!(f, "failed to process index JSON: {message}"),
            Self::InvalidTimestamp { path, value } => {
                write!(f, "invalid note timestamp in {}: {value}", path.display())
            }
            Self::EntityRegistry(message) => write!(f, "{message}"),
            Self::Projection(message) => write!(f, "{message}"),
        }
    }
}

impl Error for IndexError {}

/// Held advisory lock serializing rebuilds of one store's cache artifact.
///
/// The cache artifact (JSONL + Tantivy dir) is SHARED across agents and
/// sessions, so the rebuild lock is keyed by the store CACHE KEY rather than by
/// agent/session identity — that is the wrong granularity for a shared file. It
/// is a host-local `flock`, not a distributed lock: it only serializes rebuilds
/// on this machine; another host rebuilds its own synced copy independently.
///
/// The lock lives under `cache_dir/locks/index/`, never inside a synced store,
/// and uses a different path namespace from the hook session refresh lock
/// (`state_dir/locks/refresh/...`), so the two locks can never nest into a
/// deadlock even when `hm refresh` holds both at once.
#[derive(Debug)]
pub struct RebuildLock {
    file: File,
    /// Lock file path, exposed for diagnostics and tests.
    pub path: PathBuf,
}

impl Drop for RebuildLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

/// Return the rebuild lock path for one store cache key under `cache_dir`.
fn rebuild_lock_path(cache_dir: &Path, store_name: &str, store_root: &Path) -> PathBuf {
    cache_dir
        .join("locks")
        .join("index")
        .join(format!("{}.lock", store_cache_key(store_name, store_root)))
}

/// Try to acquire the non-blocking rebuild lock for one store cache key.
///
/// `Ok(None)` means another rebuild is already running on this host for the same
/// cache artifact. Any other I/O error surfaces so the caller knows local
/// coordination state is untrustworthy.
pub fn try_rebuild_lock(
    cache_dir: &Path,
    store_name: &str,
    store_root: &Path,
) -> Result<Option<RebuildLock>, IndexError> {
    let path = rebuild_lock_path(cache_dir, store_name, store_root);
    let Some(parent) = path.parent() else {
        return Err(IndexError::Io {
            action: "create rebuild lock parent",
            path,
            message: "lock path has no parent".to_owned(),
        });
    };
    fs::create_dir_all(parent)
        .map_err(|err| io_error("create rebuild lock parent", parent, err))?;
    for _ in 0..4 {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|err| io_error("open rebuild lock", &path, err))?;
        match FileExt::try_lock(&file) {
            Ok(()) => match lock_path_matches_file(&file, &path) {
                Ok(true) => return Ok(Some(RebuildLock { file, path })),
                Ok(false) => continue,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(io_error("verify rebuild lock", &path, err)),
            },
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(err)) => {
                return Err(io_error("lock rebuild", &path, err));
            }
        }
    }
    Err(IndexError::Projection(
        "rebuild lock path changed repeatedly during acquisition".to_owned(),
    ))
}

#[cfg(unix)]
fn lock_path_matches_file(file: &File, path: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;

    let open = file.metadata()?;
    let current = fs::metadata(path)?;
    Ok(open.dev() == current.dev() && open.ino() == current.ino())
}

#[cfg(not(unix))]
fn lock_path_matches_file(_file: &File, _path: &Path) -> std::io::Result<bool> {
    Ok(true)
}

/// Read a fresh index when possible, otherwise rebuild it from canonical files.
///
/// Context and search run on latency-sensitive hook paths. They should pay for
/// full Markdown/event parsing only when canonical inbox files changed; the
/// embedded-header fingerprint uses directory + per-file metadata (path, size,
/// mtime) so hot reads never open notes. That catches create/delete/rename and
/// in-place rewrites, including ones delivered by mtime-preserving cloud sync;
/// only an edit that keeps both the old size and the old mtime relies on an
/// explicit `hm refresh`, the same maintenance path hooks run after writes.
///
/// Concurrent rebuilds of the same store are serialized by a cache-key-scoped
/// advisory lock so two sessions cannot redundantly scan the store or fight over
/// the Tantivy writer. Interactive contenders condition-wait for the current
/// owner, then consume its fresh publication or take ownership themselves.
///
/// Only new and changed files are read (see [`update_index`]).
pub fn load_or_rebuild_index(input: LoadIndexInput<'_>) -> Result<LoadIndexReport, IndexError> {
    load_index(&input, None, load_fresh_index)
}

/// [`load_or_rebuild_index`] that stops reading files at `deadline`.
///
/// What was read until then is published and returned, with a warning that says
/// how much is missing. The walk over the store is not bounded: a caller that
/// must not wait for a hanging mount runs this on a thread of its own.
///
/// When the index was fresh, the projection holds only the curated entries:
/// a second copy of all rows would be a noticeable part of a warm search.
pub fn load_or_update_index(
    input: LoadIndexInput<'_>,
    deadline: Option<Instant>,
) -> Result<LoadIndexReport, IndexError> {
    load_index(&input, deadline, load_fresh_rows)
}

fn load_index(
    input: &LoadIndexInput<'_>,
    deadline: Option<Instant>,
    load_fresh: fn(&LoadIndexInput<'_>) -> Result<Option<LoadIndexReport>, IndexError>,
) -> Result<LoadIndexReport, IndexError> {
    if let Some(report) = load_fresh(input)? {
        return Ok(report);
    }

    let started = std::time::Instant::now();
    let mut contended = false;
    let _lock = loop {
        match try_rebuild_lock(input.cache_dir, input.store_name, input.store_root)? {
            Some(lock) => break Some(lock),
            None => {
                contended = true;
                if started.elapsed() >= std::time::Duration::from_secs(1) {
                    if let Some(mut report) = load_cached_index(input)? {
                        report.warnings.push(IndexWarning {
                            path: report.path.clone(),
                            message: "served the previous local generation after waiting one second for an index rebuild"
                                .to_owned(),
                        });
                        return Ok(report);
                    }
                    return Err(IndexError::Projection(
                        "index rebuild did not publish within one second".to_owned(),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    };
    // The previous owner may have published while we waited. Validate once
    // after acquiring the cheap local lock; never repeatedly rescan a cloud
    // tree inside the contention loop.
    if contended && let Some(report) = load_fresh(input)? {
        return Ok(report);
    }

    let report = update_index(
        RebuildIndexInput {
            store_name: input.store_name,
            store_root: input.store_root,
            cache_dir: input.cache_dir,
            options: input.options.clone(),
            path_case: input.path_case,
        },
        deadline,
    )?;
    Ok(LoadIndexReport {
        path: report.path,
        entries: report.entries,
        projection: report.projection,
        warnings: report.warnings,
        rebuilt: report.published,
        reusable: true,
        unread: report.unread,
    })
}

/// Read a fresh cached index without rebuilding stale or missing cache files.
///
/// Callers that need freshness but cannot safely rebuild can use this contract
/// to degrade on a cache miss instead of turning a latency-sensitive boundary
/// into a full store scan.
pub fn load_fresh_index(input: &LoadIndexInput<'_>) -> Result<Option<LoadIndexReport>, IndexError> {
    Ok(load_fresh_rows(input)?.map(|report| LoadIndexReport {
        projection: hydrate_local_projection(report.projection, &report.entries),
        ..report
    }))
}

/// [`load_fresh_index`] with only the curated entries in the projection.
fn load_fresh_rows(input: &LoadIndexInput<'_>) -> Result<Option<LoadIndexReport>, IndexError> {
    let path = scoped_index_path(input.cache_dir, input.store_name, input.store_root);
    if let Some((header, entries)) = read_fresh_generation(&path, input.store_root)? {
        let reusable = header_rows_identified(&header, &entries);
        let projection = header.projection.expect("checked projection");
        let warnings = incomplete_projection_warnings(&path, &projection);
        return Ok(Some(LoadIndexReport {
            path,
            entries,
            projection,
            warnings,
            rebuilt: false,
            reusable,
            unread: 0,
        }));
    }

    Ok(None)
}

/// Whether the cached index for a store is current, without rebuilding it.
///
/// True exactly when [`load_or_rebuild_index`] would serve the cached file as
/// fresh without rebuilding (its one-second lock-contention fallback aside):
/// it exists, carries a valid generation of this schema, and was built from
/// the same canonical file set (paths, sizes, mtimes) the store holds now. Unlike a
/// newest-mtime comparison this also notices deletions and synced arrivals
/// whose preserved mtime is older than the index. Costs the same canonical
/// walk as a hot read; fails only when that walk does.
pub fn index_is_fresh(
    cache_dir: &Path,
    store_name: &str,
    store_root: &Path,
) -> Result<bool, IndexError> {
    let path = scoped_index_path(cache_dir, store_name, store_root);
    Ok(read_fresh_generation(&path, store_root)?.is_some())
}

/// Read the index at `path` when its generation is valid and its fingerprint
/// matches `store_root`'s canonical files right now.
fn read_fresh_generation(
    path: &Path,
    store_root: &Path,
) -> Result<Option<(IndexHeader, Vec<IndexEntry>)>, IndexError> {
    let current = canonical_fingerprint(store_root)?;
    // The fingerprint now lives in the index file's header, so one read both
    // proves freshness and yields entries — and the fingerprint can never refer
    // to a different rebuild's data. A missing/old-format header, a stale
    // fingerprint, an oversized file, or any read/parse error is a cache miss
    // (rebuild), never a hard error on this latency-sensitive boundary.
    if let Ok((Some(header), entries)) = read_index_inner(path)
        && header.fingerprint == current
        && header_generation_valid(&header, &entries)
    {
        return Ok(Some((header, entries)));
    }
    Ok(None)
}

/// Read a locally cached hook projection without touching the canonical root.
///
/// This is intentionally weaker than [`load_fresh_index`]: lifecycle hooks use
/// it for stale-while-revalidate reads, while an out-of-band refresh updates the
/// atomic projection for later invocations.
pub fn load_cached_index(
    input: &LoadIndexInput<'_>,
) -> Result<Option<LoadIndexReport>, IndexError> {
    let path = scoped_index_path(input.cache_dir, input.store_name, input.store_root);
    // Prompt-submit is the most latency-sensitive boundary and must degrade, not
    // fail. A torn write or a partially synced line previously made the whole
    // read return `Err` and bubbled up as a hard error; now any unreadable
    // header (missing, old-format, oversized, or corrupt) is simply a cache miss
    // that callers turn into a rebuild. Per-line corruption inside the body is
    // already tolerated by `read_index_with_fingerprint` (skip-and-warn).
    let Ok((Some(header), entries)) = read_index_inner(&path) else {
        return Ok(None);
    };
    if header.fingerprint.store_root != input.store_root.display().to_string() {
        return Ok(None);
    }
    let reusable = header_rows_identified(&header, &entries);
    let projection = match header.fingerprint.schema_version {
        INDEX_FINGERPRINT_SCHEMA_VERSION if header_generation_valid(&header, &entries) => {
            header.projection.expect("validated projection")
        }
        // Schema 10 already carries full remembered bodies. Serve that
        // degraded local view while detached hydration publishes a verifiable
        // current generation; it can never qualify as fresh above.
        10 => LocalIndexProjection {
            complete: false,
            entries: Vec::new(),
            project_aliases: BTreeMap::new(),
            entity_registry: entity::EntityRegistry::builtin(),
        },
        _ => return Ok(None),
    };
    let projection = hydrate_local_projection(projection, &entries);
    let warnings = incomplete_projection_warnings(&path, &projection);

    Ok(Some(LoadIndexReport {
        path,
        entries,
        projection,
        warnings,
        rebuilt: false,
        reusable,
        unread: 0,
    }))
}

fn incomplete_projection_warnings(
    path: &Path,
    projection: &LocalIndexProjection,
) -> Vec<IndexWarning> {
    if projection.complete {
        Vec::new()
    } else {
        vec![IndexWarning {
            path: path.to_path_buf(),
            message: "using a best-available incomplete local index snapshot; background refresh will retry omitted canonical records"
                .to_owned(),
        }]
    }
}

/// Rebuild one store's JSONL triage index from canonical inbox files.
///
/// Reads every file. On a cloud mount that is one download per file, so only an
/// explicit refresh does it; everything else uses [`update_index`].
///
/// Rebuilds are intentionally deterministic: note paths are sorted before
/// parsing, and entries are written in path order. Paired event metadata wins
/// when it parses cleanly; malformed events warn and fall back to note metadata
/// so one bad sidecar does not make the whole index unusable.
pub fn rebuild_index(input: RebuildIndexInput<'_>) -> Result<RebuildIndexReport, IndexError> {
    rebuild_index_with_policy(input, false, None)
}

/// Bring one store's index up to date, reading only new and changed files.
///
/// A row is kept without reading its files when path, size, and mtime of the
/// note and of its event are those it was built from: the same rule by which
/// [`load_fresh_index`] trusts a whole index. An edit that keeps both size and
/// mtime therefore needs [`rebuild_index`].
///
/// Past `deadline` no further file is read. The generation published then
/// covers what was read, never counts as fresh, and the next update reads the
/// rest. Notes are read newest first, and each update gains at least one row
/// unless many newer notes cannot be used.
pub fn update_index(
    input: RebuildIndexInput<'_>,
    deadline: Option<Instant>,
) -> Result<RebuildIndexReport, IndexError> {
    rebuild_index_with_policy(input, true, deadline)
}

/// The published generation an index update starts from.
struct PreviousGeneration {
    header: IndexHeader,
    entries: Vec<IndexEntry>,
    projection: LocalIndexProjection,
}

impl PreviousGeneration {
    fn read(path: &Path, store_root: &Path) -> Option<Self> {
        let (header, entries) = read_index_inner(path).ok()?;
        let header = header?;
        if header.fingerprint.store_root != store_root.display().to_string() {
            return None;
        }
        let projection = previous_local_projection(&header, &entries)?;
        Some(Self {
            header,
            entries,
            projection,
        })
    }

    /// Rows that an update can keep, by note path, with the identity of the
    /// files they were read from.
    fn reusable_rows(&self, scan: &CanonicalScan, registry: &entity::EntityRegistry) -> KnownRows {
        // Entity ids in a row come from the registry it was built with.
        if !header_generation_valid(&self.header, &self.entries)
            || self.projection.entity_registry != *registry
        {
            return KnownRows::new();
        }
        if header_rows_identified(&self.header, &self.entries) {
            return self
                .entries
                .iter()
                .zip(self.header.row_files())
                .filter(|(_, files)| files.identity != UNKNOWN_IDENTITY)
                .map(|(entry, files)| (entry.note_path.clone(), (files, entry.clone())))
                .collect();
        }
        if INDEX_ROW_VERSION != UNNAMED_ROW_VERSION
            || self.header.row_version != 0
            || !self.header.row_identities.is_empty()
            || !self.projection.complete
        {
            return KnownRows::new();
        }
        // An older `hm` recorded only the sum over all files. If that sum is
        // still right without the files that no row knows, then no other file
        // changed, and today's identities are those the rows were read from.
        let mut unclaimed = scan.identities.clone();
        let mut rows = KnownRows::new();
        for entry in &self.entries {
            let Some(event_path) = event_path_of(entry) else {
                return KnownRows::new();
            };
            let identity = row_identity(&scan.identities, &entry.note_path, &event_path);
            unclaimed.remove(&identity_key(&entry.note_path));
            unclaimed.remove(&identity_key(&event_path));
            if identity != UNKNOWN_IDENTITY {
                let files = RowFiles {
                    identity,
                    pair_intact: false,
                };
                rows.insert(entry.note_path.clone(), (files, entry.clone()));
            }
        }
        let new_files = unclaimed
            .iter()
            .filter(|(path, _)| path.starts_with("inbox/"))
            .fold(0u64, |sum, (_, identity)| sum.wrapping_add(*identity));
        if scan.files_combined.wrapping_sub(new_files)
            == self.header.fingerprint.canonical_files_combined
        {
            rows
        } else {
            KnownRows::new()
        }
    }
}

/// Rows by note path, with what is known of the files they were read from.
type KnownRows = HashMap<String, (RowFiles, IndexEntry)>;

fn rebuild_index_with_policy(
    input: RebuildIndexInput<'_>,
    keep_unchanged: bool,
    deadline: Option<Instant>,
) -> Result<RebuildIndexReport, IndexError> {
    let path = scoped_index_path(input.cache_dir, input.store_name, input.store_root);
    let previous = PreviousGeneration::read(&path, input.store_root);
    let mut earlier_round: Option<(entity::EntityRegistry, KnownRows)> = None;
    let mut warnings = Vec::new();
    for _ in 0..MAX_UPDATE_ROUNDS {
        let before = scan_canonical(input.store_root)?;
        // Loaded after the scan, which holds its time: a later change makes the
        // scans differ, and the next round starts with the new registry.
        let registry = entity::EntityRegistry::load_for_store(input.store_root)
            .map_err(|err| IndexError::EntityRegistry(err.to_string()))?;
        let mut known = match earlier_round.take() {
            // Rows carry entity ids of the registry they were built with.
            Some((used, known)) if used == registry => known,
            _ => match &previous {
                Some(previous) if keep_unchanged => previous.reusable_rows(&before, &registry),
                _ => KnownRows::new(),
            },
        };
        warnings.clear();
        let candidate = read_rows(
            &input,
            &before,
            &registry,
            &mut known,
            deadline,
            &mut warnings,
        )?;
        let published = publish_rows(
            &input,
            &path,
            previous.as_ref(),
            &before,
            &registry,
            candidate,
            &mut warnings,
        )?;
        if let Some(report) = published {
            return Ok(report);
        }
        earlier_round = Some((registry, known));
    }
    match previous {
        Some(previous) => {
            let shortfall = IndexWarning {
                path: input.store_root.to_path_buf(),
                message: "retained last known good index: canonical view changed during rebuild"
                    .to_owned(),
            };
            warnings.push(shortfall.clone());
            Ok(RebuildIndexReport {
                path,
                entries: previous.entries,
                projection: previous.projection,
                warnings,
                published: false,
                current: false,
                unread: 0,
                shortfall: Some(shortfall),
            })
        }
        None => Err(IndexError::Projection(
            "canonical view changed during index rebuild; retry refresh".to_owned(),
        )),
    }
}

/// Rows of one pass over the notes, before they are published.
#[derive(Default)]
struct RowCandidate {
    entries: Vec<IndexEntry>,
    /// Files by note path; a row without them is read again next time.
    files: HashMap<String, RowFiles>,
    /// Notes the deadline left unread.
    unread: usize,
    /// Count and identity sum of the files of those notes, which the published
    /// fingerprint must not claim.
    unread_files: usize,
    unread_combined: u64,
}

/// Turn every note into a row: kept from `known` when its files are unchanged,
/// read otherwise. Rows read here are added to `known`.
fn read_rows(
    input: &RebuildIndexInput<'_>,
    scan: &CanonicalScan,
    registry: &entity::EntityRegistry,
    known: &mut KnownRows,
    deadline: Option<Instant>,
    warnings: &mut Vec<IndexWarning>,
) -> Result<RowCandidate, IndexError> {
    let mut candidate = RowCandidate::default();
    let mut gained = 0usize;
    let mut late_reads = 0usize;
    let notes = note_paths(&input.store_root.join("inbox/notes"))?
        .into_iter()
        .map(|path| {
            (
                relative_path(input.store_root, &path, input.path_case),
                path,
            )
        })
        .collect::<Vec<_>>();
    // Names that differ only in case share one row path when the store is taken
    // for case-insensitive. Such a path does not say which file a row came from,
    // so its notes are read each time.
    let mut times_seen = HashMap::<&str, usize>::new();
    for (relative, _) in &notes {
        *times_seen.entry(relative).or_default() += 1;
    }
    // Newest first: when the deadline cuts this short, the memories that are
    // most likely asked for are in.
    for (relative_note_path, note_path) in notes.iter().rev() {
        let ambiguous = times_seen[relative_note_path.as_str()] > 1;
        if !ambiguous
            && let Some((files, entry)) = known.get(relative_note_path)
            && let Some(event_path) = event_path_of(entry)
            && files.identity == row_identity(&scan.identities, relative_note_path, &event_path)
        {
            candidate.files.insert(relative_note_path.clone(), *files);
            candidate.entries.push(entry.clone());
            continue;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            // A damaged note is read each time and gains nothing, so it must
            // not use up the one read that brings every update further.
            if gained > 0 || late_reads >= MAX_LATE_READS {
                candidate.leave_unread(scan, note_path, input.store_root);
                continue;
            }
            late_reads += 1;
        }
        let warnings_before = warnings.len();
        let Some((entry, pair_intact)) =
            read_row(input, note_path, relative_note_path, registry, warnings)?
        else {
            continue;
        };
        if entry.event_path.is_none()
            && let Some(event_path) = derived_event_path(&entry)
            && scan.identities.contains_key(&identity_key(&event_path))
            && warnings.len() == warnings_before
        {
            warnings.push(IndexWarning {
                path: input.store_root.join(event_path),
                message: "event is in the store but could not be read".to_owned(),
            });
        }
        // A row with a warning is best effort: read it again next time.
        if !ambiguous
            && warnings.len() == warnings_before
            && let Some(event_path) = event_path_of(&entry)
        {
            let identity = row_identity(&scan.identities, relative_note_path, &event_path);
            if identity != UNKNOWN_IDENTITY {
                let files = RowFiles {
                    identity,
                    pair_intact,
                };
                known.insert(relative_note_path.clone(), (files, entry.clone()));
                candidate.files.insert(relative_note_path.clone(), files);
                gained += 1;
            }
        }
        candidate.entries.push(entry);
    }
    candidate.entries.reverse();
    Ok(candidate)
}

impl RowCandidate {
    fn leave_unread(&mut self, scan: &CanonicalScan, note_path: &Path, store_root: &Path) {
        self.unread += 1;
        // The note alone is enough: a fingerprint without it is never fresh.
        if let Ok(relative) = note_path.strip_prefix(store_root)
            && let Some(identity) = scan
                .identities
                .get(&identity_key(&relative.to_string_lossy()))
        {
            self.unread_files += 1;
            self.unread_combined = self.unread_combined.wrapping_add(*identity);
        }
    }
}

/// Read one note and its event from the store, and say whether they name only
/// each other. `None` when the note cannot be used; `warnings` then says why.
fn read_row(
    input: &RebuildIndexInput<'_>,
    note_path: &Path,
    relative_note_path: &str,
    registry: &entity::EntityRegistry,
    warnings: &mut Vec<IndexWarning>,
) -> Result<Option<(IndexEntry, bool)>, IndexError> {
    let contents = match fs::read_to_string(note_path) {
        Ok(contents) => contents,
        Err(err) => {
            warnings.push(IndexWarning {
                path: note_path.to_path_buf(),
                message: format!("read note: {err}"),
            });
            return Ok(None);
        }
    };
    let parsed = match note::parse_note(&contents) {
        Ok(note) => note,
        Err(err) => {
            warnings.push(IndexWarning {
                path: note_path.to_path_buf(),
                message: err.to_string(),
            });
            return Ok(None);
        }
    };

    let created_at = parse_rfc3339(relative_note_path, &parsed.front_matter.created_at)?;
    let expected_event_path = input.store_root.join(event::event_relative_path(
        &parsed.front_matter.id,
        created_at,
    ));
    let relative_event_path =
        relative_path(input.store_root, &expected_event_path, input.path_case);
    let event = read_paired_event(&expected_event_path, &parsed.front_matter.id, warnings);
    let pair_intact = note_path
        .strip_prefix(input.store_root)
        .is_ok_and(|note_path| pair_is_intact(&parsed.front_matter, note_path, event.as_ref()));
    let entry = entry_from_note(
        &parsed.front_matter,
        &parsed.body,
        relative_note_path,
        event.as_ref().map(|_| relative_event_path.as_str()),
        event.as_ref(),
        registry,
    );
    Ok(Some((entry, pair_intact)))
}

/// Publish the rows of one pass. `None` when files changed since `before`, so
/// that the rows may mix two states of the store.
fn publish_rows(
    input: &RebuildIndexInput<'_>,
    path: &Path,
    previous: Option<&PreviousGeneration>,
    before: &CanonicalScan,
    registry: &entity::EntityRegistry,
    candidate: RowCandidate,
    warnings: &mut Vec<IndexWarning>,
) -> Result<Option<RebuildIndexReport>, IndexError> {
    let RowCandidate {
        mut entries,
        mut files,
        unread,
        unread_files,
        unread_combined,
    } = candidate;
    let mut snapshot_restored = None;
    if let Some(previous) = previous {
        let restored = merge_regressed_snapshot(&previous.entries, &mut entries);
        for note_path in &restored {
            // Its files are missing or hidden right now: look again next time.
            files.remove(note_path);
        }
        // With unread notes, a restored row is an old version of one of them.
        if !restored.is_empty() && unread == 0 {
            snapshot_restored = Some(warnings.len());
            warnings.push(IndexWarning {
                path: input.store_root.to_path_buf(),
                message: format!(
                    "retained {} last-known-good entr{} while publishing other readable memories; canonical view observed {} files/{} parsed entries versus {} previous entries",
                    restored.len(),
                    if restored.len() == 1 { "y" } else { "ies" },
                    previous.header.fingerprint.canonical_files,
                    entries.len(),
                    previous.entries.len()
                ),
            });
        }
    }
    if unread > 0 {
        warnings.push(IndexWarning {
            path: input.store_root.to_path_buf(),
            message: format!(
                "{unread} new or changed {} not read yet, results can miss {}; the next refresh goes on",
                if unread == 1 { "memory" } else { "memories" },
                if unread == 1 { "it" } else { "them" },
            ),
        });
    }
    let (mut projection, projection_warnings) =
        build_local_projection(input.store_root, &entries, registry)?;
    if !projection_warnings.is_empty()
        && let Some(previous) = previous
    {
        restore_warned_curated_entries(
            input.store_root,
            &projection_warnings,
            &previous.projection,
            &mut projection,
        );
    }
    warnings.extend(projection_warnings);
    projection.complete &= warnings.is_empty();

    // Compute the fingerprint BEFORE serializing so it is published in the same
    // atomic rename as the entries it describes. This closes the two-file race:
    // a reader can no longer see a fresh fingerprint paired with stale/partial
    // data, because there is exactly one file and one rename.
    let mut fingerprint = canonical_fingerprint(input.store_root)?;
    if before.fingerprint(input.store_root) != fingerprint {
        return Ok(None);
    }
    // Claim only what was read, so that an unfinished index is never fresh.
    fingerprint.canonical_files -= unread_files;
    fingerprint.canonical_files_combined = fingerprint
        .canonical_files_combined
        .wrapping_sub(unread_combined);
    let row_files = entries
        .iter()
        .map(|entry| files.get(&entry.note_path).copied().unwrap_or_default())
        .collect::<Vec<_>>();
    let current = projection.complete && snapshot_restored.is_none();
    let shortfall = warnings
        .iter()
        .enumerate()
        .find(|(position, _)| Some(*position) != snapshot_restored)
        .map(|(_, warning)| warning.clone());
    let mut report = |entries, projection, published| RebuildIndexReport {
        path: path.to_path_buf(),
        entries,
        projection,
        warnings: std::mem::take(warnings),
        published,
        current,
        unread,
        shortfall: shortfall.clone(),
    };
    if let Some(previous) = previous
        && previous.header.fingerprint == fingerprint
        && previous.header.row_version == INDEX_ROW_VERSION
        && previous.header.row_files() == row_files
        && previous.entries == entries
        && previous.projection == projection
    {
        return Ok(Some(report(entries, projection, false)));
    }
    write_generation(
        path,
        &fingerprint,
        &projection,
        &entries,
        RowOrigin {
            version: INDEX_ROW_VERSION,
            files: row_files,
        },
        &input.options,
    )?;
    Ok(Some(report(entries, projection, true)))
}

/// Where the rows of a generation come from, as its header says it.
struct RowOrigin {
    version: u32,
    files: Vec<RowFiles>,
}

fn write_generation(
    path: &Path,
    fingerprint: &IndexFingerprint,
    projection: &LocalIndexProjection,
    entries: &[IndexEntry],
    rows: RowOrigin,
    options: &write::AtomicWriteOptions,
) -> Result<(), IndexError> {
    let jsonl = render_jsonl(fingerprint, projection, entries, rows)?;
    if jsonl.len() as u64 > MAX_CACHED_INDEX_BYTES {
        return Err(IndexError::Projection(format!(
            "rendered index is {} bytes, over the {MAX_CACHED_INDEX_BYTES}-byte cache cap",
            jsonl.len()
        )));
    }
    write::write_atomic(path, jsonl.as_bytes(), options).map_err(|err| IndexError::Io {
        action: "write index",
        path: path.to_path_buf(),
        message: err.to_string(),
    })?;
    Ok(())
}

/// Rows of an index to which [`add_written_note`] added one.
#[derive(Debug)]
pub struct AddedNote {
    /// All rows of the index.
    pub entries: Vec<IndexEntry>,
    /// Keeps other writers out until the caller has brought the full-text index
    /// to the same rows.
    pub lock: RebuildLock,
}

/// Take the index lock, waiting a moment for a process that has it.
fn wait_for_rebuild_lock(
    cache_dir: &Path,
    store_name: &str,
    store_root: &Path,
) -> Result<Option<RebuildLock>, IndexError> {
    let started = Instant::now();
    loop {
        match try_rebuild_lock(cache_dir, store_name, store_root)? {
            Some(lock) => return Ok(Some(lock)),
            None if started.elapsed() >= Duration::from_secs(1) => return Ok(None),
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// Add one note that this process just wrote to the published index.
///
/// Returns `None` when there is no index to add to, another process is writing
/// it, or the files change meanwhile or cannot be read without a warning; the
/// next refresh then brings the note.
/// Never walks the store, so it costs the same on a cloud mount as on a local
/// disk. The caller's memory is safe either way.
///
/// The fingerprint grows by exactly the files of this note. The index counts as
/// fresh afterwards only if nothing else changed.
pub fn add_written_note(
    input: &RebuildIndexInput<'_>,
    note_path: &Path,
    event_path: Option<&Path>,
) -> Result<Option<AddedNote>, IndexError> {
    let Some(lock) = wait_for_rebuild_lock(input.cache_dir, input.store_name, input.store_root)?
    else {
        return Ok(None);
    };
    let path = scoped_index_path(input.cache_dir, input.store_name, input.store_root);
    let Some(PreviousGeneration {
        header,
        mut entries,
        projection,
    }) = PreviousGeneration::read(&path, input.store_root)
    else {
        return Ok(None);
    };
    if !header_generation_valid(&header, &entries) {
        return Ok(None);
    }
    let relative_note_path = relative_path(input.store_root, note_path, input.path_case);
    let before = scan_files(input.store_root, note_path, event_path)?;
    let mut warnings = Vec::new();
    let Some((entry, pair_intact)) = read_row(
        input,
        note_path,
        &relative_note_path,
        &projection.entity_registry,
        &mut warnings,
    )?
    else {
        return Ok(None);
    };
    let files = scan_files(input.store_root, note_path, event_path)?;
    if files.identities != before.identities
        || entry.event_path.is_some() != event_path.is_some()
        || !warnings.is_empty()
    {
        return Ok(None);
    }
    if entries.iter().any(|other| other.id == entry.id) {
        return Ok(Some(AddedNote { entries, lock }));
    }
    let mut fingerprint = header.fingerprint.clone();
    fingerprint.canonical_files += files.files;
    fingerprint.canonical_files_combined = fingerprint
        .canonical_files_combined
        .wrapping_add(files.files_combined);
    fingerprint.latest_file_modified_nanos = fingerprint
        .latest_file_modified_nanos
        .max(files.latest_file_modified_nanos);
    let position = entries
        .iter()
        .position(|other| other.note_path > relative_note_path)
        .unwrap_or(entries.len());
    // Rows of other rules, or of an `hm` that named none, stay marked as such:
    // one new row says nothing about the others.
    let mut rows = RowOrigin {
        version: header.row_version,
        files: Vec::new(),
    };
    if header_rows_identified(&header, &entries) {
        rows.files = header.row_files();
        let identity = event_path_of(&entry).map_or(UNKNOWN_IDENTITY, |event_path| {
            row_identity(&files.identities, &relative_note_path, &event_path)
        });
        rows.files.insert(
            position,
            RowFiles {
                identity,
                pair_intact,
            },
        );
    }
    entries.insert(position, entry);
    write_generation(
        &path,
        &fingerprint,
        &projection,
        &entries,
        rows,
        &input.options,
    )?;
    Ok(Some(AddedNote { entries, lock }))
}

/// Scan only the files of one note.
fn scan_files(
    store_root: &Path,
    note_path: &Path,
    event_path: Option<&Path>,
) -> Result<CanonicalScan, IndexError> {
    let mut scan = CanonicalScan {
        root_len: store_root.as_os_str().as_encoded_bytes().len(),
        keep_identities: true,
        ..CanonicalScan::default()
    };
    for file in std::iter::once(note_path).chain(event_path) {
        let metadata = fs::metadata(file)
            .map_err(|err| io_error("read canonical file metadata", file, err))?;
        scan.add_file(file, &metadata)?;
    }
    Ok(scan)
}

/// Remove projections for vanished stores rooted in the OS temporary directory.
///
/// Cloud-backed roots are deliberately retained when unavailable: that local
/// snapshot is exactly what lifecycle hooks need during an outage. Temporary
/// stores are test/evaluation fixtures and cannot return after their root has
/// been deleted, so retaining those disposable indexes only leaks cache space.
pub fn prune_orphaned_temporary_indexes(cache_dir: &Path) -> Result<usize, IndexError> {
    let indexes = cache_dir.join("indexes");
    let entries = match fs::read_dir(&indexes) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            prune_unreferenced_index_locks(cache_dir, &indexes)?;
            return Ok(0);
        }
        Err(err) => return Err(io_error("read index cache", &indexes, err)),
    };
    let temp_root = std::env::temp_dir();
    let mut removed = 0;
    for entry in entries {
        let entry = entry.map_err(|err| io_error("read index cache entry", &indexes, err))?;
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let mut header = String::new();
        if std::io::BufReader::new(file)
            .read_line(&mut header)
            .is_err()
        {
            continue;
        }
        let Some(store_root) = serde_json::from_str::<serde_json::Value>(&header)
            .ok()
            .and_then(|value| {
                value
                    .pointer("/fingerprint/store_root")
                    .and_then(serde_json::Value::as_str)
                    .map(PathBuf::from)
            })
        else {
            continue;
        };
        if store_root.starts_with(&temp_root) && !store_root.exists() {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(io_error("remove orphaned index", &path, err)),
            }
            removed += 1;
        }
    }
    let entries = fs::read_dir(&indexes)
        .map_err(|err| io_error("read legacy fingerprint cache", &indexes, err))?;
    for entry in entries {
        let entry = entry.map_err(|err| io_error("read fingerprint cache entry", &indexes, err))?;
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(_key) = file_name.strip_suffix(".fingerprint.json") else {
            continue;
        };
        let Some(store_root) = fs::read_to_string(&path)
            .ok()
            .and_then(|contents| serde_json::from_str::<serde_json::Value>(&contents).ok())
            .and_then(|value| {
                value
                    .get("store_root")
                    .and_then(serde_json::Value::as_str)
                    .map(PathBuf::from)
            })
        else {
            continue;
        };
        if store_root.starts_with(&temp_root) && !store_root.exists() {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(io_error("remove legacy fingerprint", &path, err)),
            }
            removed += 1;
        }
    }
    prune_unreferenced_index_locks(cache_dir, &indexes)?;
    Ok(removed)
}

/// Remove zero-content coordination files after their cache artifacts vanish.
///
/// Lock files intentionally outlive processes, but a long-running test-heavy
/// host can otherwise accumulate one inode per disposable store forever. Never
/// unlink a referenced or actively held lock: deleting a live locked inode would
/// let a second process create a new path and bypass the original lock.
fn prune_unreferenced_index_locks(cache_dir: &Path, indexes: &Path) -> Result<(), IndexError> {
    let locks = cache_dir.join("locks/index");
    let entries = match fs::read_dir(&locks) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io_error("read index locks", &locks, err)),
    };
    for entry in entries {
        let entry = entry.map_err(|err| io_error("read index lock entry", &locks, err))?;
        let path = entry.path();
        let Some(key) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".lock"))
        else {
            continue;
        };
        if indexes.join(format!("{key}.jsonl")).exists()
            || indexes.join(format!("{key}.fingerprint.json")).exists()
        {
            continue;
        }
        let file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io_error("open orphaned index lock", &path, err)),
        };
        match FileExt::try_lock(&file) {
            Ok(()) => {
                let path_matches = match lock_path_matches_file(&file, &path) {
                    Ok(matches) => matches,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
                    Err(err) => return Err(io_error("verify orphaned index lock", &path, err)),
                };
                if !path_matches
                    || indexes.join(format!("{key}.jsonl")).exists()
                    || indexes.join(format!("{key}.fingerprint.json")).exists()
                {
                    continue;
                }
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(io_error("remove orphaned index lock", &path, err)),
                }
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(err)) => {
                return Err(io_error("lock orphaned index", &path, err));
            }
        }
    }
    Ok(())
}

/// Reject lost append-only canonical history before it replaces a complete cache.
///
/// Hive's canonical note/event log is append-only during normal operation.
/// Missing prior IDs or event pairings therefore indicates a partial mount view.
/// Curated rules, project aliases, and entity aliases remain intentionally
/// editable; their stable additions, changes, and removals must propagate after
/// the before/after fingerprint check proves one consistent observation.
fn merge_regressed_snapshot(
    previous_entries: &[IndexEntry],
    candidate_entries: &mut Vec<IndexEntry>,
) -> Vec<String> {
    let mut positions = candidate_entries
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.id.clone(), index))
        .collect::<BTreeMap<_, _>>();
    let mut restored = Vec::new();
    for previous in previous_entries {
        match positions.get(&previous.id).copied() {
            Some(index)
                if previous.event_path.is_some()
                    && candidate_entries[index].event_path.is_none() =>
            {
                candidate_entries[index] = previous.clone();
                restored.push(previous.note_path.clone());
            }
            Some(_) => {}
            None => {
                positions.insert(previous.id.clone(), candidate_entries.len());
                candidate_entries.push(previous.clone());
                restored.push(previous.note_path.clone());
            }
        }
    }
    candidate_entries.sort_by(|left, right| {
        left.note_path
            .cmp(&right.note_path)
            .then(left.id.cmp(&right.id))
    });
    restored
}

fn build_local_projection(
    store_root: &Path,
    entries: &[IndexEntry],
    registry: &entity::EntityRegistry,
) -> Result<(LocalIndexProjection, Vec<IndexWarning>), IndexError> {
    let project_aliases = project::alias_normalization_map(store_root)
        .map_err(|err| IndexError::Projection(err.to_string()))?;
    let curated = curated::collect_all_report(store_root);
    let warnings = curated
        .warnings
        .iter()
        .map(|warning| IndexWarning {
            path: warning.path().to_path_buf(),
            message: warning.to_string(),
        })
        .collect::<Vec<_>>();
    let projection = LocalIndexProjection {
        complete: warnings.is_empty(),
        entries: curated
            .files
            .into_iter()
            .map(|file| curated_index_entry(file, registry))
            .collect(),
        project_aliases,
        entity_registry: registry.clone(),
    };
    Ok((hydrate_local_projection(projection, entries), warnings))
}

fn hydrate_local_projection(
    mut projection: LocalIndexProjection,
    entries: &[IndexEntry],
) -> LocalIndexProjection {
    let curated = std::mem::take(&mut projection.entries);
    projection.entries = entries.to_vec();
    projection.entries.extend(curated);
    projection
}

fn previous_local_projection(
    header: &IndexHeader,
    entries: &[IndexEntry],
) -> Option<LocalIndexProjection> {
    match header.fingerprint.schema_version {
        INDEX_FINGERPRINT_SCHEMA_VERSION if header_generation_valid(header, entries) => {
            Some(hydrate_local_projection(
                header.projection.clone().expect("validated projection"),
                entries,
            ))
        }
        10 => Some(LocalIndexProjection {
            complete: false,
            entries: entries.to_vec(),
            project_aliases: BTreeMap::new(),
            entity_registry: entity::EntityRegistry::builtin(),
        }),
        _ => None,
    }
}

fn restore_warned_curated_entries(
    store_root: &Path,
    warnings: &[IndexWarning],
    previous: &LocalIndexProjection,
    projection: &mut LocalIndexProjection,
) {
    let mut present = projection
        .entries
        .iter()
        .map(|entry| entry.id.clone())
        .collect::<BTreeSet<_>>();
    for entry in &previous.entries {
        if !entry.id.starts_with("curated:")
            || present.contains(&entry.id)
            || !warnings
                .iter()
                .any(|warning| warning_covers_curated_entry(store_root, warning, entry))
        {
            continue;
        }
        present.insert(entry.id.clone());
        projection.entries.push(entry.clone());
    }
    projection.entries.sort_by(|left, right| {
        left.note_path
            .cmp(&right.note_path)
            .then(left.id.cmp(&right.id))
    });
}

fn warning_covers_curated_entry(
    store_root: &Path,
    warning: &IndexWarning,
    entry: &IndexEntry,
) -> bool {
    warning
        .path
        .strip_prefix(store_root)
        .is_ok_and(|relative| Path::new(&entry.note_path).starts_with(relative))
}

fn curated_index_entry(
    curated: curated::CuratedFile,
    registry: &entity::EntityRegistry,
) -> IndexEntry {
    IndexEntry {
        id: curated.id,
        store_id: String::new(),
        entry_kind: note::EntryKind::Remember,
        scope: curated.scope,
        project_id: curated.project_id,
        audience: Vec::new(),
        tags: Vec::new(),
        subject: None,
        confidence: note::Confidence::High,
        valid_from: None,
        valid_to: None,
        supersedes: Vec::new(),
        kind: None,
        entities: entity::extract_with_registry(&curated.body, registry),
        classified: None,
        agent_id: "human".to_owned(),
        host_id: String::new(),
        created_at: String::new(),
        body: curated.body,
        note_path: curated.relative_path,
        event_path: None,
    }
}

/// Read an existing JSONL index file, returning only its entries.
///
/// The index is a rebuildable cache, never a security boundary, so a single torn
/// or partially synced line must degrade — not abort the whole read. A leading
/// embedded fingerprint header is skipped, and any malformed body line is
/// skipped with a stderr warning (mirroring how `rebuild_index` tolerates one
/// bad note) so the remaining good entries are still returned. The file size is
/// capped so a pathological synced file cannot OOM the hot path; an oversized
/// file yields an `Io` error that callers treat as a cache miss.
pub fn read_index(path: &Path) -> Result<Vec<IndexEntry>, IndexError> {
    Ok(read_index_inner(path)?.1)
}

/// Read an index file as `(fingerprint, entries)` when it carries a valid
/// embedded header, or `Ok(None)` for an old/header-less or unreadable file.
///
/// Returning `None` (rather than an error) for the old two-file format is what
/// lets freshness checks treat a legacy index as stale and rebuild it without
/// panicking. Genuine I/O failures (including the size cap) still surface as
/// errors so the caller can decide; on the hot path that decision is a miss.
#[cfg(test)]
fn read_index_with_fingerprint(
    path: &Path,
) -> Result<Option<(IndexFingerprint, Vec<IndexEntry>)>, IndexError> {
    let (header, entries) = read_index_inner(path)?;
    Ok(header.map(|header| (header.fingerprint, entries)))
}

/// Shared index reader: parses an optional leading header and the entry body,
/// skipping malformed body lines with a warning and enforcing the size cap.
fn read_index_inner(path: &Path) -> Result<(Option<IndexHeader>, Vec<IndexEntry>), IndexError> {
    // Bound the read before slurping the file: a torn/runaway synced file must
    // not be loaded wholesale into memory. `metadata` is cheap relative to the
    // read it guards.
    if let Ok(metadata) = fs::metadata(path)
        && metadata.len() > MAX_CACHED_INDEX_BYTES
    {
        return Err(IndexError::Io {
            action: "read index",
            path: path.to_path_buf(),
            message: format!(
                "index file is {} bytes, over the {MAX_CACHED_INDEX_BYTES}-byte cache cap",
                metadata.len()
            ),
        });
    }
    let contents = fs::read_to_string(path).map_err(|err| io_error("read index", path, err))?;
    let mut lines = contents.lines().filter(|line| !line.trim().is_empty());

    // The header, when present, is always the first non-empty line. Peek it
    // without consuming a real entry: an entry line never parses as a header
    // (entries lack `hm_index_format`), and an old-format first line is an
    // entry that we must still keep.
    let mut entries = Vec::new();
    let mut header = None;
    if let Some(first) = lines.next() {
        match serde_json::from_str::<IndexHeader>(first) {
            Ok(parsed) if parsed.hm_index_format == INDEX_HEADER_FORMAT_VERSION => {
                header = Some(parsed);
            }
            // Not a header (old format or future header version): treat as a
            // body line so legacy header-less indexes are still readable.
            _ => push_entry_line(first, path, &mut entries),
        }
    }
    for line in lines {
        push_entry_line(line, path, &mut entries);
    }
    Ok((header, entries))
}

/// Parse one JSONL entry line, skipping it with a warning when it is malformed.
fn push_entry_line(line: &str, path: &Path, entries: &mut Vec<IndexEntry>) {
    match serde_json::from_str::<IndexEntry>(line) {
        Ok(entry) => entries.push(entry),
        Err(err) => eprintln!(
            "warning: {}: skipping malformed index line: {err}",
            path.display()
        ),
    }
}

/// Return the cache path for one store alias.
pub fn index_path(cache_dir: &Path, store_name: &str) -> PathBuf {
    cache_dir
        .join("indexes")
        .join(format!("{store_name}.jsonl"))
}

/// Return the scoped cache path for one store alias and root.
///
/// The root is part of the cache key so changing a configured store root cannot
/// accidentally reuse a stale index from an older location with the same alias.
pub fn scoped_index_path(cache_dir: &Path, store_name: &str, store_root: &Path) -> PathBuf {
    cache_dir
        .join("indexes")
        .join(format!("{}.jsonl", store_cache_key(store_name, store_root)))
}

/// Return the stable cache key for one store alias + root.
///
/// Store aliases are local labels, not durable identities, so the root spelling
/// is hashed into the key. This is the same key the JSONL filename is built
/// from, which makes it the right granularity for the rebuild lock: every host
/// process touching one store's cache artifact converges on one lock, regardless
/// of which agent or session triggered the rebuild.
pub fn store_cache_key(store_name: &str, store_root: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(store_root.display().to_string().as_bytes());
    let digest = hasher.finalize();
    let suffix = crate::hash::lower_hex(&digest[..8]);
    format!("{store_name}-{suffix}")
}

fn read_paired_event(
    path: &Path,
    expected_id: &str,
    warnings: &mut Vec<IndexWarning>,
) -> Option<event::MemoryEvent> {
    if !path.is_file() {
        return None;
    }

    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) => {
            warnings.push(IndexWarning {
                path: path.to_path_buf(),
                message: err.to_string(),
            });
            return None;
        }
    };

    match event::parse_event(&contents) {
        Ok(event) if event.id == expected_id => Some(event),
        Ok(event) => {
            warnings.push(IndexWarning {
                path: path.to_path_buf(),
                message: format!(
                    "event id {} does not match paired note id {}",
                    event.id, expected_id
                ),
            });
            None
        }
        Err(err) => {
            warnings.push(IndexWarning {
                path: path.to_path_buf(),
                message: err.to_string(),
            });
            None
        }
    }
}

/// Build a search-ready entry from an already-parsed note/event pair.
///
/// Index rebuilds own the canonical entry contract; pending-outbox reads reuse
/// it so queued payloads filter, rank, and render exactly like canonical
/// entries. `note_path` is store-relative — for pending items, the final path
/// recorded in outbox metadata, since the payload has no canonical file yet.
pub fn entry_from_parsed_note(
    front_matter: &note::NoteFrontMatter,
    body: &str,
    note_path: &str,
    event_path: Option<&str>,
    event: Option<&event::MemoryEvent>,
    registry: &entity::EntityRegistry,
) -> IndexEntry {
    entry_from_note(front_matter, body, note_path, event_path, event, registry)
}

fn entry_from_note(
    front_matter: &note::NoteFrontMatter,
    body: &str,
    note_path: &str,
    event_path: Option<&str>,
    event: Option<&event::MemoryEvent>,
    registry: &entity::EntityRegistry,
) -> IndexEntry {
    if let Some(event) = event {
        // Event sidecars are the structured machine contract. The Markdown note
        // remains the human-readable canonical record, but paired event fields
        // are preferred for filters so future migrations/repairs can update
        // machine metadata without rewriting user prose.
        let entities = entry_entities(
            event.subject.as_deref().or(front_matter.subject.as_deref()),
            &event.tags,
            event.kind.or(front_matter.kind),
            body,
            registry,
        );
        return IndexEntry {
            id: event.id.clone(),
            store_id: event.store_id.clone(),
            entry_kind: front_matter.entry_kind,
            scope: event.scope.clone(),
            project_id: event.project_id.clone(),
            audience: event.audience.clone(),
            tags: event.tags.clone(),
            subject: event.subject.clone(),
            confidence: event.confidence,
            valid_from: event
                .valid_from
                .clone()
                .or_else(|| front_matter.valid_from.clone()),
            valid_to: event
                .valid_to
                .clone()
                .or_else(|| front_matter.valid_to.clone()),
            supersedes: if event.supersedes.is_empty() {
                front_matter.supersedes.clone()
            } else {
                event.supersedes.clone()
            },
            // Prefer the event's kind, falling back to the note's so a note that
            // carries kind without an event copy is still classified correctly.
            kind: event.kind.or(front_matter.kind),
            entities,
            // Provenance follows the same machine-metadata preference as kind:
            // event sidecars are the structured contract, with note front
            // matter as the repair/fallback source for note-only history.
            classified: event
                .classified
                .clone()
                .or_else(|| front_matter.classified.clone()),
            agent_id: event.agent_id.clone(),
            host_id: event.host_id.clone(),
            created_at: event.created_at.clone(),
            body: body.to_owned(),
            note_path: note_path.to_owned(),
            event_path: event_path.map(str::to_owned),
        };
    }

    let entities = entry_entities(
        front_matter.subject.as_deref(),
        &front_matter.tags,
        front_matter.kind,
        body,
        registry,
    );
    IndexEntry {
        id: front_matter.id.clone(),
        store_id: front_matter.store_id.clone(),
        entry_kind: front_matter.entry_kind,
        scope: front_matter.scope.clone(),
        project_id: front_matter.project_id.clone(),
        audience: front_matter.audience.clone(),
        tags: front_matter.tags.clone(),
        subject: front_matter.subject.clone(),
        confidence: front_matter.confidence,
        valid_from: front_matter.valid_from.clone(),
        valid_to: front_matter.valid_to.clone(),
        supersedes: front_matter.supersedes.clone(),
        kind: front_matter.kind,
        entities,
        classified: front_matter.classified.clone(),
        agent_id: front_matter.agent_id.clone(),
        host_id: front_matter.host_id.clone(),
        created_at: front_matter.created_at.clone(),
        body: body.to_owned(),
        note_path: note_path.to_owned(),
        event_path: None,
    }
}

fn entry_entities(
    subject: Option<&str>,
    tags: &[String],
    kind: Option<note::MemoryKind>,
    body: &str,
    registry: &entity::EntityRegistry,
) -> Vec<entity::EntityId> {
    let kind_label = kind.map(note::kind_label);
    entity::extract_fields_with_registry(
        subject
            .into_iter()
            .chain(tags.iter().map(String::as_str))
            .chain(kind_label)
            .chain(std::iter::once(body)),
        registry,
    )
}

fn render_jsonl(
    fingerprint: &IndexFingerprint,
    projection: &LocalIndexProjection,
    entries: &[IndexEntry],
    rows: RowOrigin,
) -> Result<String, IndexError> {
    let mut output = String::new();
    let mut stored_projection = projection.clone();
    stored_projection
        .entries
        .retain(|entry| entry.id.starts_with("curated:"));
    let header = IndexHeader {
        hm_index_format: INDEX_HEADER_FORMAT_VERSION,
        fingerprint: fingerprint.clone(),
        entry_count: entries.len(),
        entries_sha256: index_entries_sha256(entries)?,
        projection_sha256: index_projection_sha256(&stored_projection)?,
        projection: Some(stored_projection),
        row_version: rows.version,
        row_identities: rows.files.iter().map(|files| files.identity).collect(),
        row_pairs_intact: rows.files.iter().map(|files| files.pair_intact).collect(),
    };
    let header_line =
        serde_json::to_string(&header).map_err(|err| IndexError::Json(err.to_string()))?;
    output.push_str(&header_line);
    output.push('\n');
    for entry in entries {
        let line = serde_json::to_string(entry).map_err(|err| IndexError::Json(err.to_string()))?;
        output.push_str(&line);
        output.push('\n');
    }
    Ok(output)
}

fn header_entries_valid(header: &IndexHeader, entries: &[IndexEntry]) -> bool {
    header.entry_count == entries.len()
        && index_entries_sha256(entries).is_ok_and(|digest| digest == header.entries_sha256)
}

fn header_generation_valid(header: &IndexHeader, entries: &[IndexEntry]) -> bool {
    header.fingerprint.schema_version == INDEX_FINGERPRINT_SCHEMA_VERSION
        && header_entries_valid(header, entries)
        && header.projection.as_ref().is_some_and(|projection| {
            index_projection_sha256(projection)
                .is_ok_and(|digest| digest == header.projection_sha256)
        })
}

/// Whether the header says for every row which files it was read from.
fn header_rows_identified(header: &IndexHeader, entries: &[IndexEntry]) -> bool {
    header.row_version == INDEX_ROW_VERSION && header.row_identities.len() == entries.len()
}

/// Store-relative path of the event that belongs to a row: the one it was read
/// from, otherwise the one that could still arrive.
fn event_path_of(entry: &IndexEntry) -> Option<String> {
    entry
        .event_path
        .clone()
        .or_else(|| derived_event_path(entry))
}

/// Path at which the writer of this record puts its event. `None` when the
/// creation time cannot be parsed.
fn derived_event_path(entry: &IndexEntry) -> Option<String> {
    let created_at = OffsetDateTime::parse(
        &entry.created_at,
        &time::format_description::well_known::Rfc3339,
    )
    .ok()?;
    Some(
        event::event_relative_path(&entry.id, created_at)
            .to_string_lossy()
            .into_owned(),
    )
}

/// Key of a store-relative path in a map of file identities.
///
/// Rows carry lower-case paths on a case-insensitive file system, while a walk
/// sees the real spelling. Files that differ only in case share a key, and with
/// it the sum of their identities, so a change to either is noticed.
fn identity_key(relative_path: &str) -> String {
    relative_path.to_lowercase()
}

/// Identity of the files behind one row: the note and, when there is one, its
/// event. [`UNKNOWN_IDENTITY`] when the note is not among `files`.
fn row_identity(files: &HashMap<String, u64>, note_path: &str, event_path: &str) -> u64 {
    let Some(note) = files.get(&identity_key(note_path)) else {
        return UNKNOWN_IDENTITY;
    };
    // Rotated, so that note and event cannot swap places unnoticed.
    let event = files.get(&identity_key(event_path)).copied().unwrap_or(1);
    note.rotate_left(1).wrapping_add(event).max(1)
}

fn index_projection_sha256(projection: &LocalIndexProjection) -> Result<String, IndexError> {
    let bytes = serde_json::to_vec(projection).map_err(|err| IndexError::Json(err.to_string()))?;
    Ok(crate::hash::lower_hex(&Sha256::digest(bytes)))
}

fn index_entries_sha256(entries: &[IndexEntry]) -> Result<String, IndexError> {
    let mut digest = Sha256::new();
    for entry in entries {
        let line = serde_json::to_vec(entry).map_err(|err| IndexError::Json(err.to_string()))?;
        digest.update(line);
        digest.update(b"\n");
    }
    Ok(crate::hash::lower_hex(&digest.finalize()))
}

fn note_paths(root: &Path) -> Result<Vec<PathBuf>, IndexError> {
    let mut paths = Vec::new();
    if !root.is_dir() {
        return Ok(paths);
    }
    collect_note_paths(root, &mut paths)?;
    paths.sort();
    Ok(paths)
}

fn collect_note_paths(root: &Path, paths: &mut Vec<PathBuf>) -> Result<(), IndexError> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io_error("read note directory", root, err)),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io_error("read note directory", root, err)),
        };
        let path = entry.path();
        if write::is_atomic_temp_path(&path) {
            continue;
        }
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io_error("read note file type", &path, err)),
        };
        if file_type.is_dir() {
            collect_note_paths(&path, paths)?;
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("md") {
            paths.push(path);
        }
    }
    Ok(())
}

/// Running totals for the single canonical-files walk.
///
/// Folding file count and max file mtime in here keeps the freshness signal to
/// ONE directory traversal: directory mtime catches most create/delete/rename
/// changes cheaply, and the file count + newest file mtime catch the case where
/// a file lands under a date dir whose own mtime is preserved. The combined
/// per-file (path, size, mtime) hash catches what those aggregates cannot see
/// under mtime-preserving sync: a same-count delete+add, a cross-directory
/// move, and an in-place rewrite of any file that is not the newest.
///
/// We deliberately stop short of content hashing and ctime. Hashing would read
/// every note on every hot-path check, and on a streaming FUSE mount (rclone,
/// which is how Drive is mounted on Linux) an uncached read is a network
/// download. ctime adds nothing there (rclone reports ctime == mtime) and on
/// macOS File Provider it moves for materialization, eviction, and xattr
/// updates that do not change content, which would turn hot reads into
/// spurious rebuilds. The only rewrite this misses keeps BOTH the old size and
/// the old mtime. `hm` writers always stamp a fresh mtime, so on filesystems
/// with sub-second mtimes (ext4, APFS, Drive's millisecond metadata) that takes
/// deliberate mtime restoration; on coarse ones (HFS+, exFAT) a same-size
/// rewrite within the same second can also slip by. `hm refresh` repairs both.
#[derive(Debug, Default)]
struct CanonicalScan {
    // Byte length of the store root path, so per-file hashing covers only the
    // store-relative suffix of each joined path (the root is fingerprinted
    // separately and need not be rehashed per file).
    root_len: usize,
    dirs: usize,
    files: usize,
    latest_directory_modified_nanos: u128,
    latest_file_modified_nanos: u128,
    // Wrapping sum of each file's identity hash. Addition is order-independent,
    // so the value depends on the file SET and not on enumeration order. Unlike
    // XOR it does not cancel equal terms pairwise, and the per-file hash is
    // fully mixed, so an accidental collision needs a ~2^-64 coincidence.
    files_combined: u64,
    // The same hashes by store-relative path, only for an update, which needs
    // to know WHICH files changed.
    keep_identities: bool,
    identities: HashMap<String, u64>,
    // Keys of `identities` that stand for more than one file.
    shared_keys: HashSet<String>,
    // Taken with the walk, so that two scans show a registry that changed
    // between them.
    entity_registry_modified_nanos: u128,
}

fn canonical_fingerprint(store_root: &Path) -> Result<IndexFingerprint, IndexError> {
    Ok(walk_canonical(store_root, false)?.fingerprint(store_root))
}

/// Walk the canonical files and keep the identity of each.
fn scan_canonical(store_root: &Path) -> Result<CanonicalScan, IndexError> {
    walk_canonical(store_root, true)
}

fn walk_canonical(store_root: &Path, keep_identities: bool) -> Result<CanonicalScan, IndexError> {
    let mut scan = CanonicalScan {
        root_len: store_root.as_os_str().as_encoded_bytes().len(),
        keep_identities,
        entity_registry_modified_nanos: optional_modified_nanos(&store_root.join("entities.toml"))?,
        ..CanonicalScan::default()
    };
    for tree in FINGERPRINT_ROOTS {
        collect_canonical(&store_root.join(tree), &mut scan)?;
    }
    Ok(scan)
}

impl CanonicalScan {
    fn add_file(&mut self, path: &Path, metadata: &fs::Metadata) -> Result<(), IndexError> {
        self.files += 1;
        // One extra stat per file. The dirent is already warm from
        // enumeration, so this stays cheap relative to a full note re-read,
        // and it is what lets an mtime-preserving cloud-sync arrival be seen.
        let (identity, modified) = file_identity(self.root_len, path, metadata)?;
        self.latest_file_modified_nanos = self.latest_file_modified_nanos.max(modified);
        self.files_combined = self.files_combined.wrapping_add(identity);
        if self.keep_identities {
            let relative = String::from_utf8_lossy(relative_bytes(self.root_len, path));
            let key = identity_key(relative.trim_start_matches('/'));
            if let Some(sum) = self.identities.get_mut(&key) {
                *sum = sum.wrapping_add(identity);
                self.shared_keys.insert(key);
            } else {
                self.identities.insert(key, identity);
            }
        }
        Ok(())
    }

    fn fingerprint(&self, store_root: &Path) -> IndexFingerprint {
        IndexFingerprint {
            // v8: entity extraction includes deterministic quoted/proper-name
            // phrase links in addition to built-in aliases and the store registry.
            // v9: folds canonical file count + newest file mtime into freshness and
            // moves the fingerprint into the index header for atomic publish.
            // v10: folds an order-independent XOR of per-file name hashes so a
            // delete+add netting the same count under an mtime-preserving sync still
            // invalidates the cache (file-SET membership, not just file count).
            // v11: publishes curated records, project aliases, and entity aliases
            // in the atomic local projection used by lifecycle hooks.
            // v12 (unbumped widening): the per-file combine hashes (path, size,
            // mtime) so synced in-place rewrites invalidate the cache.
            schema_version: INDEX_FINGERPRINT_SCHEMA_VERSION,
            store_root: store_root.display().to_string(),
            canonical_dirs: self.dirs,
            latest_directory_modified_nanos: self.latest_directory_modified_nanos,
            canonical_files: self.files,
            latest_file_modified_nanos: self.latest_file_modified_nanos,
            canonical_files_combined: self.files_combined,
            entity_registry_modified_nanos: self.entity_registry_modified_nanos,
        }
    }
}

fn optional_modified_nanos(path: &Path) -> Result<u128, IndexError> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(modified_nanos(metadata.modified().map_err(|err| {
            io_error("read entity registry modified time", path, err)
        })?)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(io_error("read entity registry metadata", path, err)),
    }
}

fn collect_canonical(root: &Path, scan: &mut CanonicalScan) -> Result<(), IndexError> {
    if !root.is_dir() {
        return Ok(());
    }
    let metadata = match fs::metadata(root) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io_error("read canonical directory metadata", root, err)),
    };
    scan.dirs += 1;
    scan.latest_directory_modified_nanos =
        scan.latest_directory_modified_nanos.max(modified_nanos(
            metadata
                .modified()
                .map_err(|err| io_error("read canonical directory modified time", root, err))?,
        ));
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io_error("read canonical directory", root, err)),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io_error("read canonical directory", root, err)),
        };
        let path = entry.path();
        // Atomic writers publish through this reserved temp namespace. These
        // files are never canonical memories, and they may disappear between
        // directory enumeration and metadata reads during a concurrent write.
        if write::is_atomic_temp_path(&path) {
            continue;
        }
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io_error("read canonical file type", &path, err)),
        };
        if file_type.is_dir() {
            collect_canonical(&path, scan)?;
        } else if file_type.is_file() {
            let file_metadata = match fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(io_error("read canonical file metadata", &path, err)),
            };
            scan.add_file(&path, &file_metadata)?;
        }
    }
    Ok(())
}

/// Identity and mtime of one canonical file, from a `stat` the caller has.
fn file_identity(
    root_len: usize,
    path: &Path,
    metadata: &fs::Metadata,
) -> Result<(u64, u128), IndexError> {
    let modified = modified_nanos(
        metadata
            .modified()
            .map_err(|err| io_error("read canonical file modified time", path, err))?,
    );
    let identity = file_identity_hash(relative_bytes(root_len, path), metadata.len(), modified);
    Ok((identity, modified))
}

/// Every canonical path is `store_root.join(..)`, so slicing off the root bytes
/// leaves the store-relative path.
fn relative_bytes(root_len: usize, path: &Path) -> &[u8] {
    let bytes = path.as_os_str().as_encoded_bytes();
    bytes.get(root_len..).unwrap_or(bytes)
}

fn modified_nanos(time: SystemTime) -> u128 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

/// Cheap, stable 64-bit hash of one canonical file's identity: its
/// store-relative path bytes, size, and mtime.
///
/// FNV-1a over the bytes, then the MurmurHash3 64-bit finalizer so a change
/// in the trailing size/mtime bytes avalanches across the whole word; the
/// additive combine relies on per-file hashes looking independent. It never
/// needs to be cryptographic (the cache is local and not adversarial), only
/// deterministic: `std`'s `DefaultHasher` is avoided because its algorithm may
/// change between Rust releases, which would make every toolchain bump look
/// like a canonical change.
fn file_identity_hash(relative_path: &[u8], size: u64, modified_nanos: u128) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = FNV_OFFSET;
    // Size and mtime are fixed-width, so two equal-length inputs can only
    // match byte-for-byte if path, size, and mtime all match; no separator.
    let size = size.to_le_bytes();
    let modified = modified_nanos.to_le_bytes();
    for byte in [relative_path, &size, &modified].into_iter().flatten() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    hash ^ (hash >> 33)
}

fn relative_path(root: &Path, path: &Path, path_case: memory_path::PathCase) -> String {
    memory_path::relative_string(path.strip_prefix(root).unwrap_or(path), path_case)
}

fn parse_rfc3339(path: &str, value: &str) -> Result<OffsetDateTime, IndexError> {
    OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).map_err(|_| {
        IndexError::InvalidTimestamp {
            path: PathBuf::from(path),
            value: value.to_owned(),
        }
    })
}

fn io_error(action: &'static str, path: &Path, err: std::io::Error) -> IndexError {
    IndexError::Io {
        action,
        path: path.to_path_buf(),
        message: err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Sensitivity;
    use crate::memory;
    use crate::store::StoreManifest;
    use crate::write::{AtomicWriteOptions, FsyncPolicy};
    use std::time::SystemTime;

    use crate::test_support::temp_dir;

    fn timestamp() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_778_946_153)
            .expect("timestamp")
            .replace_nanosecond(184_921_000)
            .expect("nanos")
    }

    fn manifest() -> StoreManifest {
        StoreManifest::with_identity(
            "personal",
            Some("Personal memory".to_owned()),
            Sensitivity::Private,
            "018f5f57-bd9b-7d33-9e21-1f44f0c5a013".to_owned(),
            "2026-05-16T00:00:00Z".to_owned(),
        )
    }

    fn options() -> AtomicWriteOptions {
        AtomicWriteOptions {
            fsync: FsyncPolicy::Never,
            ..AtomicWriteOptions::default()
        }
    }

    fn write_record(root: &Path, write_event: bool) -> memory::WriteRecordResult {
        memory::write_record(memory::WriteRecordInput {
            root,
            manifest: &manifest(),
            entry_kind: note::EntryKind::Remember,
            created_at: timestamp(),
            agent_id: "codex".to_owned(),
            host_id: "taylor".to_owned(),
            user_id: "chris".to_owned(),
            session_id: Some("abc123".to_owned()),
            scope: "global".to_owned(),
            confidence: note::Confidence::High,
            body: "Chris prefers TOML config.".to_owned(),
            project_id: Some("github-com-cgraf78-hive-memory-018f5f57".to_owned()),
            subject: Some("workflow.preference".to_owned()),
            kind: None,
            valid_from: None,
            valid_to: None,
            supersedes: Vec::new(),
            tags: vec!["preference".to_owned(), "config".to_owned()],
            audience: Vec::new(),
            source_kind: Some("session".to_owned()),
            source_ref: Some("abc123".to_owned()),
            write_event,
            options: options(),
        })
        .expect("write memory record")
    }

    #[test]
    fn rebuilds_jsonl_index_from_notes_and_events() {
        let dir = temp_dir("rebuild");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let written = write_record(&root, true);

        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("rebuild index");

        assert_eq!(report.entries.len(), 1);
        assert!(report.warnings.is_empty());
        assert_eq!(report.path, scoped_index_path(&cache, "personal", &root));
        assert_eq!(
            report.entries[0].note_path,
            relative_path(&root, &written.note_path, memory_path::PathCase::Sensitive)
        );
        assert_eq!(report.entries[0].body, "Chris prefers TOML config.");
        // Host identity rides along so diagnostics (sync-status) can report
        // per-host last-seen activity from the index alone.
        assert_eq!(report.entries[0].host_id, "taylor");
        assert_eq!(
            report.entries[0].event_path.as_deref(),
            Some(
                relative_path(
                    &root,
                    &written.event_path.expect("event"),
                    memory_path::PathCase::Sensitive
                )
                .as_str()
            )
        );
        let read = read_index(&report.path).expect("read index");
        assert_eq!(read, report.entries);
    }

    #[test]
    fn malformed_event_warns_and_uses_note_metadata() {
        let dir = temp_dir("bad-event");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let written = write_record(&root, true);
        fs::write(written.event_path.expect("event"), "{bad json").expect("corrupt event");

        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("rebuild index");

        assert_eq!(report.entries.len(), 1);
        assert_eq!(
            report.entries[0].subject.as_deref(),
            Some("workflow.preference")
        );
        assert!(report.entries[0].event_path.is_none());
        assert_eq!(report.warnings.len(), 1);
    }

    #[test]
    fn index_lowercases_paths_when_store_is_case_insensitive() {
        let dir = temp_dir("case-insensitive-paths");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let written = write_record(&root, false);
        let renamed = written.note_path.with_file_name("RENAMED.md");
        fs::rename(&written.note_path, &renamed).expect("rename note");

        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Insensitive,
        })
        .expect("rebuild index");

        assert_eq!(report.entries.len(), 1);
        assert!(report.entries[0].note_path.ends_with("/renamed.md"));
    }

    #[test]
    fn load_or_rebuild_reuses_fresh_index() {
        let dir = temp_dir("load-fresh");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);

        let first = load_or_rebuild_index(LoadIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("first load");
        let second = load_or_rebuild_index(LoadIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("second load");

        assert!(first.rebuilt);
        assert!(!second.rebuilt);
        assert_eq!(second.entries, first.entries);
    }

    #[test]
    fn load_or_rebuild_refreshes_after_canonical_change() {
        let dir = temp_dir("load-stale");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, false);
        let first = load_or_rebuild_index(LoadIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("first load");
        write_record(&root, false);

        let second = load_or_rebuild_index(LoadIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("second load");

        assert!(first.rebuilt);
        assert!(second.rebuilt);
        assert_eq!(second.entries.len(), 2);
    }

    #[test]
    fn load_or_rebuild_merges_last_good_rows_with_new_good_siblings() {
        let dir = temp_dir("load-regressing-view");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        let hidden = write_record(&root, true);
        let first = load_or_rebuild_index(LoadIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("first load");
        assert_eq!(first.entries.len(), 2);

        // A cloud mount can temporarily expose a valid but incomplete directory
        // view. That must not replace the complete local projection.
        fs::remove_file(&hidden.note_path).expect("hide note from canonical view");
        fs::remove_file(hidden.event_path.as_ref().expect("paired event"))
            .expect("hide event from canonical view");
        let replacement = write_record(&root, true);
        let second = load_or_rebuild_index(LoadIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("second load");

        assert!(second.rebuilt, "best-available union must be published");
        assert_eq!(second.entries.len(), 3);
        assert_eq!(read_index(&second.path).expect("merged index").len(), 3);
        assert!(second.entries.iter().any(|entry| entry.id == hidden.id));
        assert!(
            second
                .entries
                .iter()
                .any(|entry| entry.id == replacement.id),
            "a missing old row must not hide a new readable sibling"
        );
        assert!(!second.projection.complete);
        assert!(
            second
                .warnings
                .iter()
                .any(|warning| warning.message.contains("last-known-good")),
            "retention must be visible to callers"
        );
    }

    #[test]
    fn load_or_rebuild_propagates_intentional_curated_removal() {
        let dir = temp_dir("load-curated-removal");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        let curated = root.join("rules/temporary.md");
        fs::create_dir_all(curated.parent().expect("rules parent")).expect("create rules");
        fs::write(&curated, "Temporary curated guidance.\n").expect("write curated");
        let first =
            load_or_rebuild_index(load_input("personal", &root, &cache)).expect("first load");
        assert!(
            first
                .projection
                .entries
                .iter()
                .any(|entry| entry.id == "curated:rules/temporary.md")
        );

        fs::remove_file(curated).expect("remove curated");
        let second =
            load_or_rebuild_index(load_input("personal", &root, &cache)).expect("second load");
        assert!(second.rebuilt);
        assert!(
            !second
                .projection
                .entries
                .iter()
                .any(|entry| entry.id == "curated:rules/temporary.md")
        );
    }

    #[test]
    fn load_or_rebuild_repairs_corrupt_cached_index() {
        let dir = temp_dir("load-corrupt");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        let first = load_or_rebuild_index(LoadIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("first load");
        fs::write(&first.path, "{bad json").expect("corrupt index");

        let second = load_or_rebuild_index(LoadIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("second load");

        assert!(second.rebuilt);
        assert_eq!(second.entries.len(), 1);
    }

    #[test]
    fn index_is_fresh_is_false_without_an_index() {
        let dir = temp_dir("fresh-missing");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);

        assert!(!index_is_fresh(&cache, "personal", &root).expect("freshness"));
    }

    #[test]
    fn index_is_fresh_is_true_when_a_read_would_reuse_the_index() {
        let dir = temp_dir("fresh-current");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        load_or_rebuild_index(load_input("personal", &root, &cache)).expect("build index");

        assert!(index_is_fresh(&cache, "personal", &root).expect("freshness"));
        // Agreement with the reader it predicts: a fresh answer means reuse.
        let reread = load_or_rebuild_index(load_input("personal", &root, &cache)).expect("reread");
        assert!(!reread.rebuilt);
    }

    #[test]
    fn index_is_fresh_is_false_after_a_canonical_change() {
        let dir = temp_dir("fresh-changed");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        load_or_rebuild_index(load_input("personal", &root, &cache)).expect("build index");
        let rules = root.join("rules");
        fs::create_dir_all(&rules).expect("rules dir");
        fs::write(rules.join("new.md"), "# A new curated rule\n").expect("write rule");

        assert!(!index_is_fresh(&cache, "personal", &root).expect("freshness"));
    }

    #[test]
    fn index_is_fresh_is_false_for_a_damaged_index() {
        let dir = temp_dir("fresh-damaged");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        let built =
            load_or_rebuild_index(load_input("personal", &root, &cache)).expect("build index");
        fs::write(&built.path, "{bad json").expect("corrupt index");

        assert!(!index_is_fresh(&cache, "personal", &root).expect("freshness"));
    }

    #[test]
    fn fingerprint_roots_cover_the_store_skeleton() {
        // A record tree added to the init skeleton but not here would be
        // neither fingerprinted nor probed by `hm sync-status`.
        for tree in FINGERPRINT_ROOTS {
            assert!(
                crate::store::CANONICAL_DIRS
                    .iter()
                    .any(|dir| Path::new(dir).starts_with(tree)),
                "{tree} is not part of the store skeleton"
            );
        }
        for dir in crate::store::CANONICAL_DIRS {
            assert!(
                *dir == "generated"
                    || FINGERPRINT_ROOTS
                        .iter()
                        .any(|tree| Path::new(dir).starts_with(tree)),
                "{dir} holds records but no fingerprint root covers it"
            );
        }
    }

    #[test]
    fn fingerprint_includes_store_root_identity() {
        let dir = temp_dir("fingerprint-root");
        let first = dir.join("first");
        let second = dir.join("second");
        fs::create_dir_all(first.join("inbox/notes")).expect("first notes");
        fs::create_dir_all(first.join("inbox/events")).expect("first events");
        fs::create_dir_all(second.join("inbox/notes")).expect("second notes");
        fs::create_dir_all(second.join("inbox/events")).expect("second events");

        let first = canonical_fingerprint(&first).expect("first fingerprint");
        let second = canonical_fingerprint(&second).expect("second fingerprint");

        assert_ne!(first, second);
    }

    #[test]
    fn malformed_note_warns_and_skips_entry() {
        let dir = temp_dir("bad-note");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let note_dir = root.join("inbox/notes/2026/05/16");
        fs::create_dir_all(&note_dir).expect("create note dir");
        fs::write(note_dir.join("bad.md"), "not front matter").expect("write bad note");

        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("rebuild index");

        assert!(report.entries.is_empty());
        assert_eq!(report.warnings.len(), 1);
        assert!(
            !report.projection.complete,
            "an omitted raw note must keep the best available projection but mark it incomplete"
        );
    }

    #[test]
    fn malformed_existing_note_cannot_hide_new_good_sibling() {
        let dir = temp_dir("bad-existing-note-good-sibling");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let first = write_record(&root, true);
        let seeded = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("seed index");
        let first_id = seeded.entries[0].id.clone();
        fs::write(&first.note_path, "not front matter").expect("corrupt existing note");
        let second = write_record(&root, true);

        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("publish best available siblings");

        assert!(!report.projection.complete);
        assert!(report.entries.iter().any(|entry| entry.id == first_id));
        assert!(report.entries.iter().any(|entry| {
            entry.note_path
                == relative_path(&root, &second.note_path, memory_path::PathCase::Sensitive)
        }));
        assert_eq!(report.entries.len(), 2);
        let retry = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("retry incomplete generation");
        assert!(!retry.current);
        assert!(!retry.published);
    }

    #[test]
    fn unreadable_utf8_note_cannot_poison_good_sibling() {
        let dir = temp_dir("invalid-utf8-good-sibling");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let good = write_record(&root, true);
        let bad = root.join("inbox/notes/2026/05/16/invalid-utf8.md");
        fs::write(&bad, [0xff, 0xfe]).expect("invalid UTF-8 note");

        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("publish readable sibling");

        assert_eq!(report.entries.len(), 1);
        assert_eq!(
            report.entries[0].note_path,
            relative_path(&root, &good.note_path, memory_path::PathCase::Sensitive)
        );
        assert!(!report.projection.complete);
        assert!(report.warnings.iter().any(|warning| warning.path == bad));
    }

    fn load_input<'a>(store_name: &'a str, root: &'a Path, cache: &'a Path) -> LoadIndexInput<'a> {
        LoadIndexInput {
            store_name,
            store_root: root,
            cache_dir: cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        }
    }

    /// A single torn JSONL body line (a partial sync / interrupted write) must
    /// not make `load_cached_index` return `Err` on the prompt hot path. The
    /// header still validates, so the cache is reused and the good entry survives
    /// while the corrupt line is dropped.
    #[test]
    fn load_cached_index_tolerates_corrupt_body_line() {
        let dir = temp_dir("cached-corrupt-line");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("rebuild");

        let contents = fs::read_to_string(&report.path).expect("read index");
        // Append a torn line after the valid header + entry.
        fs::write(&report.path, format!("{contents}{{partial line\n")).expect("corrupt body");

        let loaded = load_cached_index(&load_input("personal", &root, &cache))
            .expect("load cached must not error on a torn line");
        let loaded = loaded.expect("header still valid, cache reused");
        assert_eq!(loaded.entries.len(), 1);
    }

    #[test]
    fn corrupted_real_row_invalidates_warm_projection_and_rebuilds() {
        let dir = temp_dir("corrupt-real-row");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        write_record(&root, true);
        let initial = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("seed index");
        assert_eq!(initial.entries.len(), 2);
        let contents = fs::read_to_string(&initial.path).expect("read index");
        let mut lines = contents.lines().map(str::to_owned).collect::<Vec<_>>();
        lines[1] = "{malformed-row".to_owned();
        fs::write(&initial.path, format!("{}\n", lines.join("\n"))).expect("corrupt row");

        let input = load_input("personal", &root, &cache);
        assert!(
            load_cached_index(&input).expect("cached read").is_none(),
            "a partial projection must not be presented as complete"
        );
        assert!(
            load_fresh_index(&input).expect("fresh read").is_none(),
            "canonical fingerprint alone must not bless a damaged index"
        );
        let repaired = load_or_rebuild_index(input).expect("repair damaged index");
        assert_eq!(repaired.entries.len(), 2);
        assert!(repaired.rebuilt);
    }

    #[test]
    fn rebuild_publishes_good_memories_and_marks_curated_omissions() {
        let dir = temp_dir("partial-curated-projection");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let project = root.join("memories/projects/example");
        fs::create_dir_all(&project).expect("project dir");
        fs::write(project.join("good.md"), "Good project memory.\n").expect("good memory");
        fs::write(project.join("broken.md"), [0xff, 0xfe]).expect("broken memory");
        write_record(&root, true);

        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("publish best available projection");

        assert!(!report.projection.complete);
        assert_eq!(report.projection.entries.len(), 2);
        assert!(
            report
                .projection
                .entries
                .iter()
                .any(|entry| entry.body == "Good project memory.\n")
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.path.ends_with("broken.md"))
        );
    }

    #[test]
    fn rebuild_retains_last_good_curated_memory_beside_new_good_records() {
        let dir = temp_dir("retain-curated-on-warning");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let curated = root.join("rules/good.md");
        fs::create_dir_all(curated.parent().expect("rules dir")).expect("rules dir");
        fs::write(&curated, "Last known good curated memory.\n").expect("curated memory");
        write_record(&root, true);
        let first = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("seed complete projection");
        assert!(first.projection.complete);

        fs::write(&curated, [0xff, 0xfe]).expect("damage curated memory");
        write_record(&root, true);
        let rebuilt = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("publish best available projection");

        assert!(!rebuilt.projection.complete);
        assert_eq!(
            rebuilt.entries.len(),
            2,
            "new good records must not be delayed"
        );
        assert!(
            rebuilt
                .projection
                .entries
                .iter()
                .any(|entry| entry.body == "Last known good curated memory.\n"),
            "one damaged curated file must not erase its last known good body"
        );
        let current = load_fresh_index(&load_input("personal", &root, &cache))
            .expect("fresh check")
            .expect("interactive reads should reuse best available current data");
        assert!(!current.projection.complete);
        assert!(
            load_cached_index(&load_input("personal", &root, &cache))
                .expect("cached check")
                .is_some(),
            "hooks must still receive the best available incomplete projection"
        );
    }

    #[test]
    fn projection_digest_rejects_valid_json_curated_mutation() {
        let dir = temp_dir("projection-digest");
        let root = dir.join("store");
        let cache = dir.join("cache");
        fs::create_dir_all(root.join("rules")).expect("rules dir");
        fs::write(
            root.join("rules/good.md"),
            "Authenticated curated memory.\n",
        )
        .expect("curated memory");
        write_record(&root, true);
        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("seed index");
        let contents = fs::read_to_string(&report.path).expect("read index");
        let mut lines = contents.lines().map(str::to_owned).collect::<Vec<_>>();
        let mut header: serde_json::Value = serde_json::from_str(&lines[0]).expect("header json");
        header["projection"]["entries"] = serde_json::json!([]);
        lines[0] = serde_json::to_string(&header).expect("mutated header");
        fs::write(&report.path, format!("{}\n", lines.join("\n"))).expect("mutate projection");

        assert!(
            load_cached_index(&load_input("personal", &root, &cache))
                .expect("cached read")
                .is_none(),
            "valid JSON must not bypass projection integrity"
        );
    }

    #[test]
    fn missing_projection_is_rebuilt_without_panicking() {
        let dir = temp_dir("missing-projection-repair");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("seed index");
        let contents = fs::read_to_string(&report.path).expect("read index");
        let mut lines = contents.lines().map(str::to_owned).collect::<Vec<_>>();
        let mut header: serde_json::Value = serde_json::from_str(&lines[0]).expect("header json");
        header
            .as_object_mut()
            .expect("header object")
            .remove("projection");
        lines[0] = serde_json::to_string(&header).expect("mutated header");
        fs::write(&report.path, format!("{}\n", lines.join("\n"))).expect("drop projection");

        let repaired = load_or_rebuild_index(load_input("personal", &root, &cache))
            .expect("repair missing projection");
        assert_eq!(repaired.entries.len(), 1);
        assert!(repaired.rebuilt);
        assert!(repaired.projection.complete);
    }

    #[test]
    fn schema_ten_rows_remain_the_upgrade_regression_baseline() {
        let dir = temp_dir("schema-ten-regression-baseline");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let first = write_record(&root, true);
        let second = write_record(&root, true);
        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("seed index");
        let contents = fs::read_to_string(&report.path).expect("read index");
        let mut lines = contents.lines().map(str::to_owned).collect::<Vec<_>>();
        let mut header: serde_json::Value = serde_json::from_str(&lines[0]).expect("header json");
        header["fingerprint"]["schema_version"] = serde_json::json!(10);
        header
            .as_object_mut()
            .expect("header object")
            .remove("projection");
        header
            .as_object_mut()
            .expect("header object")
            .remove("projection_sha256");
        lines[0] = serde_json::to_string(&header).expect("legacy header");
        fs::write(&report.path, format!("{}\n", lines.join("\n"))).expect("write legacy cache");

        fs::remove_file(&second.note_path).expect("hide second note");
        fs::remove_file(second.event_path.expect("second event")).expect("hide second event");
        let rebuilt = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("retain legacy baseline");

        assert_eq!(rebuilt.entries.len(), 2);
        assert!(!rebuilt.current);
        assert!(
            rebuilt.published,
            "schema-12 best-available union is published"
        );
        assert!(rebuilt.entries.iter().any(|entry| entry.id == first.id));
        assert!(rebuilt.entries.iter().any(|entry| entry.id == second.id));
    }

    #[test]
    fn load_cached_index_bootstraps_unverifiable_schema_ten_rows() {
        let dir = temp_dir("cached-schema-ten");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("rebuild");
        let contents = fs::read_to_string(&report.path).expect("read index");
        let mut lines = contents.lines();
        let mut header: serde_json::Value =
            serde_json::from_str(lines.next().expect("header")).expect("parse header");
        header["fingerprint"]["schema_version"] = serde_json::Value::from(10);
        header
            .as_object_mut()
            .expect("header object")
            .remove("projection");
        let mut schema_ten = serde_json::to_string(&header).expect("serialize header");
        schema_ten.push('\n');
        for line in lines {
            schema_ten.push_str(line);
            schema_ten.push('\n');
        }
        fs::write(&report.path, schema_ten).expect("write schema ten cache");

        let loaded = load_cached_index(&load_input("personal", &root, &cache))
            .expect("load cache")
            .expect("legacy rows remain available while hydration runs");
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.projection.entries, loaded.entries);
        assert!(!loaded.projection.complete);
    }

    /// `read_index` skips one malformed body line and returns the rest rather
    /// than aborting the whole index on a single torn write.
    #[test]
    fn read_index_skips_bad_line_returns_rest() {
        let dir = temp_dir("read-skip-line");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("rebuild");
        let contents = fs::read_to_string(&report.path).expect("read index");
        fs::write(&report.path, format!("{contents}{{garbled\n")).expect("append bad line");

        let entries = read_index(&report.path).expect("read index skips bad line");
        assert_eq!(entries.len(), 1);
    }

    /// An index file over the size cap is declined as a cache miss, never loaded
    /// into memory and never a hard error to the caller.
    #[test]
    fn read_index_rejects_oversized_file() {
        let dir = temp_dir("read-oversized");
        let path = dir.join("huge.jsonl");
        // Sparse file: set a length past the cap without writing the bytes.
        let file = File::create(&path).expect("create");
        file.set_len(MAX_CACHED_INDEX_BYTES + 1).expect("grow");
        drop(file);

        let err = read_index(&path).expect_err("oversized file is an error");
        assert!(matches!(err, IndexError::Io { .. }));
    }

    /// The fingerprint travels inside the index header, so one read recovers both
    /// the freshness fingerprint and the entries that were published with it.
    #[test]
    fn embedded_fingerprint_round_trips_atomically() {
        let dir = temp_dir("embedded-fingerprint");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("rebuild");

        let (fingerprint, entries) = read_index_with_fingerprint(&report.path)
            .expect("read")
            .expect("header present");
        assert_eq!(
            fingerprint,
            canonical_fingerprint(&root).expect("fingerprint")
        );
        assert_eq!(entries, report.entries);
    }

    /// An old-format, header-less index (the pre-9 two-file layout) must be
    /// treated as stale and rebuilt, never trusted and never a panic.
    #[test]
    fn old_format_index_triggers_rebuild() {
        let dir = temp_dir("old-format");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        let path = scoped_index_path(&cache, "personal", &root);
        fs::create_dir_all(path.parent().expect("parent")).expect("mk cache");
        // Simulate an old index: entry lines only, no embedded header.
        let entry_line = serde_json::to_string(
            &rebuild_index(RebuildIndexInput {
                store_name: "personal",
                store_root: &root,
                cache_dir: &cache,
                options: options(),
                path_case: memory_path::PathCase::Sensitive,
            })
            .expect("rebuild")
            .entries[0],
        )
        .expect("serialize entry");
        fs::write(&path, format!("{entry_line}\n")).expect("write old-format index");

        // Header-less file yields no fingerprint, so it is a cache miss.
        assert!(read_index_with_fingerprint(&path).expect("read").is_none());
        let loaded =
            load_cached_index(&load_input("personal", &root, &cache)).expect("load cached");
        assert!(loaded.is_none(), "old format must miss, not be trusted");

        // And the lazy path rebuilds cleanly into the new format.
        let rebuilt =
            load_or_rebuild_index(load_input("personal", &root, &cache)).expect("rebuild");
        assert!(rebuilt.rebuilt);
        assert!(
            read_index_with_fingerprint(&rebuilt.path)
                .expect("read")
                .is_some()
        );
    }

    /// Adding a new note file into an existing date directory changes the
    /// fingerprint and bumps the canonical file count. The file count + newest
    /// file mtime are the signals that catch an mtime-preserving cloud-sync
    /// arrival, which a directory-mtime-only fingerprint can miss.
    #[test]
    fn freshness_detects_new_file_in_existing_dir() {
        let dir = temp_dir("freshness-new-file");
        let root = dir.join("store");
        let note_dir = root.join("inbox/notes/2026/05/16");
        fs::create_dir_all(&note_dir).expect("note dir");
        fs::create_dir_all(root.join("inbox/events")).expect("events dir");
        fs::write(note_dir.join("a.md"), "placeholder").expect("first note");

        let before = canonical_fingerprint(&root).expect("before");
        fs::write(note_dir.join("b.md"), "placeholder").expect("second note");
        let after = canonical_fingerprint(&root).expect("after");

        assert_ne!(before, after, "adding a file must change the fingerprint");
        assert_eq!(after.canonical_files, before.canonical_files + 1);
    }

    #[test]
    fn fingerprint_ignores_atomic_writer_temp_files() {
        let dir = temp_dir("fingerprint-atomic-temp");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let note_dir = root.join("inbox/notes/2026/05/16");
        fs::create_dir_all(&note_dir).expect("note dir");
        fs::write(
            note_dir.join(".tmp.unfinished-note.md"),
            "unfinished atomic write",
        )
        .expect("writer temp");
        let rules = root.join("rules");
        fs::create_dir_all(&rules).expect("rules dir");
        fs::write(
            rules.join(".tmp.unfinished-rule.md"),
            "unfinished curated write",
        )
        .expect("curated writer temp");

        let fingerprint = canonical_fingerprint(&root).expect("fingerprint");
        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("rebuild");

        assert_eq!(fingerprint.canonical_files, 0);
        assert_eq!(fingerprint.canonical_files_combined, 0);
        assert!(report.entries.is_empty());
        assert!(report.projection.entries.is_empty());
        assert!(report.warnings.is_empty());
    }

    /// A delete+add that nets the SAME file count, under an mtime-preserving
    /// cloud-sync arrival where the added file's mtime is <= the prior newest,
    /// leaves dir count, file count, and newest mtime all unchanged. Only the
    /// per-file combine moves, so without it the cache would be served stale and
    /// the new note invisible until `hm refresh`.
    #[test]
    fn freshness_detects_same_count_file_swap_under_preserved_mtime() {
        let dir = temp_dir("freshness-file-swap");
        let root = dir.join("store");
        let note_dir = root.join("inbox/notes/2026/05/16");
        fs::create_dir_all(&note_dir).expect("note dir");
        fs::create_dir_all(root.join("inbox/events")).expect("events dir");

        // Pin file A's mtime so we can land B at exactly the same instant,
        // neutralizing the newest-mtime signal as a mtime-preserving sync would.
        let pinned = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let path_a = note_dir.join("a.md");
        fs::write(&path_a, "placeholder").expect("note a");
        File::options()
            .write(true)
            .open(&path_a)
            .expect("open a")
            .set_modified(pinned)
            .expect("set a mtime");

        let before = canonical_fingerprint(&root).expect("before");

        // Swap A for B: same count, B's mtime forced equal to A's (the prior
        // newest), and the parent dir mtime left as-is to mimic the sync case.
        fs::remove_file(&path_a).expect("remove a");
        let path_b = note_dir.join("b.md");
        fs::write(&path_b, "placeholder").expect("note b");
        File::options()
            .write(true)
            .open(&path_b)
            .expect("open b")
            .set_modified(pinned)
            .expect("set b mtime");

        let after = canonical_fingerprint(&root).expect("after");

        assert_eq!(
            after.canonical_files, before.canonical_files,
            "the swap must keep the file count identical"
        );
        assert_eq!(
            after.latest_file_modified_nanos, before.latest_file_modified_nanos,
            "B's mtime must equal A's so the mtime signal cannot move"
        );
        assert_ne!(
            before.canonical_files_combined, after.canonical_files_combined,
            "the per-file combine must change so the swap is visible"
        );
        assert_ne!(
            before, after,
            "a same-count file swap must change the fingerprint"
        );
    }

    /// The canonical file count participates in fingerprint equality, so a
    /// file-set change is detected even when every directory mtime is identical
    /// (the mtime-preserving cloud-sync case directory mtime alone would miss).
    #[test]
    fn fingerprint_file_count_drives_freshness() {
        let base = IndexFingerprint {
            schema_version: INDEX_FINGERPRINT_SCHEMA_VERSION,
            store_root: "/store".to_owned(),
            canonical_dirs: 3,
            latest_directory_modified_nanos: 42,
            canonical_files: 10,
            latest_file_modified_nanos: 42,
            canonical_files_combined: 0,
            entity_registry_modified_nanos: 0,
        };
        let one_more_file = IndexFingerprint {
            canonical_files: 11,
            ..base.clone()
        };
        assert_ne!(base, one_more_file);
    }

    fn set_mtime(path: &Path, mtime: SystemTime) {
        // Directories open read-only on Unix; futimens only needs ownership.
        File::open(path)
            .or_else(|_| File::options().write(true).open(path))
            .expect("open for set_times")
            .set_times(fs::FileTimes::new().set_modified(mtime))
            .expect("set mtime");
    }

    fn mtime(path: &Path) -> SystemTime {
        fs::metadata(path)
            .expect("metadata")
            .modified()
            .expect("mtime")
    }

    /// Record the mtime of every directory and file under `root`.
    fn snapshot_mtimes(root: &Path) -> BTreeMap<PathBuf, SystemTime> {
        let mut out = BTreeMap::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(path) = pending.pop() {
            out.insert(path.clone(), mtime(&path));
            if path.is_dir() {
                for entry in fs::read_dir(&path).expect("read dir") {
                    pending.push(entry.expect("dir entry").path());
                }
            }
        }
        out
    }

    /// Put back the recorded mtimes of every path that still exists.
    ///
    /// This models what a peer machine observes after rclone/Drive delivers an
    /// in-place rewrite: the file keeps the mtime the writer gave it (here the
    /// recorded one, the worst case) and Drive folder mtimes never move.
    fn restore_mtimes(snapshot: &BTreeMap<PathBuf, SystemTime>) {
        // Children first so restoring a file cannot disturb its parent again.
        for (path, recorded) in snapshot.iter().rev() {
            if path.exists() {
                set_mtime(path, *recorded);
            }
        }
    }

    fn retag_scope(root: &Path, written: &memory::WriteRecordResult, scope: &str) {
        memory::retag_record(memory::RetagRecordInput {
            root,
            note_path: &relative_path(root, &written.note_path, memory_path::PathCase::Sensitive),
            update_kind: false,
            kind: None,
            scope: Some(scope.to_owned()),
            project_id: None,
            classified: memory::ClassifiedUpdate::Keep,
            options: options(),
        })
        .expect("retag record");
    }

    fn scope_of(report: &LoadIndexReport, id: &str) -> String {
        report
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.scope.clone())
            .expect("entry present")
    }

    /// HM-1: a retag that narrows a record on another machine arrives by sync
    /// as an in-place rewrite. Even when every file and directory mtime looks
    /// untouched afterwards (the worst case of mtime-preserving sync), the
    /// rewritten bytes change the file size, so the cached index must not keep
    /// serving the old, wider scope.
    #[test]
    fn synced_rewrite_with_preserved_mtimes_invalidates_index() {
        let dir = temp_dir("synced-rewrite-preserved-mtime");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let written = write_record(&root, true);
        let first = load_or_rebuild_index(load_input("personal", &root, &cache)).expect("first");
        assert_eq!(scope_of(&first, &written.id), "global");

        let snapshot = snapshot_mtimes(&root);
        retag_scope(&root, &written, "project");
        restore_mtimes(&snapshot);

        let second = load_or_rebuild_index(load_input("personal", &root, &cache)).expect("second");
        assert_eq!(
            scope_of(&second, &written.id),
            "project",
            "the cached index must not serve the pre-rewrite scope"
        );
        assert!(
            second.rebuilt,
            "the synced rewrite must invalidate the cache"
        );
    }

    /// The realistic sync shape: the writer's rewrite carries a NEW mtime, but
    /// a sibling written later (or by a host with a fast clock) is still the
    /// newest file, the size is unchanged (equal-length scope swap), and the
    /// date directories keep their mtimes. Only the per-file mtime moves.
    #[test]
    fn synced_same_size_rewrite_older_than_newest_file_invalidates_index() {
        let dir = temp_dir("synced-rewrite-same-size");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let rewritten = write_record(&root, true);
        let newest = write_record(&root, true);
        let base = mtime(&rewritten.note_path);
        let far = base + std::time::Duration::from_secs(3600);
        set_mtime(&newest.note_path, far);
        set_mtime(newest.event_path.as_deref().expect("event"), far);
        let first = load_or_rebuild_index(load_input("personal", &root, &cache)).expect("first");
        assert_eq!(scope_of(&first, &rewritten.id), "global");

        let snapshot = snapshot_mtimes(&root);
        let note_size = fs::metadata(&rewritten.note_path).expect("note").len();
        retag_scope(&root, &rewritten, "narrow");
        assert_eq!(
            fs::metadata(&rewritten.note_path).expect("note").len(),
            note_size,
            "the equal-length scope swap must keep the note size"
        );
        restore_mtimes(&snapshot);
        let synced = base + std::time::Duration::from_secs(60);
        set_mtime(&rewritten.note_path, synced);
        set_mtime(rewritten.event_path.as_deref().expect("event"), synced);

        let second = load_or_rebuild_index(load_input("personal", &root, &cache)).expect("second");
        assert_eq!(
            scope_of(&second, &rewritten.id),
            "narrow",
            "the cached index must not serve the pre-rewrite scope"
        );
        assert!(
            second.rebuilt,
            "the synced rewrite must invalidate the cache"
        );
    }

    /// Moving a curated file between canonical directories keeps its name,
    /// size, and mtime. File identity is the store-relative path, so the move
    /// must still change the fingerprint when directory mtimes do not move.
    #[test]
    fn fingerprint_detects_same_name_move_between_directories() {
        let dir = temp_dir("fingerprint-same-name-move");
        let root = dir.join("store");
        fs::create_dir_all(root.join("rules")).expect("rules dir");
        fs::create_dir_all(root.join("memories")).expect("memories dir");
        fs::write(root.join("rules/shared.md"), "curated").expect("rule");
        let before = canonical_fingerprint(&root).expect("before");

        let snapshot = snapshot_mtimes(&root);
        fs::rename(
            root.join("rules/shared.md"),
            root.join("memories/shared.md"),
        )
        .expect("move curated file");
        restore_mtimes(&snapshot);
        set_mtime(
            &root.join("memories/shared.md"),
            snapshot[&root.join("rules/shared.md")],
        );

        let after = canonical_fingerprint(&root).expect("after");
        assert_ne!(before, after, "a cross-directory move must be visible");
    }

    /// A synced rewrite can land within the same second as the original write
    /// (a classifier or retag right after `remember`). Sub-second mtime
    /// resolution is what separates the two, so truncating the per-file mtime
    /// to whole seconds would reopen the stale-cache window for that rewrite.
    #[test]
    fn fingerprint_detects_sub_second_mtime_change() {
        let dir = temp_dir("fingerprint-sub-second-mtime");
        let root = dir.join("store");
        let note_dir = root.join("inbox/notes/2026/05/16");
        fs::create_dir_all(&note_dir).expect("note dir");
        let rewritten = note_dir.join("a.md");
        let newest = note_dir.join("b.md");
        fs::write(&rewritten, "placeholder").expect("note a");
        fs::write(&newest, "placeholder").expect("note b");
        // Start on a whole second so a few milliseconds cannot cross a second
        // boundary, and keep a sibling newest so only the per-file combine can
        // see the shift (not the newest-file aggregate).
        let base = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        set_mtime(&rewritten, base);
        set_mtime(&newest, base + std::time::Duration::from_secs(3600));
        let before = canonical_fingerprint(&root).expect("before");

        // `set_mtime` touches only this file, so no directory mtime moves.
        let shifted = base + std::time::Duration::from_millis(3);
        set_mtime(&rewritten, shifted);
        assert_eq!(
            mtime(&rewritten),
            shifted,
            "the test filesystem must keep sub-second mtimes"
        );

        let after = canonical_fingerprint(&root).expect("after");
        assert_eq!(
            after.latest_file_modified_nanos, before.latest_file_modified_nanos,
            "the sibling must stay the newest file"
        );
        assert_ne!(
            before.canonical_files_combined, after.canonical_files_combined,
            "a millisecond mtime shift must change the per-file combine"
        );
    }

    /// Old and new `hm` binaries share one cache during the auto-update window
    /// and must parse each other's index headers. The wire key for the
    /// per-file combine is frozen as `canonical_names_combined` (its pre-widening
    /// name); renaming the Rust field must not rename the serialized key.
    #[test]
    fn index_header_keeps_legacy_combined_key_on_the_wire() {
        let wire = r#"{
            "hm_index_format": 1,
            "fingerprint": {
                "schema_version": 12,
                "store_root": "/store",
                "canonical_dirs": 3,
                "latest_directory_modified_nanos": 42,
                "canonical_files": 10,
                "latest_file_modified_nanos": 43,
                "canonical_names_combined": 12345,
                "entity_registry_modified_nanos": 0
            },
            "entry_count": 0,
            "entries_sha256": "",
            "projection_sha256": "",
            "projection": null
        }"#;
        let header: IndexHeader = serde_json::from_str(wire).expect("parse legacy-keyed header");
        assert_eq!(header.fingerprint.canonical_files_combined, 12345);

        // Compare only the fingerprint object: new header-level fields are
        // `#[serde(default)]` and stay cross-version compatible, so a whole-
        // header comparison would fail on a legitimate addition.
        let reserialized = serde_json::to_value(&header).expect("serialize header");
        let original: serde_json::Value = serde_json::from_str(wire).expect("wire json");
        assert_eq!(
            reserialized["fingerprint"], original["fingerprint"],
            "the fingerprint must serialize back to the same wire keys"
        );
    }

    #[test]
    fn prune_removes_only_vanished_temporary_store_index() {
        let dir = temp_dir("prune-temp-index");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("build temporary index");
        fs::remove_dir_all(&root).expect("remove temporary store");

        assert_eq!(
            prune_orphaned_temporary_indexes(&cache).expect("prune indexes"),
            1
        );
        assert!(!report.path.exists());
    }

    #[test]
    fn prune_removes_legacy_temp_fingerprint_and_matching_lock() {
        let dir = temp_dir("prune-legacy-fingerprint");
        let root = dir.join("vanished-store");
        let cache = dir.join("cache");
        let key = store_cache_key("personal", &root);
        let fingerprint = cache
            .join("indexes")
            .join(format!("{key}.fingerprint.json"));
        let lock = cache.join("locks/index").join(format!("{key}.lock"));
        fs::create_dir_all(fingerprint.parent().expect("fingerprint parent"))
            .expect("fingerprint parent");
        fs::create_dir_all(lock.parent().expect("lock parent")).expect("lock parent");
        fs::write(
            &fingerprint,
            format!(
                r#"{{"schema_version":8,"store_root":"{}"}}"#,
                root.display()
            ),
        )
        .expect("legacy fingerprint");
        fs::write(&lock, b"").expect("legacy lock");

        assert_eq!(
            prune_orphaned_temporary_indexes(&cache).expect("prune legacy artifacts"),
            1
        );
        assert!(!fingerprint.exists());
        assert!(!lock.exists());
    }

    #[test]
    fn prune_removes_unreferenced_unlocked_index_lock() {
        let dir = temp_dir("prune-orphan-lock");
        let cache = dir.join("cache");
        let indexes = cache.join("indexes");
        let lock = cache.join("locks/index/orphan.lock");
        fs::create_dir_all(&indexes).expect("indexes dir");
        fs::create_dir_all(lock.parent().expect("lock parent")).expect("lock parent");
        fs::write(&lock, b"").expect("orphan lock");

        assert_eq!(
            prune_orphaned_temporary_indexes(&cache).expect("prune orphan lock"),
            0
        );
        assert!(!lock.exists());
    }

    #[test]
    fn prune_preserves_unreferenced_contended_index_lock() {
        let dir = temp_dir("prune-live-lock");
        let root = dir.join("store");
        let cache = dir.join("cache");
        fs::create_dir_all(cache.join("indexes")).expect("indexes dir");
        let held = try_rebuild_lock(&cache, "personal", &root)
            .expect("take lock")
            .expect("lock available");

        prune_orphaned_temporary_indexes(&cache).expect("prune around live lock");
        assert!(held.path.exists());
    }

    #[test]
    fn prune_preserves_held_lock_after_vanished_temp_index_is_removed() {
        let dir = temp_dir("prune-vanished-held-lock");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        let report = rebuild_index(RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        })
        .expect("build temporary index");
        let held = try_rebuild_lock(&cache, "personal", &root)
            .expect("take matching lock")
            .expect("lock available");
        fs::remove_dir_all(&root).expect("remove temporary store");

        assert_eq!(
            prune_orphaned_temporary_indexes(&cache).expect("prune vanished index"),
            1
        );
        assert!(!report.path.exists());
        assert!(held.path.exists(), "active matching lock must survive");
    }

    #[cfg(unix)]
    #[test]
    fn lock_identity_detects_path_replacement() {
        let dir = temp_dir("lock-path-replacement");
        let path = dir.join("index.lock");
        fs::write(&path, b"").expect("lock file");
        let open = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open original lock");
        assert!(lock_path_matches_file(&open, &path).expect("match original"));

        fs::remove_file(&path).expect("unlink original");
        fs::write(&path, b"").expect("replace lock path");
        assert!(!lock_path_matches_file(&open, &path).expect("detect replacement"));
    }

    #[test]
    fn contended_interactive_rebuild_waits_for_fresh_generation() {
        let dir = temp_dir("lock-serve-cache");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        let first =
            load_or_rebuild_index(load_input("personal", &root, &cache)).expect("seed index");
        write_record(&root, true);
        let lock = try_rebuild_lock(&cache, "personal", &root)
            .expect("take lock")
            .expect("lock available");
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(lock);
        });

        let contended = load_or_rebuild_index(load_input("personal", &root, &cache))
            .expect("wait then rebuild current generation");
        release.join().expect("release rebuild lock");

        assert!(contended.rebuilt);
        assert_eq!(contended.entries.len(), first.entries.len() + 1);
    }

    #[test]
    fn contended_interactive_rebuild_has_bounded_stale_fallback() {
        let dir = temp_dir("lock-bounded-stale-fallback");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        let first =
            load_or_rebuild_index(load_input("personal", &root, &cache)).expect("seed index");
        write_record(&root, true);
        let lock = try_rebuild_lock(&cache, "personal", &root)
            .expect("take lock")
            .expect("lock available");

        let started = std::time::Instant::now();
        let contended = load_or_rebuild_index(load_input("personal", &root, &cache))
            .expect("serve explicit stale fallback");
        let elapsed = started.elapsed();
        drop(lock);

        assert!(elapsed >= std::time::Duration::from_secs(1));
        assert!(elapsed < std::time::Duration::from_secs(3));
        assert_eq!(contended.entries, first.entries);
        assert!(contended.warnings.iter().any(|warning| {
            warning
                .message
                .contains("previous local generation after waiting one second")
        }));
    }

    #[test]
    fn direct_rebuild_does_not_republish_identical_generation() {
        let dir = temp_dir("rebuild-identical");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);
        let input = || RebuildIndexInput {
            store_name: "personal",
            store_root: &root,
            cache_dir: &cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        };
        let first = rebuild_index(input()).expect("first rebuild");
        let second = rebuild_index(input()).expect("identical rebuild");

        assert!(first.published);
        assert!(first.current);
        assert!(!second.published);
        assert!(second.current);
        assert_eq!(first.entries, second.entries);
        assert_eq!(first.projection, second.projection);
    }

    /// Two threads racing `load_or_rebuild_index` against the same cache key must
    /// not corrupt the index: the cache-key lock serializes the rebuild+publish,
    /// and the atomic header publish means whoever wins leaves a valid index.
    #[test]
    fn cache_key_lock_serializes_concurrent_rebuilds() {
        let dir = temp_dir("lock-serialize");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(&root, true);

        let results = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    let root = root.clone();
                    let cache = cache.clone();
                    scope.spawn(move || {
                        load_or_rebuild_index(load_input("personal", &root, &cache))
                            .map(|report| report.entries.len())
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("thread join"))
                .collect::<Vec<_>>()
        });

        for result in results {
            assert_eq!(result.expect("rebuild result"), 1);
        }
        // The final on-disk index is valid and fresh for the canonical store.
        let path = scoped_index_path(&cache, "personal", &root);
        let (fingerprint, entries) = read_index_with_fingerprint(&path)
            .expect("read")
            .expect("valid header after races");
        assert_eq!(
            fingerprint,
            canonical_fingerprint(&root).expect("fingerprint")
        );
        assert_eq!(entries.len(), 1);
    }

    /// The rebuild lock is held while taken and released on drop, so a second
    /// non-blocking acquire reports the existing holder rather than blocking.
    #[test]
    fn rebuild_lock_reports_existing_holder_without_blocking() {
        let dir = temp_dir("rebuild-lock");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let first = try_rebuild_lock(&cache, "personal", &root)
            .expect("first lock")
            .expect("acquired");
        let second = try_rebuild_lock(&cache, "personal", &root).expect("second lock");
        assert!(second.is_none(), "held lock must report existing holder");
        drop(first);
        let third = try_rebuild_lock(&cache, "personal", &root).expect("third lock");
        assert!(third.is_some(), "lock is reacquirable after drop");
    }

    /// Write a memory of its own minute, so that rows have a stable order.
    fn write_numbered(root: &Path, number: i64, body: &str) -> memory::WriteRecordResult {
        memory::write_record(memory::WriteRecordInput {
            root,
            manifest: &manifest(),
            entry_kind: note::EntryKind::Remember,
            created_at: timestamp() + time::Duration::minutes(number),
            agent_id: "codex".to_owned(),
            host_id: "taylor".to_owned(),
            user_id: "chris".to_owned(),
            session_id: None,
            scope: "global".to_owned(),
            confidence: note::Confidence::High,
            body: body.to_owned(),
            project_id: None,
            subject: None,
            kind: None,
            valid_from: None,
            valid_to: None,
            supersedes: Vec::new(),
            tags: Vec::new(),
            audience: Vec::new(),
            source_kind: None,
            source_ref: None,
            write_event: true,
            options: options(),
        })
        .expect("write memory record")
    }

    fn rebuild_input<'a>(root: &'a Path, cache: &'a Path) -> RebuildIndexInput<'a> {
        RebuildIndexInput {
            store_name: "personal",
            store_root: root,
            cache_dir: cache,
            options: options(),
            path_case: memory_path::PathCase::Sensitive,
        }
    }

    fn update(root: &Path, cache: &Path) -> RebuildIndexReport {
        update_index(rebuild_input(root, cache), None).expect("update index")
    }

    /// Add a written note; the rows of the index, if it took the note.
    fn add(
        input: &RebuildIndexInput<'_>,
        written: &memory::WriteRecordResult,
    ) -> Option<Vec<IndexEntry>> {
        add_written_note(input, &written.note_path, written.event_path.as_deref())
            .expect("add note")
            .map(|added| added.entries)
    }

    fn bodies(entries: &[IndexEntry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.body.trim()).collect()
    }

    /// Make both files of a memory unusable without a trace in size or mtime:
    /// whoever reads one of them gets a warning or loses the row.
    fn spoil(written: &memory::WriteRecordResult) {
        for path in std::iter::once(&written.note_path).chain(&written.event_path) {
            let modified = mtime(path);
            let size = fs::metadata(path).expect("file size").len();
            fs::write(path, vec![b'#'; usize::try_from(size).expect("small file")])
                .expect("spoil file");
            set_mtime(path, modified);
        }
    }

    /// Turn the index into one of an `hm` that did not note identities.
    fn strip_identities(root: &Path, cache: &Path) {
        let path = scoped_index_path(cache, "personal", root);
        let contents = fs::read_to_string(&path).expect("read index");
        let (header, rows) = contents.split_once('\n').expect("header line");
        let mut header: serde_json::Value = serde_json::from_str(header).expect("header json");
        let fields = header.as_object_mut().expect("header object");
        assert!(fields.remove("row_version").is_some());
        assert!(fields.remove("row_identities").is_some());
        assert!(fields.remove("row_pairs_intact").is_some());
        fs::write(&path, format!("{header}\n{rows}")).expect("write old index");
    }

    #[test]
    fn update_reads_only_new_and_changed_files() {
        let root = temp_dir("update-reads-changed");
        let cache = temp_dir("update-reads-changed-cache");
        let unchanged = write_numbered(&root, 1, "Unchanged memory.");
        let changed = write_numbered(&root, 2, "Changed memory.");
        assert!(update(&root, &cache).current);
        spoil(&unchanged);
        retag_scope(&root, &changed, "user");
        write_numbered(&root, 3, "New memory.");

        let report = update(&root, &cache);

        assert_eq!(report.warnings, Vec::new());
        assert!(report.current && report.published);
        assert_eq!(
            bodies(&report.entries),
            ["Unchanged memory.", "Changed memory.", "New memory."]
        );
        assert_eq!(report.entries[1].scope, "user");
        assert!(index_is_fresh(&cache, "personal", &root).expect("freshness"));
    }

    #[test]
    fn full_rebuild_reads_unchanged_files_too() {
        let root = temp_dir("rebuild-reads-all");
        let cache = temp_dir("rebuild-reads-all-cache");
        let unchanged = write_numbered(&root, 1, "Unchanged memory.");
        update(&root, &cache);
        spoil(&unchanged);

        let report = rebuild_index(rebuild_input(&root, &cache)).expect("rebuild");

        assert!(!report.warnings.is_empty(), "the spoiled note was read");
    }

    #[test]
    fn update_and_full_rebuild_agree() {
        let root = temp_dir("update-agrees");
        let cache = temp_dir("update-agrees-cache");
        let other_cache = temp_dir("update-agrees-other-cache");
        let first = write_numbered(&root, 5, "First memory about `hm`.");
        write_numbered(&root, 2, "Second memory.");
        update(&root, &cache);
        retag_scope(&root, &first, "user");
        write_numbered(&root, 1, "Older memory that arrives late.");
        write_numbered(&root, 9, "Newest memory.");

        let updated = update(&root, &cache);
        let rebuilt = rebuild_index(rebuild_input(&root, &other_cache)).expect("rebuild");

        assert_eq!(updated.entries, rebuilt.entries);
        assert_eq!(updated.projection, rebuilt.projection);
        let file = |cache: &Path| {
            fs::read(scoped_index_path(cache, "personal", &root)).expect("index file")
        };
        assert_eq!(
            file(&cache),
            file(&other_cache),
            "the same file, byte for byte"
        );
    }

    #[test]
    fn update_notices_a_change_of_the_event_alone() {
        let root = temp_dir("update-event");
        let cache = temp_dir("update-event-cache");
        let written = write_numbered(&root, 1, "Memory with an event.");
        update(&root, &cache);
        let event = written.event_path.expect("event path");
        let contents = fs::read_to_string(&event).expect("read event");
        fs::write(&event, contents.replace("\"global\"", "\"user\"")).expect("change event");

        assert_eq!(update(&root, &cache).entries[0].scope, "user");
    }

    #[test]
    fn update_notices_a_change_of_an_event_dated_differently_from_its_note() {
        let root = temp_dir("update-event-date");
        let cache = temp_dir("update-event-date-cache");
        let written = write_numbered(&root, 1, "Memory with a corrected date.");
        let event = written.event_path.expect("event path");
        let contents = fs::read_to_string(&event).expect("read event");
        let day = written.note_path.parent().expect("day folder");
        let date = day
            .strip_prefix(root.join("inbox/notes"))
            .expect("date below notes")
            .to_string_lossy()
            .replace('/', "-");
        assert!(
            contents.contains(&format!("\"created_at\": \"{date}")),
            "{contents}"
        );
        let contents = contents.replace(
            &format!("\"created_at\": \"{date}"),
            "\"created_at\": \"2001-02-03",
        );
        fs::write(&event, &contents).expect("date event");
        assert!(
            update(&root, &cache).entries[0]
                .created_at
                .starts_with("2001-02-03")
        );

        fs::write(&event, contents.replace("\"global\"", "\"user\"")).expect("change event");

        assert_eq!(update(&root, &cache).entries[0].scope, "user");
    }

    #[test]
    fn update_notices_an_event_that_arrives_after_its_note() {
        let root = temp_dir("update-late-event");
        let cache = temp_dir("update-late-event-cache");
        let written = write_numbered(&root, 1, "Memory whose event syncs later.");
        let event = written.event_path.expect("event path");
        let held_back = root.join("held-back.json");
        fs::rename(&event, &held_back).expect("hold event back");
        assert_eq!(update(&root, &cache).entries[0].event_path, None);

        fs::rename(&held_back, &event).expect("event arrives");

        assert!(update(&root, &cache).entries[0].event_path.is_some());
    }

    #[test]
    fn update_keeps_reporting_a_row_whose_files_are_missing() {
        let root = temp_dir("update-missing-event");
        let cache = temp_dir("update-missing-event-cache");
        let written = write_numbered(&root, 1, "Memory with a hidden event.");
        update(&root, &cache);
        let event = written.event_path.expect("event path");
        let hidden = root.join("hidden.json");
        fs::rename(&event, &hidden).expect("hide event");

        for _ in 0..2 {
            let report = update(&root, &cache);
            assert!(!report.current, "a hidden file is no normal state");
            assert_eq!(report.shortfall, None, "but the index misses nothing");
            assert!(report.entries[0].event_path.is_some(), "last good row");
        }
        fs::rename(&hidden, &event).expect("event is back");
        assert!(update(&root, &cache).current);
    }

    #[test]
    fn update_reads_a_row_with_a_warning_again() {
        let root = temp_dir("update-warned-row");
        let cache = temp_dir("update-warned-row-cache");
        let written = write_numbered(&root, 1, "Memory with a damaged event.");
        let event = written.event_path.expect("event path");
        fs::write(&event, "{").expect("damage event");
        for _ in 0..2 {
            let report = update(&root, &cache);
            assert!(!report.current && !report.warnings.is_empty());
            assert!(report.shortfall.is_some());
        }
    }

    #[test]
    fn update_past_its_deadline_gets_one_memory_further_each_time() {
        let root = temp_dir("update-deadline");
        let cache = temp_dir("update-deadline-cache");
        for number in 1..=3 {
            write_numbered(&root, number, &format!("Memory {number}."));
        }
        for read in 1..=3 {
            let report = update_index(rebuild_input(&root, &cache), Some(Instant::now()))
                .expect("update index");
            assert_eq!(report.entries.len(), read);
            assert_eq!(report.unread, 3 - read);
            assert_eq!(report.current, read == 3);
            assert_eq!(report.warnings.is_empty(), read == 3);
            assert_eq!(
                index_is_fresh(&cache, "personal", &root).expect("freshness"),
                read == 3,
                "an unfinished index never counts as fresh"
            );
        }
    }

    #[test]
    fn unread_change_keeps_the_old_row_until_it_is_read() {
        let root = temp_dir("update-deadline-change");
        let cache = temp_dir("update-deadline-change-cache");
        let first = write_numbered(&root, 1, "First memory.");
        let second = write_numbered(&root, 2, "Second memory.");
        update(&root, &cache);
        retag_scope(&root, &first, "user");
        retag_scope(&root, &second, "user");
        let scopes = |report: &RebuildIndexReport| {
            report
                .entries
                .iter()
                .map(|entry| entry.scope.clone())
                .collect::<Vec<_>>()
        };
        let now = || Some(Instant::now());

        let partial = update_index(rebuild_input(&root, &cache), now()).expect("first update");
        assert_eq!(scopes(&partial), ["global", "user"], "newest first");
        assert_eq!((partial.unread, partial.current), (1, false));
        let complete = update_index(rebuild_input(&root, &cache), now()).expect("second update");
        assert_eq!(scopes(&complete), ["user", "user"]);
        assert_eq!((complete.unread, complete.current), (0, true));
    }

    #[test]
    fn load_says_how_many_memories_are_unread() {
        let root = temp_dir("load-deadline");
        let cache = temp_dir("load-deadline-cache");
        for number in 1..=3 {
            write_numbered(&root, number, &format!("Memory {number}."));
        }
        let report =
            load_or_update_index(load_input("personal", &root, &cache), Some(Instant::now()))
                .expect("load index");
        assert_eq!((report.entries.len(), report.unread), (1, 2));
        assert!(
            report.warnings[0]
                .message
                .starts_with("2 new or changed memories not read yet")
        );
    }

    #[test]
    fn index_of_an_older_hm_is_taken_over_without_reading_it_again() {
        let root = temp_dir("update-old-index");
        let cache = temp_dir("update-old-index-cache");
        let old = write_numbered(&root, 1, "Old memory.");
        fs::create_dir_all(root.join("rules")).expect("rules dir");
        fs::write(root.join("rules/shared.md"), "Shared rule.\n").expect("curated file");
        update(&root, &cache);
        strip_identities(&root, &cache);
        let loaded = load_fresh_index(&load_input("personal", &root, &cache))
            .expect("load")
            .expect("still fresh");
        assert!(!loaded.reusable);
        spoil(&old);
        write_numbered(&root, 2, "New memory.");

        let report = update(&root, &cache);

        assert_eq!(report.warnings, Vec::new());
        assert_eq!(bodies(&report.entries), ["Old memory.", "New memory."]);
        let loaded = load_fresh_index(&load_input("personal", &root, &cache))
            .expect("load")
            .expect("fresh");
        assert!(loaded.reusable);
    }

    #[test]
    fn index_of_an_older_hm_is_read_again_after_a_change_to_an_old_memory() {
        let root = temp_dir("update-old-index-changed");
        let cache = temp_dir("update-old-index-changed-cache");
        let first = write_numbered(&root, 1, "First memory.");
        write_numbered(&root, 2, "Second memory.");
        update(&root, &cache);
        strip_identities(&root, &cache);
        retag_scope(&root, &first, "user");
        write_numbered(&root, 3, "New memory.");

        let report = update(&root, &cache);

        assert_eq!(report.entries[0].scope, "user");
        assert_eq!(report.entries.len(), 3);
        assert!(report.current);
    }

    #[test]
    fn index_of_an_older_hm_gets_identities_without_any_change() {
        let root = temp_dir("update-old-index-same");
        let cache = temp_dir("update-old-index-same-cache");
        let old = write_numbered(&root, 1, "Old memory.");
        update(&root, &cache);
        strip_identities(&root, &cache);
        spoil(&old);
        assert_eq!(update(&root, &cache).warnings, Vec::new());
        let loaded = load_fresh_index(&load_input("personal", &root, &cache))
            .expect("load")
            .expect("fresh");
        assert!(loaded.reusable, "the next change reads one file, not all");
    }

    #[test]
    fn incomplete_index_of_an_older_hm_is_read_again() {
        let root = temp_dir("update-old-index-incomplete");
        let cache = temp_dir("update-old-index-incomplete-cache");
        let written = write_numbered(&root, 1, "Memory with a damaged event.");
        fs::write(written.event_path.expect("event path"), "{").expect("damage event");
        assert!(!update(&root, &cache).current);
        strip_identities(&root, &cache);

        let report = update(&root, &cache);

        assert!(!report.current, "the damage is still there");
        assert!(!report.warnings.is_empty());
    }

    #[test]
    fn rows_of_other_rules_are_read_again() {
        let root = temp_dir("update-row-version");
        let cache = temp_dir("update-row-version-cache");
        let written = write_numbered(&root, 1, "Memory.");
        update(&root, &cache);
        let path = scoped_index_path(&cache, "personal", &root);
        let contents = fs::read_to_string(&path).expect("read index");
        let current = format!("\"row_version\":{INDEX_ROW_VERSION}");
        assert!(contents.contains(&current));
        fs::write(&path, contents.replacen(&current, "\"row_version\":999", 1))
            .expect("other rules");
        spoil(&written);

        assert!(
            !update(&root, &cache).warnings.is_empty(),
            "the note was read"
        );
    }

    #[test]
    fn update_finds_entities_of_a_changed_registry() {
        let root = temp_dir("update-registry");
        let cache = temp_dir("update-registry-cache");
        write_numbered(&root, 1, "The quokka likes leaves.");
        let before = update(&root, &cache).entries[0].entities.clone();
        fs::write(
            root.join("entities.toml"),
            "schema_version = 1\n\n[[entity]]\nid = \"animal:quokka\"\naliases = [\"quokka\"]\n",
        )
        .expect("write registry");

        let after = update(&root, &cache).entries[0].entities.clone();

        assert_ne!(after, before);
        assert!(
            after.iter().any(|id| id.to_string().contains("quokka")),
            "{after:?}"
        );
    }

    #[test]
    fn update_keeps_rows_on_a_case_insensitive_store() {
        let root = temp_dir("update-case");
        let cache = temp_dir("update-case-cache");
        let insensitive = || RebuildIndexInput {
            path_case: memory_path::PathCase::Insensitive,
            ..rebuild_input(&root, &cache)
        };
        let old = write_numbered(&root, 1, "Old memory.");
        update_index(insensitive(), None).expect("first update");
        spoil(&old);
        let new = write_numbered(&root, 2, "New memory.");
        let added = add(&insensitive(), &new).expect("note is in the index");
        assert_eq!(bodies(&added), ["Old memory.", "New memory."]);
        spoil(&new);

        let report = update_index(insensitive(), None).expect("second update");

        assert_eq!(report.warnings, Vec::new());
        assert_eq!(bodies(&report.entries), ["Old memory.", "New memory."]);
    }

    #[test]
    fn files_that_appear_during_an_update_start_another_round() {
        let root = temp_dir("update-round");
        let cache = temp_dir("update-round-cache");
        let first = write_numbered(&root, 1, "First memory.");
        let input = rebuild_input(&root, &cache);
        let path = scoped_index_path(&cache, "personal", &root);
        let registry = entity::EntityRegistry::builtin();
        let mut known = KnownRows::new();
        let mut warnings = Vec::new();
        let mut round = |known: &mut KnownRows, meanwhile: &dyn Fn()| {
            let before = scan_canonical(&root).expect("scan");
            let rows = read_rows(&input, &before, &registry, known, None, &mut warnings)
                .expect("read rows");
            meanwhile();
            publish_rows(&input, &path, None, &before, &registry, rows, &mut warnings)
                .expect("publish")
        };
        let interrupted = round(&mut known, &|| {
            write_numbered(&root, 2, "Second memory.");
        });
        assert_eq!(interrupted, None);
        assert!(!path.exists(), "a mixed state is not published");
        // What the first round read is not read again.
        spoil(&first);
        let report = round(&mut known, &|| {}).expect("published");
        assert_eq!(bodies(&report.entries), ["First memory.", "Second memory."]);
    }

    #[test]
    fn registry_that_changes_during_an_update_starts_another_round() {
        let root = temp_dir("update-registry-round");
        let cache = temp_dir("update-registry-round-cache");
        write_numbered(&root, 1, "The quokka likes leaves.");
        let input = rebuild_input(&root, &cache);
        let path = scoped_index_path(&cache, "personal", &root);
        let registry = entity::EntityRegistry::builtin();
        let mut warnings = Vec::new();
        let before = scan_canonical(&root).expect("scan");
        let rows = read_rows(
            &input,
            &before,
            &registry,
            &mut KnownRows::new(),
            None,
            &mut warnings,
        )
        .expect("read rows");
        fs::write(
            root.join("entities.toml"),
            "schema_version = 1\n\n[[entity]]\nid = \"animal:quokka\"\naliases = [\"quokka\"]\n",
        )
        .expect("registry arrives");
        let published = publish_rows(&input, &path, None, &before, &registry, rows, &mut warnings)
            .expect("publish");
        assert_eq!(published, None, "rows of the old registry are not current");
    }

    /// Put a pipe at `path` that gives its one reader `contents`, but only after
    /// `meanwhile` ran. Join the result when the reader is done.
    fn hold_reader(
        path: &Path,
        contents: Vec<u8>,
        meanwhile: impl FnOnce() + Send + 'static,
    ) -> std::thread::JoinHandle<()> {
        fs::create_dir_all(path.parent().expect("parent")).expect("create folder");
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("run mkfifo");
        assert!(status.success());
        let path = path.to_owned();
        std::thread::spawn(move || {
            let mut pipe = OpenOptions::new()
                .write(true)
                .open(path)
                .expect("a reader opens the pipe");
            meanwhile();
            std::io::Write::write_all(&mut pipe, &contents).expect("answer reader");
        })
    }

    #[test]
    fn a_second_round_reads_rows_of_another_registry_again() {
        let root = temp_dir("update-registry-rounds");
        let cache = temp_dir("update-registry-rounds-cache");
        write_numbered(&root, 1, "The quokka likes leaves.");
        // Read last, when the row above is already built.
        let last = root.join("inbox/notes/2000/01/01/last.md");
        let (store, gone) = (root.clone(), last.clone());
        let registry_arrives = hold_reader(&last, b"not a note".to_vec(), move || {
            fs::write(
                store.join("entities.toml"),
                "schema_version = 1\n\n[[entity]]\nid = \"animal:quokka\"\naliases = [\"quokka\"]\n",
            )
            .expect("write registry");
            fs::remove_file(gone).expect("remove pipe");
        });

        let report = update(&root, &cache);

        registry_arrives.join().expect("writer");
        assert!(report.current, "{:?}", report.warnings);
        let entities = &report.entries[0].entities;
        assert!(
            entities.iter().any(|id| id.to_string().contains("quokka")),
            "{entities:?}"
        );
    }

    #[test]
    fn a_second_round_keeps_what_the_first_one_read() {
        let root = temp_dir("update-rounds");
        let cache = temp_dir("update-rounds-cache");
        let first = write_numbered(&root, 1, "First memory.");
        let last = root.join("inbox/notes/2000/01/01/last.md");
        let (store, gone) = (root.clone(), last.clone());
        let note_arrives = hold_reader(&last, b"not a note".to_vec(), move || {
            write_numbered(&store, 2, "Second memory.");
            spoil(&first);
            fs::remove_file(gone).expect("remove pipe");
        });

        let report = update(&root, &cache);

        note_arrives.join().expect("writer");
        assert_eq!(report.warnings, Vec::new());
        assert_eq!(bodies(&report.entries), ["First memory.", "Second memory."]);
    }

    #[test]
    fn a_note_that_changes_while_it_is_added_is_left_to_the_next_update() {
        let root = temp_dir("add-changing-note");
        let cache = temp_dir("add-changing-note-cache");
        write_numbered(&root, 1, "Old memory.");
        update(&root, &cache);
        let mut new = write_numbered(&root, 2, "New memory.");
        fs::remove_file(new.event_path.take().expect("event")).expect("remove event");
        let old_contents = fs::read(&new.note_path).expect("read note");
        retag_scope(&root, &new, "user");
        let retagged = root.join("retagged");
        fs::rename(&new.note_path, &retagged).expect("move note away");
        let note_path = new.note_path.clone();
        let retag = hold_reader(&new.note_path, old_contents, move || {
            fs::rename(retagged, note_path).expect("retag arrives");
        });

        let added = add(&rebuild_input(&root, &cache), &new);

        retag.join().expect("writer");
        assert_eq!(added, None);
        assert_eq!(update(&root, &cache).entries[1].scope, "user");
    }

    #[test]
    fn notes_whose_names_differ_only_in_case_keep_their_own_rows() {
        let root = temp_dir("update-case-twins");
        let cache = temp_dir("update-case-twins-cache");
        let day = root.join("inbox/notes/2026/05/16");
        let first = write_numbered(&root, 1, "First twin.");
        let second = write_numbered(&root, 2, "Second twin.");
        fs::create_dir_all(&day).expect("day folder");
        fs::rename(&first.note_path, day.join("twin.md")).expect("rename first");
        fs::rename(&second.note_path, day.join("TWIN.md")).expect("rename second");
        if fs::read_dir(&day).expect("day").count() < 2 {
            return; // This file system cannot hold both names.
        }
        let insensitive = || RebuildIndexInput {
            path_case: memory_path::PathCase::Insensitive,
            ..rebuild_input(&root, &cache)
        };
        let sorted = |report: RebuildIndexReport| {
            let mut bodies = report
                .entries
                .iter()
                .map(|entry| entry.body.trim().to_owned())
                .collect::<Vec<_>>();
            bodies.sort();
            bodies
        };
        let expected = ["First twin.", "Second twin."];
        assert_eq!(
            sorted(rebuild_index(insensitive()).expect("rebuild")),
            expected
        );
        for _ in 0..2 {
            assert_eq!(
                sorted(update_index(insensitive(), None).expect("update")),
                expected
            );
        }
    }

    #[test]
    fn written_note_is_added_without_reading_others() {
        let root = temp_dir("add-note");
        let cache = temp_dir("add-note-cache");
        let other_cache = temp_dir("add-note-other-cache");
        let old = write_numbered(&root, 1, "Old memory.");
        let later = write_numbered(&root, 7, "Later memory.");
        update(&root, &cache);
        let new = write_numbered(&root, 3, "New memory.");
        let expected = rebuild_index(rebuild_input(&root, &other_cache)).expect("rebuild");
        spoil(&old);
        spoil(&later);

        let entries = add(&rebuild_input(&root, &cache), &new).expect("note is in the index");

        assert_eq!(entries, expected.entries, "same rows in the same order");
        let cached = load_cached_index(&load_input("personal", &root, &cache))
            .expect("cached read")
            .expect("valid index");
        assert_eq!(cached.entries, expected.entries);
        assert_eq!(cached.projection, expected.projection);
        // The next refresh has nothing to read, not even the new note.
        spoil(&new);
        let report = update(&root, &cache);
        assert_eq!(report.warnings, Vec::new());
        assert_eq!(report.entries, expected.entries);
        assert!(report.current);
    }

    #[test]
    fn adding_a_note_does_not_hide_the_arrival_of_another() {
        let root = temp_dir("add-note-sync");
        let cache = temp_dir("add-note-sync-cache");
        write_numbered(&root, 1, "Old memory.");
        update(&root, &cache);
        write_numbered(&root, 2, "Memory of another machine.");
        let new = write_numbered(&root, 3, "New memory.");
        assert!(add(&rebuild_input(&root, &cache), &new).is_some());

        assert!(!index_is_fresh(&cache, "personal", &root).expect("freshness"));
        assert_eq!(update(&root, &cache).entries.len(), 3);
    }

    #[test]
    fn note_added_to_the_index_of_an_older_hm_keeps_it_provable() {
        let root = temp_dir("add-note-old-index");
        let cache = temp_dir("add-note-old-index-cache");
        let old = write_numbered(&root, 1, "Old memory.");
        update(&root, &cache);
        strip_identities(&root, &cache);
        let new = write_numbered(&root, 2, "New memory.");
        let added = add(&rebuild_input(&root, &cache), &new).expect("note is in the index");
        assert_eq!(added.len(), 2);
        spoil(&old);
        spoil(&new);

        let report = update(&root, &cache);

        assert_eq!(report.warnings, Vec::new());
        assert_eq!(bodies(&report.entries), ["Old memory.", "New memory."]);
    }

    #[test]
    fn note_without_an_event_can_be_added() {
        let root = temp_dir("add-note-no-event");
        let cache = temp_dir("add-note-no-event-cache");
        write_numbered(&root, 1, "Old memory.");
        update(&root, &cache);
        let new = write_record(&root, false);
        add(&rebuild_input(&root, &cache), &new).expect("note is in the index");
        spoil(&new);
        assert_eq!(update(&root, &cache).warnings, Vec::new());
    }

    #[test]
    fn event_that_the_scan_saw_is_never_silently_missing_from_a_row() {
        let root = temp_dir("update-event-vanishes");
        let cache = temp_dir("update-event-vanishes-cache");
        let written = write_numbered(&root, 1, "Memory whose event blinks.");
        let scan = scan_canonical(&root).expect("scan");
        fs::remove_file(written.event_path.expect("event path")).expect("event blinks");
        let mut warnings = Vec::new();
        let rows = read_rows(
            &rebuild_input(&root, &cache),
            &scan,
            &entity::EntityRegistry::builtin(),
            &mut KnownRows::new(),
            None,
            &mut warnings,
        )
        .expect("read rows");
        assert_eq!(rows.entries.len(), 1);
        assert_eq!(rows.files.len(), 0, "the row is read again next time");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[test]
    fn note_with_a_damaged_event_is_left_to_the_next_update() {
        let root = temp_dir("add-note-damaged");
        let cache = temp_dir("add-note-damaged-cache");
        write_numbered(&root, 1, "Old memory.");
        update(&root, &cache);
        let new = write_numbered(&root, 2, "New memory.");
        fs::write(new.event_path.as_ref().expect("event path"), "{").expect("damage event");
        assert_eq!(add(&rebuild_input(&root, &cache), &new), None);
        assert!(!update(&root, &cache).current);
    }

    #[test]
    fn added_note_does_not_vouch_for_rows_of_other_rules() {
        let root = temp_dir("add-note-row-version");
        let cache = temp_dir("add-note-row-version-cache");
        let old = write_numbered(&root, 1, "Old memory.");
        update(&root, &cache);
        let path = scoped_index_path(&cache, "personal", &root);
        let contents = fs::read_to_string(&path).expect("read index");
        let current = format!("\"row_version\":{INDEX_ROW_VERSION}");
        fs::write(&path, contents.replacen(&current, "\"row_version\":999", 1))
            .expect("other rules");
        let new = write_numbered(&root, 2, "New memory.");
        assert!(add(&rebuild_input(&root, &cache), &new).is_some());
        spoil(&old);
        assert!(
            !update(&root, &cache).warnings.is_empty(),
            "the old note was read"
        );
    }

    #[test]
    fn damaged_notes_do_not_stop_an_update_past_its_deadline() {
        let root = temp_dir("update-deadline-damaged");
        let cache = temp_dir("update-deadline-damaged-cache");
        for number in 1..=3 {
            write_numbered(&root, number, &format!("Memory {number}."));
        }
        let newest = write_numbered(&root, 9, "Damaged memory.");
        fs::write(&newest.note_path, "not front matter").expect("damage note");
        let mut lengths = Vec::new();
        for _ in 0..3 {
            let report = update_index(rebuild_input(&root, &cache), Some(Instant::now()))
                .expect("update index");
            lengths.push(bodies(&report.entries).join(" "));
        }
        assert_eq!(
            lengths,
            [
                "Memory 3.",
                "Memory 2. Memory 3.",
                "Memory 1. Memory 2. Memory 3."
            ]
        );
    }

    #[test]
    fn many_damaged_notes_do_not_keep_an_update_busy_past_its_deadline() {
        let root = temp_dir("update-deadline-many-damaged");
        let cache = temp_dir("update-deadline-many-damaged-cache");
        let damaged = MAX_LATE_READS + 5;
        for number in 0..damaged {
            let number = i64::try_from(number).expect("small number");
            let written = write_numbered(&root, number, "Damaged memory.");
            fs::write(&written.note_path, "not front matter").expect("damage note");
        }
        let report =
            update_index(rebuild_input(&root, &cache), Some(Instant::now())).expect("update index");
        assert_eq!(report.unread, 5);
    }

    #[test]
    fn added_note_goes_to_its_place_in_the_order() {
        let root = temp_dir("add-note-order");
        let cache = temp_dir("add-note-order-cache");
        let mut written = (1..=3)
            .map(|number| write_numbered(&root, number, &format!("Memory {number}.")))
            .collect::<Vec<_>>();
        let expected = update(&root, &cache).entries;
        written.sort_by(|left, right| left.note_path.cmp(&right.note_path));
        for written in &written {
            // An index that lacks exactly this note, whatever its place.
            let cache = temp_dir("add-note-order-partial-cache");
            let event = written.event_path.as_ref().expect("event path");
            let (note_aside, event_aside) = (root.join("note-aside"), root.join("event-aside"));
            fs::rename(&written.note_path, &note_aside).expect("note aside");
            fs::rename(event, &event_aside).expect("event aside");
            assert_eq!(update(&root, &cache).entries.len(), 2);
            fs::rename(&note_aside, &written.note_path).expect("note back");
            fs::rename(&event_aside, event).expect("event back");
            assert_eq!(
                add(&rebuild_input(&root, &cache), written).as_ref(),
                Some(&expected)
            );
        }
    }

    #[test]
    fn index_is_fresh_after_an_added_note_when_folder_times_do_not_move() {
        // As on a Drive mount.
        let root = temp_dir("add-note-fresh");
        let cache = temp_dir("add-note-fresh-cache");
        let old = write_numbered(&root, 1, "Old memory.");
        set_mtime(&old.note_path, SystemTime::now() - Duration::from_secs(60));
        update(&root, &cache);
        let folders = snapshot_mtimes(&root);
        let new = write_numbered(&root, 2, "New memory.");
        restore_mtimes(&folders);
        assert!(add(&rebuild_input(&root, &cache), &new).is_some());
        assert!(index_is_fresh(&cache, "personal", &root).expect("freshness"));
    }

    #[test]
    fn update_finishes_although_files_change_while_it_runs() {
        let root = temp_dir("update-rounds");
        let cache = temp_dir("update-rounds-cache");
        let written = write_numbered(&root, 1, "Memory from the pipe.");
        let contents = fs::read(&written.note_path).expect("read note");
        fs::remove_file(written.event_path.expect("event path")).expect("remove event");
        fs::remove_file(&written.note_path).expect("remove note");
        let status = std::process::Command::new("mkfifo")
            .arg(&written.note_path)
            .status()
            .expect("run mkfifo");
        assert!(status.success());
        // Whoever reads the note waits for this thread, so it acts in the middle
        // of each round. Not joined: it may wait for a reader that never comes.
        let (pipe, store) = (written.note_path, root.clone());
        std::thread::spawn(move || {
            for round in 1..=MAX_UPDATE_ROUNDS {
                let mut writer = OpenOptions::new()
                    .write(true)
                    .open(&pipe)
                    .expect("open pipe");
                let answer = if round == 1 {
                    write_numbered(&store, 2, "Memory that arrives meanwhile.");
                    b"not front matter".as_slice()
                } else {
                    &contents
                };
                std::io::Write::write_all(&mut writer, answer).expect("answer reader");
                drop(writer);
                // Let the reader see the end before the next open.
                std::thread::sleep(Duration::from_millis(50));
            }
        });

        let report = update(&root, &cache);

        assert!(report.published);
        let mut found = bodies(&report.entries);
        found.sort_unstable();
        assert_eq!(
            found,
            ["Memory from the pipe.", "Memory that arrives meanwhile."]
        );
        assert_eq!(
            report.warnings,
            Vec::new(),
            "a warning of a repeated round is out of date"
        );
    }

    #[test]
    fn note_is_added_once() {
        let root = temp_dir("add-note-twice");
        let cache = temp_dir("add-note-twice-cache");
        let written = write_numbered(&root, 1, "Memory.");
        update(&root, &cache);
        let entries = add(&rebuild_input(&root, &cache), &written).expect("note is in the index");
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn note_is_not_added_without_an_index_or_while_another_writes_it() {
        let root = temp_dir("add-note-none");
        let cache = temp_dir("add-note-none-cache");
        let written = write_numbered(&root, 1, "Memory.");
        assert_eq!(
            add(&rebuild_input(&root, &cache), &written),
            None,
            "no index"
        );
        update(&root, &cache);
        let new = write_numbered(&root, 2, "New memory.");
        let _lock = try_rebuild_lock(&cache, "personal", &root)
            .expect("lock")
            .expect("free lock");
        let started = Instant::now();
        assert_eq!(add(&rebuild_input(&root, &cache), &new), None, "locked");
        assert!(started.elapsed() < Duration::from_secs(10), "bounded wait");
    }
}
