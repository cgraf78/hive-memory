//! Outbox flushing and index refresh command adapters.

use crate::{
    CliContext, context_session_id, hook_active, hook_options, load_config, resolve_agent_id,
    resolve_host_id,
};
use anyhow::Result;
use clap::{Args, Subcommand};
use hive_memory::config::{Config, StoreConfig};
use hive_memory::{
    hook as memory_hook, index, outbox, path as memory_path, recall_cutoff, refresh_state, write,
};
use std::time::{Duration, Instant};

/// Hard ceiling for detached refresh children. They may be killed at any time:
/// indexes are disposable, and `outbox::flush` resumes its own half-done work.
pub(super) const BACKGROUND_REFRESH_WATCHDOG_SECS: u64 = 300;

/// When a detached refresh stops reading files and publishes what it has.
///
/// On a cloud mount each file that is not cached costs a download, so a large
/// backlog does not fit below the ceiling above. Publishing before it makes the
/// next refresh go on instead of starting over.
const BACKGROUND_READ_BUDGET: Duration = Duration::from_secs(240);
const _: () = assert!(
    BACKGROUND_READ_BUDGET.as_secs() + 30 <= BACKGROUND_REFRESH_WATCHDOG_SECS,
    "a refresh needs time to publish what it has read"
);

/// Time a detached refresh may spend on starting queued items of one store.
/// Each item costs several syncs on the mount; the index must get its turn.
const BACKGROUND_FLUSH_BUDGET: Duration = Duration::from_secs(60);

/// How long an explicit flush waits for one that already runs on this host.
const FOREGROUND_FLUSH_WAIT: Duration = Duration::from_secs(5);
const INCOMPLETE_REFRESH_RETRY_SECS: u64 = 15 * 60;
use serde::Serialize;

/// Local outbox commands.
#[derive(Debug, Subcommand)]
pub(crate) enum OutboxCommand {
    /// Flush local outbox writes to reachable stores.
    Flush(FlushArgs),
}

impl OutboxCommand {
    pub(crate) fn wants_json(&self) -> bool {
        match self {
            Self::Flush(args) => args.wants_json(),
        }
    }
}

/// Arguments for `hm refresh`.
#[derive(Debug, Args)]
pub(crate) struct RefreshArgs {
    /// Suppress the summary line.
    #[arg(long)]
    quiet: bool,
    /// Run even when future receipt tracking would otherwise skip work.
    #[arg(long)]
    force: bool,
    /// Publish queued offline writes and refresh indexes in a bounded detached child.
    #[arg(long, hide = true)]
    background: bool,
    /// Wait while another process writes the index instead of leaving it the work.
    #[arg(long, hide = true, requires = "background")]
    wait_for_index: bool,
    /// Emit machine-readable output.
    #[arg(long)]
    json: bool,
}

impl RefreshArgs {
    pub(crate) fn wants_json(&self) -> bool {
        self.json
    }
}

/// Arguments for `hm flush`.
#[derive(Debug, Args)]
pub(crate) struct FlushArgs {
    /// Suppress the human summary line.
    #[arg(long)]
    quiet: bool,
    /// Bind one unbound outbox item id to the selected --store before flushing.
    #[arg(long)]
    bind: Option<String>,
    /// Emit machine-readable output.
    #[arg(long)]
    json: bool,
}

