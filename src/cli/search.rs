//! Search CLI arguments, output models, and backend adapters.

use crate::{
    CliContext, StoreAccess, hook_options, load_config, read_store_manifest, resolve_agent_id,
    resolve_project_id, resolve_store,
};
use anyhow::Result;
use clap::Args;
use hive_memory::config::Config;
use hive_memory::{
    config, entity, event, index, note, outbox, path as memory_path, refresh_state, retrieval,
    search,
};
use serde::Serialize;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime};
use time::OffsetDateTime;

use super::hook::{BackgroundRefreshTarget, IndexLock, maybe_spawn_background_refresh};

/// How long a search reads new and changed files before it answers.
const READ_BUDGET: Duration = Duration::from_secs(3);

/// How long a search waits for a store that does not answer at all.
const STORE_WAIT: Duration = Duration::from_secs(5);

/// Arguments for `hm search`.
#[derive(Debug, Args)]
pub(crate) struct SearchArgs {
    /// Text query. Exact case-insensitive phrase matches rank highest, then
    /// term and alias matches; `search_backend = "tantivy"` interleaves BM25
    /// results.
    query: String,
    /// Maximum hits to show.
    #[arg(long, default_value_t = 20)]
    limit: usize,
    /// Only search indexed records created within this age (for example 30m, 2h, 1d) or today.
    #[arg(long)]
    since: Option<String>,
    /// Include lower-confidence raw `hm note` entries.
    #[arg(long)]
    include_inbox: bool,
    /// Optional comma-separated scope filter.
    #[arg(long, value_delimiter = ',')]
    scope: Vec<String>,
    /// Optional comma-separated source filter.
    #[arg(long, value_delimiter = ',')]
    source: Vec<String>,
    /// Active project id for project-scoped memory.
    #[arg(long)]
    project_id: Option<String>,
    /// Active project path or file hint.
    #[arg(long)]
    project: Option<String>,
    /// Restrict results to memory owned by the active project.
    #[arg(long)]
    project_only: bool,
    /// Include structured scoring diagnostics.
    #[arg(long)]
    explain: bool,
    /// Emit machine-readable output.
    #[arg(long)]
    json: bool,
}

impl SearchArgs {
    /// Return whether this invocation requires structured error output.
    pub(crate) fn wants_json(&self) -> bool {
        self.json
    }
}