impl FlushArgs {
    pub(crate) fn wants_json(&self) -> bool {
        self.json
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct RefreshReport {
    /// Number of configured store indexes rebuilt.
    indexes: usize,
    /// Outbox items newly published before indexing.
    flushed: usize,
    /// Outbox items removed because identical payloads were already present.
    skipped: usize,
    /// Outbox items that hit an unsafe consistency or policy problem.
    failed: usize,
    /// Outbox items left for explicit human/store binding.
    unbound: usize,
    /// Outbox items left for retry because their store root is unavailable.
    pending: usize,
    /// Whether the caller requested a force refresh.
    forced: bool,
    /// New session write receipts consumed by this refresh.
    write_receipts: usize,
    /// Stable boolean for hook adapters that only need success/failure state.
    refreshed: bool,
    /// Whether another hook refresh was already running for this session.
    coalesced: bool,
}

impl RefreshReport {
    /// Attach the receipt count observed by the lifecycle adapter.
    pub(crate) fn record_receipts(&mut self, count: usize) {
        self.write_receipts = count;
    }

    fn record_flush(&mut self, flush: &outbox::FlushReport) {
        self.flushed = flush.flushed;
        self.skipped = flush.skipped;
        self.failed = flush.failed;
        self.unbound = flush.unbound;
        self.pending = flush.pending;
    }
}

pub(crate) fn run_outbox(command: OutboxCommand, context: CliContext) -> Result<()> {
    match command {
        OutboxCommand::Flush(args) => run_flush(args, context),
    }
}

pub(crate) fn run_refresh(args: RefreshArgs, context: CliContext) -> Result<()> {
    let read_deadline = Instant::now() + BACKGROUND_READ_BUDGET;
    if args.background {
        // A blocked FUSE syscall cannot be cancelled safely in-process. Keep a
        // detached refresh bounded by terminating the child; the published
        // local projection stays valid, and a killed flush is resumable.
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(
                BACKGROUND_REFRESH_WATCHDOG_SECS,
            ));
            std::process::exit(124);
        });
    }
    let config = load_config(context.config_path.as_deref())?;
    let mut receipt_cursor = refresh_receipt_cursor(&config, &context)?;
    if let Some(cursor) = receipt_cursor.as_ref()
        && cursor.unrefreshed == 0
        && !args.background
        && !args.force
    {
        let report = skipped_refresh_report(args.force);
        emit_refresh_report(&report, &args)?;
        return Ok(());
    }

    let wait_for_receipt = args.background
        && receipt_cursor
            .as_ref()
            .is_some_and(|cursor| cursor.unrefreshed > 0);
    // The session lock protects receipt cursor consumption, not ordinary cache
    // maintenance. Periodic requests already deduplicate per store and serialize
    // on the store's rebuild lock; taking the session lock here would let a
    // personal-store refresh incorrectly swallow a distinct work-store request.
    let refresh_lock = if let Some(cursor) = receipt_cursor
        .as_ref()
        .filter(|cursor| cursor.unrefreshed > 0)
    {
        loop {
            match memory_hook::try_refresh_lock(
                &config.state_dir,
                &cursor.agent_id,
                &cursor.session_id,
            )? {
                Some(lock) => break Some(lock),
                None if wait_for_receipt => {
                    // The detached watchdog bounds this condition wait. A
                    // receipt must not be dropped merely because the periodic
                    // refresh from session start reached the lock first.
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                None => {
                    let report = coalesced_refresh_report(args.force, cursor.unrefreshed);
                    emit_refresh_report(&report, &args)?;
                    return Ok(());
                }
            }
        }
    } else {
        None
    };

    if wait_for_receipt {
        // The cursor observed before waiting may already have been covered by
        // the lock holder, or newer receipts may have arrived. Re-read under
        // refresh ownership so this child neither rebuilds redundantly nor
        // publishes stale progress.
        receipt_cursor = refresh_receipt_cursor(&config, &context)?;
        if receipt_cursor
            .as_ref()
            .is_some_and(|cursor| cursor.unrefreshed == 0)
        {
            let report = skipped_refresh_report(args.force);
            emit_refresh_report(&report, &args)?;
            return Ok(());
        }
    }

    let refreshed = refresh_and_record(
        &args,
        &config,
        &context,
        receipt_cursor,
        refresh_lock,
        read_deadline,
    );
    if !args.background {
        return emit_refresh_report(&refreshed?, &args);
    }
    // Hooks are what publishes offline writes once the store is back: without
    // this, a memory queued on this machine reaches neither context nor peers. It
    // comes after everything this session waits for, because the mount of another
    // store may hang until the watchdog ends this child. A broken index or store
    // is no reason to keep the writes of the others.
    let flush = publish_queued(&config, context.store.as_deref(), read_deadline);
    let mut report = refreshed?;
    report.record_flush(&flush);
    emit_refresh_report(&report, &args)
}