pub(crate) fn run(args: SearchArgs, context: CliContext) -> Result<()> {
    let config = load_config(context.config_path.as_deref())?;
    let agent_id = resolve_agent_id(context.as_agent.clone());
    let project_id = resolve_project_id(args.project_id, args.project.as_deref())?;
    if args.project_only && project_id.is_none() {
        anyhow::bail!("--project-only requires --project or --project-id");
    }
    let resolved_store = resolve_store(
        &config,
        context.store.as_deref(),
        None,
        agent_id.as_deref(),
        StoreAccess::Read,
    )?;
    let store_config = &config.stores[resolved_store.name.as_str()];
    let started = Instant::now();
    let LoadedStore {
        mut report,
        store_id,
    } = load_store_in_time(&config, &resolved_store.name)?;
    // Shared with the thread that searches the store: a copy of all rows would
    // be a noticeable part of a warm search.
    let indexed = Arc::new(std::mem::take(&mut report.entries));
    let behind = store_id.is_none() || report.unread > 0;
    let since = args.since.as_deref().map(search_since_cutoff).transpose()?;

    let scopes = if args.scope.is_empty() {
        config.defaults.search_scopes.clone()
    } else {
        args.scope
    };
    let sources = if args.source.is_empty() {
        config.defaults.search_sources.clone()
    } else {
        args.source
    };
    let include_inbox = search_include_inbox(args.include_inbox, &sources);

    let supplement = load_outbox_supplement(
        &config,
        &resolved_store.name,
        &report.projection.entity_registry,
        &indexed,
    )?;
    // An empty supplement keeps the exact pre-outbox entry slices so search
    // output stays byte-identical while no payload is queued for this store.
    let mut entries = Arc::clone(&indexed);
    if !supplement.entries.is_empty() {
        Arc::make_mut(&mut entries).extend(supplement.entries.iter().cloned());
    }
    if let Some(cutoff) = since {
        entries = Arc::new(
            entries
                .iter()
                .filter(|entry| entry_created_at_is_since(entry, cutoff))
                .cloned()
                .collect(),
        );
    }

    let search_input = search::SearchInput {
        store_root: &store_config.root,
        entries: &entries,
        query: &args.query,
        scopes: &scopes,
        sources: &sources,
        include_inbox,
        agent_id: agent_id.as_deref(),
        project_id: project_id.as_deref(),
        limit: args.limit,
    };
    let local_search = |input| {
        search_projection(
            &config,
            &resolved_store.name,
            &report.projection,
            &indexed,
            input,
            args.project_only,
            args.project_only || since.is_some(),
        )
    };
    let (store_id, found) = match store_id {
        Some(store_id) => {
            let left = STORE_WAIT.saturating_sub(started.elapsed());
            let found = match search_store_in_time(
                &config,
                &resolved_store.name,
                &search_input,
                Arc::clone(&entries),
                args.project_only,
                left,
            )? {
                Some(found) => found,
                None => {
                    eprintln!(
                        "warning: {}: reading the curated files took too long; this search used their copies in the local index",
                        store_config.root.display()
                    );
                    local_search(search_input)?
                }
            };
            (store_id, found)
        }
        // The store hangs: nothing from here on may touch it.
        None => {
            let known = crate::known_store_identity(&config, &resolved_store.name, store_config)?;
            let found = local_search(search_input)?;
            (known.unwrap_or_default(), found)
        }
    };
    if behind {
        // After the search, which needs the index lock itself. The refresh waits
        // for it: a thread left behind keeps it until this process exits.
        maybe_spawn_background_refresh(
            &config,
            &context,
            BackgroundRefreshTarget::One(resolved_store.name.clone()),
            None,
            IndexLock::Wait,
        );
    }
    let hits = found.hits;
    for warning in &found.warnings {
        eprintln!("warning: {warning}");
    }
    for warning in &supplement.warnings {
        eprintln!("warning: {warning}");
    }

    if args.json {
        let output = hits
            .iter()
            .map(|hit| {
                search_json_hit(
                    &resolved_store.name,
                    &store_id,
                    hit,
                    args.explain,
                    supplement.pending_ids.contains(hit.entry.id.as_str()),
                )
            })
            .collect::<Vec<_>>();
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    println!("store: {}", resolved_store.name);
    println!("scopes: {}", display_filter_values(&scopes));
    println!("sources: {}", display_filter_values(&sources));
    println!(
        "inbox: {}",
        if include_inbox {
            "included"
        } else {
            "excluded (use --include-inbox or --source inbox)"
        }
    );
    if let Some(since) = args.since.as_deref() {
        println!("since: {since}");
    }
    println!("hits: {}", hits.len());
    for hit in hits {
        println!("id: {}", hit.entry.id);
        println!("score: {}", hit.score);
        if args.explain {
            print_score_trace(&hit.trace);
        }
        println!("note: {}", hit.entry.note_path);
        if supplement.pending_ids.contains(hit.entry.id.as_str()) {
            println!("pending: true");
        }
        println!("snippet: {}", hit.snippet);
    }
    Ok(())
}

/// What a search needs from a store.
struct LoadedStore {
    report: index::LoadIndexReport,
    /// Id from the store's manifest. `None` when the store did not answer and
    /// `report` is the last local index.
    store_id: Option<String>,
}

/// Check the store, bring its index up to date, and load it, but never wait
/// long for the store.
///
/// A store on a cloud mount can take minutes to read. The search then answers
/// from what is local and says what may be missing.
fn load_store_in_time(config: &Config, store_name: &str) -> Result<LoadedStore> {
    let deadline = Instant::now() + READ_BUDGET;
    let (sender, receiver) = mpsc::channel();
    // A system call on a hanging mount cannot be cancelled, so the store is
    // read on a thread that may be left behind. All it publishes is atomic.
    {
        let (config, name) = (config.clone(), store_name.to_owned());
        std::thread::spawn(move || {
            // The search may have gone on without this answer.
            let _ = sender.send(load_store(&config, &name, deadline));
        });
    }
    let loaded = match receiver.recv_timeout(STORE_WAIT) {
        Ok(loaded) => loaded?,
        Err(mpsc::RecvTimeoutError::Timeout) => load_local_index(config, store_name)?,
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            anyhow::bail!("reading the index of store {store_name} failed unexpectedly")
        }
    };
    for warning in &loaded.report.warnings {
        eprintln!("warning: {}: {}", warning.path.display(), warning.message);
    }
    Ok(loaded)
}