/// Refresh the indexes and record which write receipts of this session they
/// cover. The lock is held until that is known.
fn refresh_and_record(
    args: &RefreshArgs,
    config: &Config,
    context: &CliContext,
    receipt_cursor: Option<RefreshReceiptCursor>,
    refresh_lock: Option<memory_hook::RefreshLock>,
    read_deadline: Instant,
) -> Result<RefreshReport> {
    let use_fresh_index = args.background
        && receipt_cursor
            .as_ref()
            .is_none_or(|cursor| cursor.unrefreshed == 0);
    // A receipt-driven child must eventually publish the generation containing
    // that write. Periodic maintenance can still coalesce immediately.
    let wait_for_rebuild_lock = args.background && (!use_fresh_index || args.wait_for_index);
    let mut report = if args.background {
        perform_background(
            config,
            context.store.as_deref(),
            use_fresh_index,
            wait_for_rebuild_lock,
            read_deadline,
        )?
    } else {
        perform(config, args.force)?
    };
    if args.background && report.refreshed && context.store.is_none() {
        stamp_success(config, "all-stores");
    }
    let receipts_covered = if let Some(cursor) = receipt_cursor.as_ref() {
        cursor.unrefreshed > 0
            && cursor.covered_by(context.store.as_deref())
            && receipt_rows_available(config, context.store.as_deref(), cursor)?
    } else {
        false
    };
    // Exact-row verification above establishes whether this cursor is safe to
    // publish. Release refresh ownership before the monotonic hook-state update
    // so no path waits for StateLock while holding RefreshLock.
    drop(refresh_lock);
    if receipts_covered && let Some(cursor) = receipt_cursor {
        report.record_receipts(cursor.unrefreshed);
        // `hm refresh` owns only maintenance idempotency. Memory-pending debt is
        // cleared by the hooks, which compare receipts against the count when
        // the intent was recorded.
        memory_hook::mark_receipts_refreshed(
            &config.state_dir,
            &cursor.session_id,
            cursor.receipt_count,
            &hook_options(config),
        )?;
    }

    Ok(report)
}

fn emit_refresh_report(report: &RefreshReport, args: &RefreshArgs) -> Result<()> {
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    if !args.quiet {
        println!(
            "refresh: indexes={} flushed={} skipped={} failed={} unbound={} pending={} forced={} write_receipts={} refreshed={} coalesced={}",
            report.indexes,
            report.flushed,
            report.skipped,
            report.failed,
            report.unbound,
            report.pending,
            report.forced,
            report.write_receipts,
            report.refreshed,
            report.coalesced
        );
    }

    Ok(())
}

struct RefreshReceiptCursor {
    agent_id: String,
    session_id: String,
    receipt_count: usize,
    unrefreshed: usize,
    unrefreshed_stores: std::collections::BTreeSet<String>,
    unrefreshed_rows: Vec<(String, String)>,
}

impl RefreshReceiptCursor {
    /// A targeted refresh may only consume receipts for the store it indexed.
    fn covered_by(&self, selected_store: Option<&str>) -> bool {
        selected_store.is_none_or(|selected| {
            self.unrefreshed_stores
                .iter()
                .all(|store| store == selected)
        })
    }
}

/// Return hook-session receipt progress when refresh is running in hook mode.
///
/// Plain human `hm refresh` remains eager and deterministic. Only hook-active
/// refreshes use write receipts as a cheap idempotency cursor, because hooks may
/// call refresh after many tool boundaries where no memory write happened.
fn refresh_receipt_cursor(
    config: &Config,
    context: &CliContext,
) -> Result<Option<RefreshReceiptCursor>> {
    if !hook_active(context) {
        return Ok(None);
    }
    let Some(session_id) = context_session_id() else {
        return Ok(None);
    };
    let agent_id =
        resolve_agent_id(context.as_agent.clone()).unwrap_or_else(|| "unknown".to_owned());

    let receipts = memory_hook::load_write_receipts(&config.state_dir, &session_id)?;
    let state = memory_hook::load_state(&config.state_dir, &session_id)?;
    let first_unrefreshed = state.refreshed_receipts.min(receipts.len());
    let unrefreshed_receipts = &receipts[first_unrefreshed..];
    let unrefreshed = unrefreshed_receipts.len();
    let unrefreshed_stores = unrefreshed_receipts
        .iter()
        .map(|receipt| receipt.store.clone())
        .collect();
    let unrefreshed_rows = unrefreshed_receipts
        .iter()
        .map(|receipt| (receipt.store.clone(), receipt.note_id.clone()))
        .collect();
    Ok(Some(RefreshReceiptCursor {
        agent_id,
        session_id,
        receipt_count: receipts.len(),
        unrefreshed,
        unrefreshed_stores,
        unrefreshed_rows,
    }))
}

fn receipt_rows_available(
    config: &Config,
    selected_store: Option<&str>,
    cursor: &RefreshReceiptCursor,
) -> Result<bool> {
    let mut rows_by_store =
        std::collections::BTreeMap::<&str, std::collections::BTreeSet<&str>>::new();
    for (store, note_id) in &cursor.unrefreshed_rows {
        if selected_store.is_some_and(|selected| selected != store) {
            return Ok(false);
        }
        rows_by_store
            .entry(store.as_str())
            .or_default()
            .insert(note_id.as_str());
    }
    for (store, expected_ids) in rows_by_store {
        let Some(store_config) = config.stores.get(store) else {
            return Ok(false);
        };
        let Some(report) = index::load_cached_index(&index::LoadIndexInput {
            store_name: store,
            store_root: &store_config.root,
            cache_dir: &config.cache_dir,
            options: hook_options(config),
            path_case: memory_path::PathCase::Sensitive,
        })?
        else {
            return Ok(false);
        };
        let available_ids = report
            .entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        if !expected_ids.is_subset(&available_ids) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn run_flush(args: FlushArgs, context: CliContext) -> Result<()> {
    let config = load_config(context.config_path.as_deref())?;
    if let Some(item_id) = args.bind.as_deref() {
        let Some(store) = context.store.as_deref() else {
            anyhow::bail!("hm flush --bind requires --store <name>");
        };
        outbox::bind_item(outbox::BindInput {
            data_dir: &config.data_dir,
            stores: &config.stores,
            item_id,
            store,
            options: hook_options(&config),
        })?;
    }
    let report = flush_outbox(&config, None, FOREGROUND_FLUSH_WAIT, None)?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if !args.quiet {
        println!(
            "flush: flushed={} skipped={} failed={} unbound={} pending={}",
            report.flushed, report.skipped, report.failed, report.unbound, report.pending
        );
        for item in &report.items {
            if item.result == "flushed" || item.result == "skipped" {
                continue;
            }
            println!(
                "{}\t{}\t{}\t{}",
                item.result, item.store, item.id, item.message
            );
        }
    }

    if report.failed > 0 {
        anyhow::bail!("flush failed for {} item(s)", report.failed);
    }
    Ok(())
}

fn flush_outbox(
    config: &Config,
    only_store: Option<&str>,
    lock_wait: Duration,
    budget: Option<Duration>,
) -> Result<outbox::FlushReport> {
    Ok(outbox::flush(outbox::FlushInput {
        data_dir: &config.data_dir,
        state_dir: &config.state_dir,
        stores: &config.stores,
        only_store,
        lock_wait,
        deadline: budget.map(|budget| Instant::now() + budget),
        host_id: &resolve_host_id(config),
        options: hook_options(config),
    })?)
}

/// Publish what is queued for any store, `first` before the others, and index
/// what that changed.
///
/// Nobody reads a detached child's exit status, so failures are only warnings.
/// An item that cannot be published stays queued for the next refresh, and
/// `hm doctor` reports it.
fn publish_queued(
    config: &Config,
    first: Option<&str>,
    read_deadline: Instant,
) -> outbox::FlushReport {
    let mut stores = config.stores.keys().collect::<Vec<_>>();
    stores.sort_by_key(|store| Some(store.as_str()) != first);
    let mut report = outbox::FlushReport::default();
    for store in stores {
        let budget = Some(BACKGROUND_FLUSH_BUDGET);
        let flush = match flush_outbox(config, Some(store), Duration::ZERO, budget) {
            Ok(flush) => flush,
            Err(err) => {
                eprintln!("warning: queued writes of store {store} skipped: {err}");
                continue;
            }
        };
        // Wait for a rebuild that runs already: it gives up when files appear
        // under it, so it does not bring these items into the index.
        if flush.flushed > 0
            && let Err(err) = refresh_indexes(
                config,
                Some(store),
                IndexUpdate::Changed { read_deadline },
                true,
                Duration::from_secs(BACKGROUND_REFRESH_WATCHDOG_SECS - 1),
            )
        {
            eprintln!("warning: index refresh of store {store} skipped: {err}");
        }
        report.add(flush);
    }
    report
}

pub(crate) fn perform(config: &Config, forced: bool) -> Result<RefreshReport> {
    // Refresh is the one maintenance command hooks need to call after writes.
    // Flushing first makes any locally queued memory visible to the index in
    // the same cycle without teaching hook scripts outbox policy.
    let flush = flush_outbox(config, None, FOREGROUND_FLUSH_WAIT, None)?;
    if flush.failed > 0 {
        anyhow::bail!("flush failed for {} item(s)", flush.failed);
    }

    let index_refresh = refresh_indexes(
        config,
        None,
        IndexUpdate::Everything,
        true,
        std::time::Duration::from_secs(1),
    )?;

    Ok(RefreshReport {
        indexes: index_refresh.maintained,
        flushed: flush.flushed,
        skipped: flush.skipped,
        failed: flush.failed,
        unbound: flush.unbound,
        pending: flush.pending,
        forced,
        write_receipts: 0,
        refreshed: index_refresh.eligible > 0 && index_refresh.current == index_refresh.eligible,
        coalesced: index_refresh.coalesced > 0,
    })
}

fn perform_background(
    config: &Config,
    store_name: Option<&str>,
    use_fresh_index: bool,
    wait_for_rebuild_lock: bool,
    read_deadline: Instant,
) -> Result<RefreshReport> {
    if let Some(store_name) = store_name
        && !config.stores.contains_key(store_name)
    {
        anyhow::bail!("unknown store: {store_name}");
    }
    let index_refresh = refresh_indexes(
        config,
        store_name,
        if use_fresh_index {
            IndexUpdate::IfStale { read_deadline }
        } else {
            IndexUpdate::Changed { read_deadline }
        },
        wait_for_rebuild_lock,
        std::time::Duration::from_secs(BACKGROUND_REFRESH_WATCHDOG_SECS - 1),
    )?;
    let refreshed = index_refresh.eligible > 0 && index_refresh.current == index_refresh.eligible;
    Ok(RefreshReport {
        indexes: index_refresh.maintained,
        flushed: 0,
        skipped: 0,
        failed: 0,
        unbound: 0,
        pending: 0,
        forced: false,
        write_receipts: 0,
        refreshed,
        coalesced: index_refresh.coalesced > 0,
    })
}

/// How long hook session state and the recall-cutoff log are kept.
const HOOK_STATE_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

struct IndexRefreshReport {
    maintained: usize,
    current: usize,
    eligible: usize,
    coalesced: usize,
}

/// How much of a store an index refresh reads.
#[derive(Debug, Clone, Copy)]
enum IndexUpdate {
    /// Every file: also finds an edit that kept size and modification time.
    Everything,
    /// New and changed files, until the deadline.
    Changed { read_deadline: Instant },
    /// Nothing while the index is fresh, otherwise as `Changed`.
    IfStale { read_deadline: Instant },
}

fn refresh_indexes(
    config: &Config,
    selected_store: Option<&str>,
    update: IndexUpdate,
    wait_for_rebuild_lock: bool,
    rebuild_wait_budget: std::time::Duration,
) -> Result<IndexRefreshReport> {
    // Cleanup is deliberately attached to refresh, not lifecycle-hook response
    // paths. Preserve unavailable cloud snapshots; only unusable/expired local
    // state and vanished temporary-store projections are eligible.
    if let Err(err) = super::context::prune_expired_context_cache(config) {
        eprintln!("warning: expired context-cache cleanup skipped: {err}");
    }
    if let Err(err) = index::prune_orphaned_temporary_indexes(&config.cache_dir) {
        eprintln!("warning: orphaned index cleanup skipped: {err}");
    }
    if let Err(err) = memory_hook::prune_inactive_runs(&config.state_dir, HOOK_STATE_RETENTION) {
        eprintln!("warning: inactive hook-run cleanup skipped: {err}");
    }
    if let Err(err) = recall_cutoff::prune(&config.state_dir, HOOK_STATE_RETENTION) {
        eprintln!("warning: recall-cutoff log cleanup skipped: {err}");
    }
    let mut maintained = 0usize;
    let mut current_indexes = 0usize;
    let mut eligible = 0usize;
    let mut coalesced = 0usize;
    let rebuild_wait_started = std::time::Instant::now();
    for (store_name, store_config) in &config.stores {
        if selected_store.is_some_and(|selected| selected != store_name) {
            continue;
        }
        // Serialize the whole rebuild+publish (JSONL + Tantivy) for this store's
        // shared cache artifact under one host-local, cache-key-scoped lock so
        // concurrent `hm refresh` runs or lazy read rebuilds cannot redundantly
        // scan the store or fight over the Tantivy writer. If another rebuild
        // already holds the lock, skip this store: that other run is producing
        // the same artifact, so this is a safe coalesce, not a dropped update.
        let rebuild_lock = loop {
            match index::try_rebuild_lock(&config.cache_dir, store_name, &store_config.root)? {
                Some(lock) => break Some(lock),
                None if wait_for_rebuild_lock
                    && rebuild_wait_started.elapsed() < rebuild_wait_budget =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                None => break None,
            }
        };
        let initialized = || store_config.root.join("manifest.toml").is_file();
        let Some(_rebuild_lock) = rebuild_lock else {
            if initialized() {
                eligible += 1;
                coalesced += 1;
            }
            continue;
        };
        // From here on the store is touched, and a mount can hang at any call.
        let store_key = index::store_cache_key(store_name, &store_config.root);
        let attempt = refresh_state::start(&config.state_dir, &store_key, hook_options(config));
        if !initialized() {
            attempt.withdraw();
            continue;
        }
        eligible += 1;
        let progress = match refresh_store(config, store_name, store_config, update) {
            Ok(progress) => progress,
            Err(err) => {
                attempt.fail(&err.to_string());
                return Err(err);
            }
        };
        match progress {
            StoreProgress::Current => {
                attempt.finish();
                stamp_success(config, &store_key);
                current_indexes += 1;
            }
            StoreProgress::NothingMissing => {
                attempt.finish();
                stamp_success(config, &store_key);
            }
            StoreProgress::Behind(reason) => attempt.fail(&reason),
            StoreProgress::StillIncomplete => attempt.withdraw(),
        }
        maintained += 1;
    }
    Ok(IndexRefreshReport {
        maintained,
        current: current_indexes,
        eligible,
        coalesced,
    })
}

fn stamp_success(config: &Config, refresh_key: &str) {
    let stamp = refresh_state::success_stamp(&config.state_dir, refresh_key);
    if let Err(err) = write::write_atomic(&stamp, b"", &hook_options(config)) {
        eprintln!("warning: refresh success stamp skipped: {err}");
    }
}

/// What a refresh of one store achieved.
enum StoreProgress {
    /// The index represents the store.
    Current,
    /// The index has all of the store, and rows whose files are gone.
    NothingMissing,
    /// The index misses something, for this reason.
    Behind(String),
    /// Known to be incomplete, and not yet time to try again.
    StillIncomplete,
}

/// Bring both indexes of one store up to date. The caller holds its index lock.
fn refresh_store(
    config: &Config,
    store_name: &str,
    store_config: &StoreConfig,
    update: IndexUpdate,
) -> Result<StoreProgress> {
    // A successful refresh is also a trustworthy last-seen observation for
    // offline write binding. Use the shared helper so a stale advisory
    // identity repairs itself without weakening manifest checks.
    crate::read_store_manifest(config, store_name, store_config)?;
    // Periodic background checks with no write receipts only need to prove
    // the atomic local generation still matches canonical metadata. A
    // receipt-driven refresh reads the files that changed. Only an explicit
    // one parses everything, so that it also recovers content-only edits
    // whose timestamps were preserved.
    let cached = if matches!(update, IndexUpdate::IfStale { .. }) {
        let report = index::load_fresh_index(&index::LoadIndexInput {
            store_name,
            store_root: &store_config.root,
            cache_dir: &config.cache_dir,
            options: write::AtomicWriteOptions {
                fsync: config.storage.fsync.into(),
                ..write::AtomicWriteOptions::default()
            },
            // Freshness validation does not use path-case behavior. Avoid
            // the canonical case probe unless a rebuild is actually needed.
            path_case: memory_path::PathCase::Sensitive,
        })?;
        match report {
            Some(report)
                if !report.projection.complete
                    && mark_incomplete_retry_due(config, store_name, &store_config.root) =>
            {
                None
            }
            // From an older `hm`: let the update note which files each row
            // came from while that can still be proven without reading.
            Some(report) if !report.reusable => None,
            report => report,
        }
    } else {
        None
    };
    let (entries, warnings, progress) = if let Some(report) = cached {
        let progress = if report.projection.complete {
            StoreProgress::Current
        } else {
            StoreProgress::StillIncomplete
        };
        (report.entries, report.warnings, progress)
    } else {
        // We already hold the cache-key lock, so call the direct rebuild
        // API. The general lazy loader would try to acquire the same
        // non-reentrant lock and mistake this process for a contender.
        let input = index::RebuildIndexInput {
            store_name,
            store_root: &store_config.root,
            cache_dir: &config.cache_dir,
            options: hook_options(config),
            path_case: memory_path::resolve_case(
                &config.storage.case_sensitive,
                &store_config.root,
            ),
        };
        let report = match update {
            IndexUpdate::Everything => index::rebuild_index(input)?,
            IndexUpdate::Changed { read_deadline } | IndexUpdate::IfStale { read_deadline } => {
                index::update_index(input, Some(read_deadline))?
            }
        };
        let progress = match &report.shortfall {
            _ if report.current => StoreProgress::Current,
            Some(warning) => {
                StoreProgress::Behind(format!("{}: {}", warning.path.display(), warning.message))
            }
            None => StoreProgress::NothingMissing,
        };
        (report.entries, report.warnings, progress)
    };
    for warning in &warnings {
        eprintln!("warning: {}: {}", warning.path.display(), warning.message);
    }
    // Keep the full-text index fresh off the hot path so the prompt-submit
    // hook can query BM25 cheaply (it never rebuilds). No-op unless the
    // tantivy backend is enabled.
    // A malformed sibling makes the generation incomplete, but every good
    // row in the published best-available JSONL must still reach Tantivy.
    // Keep completion status separate so callers never call it fully current.
    super::search::refresh_tantivy_index(config, store_name, &store_config.root, &entries);
    Ok(progress)
}

fn mark_incomplete_retry_due(
    config: &Config,
    store_name: &str,
    store_root: &std::path::Path,
) -> bool {
    let stamp = config
        .state_dir
        .join(refresh_state::REFRESH_DIR)
        .join(format!(
            "{}.incomplete-last-attempt",
            index::store_cache_key(store_name, store_root)
        ));
    let recent = std::fs::metadata(&stamp)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < std::time::Duration::from_secs(INCOMPLETE_REFRESH_RETRY_SECS));
    if recent {
        return false;
    }
    let Some(parent) = stamp.parent() else {
        return true;
    };
    if std::fs::create_dir_all(parent).is_err()
        || write::write_atomic(&stamp, b"", &hook_options(config)).is_err()
    {
        return true;
    }
    true
}

/// Build the successful no-op report for receipt-aware hook refresh.
///
/// A skipped refresh means no writes happened since the last consumed receipt,
/// so there is no maintenance work to do and no receipt cursor to advance.
fn skipped_refresh_report(forced: bool) -> RefreshReport {
    RefreshReport {
        indexes: 0,
        flushed: 0,
        skipped: 0,
        failed: 0,
        unbound: 0,
        pending: 0,
        forced,
        write_receipts: 0,
        refreshed: false,
        coalesced: false,
    }
}

/// Build the successful coalesced report for overlapping hook refreshes.
///
/// Coalescing must leave receipts unconsumed. The refresh holding the lock is
/// responsible for advancing the cursor after it completes successfully.
fn coalesced_refresh_report(forced: bool, write_receipts: usize) -> RefreshReport {
    RefreshReport {
        indexes: 0,
        flushed: 0,
        skipped: 0,
        failed: 0,
        unbound: 0,
        pending: 0,
        forced,
        write_receipts,
        refreshed: false,
        coalesced: true,
    }
}