fn load_store(config: &Config, store_name: &str, deadline: Instant) -> Result<LoadedStore> {
    let store = &config.stores[store_name];
    let manifest = read_store_manifest(config, store_name, store)?;
    let report = index::load_or_update_index(
        index::LoadIndexInput {
            store_name,
            store_root: &store.root,
            cache_dir: &config.cache_dir,
            options: hook_options(config),
            path_case: memory_path::resolve_case(&config.storage.case_sensitive, &store.root),
        },
        Some(deadline),
    )?;
    // This search may have brought what an unfinished refresh left over.
    if report.projection.complete && report.warnings.is_empty() {
        let key = index::store_cache_key(store_name, &store.root);
        // Under the lock, so that it is not the note of a refresh that runs.
        if refresh_state::load(&config.state_dir, &key).is_some()
            && let Ok(Some(_lock)) =
                index::try_rebuild_lock(&config.cache_dir, store_name, &store.root)
        {
            refresh_state::finish(&config.state_dir, &key);
        }
    }
    Ok(LoadedStore {
        report,
        store_id: Some(manifest.store.id),
    })
}

/// Search `entries` together with the store's curated files, unless that takes
/// longer than `wait`. `None` then. The rest of the search is as in `input`.
fn search_store_in_time(
    config: &Config,
    store_name: &str,
    input: &search::SearchInput<'_>,
    entries: Arc<Vec<index::IndexEntry>>,
    project_only: bool,
    wait: Duration,
) -> Result<Option<search::SearchReport>> {
    let (sender, receiver) = mpsc::channel();
    // On a thread that may be left behind, as in `load_store_in_time`.
    {
        let (config, name) = (config.clone(), store_name.to_owned());
        let (root, query) = (input.store_root.to_owned(), input.query.to_owned());
        let limit = input.limit;
        let (scopes, sources) = (input.scopes.to_vec(), input.sources.to_vec());
        let include_inbox = input.include_inbox;
        let agent_id = input.agent_id.map(str::to_owned);
        let project_id = input.project_id.map(str::to_owned);
        std::thread::spawn(move || {
            let input = search::SearchInput {
                store_root: &root,
                entries: &entries,
                query: &query,
                scopes: &scopes,
                sources: &sources,
                include_inbox,
                agent_id: agent_id.as_deref(),
                project_id: project_id.as_deref(),
                limit,
            };
            // The search may have gone on without this answer.
            let _ = sender.send(run_search_backend(
                &config,
                &name,
                &root,
                input,
                project_only,
            ));
        });
    }
    match receiver.recv_timeout(wait) {
        Ok(found) => found.map(Some),
        Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            anyhow::bail!("searching store {store_name} failed unexpectedly")
        }
    }
}

/// The index as it was last written, with a warning that says so.
fn load_local_index(config: &Config, store_name: &str) -> Result<LoadedStore> {
    let root = &config.stores[store_name].root;
    let waited = STORE_WAIT.as_secs();
    let Some(mut report) = super::hook::load_cached_store_index(config, store_name)? else {
        anyhow::bail!(
            "store {store_name} did not answer within {waited} seconds and has no local index yet"
        );
    };
    // Not the time of the index file: this machine's own writes renew that.
    let key = index::store_cache_key(store_name, root);
    let checked = refresh_state::success_stamp(&config.state_dir, &key)
        .metadata()
        .and_then(|stamp| stamp.modified())
        .ok()
        .and_then(|checked| SystemTime::now().duration_since(checked).ok())
        .map_or_else(String::new, |age| {
            format!(", last refreshed {} ago,", display_age(age))
        });
    report.warnings.push(index::IndexWarning {
        path: root.clone(),
        message: format!(
            "the store did not answer within {waited} seconds; this search used the local index{checked} and can miss newer memories"
        ),
    });
    Ok(LoadedStore {
        report,
        store_id: None,
    })
}

/// Search only what the local index holds, without touching the store.
///
/// `filtered` says whether `input` lacks rows of the index.
fn search_projection(
    config: &Config,
    store_name: &str,
    projection: &index::LocalIndexProjection,
    indexed: &[index::IndexEntry],
    input: search::SearchInput<'_>,
    project_only: bool,
    filtered: bool,
) -> Result<search::SearchReport> {
    let aliases = &projection.project_aliases;
    let registry = &projection.entity_registry;
    // `input` has the rows left after `--since`; curated files carry no time.
    let curated = projection
        .entries
        .iter()
        .filter(|entry| entry.id.starts_with("curated:"));
    let mut entries = input
        .entries
        .iter()
        .chain(curated)
        .cloned()
        .collect::<Vec<_>>();
    if project_only {
        search::retain_project_entries(&mut entries, input.project_id, aliases);
    }
    let input = search::SearchInput {
        entries: &entries,
        ..input
    };
    // The full-text path looks hits up in the whole index, which would bring back
    // what a filter took out.
    let full_text = if filtered {
        None
    } else {
        tantivy_search_local_if_fresh(
            config,
            store_name,
            indexed,
            input.clone(),
            registry,
            aliases,
        )
    };
    let hits = match full_text {
        Some(hits) => hits,
        None => search::search_local_index(input, registry, aliases)?,
    };
    Ok(search::SearchReport {
        hits,
        warnings: Vec::new(),
    })
}

/// An age in its largest whole unit, for example `41m`.
fn display_age(age: Duration) -> String {
    let secs = age.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3_600 => format!("{}m", secs / 60),
        3_600..86_400 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// Pending outbox entries merged into one search invocation.
struct OutboxSupplement {
    /// Synthetic index entries built from queued payloads.
    entries: Vec<index::IndexEntry>,
    /// Entry ids that are queued (not yet flushed), for `pending` marking.
    pending_ids: BTreeSet<String>,
    /// Non-fatal diagnostics rendered as `warning:` lines.
    warnings: Vec<String>,
}

/// Load queued outbox payloads for `store_name` as search-ready entries.
///
/// Pending writes are user data that reads must surface: each queued payload
/// is parsed and scored exactly like a canonical entry, marked `pending` at
/// render time. Unbound items are included the same way — they cannot flush
/// until bound, but hiding them from reads would lose acknowledged writes —
/// with an additional warning that names the binding repair. Canonical entries
/// win id ties so an already-flushed payload never double-reports.
fn load_outbox_supplement(
    config: &Config,
    store_name: &str,
    registry: &entity::EntityRegistry,
    canonical_entries: &[index::IndexEntry],
) -> Result<OutboxSupplement> {
    let mut supplement = OutboxSupplement {
        entries: Vec::new(),
        pending_ids: BTreeSet::new(),
        warnings: Vec::new(),
    };
    let listed = match outbox::pending_search_items(&config.data_dir, store_name) {
        Ok(listed) => listed,
        Err(err) => {
            // Reads stay available when the outbox root itself is unreadable;
            // doctor owns outbox health reporting, search only notes the gap.
            supplement
                .warnings
                .push(format!("failed to read local outbox: {err}"));
            return Ok(supplement);
        }
    };
    supplement.warnings.extend(listed.warnings);
    let unbound = listed
        .items
        .iter()
        .filter(|item| item.meta.state == outbox::OutboxState::Unbound)
        .count();
    if unbound > 0 {
        // Same vocabulary as the doctor `outbox.unbound` check so one repair
        // (explicit binding) is named consistently everywhere it surfaces.
        supplement.warnings.push(format!(
            "{unbound} outbox item(s) require explicit store binding"
        ));
    }
    if listed.items.is_empty() {
        return Ok(supplement);
    }
    let canonical_ids: BTreeSet<&str> = canonical_entries
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    for item in listed.items {
        let note_text = match String::from_utf8(item.note) {
            Ok(text) => text,
            Err(_) => {
                supplement.warnings.push(format!(
                    "skipping outbox item {}: note payload is not valid UTF-8",
                    item.meta.id
                ));
                continue;
            }
        };
        let parsed = match note::parse_note(&note_text) {
            Ok(parsed) => parsed,
            Err(err) => {
                supplement
                    .warnings
                    .push(format!("skipping outbox item {}: {err}", item.meta.id));
                continue;
            }
        };
        if parsed.body.is_empty() {
            // `indexed_body` falls back to a canonical store read for empty
            // bodies; a pending payload has no canonical file yet, so the
            // fallback would fail the whole search. Skip with a warning.
            supplement.warnings.push(format!(
                "skipping outbox item {}: note payload has an empty body",
                item.meta.id
            ));
            continue;
        }
        let parsed_event = match item.event {
            None => None,
            Some(bytes) => match String::from_utf8(bytes) {
                Ok(text) => match event::parse_event(&text) {
                    Ok(parsed) => Some(parsed),
                    Err(err) => {
                        supplement.warnings.push(format!(
                            "outbox item {} has an unreadable event payload, using note metadata: {err}",
                            item.meta.id
                        ));
                        None
                    }
                },
                Err(_) => {
                    supplement.warnings.push(format!(
                        "outbox item {} has an unreadable event payload, using note metadata",
                        item.meta.id
                    ));
                    None
                }
            },
        };
        let entry = index::entry_from_parsed_note(
            &parsed.front_matter,
            &parsed.body,
            &item.meta.final_note_path,
            item.meta.final_event_path.as_deref(),
            parsed_event.as_ref(),
            registry,
        );
        if canonical_ids.contains(entry.id.as_str()) {
            continue;
        }
        supplement.pending_ids.insert(entry.id.clone());
        supplement.entries.push(entry);
    }
    Ok(supplement)
}

/// Run `hm search` through the configured backend. The Tantivy backend raises
/// recall on paraphrased queries; on any retrieval failure it falls back to the
/// lexical scan with a warning so a degraded index never strips results.
fn run_search_backend(
    config: &Config,
    store_name: &str,
    store_root: &Path,
    input: search::SearchInput<'_>,
    project_only: bool,
) -> Result<search::SearchReport> {
    if uses_tantivy(config) {
        match tantivy_search(config, store_name, store_root, input.clone(), project_only) {
            Ok(report) => return Ok(report),
            Err(err) => {
                eprintln!(
                    "warning: full-text search backend unavailable ({err}); using lexical search"
                );
            }
        }
    }
    if project_only {
        Ok(search::search_project_only_report(input)?)
    } else {
        Ok(search::search_report(input)?)
    }
}

/// Open (or create) the store's persistent Tantivy index, refresh it from the
/// current entries when their fingerprint changed, and run a policy-filtered
/// BM25 search. The index lives under the disposable cache dir, keyed by store.
///
/// The rebuild branch takes the same cache-key `RebuildLock` that
/// `cli::sync::perform` holds, so an interactive `hm search` and a concurrent
/// `hm refresh` cannot fight over the shared cache artifact. On contention we
/// degrade to read-only/lexical rather than block this latency-sensitive read: a
/// a stale index can omit newly arrived memories, so contention must fall back
/// to the current lexical corpus rather than serving the old snapshot.
/// (Tantivy's own writer lock already prevents corruption; this is about honoring
/// the documented single-writer contract and avoiding redundant rebuild scans.)
fn tantivy_search(
    config: &Config,
    store_name: &str,
    store_root: &Path,
    input: search::SearchInput<'_>,
    project_only: bool,
) -> std::result::Result<search::SearchReport, search::SearchError> {
    let dir = tantivy_index_dir(config, store_name);
    let index = retrieval::SearchIndex::open_or_create_in_dir(&dir)
        .map_err(|err| search::SearchError::Retrieval(err.to_string()))?;
    let fingerprint = search::entries_fingerprint(input.entries);
    if !index.is_fresh(&fingerprint) {
        // Serialize the rebuild against refresh/other interactive rebuilds via the
        // cache-key lock. `Ok(Some(lock))` lets us rebuild while holding it;
        // `Ok(None)` means another rebuild already holds it. Never serve the
        // populated-but-stale index in that case: it may silently omit current
        // JSONL rows. Signal degradation so the caller uses lexical search.
        match index::try_rebuild_lock(&config.cache_dir, store_name, store_root) {
            Ok(Some(_rebuild_lock)) => {
                let documents = search::search_documents(store_root, input.entries)?;
                index
                    .rebuild_tagged(&documents, Some(&fingerprint))
                    .map_err(|err| search::SearchError::Retrieval(err.to_string()))?;
            }
            Ok(None) => {
                return Err(search::SearchError::Retrieval(
                    "full-text index is stale and another rebuild holds the cache lock".to_owned(),
                ));
            }
            Err(err) => return Err(search::SearchError::Retrieval(err.to_string())),
        }
    }
    if project_only {
        search::search_indexed_project_only_report(input, &index)
    } else {
        search::search_indexed_report(input, &index)
    }
}

/// Whether the configuration selects the Tantivy backend.
///
/// An index on disk does not show that: it stays there, and gets old, after a
/// change back to the lexical backend.
pub(super) fn uses_tantivy(config: &Config) -> bool {
    config
        .defaults
        .search_backend
        .trim()
        .eq_ignore_ascii_case("tantivy")
}

/// Folder of the persistent Tantivy index of one store.
pub(super) fn tantivy_index_dir(config: &Config, store_name: &str) -> PathBuf {
    config.cache_dir.join("search").join(store_name)
}

/// Canonical-free hook query over an already-published local projection.
pub(crate) fn tantivy_search_local_if_fresh(
    config: &Config,
    store_name: &str,
    indexed_entries: &[index::IndexEntry],
    input: search::SearchInput<'_>,
    registry: &hive_memory::entity::EntityRegistry,
    project_aliases: &std::collections::BTreeMap<String, String>,
) -> Option<Vec<search::SearchHit>> {
    if !uses_tantivy(config) {
        return None;
    }
    let dir = tantivy_index_dir(config, store_name);
    let index = retrieval::SearchIndex::open_existing_in_dir(&dir)
        .ok()
        .flatten()?;
    // The shared persistent corpus is remembered/raw JSONL only. Curated files
    // stay in the atomic local projection and are merged lexically below. This
    // keeps hook and interactive searches on one fingerprint instead of making
    // each path invalidate the other's Tantivy cache.
    if !index.is_fresh(&search::entries_fingerprint(indexed_entries)) {
        return None;
    }
    let indexed_input = search::SearchInput {
        entries: indexed_entries,
        ..input.clone()
    };
    search::search_indexed_local(
        indexed_input,
        input.entries,
        &index,
        registry,
        project_aliases,
    )
    .ok()
}

/// Rebuild the store's persistent Tantivy index from `entries` when the backend
/// is enabled and the index is stale. Called off the hot path (refresh /
/// tool-complete) so the prompt hook can query a fresh index cheaply.
pub(crate) fn refresh_tantivy_index(
    config: &Config,
    store_name: &str,
    store_root: &Path,
    entries: &[index::IndexEntry],
) {
    if !uses_tantivy(config) {
        return;
    }
    let dir = tantivy_index_dir(config, store_name);
    let result = retrieval::SearchIndex::open_or_create_in_dir(&dir).and_then(|index| {
        let fingerprint = search::entries_fingerprint(entries);
        if index.is_fresh(&fingerprint) {
            return Ok(());
        }
        let documents = search::search_documents(store_root, entries)
            .map_err(|err| retrieval::RetrievalError::Engine(err.to_string()))?;
        index
            .rebuild_tagged(&documents, Some(&fingerprint))
            .map(|_| ())
    });
    if let Err(err) = result {
        // Best-effort: a failed cache refresh must never break the write/refresh
        // flow. The next interactive search rebuilds, and recall falls back to
        // lexical meanwhile.
        eprintln!("warning: full-text index refresh skipped: {err}");
    }
}

#[derive(Debug, Serialize)]
struct SearchJsonHit {
    id: String,
    store: String,
    store_id: String,
    scope: String,
    project_id: Option<String>,
    trust: &'static str,
    audience: Vec<String>,
    path: String,
    title: String,
    snippet: String,
    score: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    score_trace: Option<SearchJsonScoreTrace>,
    /// True when the hit is a queued outbox payload not yet flushed into the
    /// store. Absent for canonical hits so empty-outbox output is unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pending: Option<bool>,
    created_at: String,
}

#[derive(Debug, Serialize)]
struct SearchJsonScoreTrace {
    retrieval: usize,
    body_phrase: usize,
    body_terms: usize,
    metadata_phrase: usize,
    metadata_terms: usize,
    combined_phrase: usize,
    combined_terms: usize,
    entity: usize,
    project: usize,
    total: usize,
}

fn search_json_hit(
    store_name: &str,
    manifest_store_id: &str,
    hit: &search::SearchHit,
    explain: bool,
    pending: bool,
) -> SearchJsonHit {
    let entry = &hit.entry;
    SearchJsonHit {
        id: entry.id.clone(),
        store: store_name.to_owned(),
        store_id: if entry.store_id.is_empty() {
            manifest_store_id.to_owned()
        } else {
            entry.store_id.clone()
        },
        scope: entry.scope.clone(),
        project_id: entry.project_id.clone(),
        trust: search_trust(entry),
        audience: entry.audience.clone(),
        path: entry.note_path.clone(),
        title: entry
            .subject
            .clone()
            .unwrap_or_else(|| entry.note_path.clone()),
        snippet: hit.snippet.clone(),
        score: hit.score,
        score_trace: explain.then(|| search_json_score_trace(&hit.trace)),
        pending: pending.then_some(true),
        created_at: entry.created_at.clone(),
    }
}

fn search_json_score_trace(trace: &search::SearchScoreTrace) -> SearchJsonScoreTrace {
    SearchJsonScoreTrace {
        retrieval: trace.retrieval,
        body_phrase: trace.body_phrase,
        body_terms: trace.body_terms,
        metadata_phrase: trace.metadata_phrase,
        metadata_terms: trace.metadata_terms,
        combined_phrase: trace.combined_phrase,
        combined_terms: trace.combined_terms,
        entity: trace.entity,
        project: trace.project,
        total: trace.total(),
    }
}

fn print_score_trace(trace: &search::SearchScoreTrace) {
    println!(
        "score_trace: retrieval={} body_phrase={} body_terms={} metadata_phrase={} metadata_terms={} combined_phrase={} combined_terms={} entity={} project={} total={}",
        trace.retrieval,
        trace.body_phrase,
        trace.body_terms,
        trace.metadata_phrase,
        trace.metadata_terms,
        trace.combined_phrase,
        trace.combined_terms,
        trace.entity,
        trace.project,
        trace.total()
    );
}

fn display_filter_values(values: &[String]) -> String {
    if values.is_empty() {
        "(none)".to_owned()
    } else {
        values.join(",")
    }
}

pub(crate) fn search_include_inbox(include_inbox: bool, sources: &[String]) -> bool {
    include_inbox || source_filter_includes_inbox(sources)
}

/// Source filters are machine policy, not display text: `inbox` and `all`
/// both grant access to raw notes everywhere search policy is applied.
fn source_filter_includes_inbox(sources: &[String]) -> bool {
    sources
        .iter()
        .any(|source| source == "inbox" || source == "all")
}

fn search_since_cutoff(value: &str) -> Result<OffsetDateTime> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("today") {
        return Ok(OffsetDateTime::now_utc().date().midnight().assume_utc());
    }
    if let Some(duration) = config::parse_duration_time(trimmed) {
        return Ok(OffsetDateTime::now_utc() - duration);
    }
    OffsetDateTime::parse(trimmed, &time::format_description::well_known::Rfc3339).map_err(|err| {
        anyhow::anyhow!("--since must be today, a duration like 30m/2h/1d, or RFC3339: {err}")
    })
}

fn entry_created_at_is_since(entry: &index::IndexEntry, cutoff: OffsetDateTime) -> bool {
    OffsetDateTime::parse(
        &entry.created_at,
        &time::format_description::well_known::Rfc3339,
    )
    .is_ok_and(|created_at| created_at >= cutoff)
}

fn search_trust(entry: &index::IndexEntry) -> &'static str {
    if entry.id.starts_with("curated:") {
        return "curated";
    }
    match entry.entry_kind {
        note::EntryKind::Remember => "remembered",
        note::EntryKind::Note => "raw",
    }
}
