use hive_memory::config::Sensitivity;
use hive_memory::index;
use hive_memory::note::{self, Confidence};
use hive_memory::outbox;
use hive_memory::store::{self, StoreInitOptions};
use hive_memory::supersession;
use hive_memory::write::{AtomicWriteOptions, FsyncPolicy};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use time::OffsetDateTime;

mod common;

const SYNTHETIC_NOTES: usize = 5_000;
const RUNS: usize = 30;
const DOCTOR_RUNS: usize = 20;
// These are user-facing CLI budgets, not microbenchmarks. They intentionally
// include process startup and JSON serialization because agent hooks pay those
// costs every time they ask Hive Memory for context. Full doctor is a human
// audit, so its looser budget catches scaling regressions without imposing a
// hook-path latency target.
const CONTEXT_WARM_BUDGET_MS: u128 = 200;
const SEARCH_WARM_BUDGET_MS: u128 = 300;
const DOCTOR_WARM_BUDGET_MS: u128 = 750;
const HOOK_PROMPT_BASELINE_WARM_BUDGET_MS: u128 = 300;
const HOOK_PROMPT_RECALL_WARM_BUDGET_MS: u128 = 350;
const HOOK_PROMPT_CACHED_OFFLINE_BUDGET_MS: u128 = 350;
// Session-start performs the same context assembly as `hm context` plus one
// session-state write, so it gets a small amount of headroom over that budget.
const HOOK_SESSION_START_WARM_BUDGET_MS: u128 = 250;
const HOOK_TOOL_COMPLETE_NO_RECEIPT_WARM_BUDGET_MS: u128 = 200;
// Receipt maintenance is detached; foreground latency should remain comparable
// to the no-receipt path even when the child must rebuild 5,000 notes.
const HOOK_TOOL_COMPLETE_RECEIPT_WARM_BUDGET_MS: u128 = 200;
// Periodic refresh with no new write receipts validates the local projection
// instead of reparsing every canonical note. The pre-optimization 5k-note path
// was about 300ms on the reference host, so this budget catches that regression.
const BACKGROUND_REFRESH_UNCHANGED_BUDGET_MS: u128 = 200;
// Ten refreshes make p95 the slowest sample while keeping this filesystem-heavy
// regression gate proportionate to the rest of the suite.
const HOOK_REFRESH_RUNS: usize = 10;
const SYNTHETIC_OUTBOX_ITEMS: usize = 100;
const FLUSH_RUNS: usize = 10;
const FLUSH_100_ITEM_BUDGET_MS: u128 = 2_000;
// Project resolution must stay fast even when the `git` on PATH is pathologically
// slow, because agent sessions set `HIVE_MEMORY_PROJECT` on every recall. The
// guard installs a `git` shim that sleeps far longer than this budget, so the
// only way to pass is for resolution to read the VCS config directly and never
// exec git. Generous enough to absorb process startup on a busy CI host.
const PROJECT_RESOLUTION_WARM_BUDGET_MS: u128 = 300;
const SLOW_GIT_SHIM_SLEEP_SECS: u64 = 5;
// Long memories full of words like "old" and "now" are normal in a lived-in store.
// Reading both bodies again for every pair took seconds here.
const SUPERSESSION_LONG_BODIES_BUDGET_MS: u128 = 200;
const PERF_BUDGET_MULTIPLIER_ENV: &str = "HIVE_MEMORY_PERF_BUDGET_MULTIPLIER";

fn temp_dir(name: &str) -> TempDir {
    tempfile::Builder::new()
        .prefix(&format!("hive-memory-perf-{name}-"))
        .tempdir()
        .expect("create temp dir")
}

// Malformed assignment syntax must not turn a pasted note into seconds of
// synchronous secret-scanner work. These small stores isolate write latency.
#[test]
#[ignore = "CI runs timing budgets explicitly in release mode"]
fn remember_colon_run_stays_within_budget() {
    assert_remember_budget(&":".repeat(80_000), 0);
}

#[test]
#[ignore = "CI runs timing budgets explicitly in release mode"]
fn remember_unclosed_brackets_stays_within_budget() {
    assert_remember_budget(&"]:".repeat(40_000), 0);
}

#[test]
#[ignore = "CI runs timing budgets explicitly in release mode"]
fn remember_malformed_prefix_with_credential_stays_within_budget() {
    let text = format!("{} password=syntheticcredentialvalue", "]:".repeat(40_000));
    assert_remember_budget(&text, 4);
}

fn assert_remember_budget(text: &str, expected_code: i32) {
    let dir = temp_dir("assignment-budget");
    let root = dir.path().join("personal");
    let config = dir.path().join("config.toml");
    store::init_store(&StoreInitOptions {
        name: "personal".to_owned(),
        root: root.clone(),
        description: None,
        sensitivity: Sensitivity::Private,
    })
    .expect("init assignment budget store");
    write_config(
        &config,
        &root,
        &dir.path().join("cache"),
        &dir.path().join("state"),
        &dir.path().join("data"),
        "lexical",
    );
    let started = Instant::now();
    hm_command(&config, ["remember", "--text", text])
        .assert()
        .code(expected_code);
    let elapsed = started.elapsed().as_millis();
    let budget = budget_ms(200);
    assert!(
        elapsed <= budget,
        "hm remember malformed assignment input took {elapsed}ms, exceeding {budget}ms"
    );
}

#[test]
#[ignore = "CI runs this explicitly because it creates a 5000-note synthetic store"]
fn context_and_search_stay_within_warm_budget() {
    let fixture = SyntheticStore::new();
    let fixture_path = fixture.config.parent().expect("fixture root").to_path_buf();
    fixture.refresh_index();

    // Include process startup in the budget: hooks and agent launchers invoke
    // `hm` as a CLI, so an in-process microbenchmark would miss the latency the
    // user actually feels.
    let context_p95 = p95_ms(repeat(RUNS, || {
        fixture.hm(["context", "--json", "--max-tokens", "4000"])
    }));
    let search_p95 = p95_ms(repeat(RUNS, || {
        fixture.hm(["search", "needle-4999", "--json"])
    }));
    eprintln!("hm context warm p95: {context_p95}ms");
    eprintln!("hm search warm p95: {search_p95}ms");

    let context_budget = budget_ms(CONTEXT_WARM_BUDGET_MS);
    let search_budget = budget_ms(SEARCH_WARM_BUDGET_MS);
    assert!(
        context_p95 <= context_budget,
        "hm context p95 {context_p95}ms exceeded {context_budget}ms"
    );
    assert!(
        search_p95 <= search_budget,
        "hm search p95 {search_p95}ms exceeded {search_budget}ms"
    );
    drop(fixture);
    assert!(
        !fixture_path.exists(),
        "synthetic store fixture was not removed: {}",
        fixture_path.display()
    );
}

#[test]
#[ignore = "CI runs this explicitly because it creates a 5000-note synthetic store"]
fn unchanged_background_refresh_stays_within_warm_budget() {
    let fixture = SyntheticStore::new();
    fixture.refresh_index();

    let refresh_p95 = p95_ms(repeat(HOOK_REFRESH_RUNS, || {
        fixture.hm(["refresh", "--background", "--quiet"])
    }));
    eprintln!("hm unchanged background refresh p95: {refresh_p95}ms");

    let budget = budget_ms(BACKGROUND_REFRESH_UNCHANGED_BUDGET_MS);
    assert!(
        refresh_p95 <= budget,
        "hm unchanged background refresh p95 {refresh_p95}ms exceeded {budget}ms"
    );
}

#[test]
#[ignore = "CI runs this explicitly because it audits a 5000-note synthetic store"]
fn doctor_stays_within_warm_budget() {
    let fixture = SyntheticStore::new();
    let fixture_path = fixture.config.parent().expect("fixture root").to_path_buf();

    let doctor_p95 = p95_ms(repeat(DOCTOR_RUNS, || fixture.hm(["doctor", "--json"])));
    eprintln!("hm doctor warm p95: {doctor_p95}ms");

    let budget = budget_ms(DOCTOR_WARM_BUDGET_MS);
    assert!(
        doctor_p95 <= budget,
        "hm doctor p95 {doctor_p95}ms exceeded {budget}ms"
    );
    drop(fixture);
    assert!(
        !fixture_path.exists(),
        "synthetic doctor fixture was not removed: {}",
        fixture_path.display()
    );
}

#[test]
#[ignore = "CI runs this explicitly because it creates a 5000-note synthetic store"]
fn project_resolution_does_not_exec_git() {
    let fixture = SyntheticStore::new();
    fixture.refresh_index();

    // A checkout whose remote identity is only discoverable from `.git/config`.
    // If resolution still shelled out to `git`, it would hit the slow shim below
    // and blow the budget by seconds.
    let checkout = temp_dir("resolution-checkout");
    let git_dir = checkout.path().join(".git");
    fs::create_dir_all(&git_dir).expect("git dir");
    fs::write(
        git_dir.join("config"),
        "[remote \"origin\"]\n\turl = git@github.com:cgraf78/hive-memory.git\n",
    )
    .expect("git config");

    let shim_dir = temp_dir("slow-git-shim");
    install_slow_git_shim(shim_dir.path());
    let shimmed_path = match std::env::var_os("PATH") {
        Some(existing) => {
            let mut paths = vec![shim_dir.path().to_path_buf()];
            paths.extend(std::env::split_paths(&existing));
            std::env::join_paths(paths).expect("join PATH")
        }
        None => shim_dir.path().as_os_str().to_owned(),
    };

    let checkout_str = checkout.path().to_str().expect("utf8 checkout").to_owned();
    let resolution_p95 = p95_ms(repeat(RUNS, || {
        hm_command(&fixture.config, ["search", "needle-4999", "--json"])
            .env("PATH", &shimmed_path)
            .env("HIVE_MEMORY_PROJECT", &checkout_str)
            .assert()
            .success();
    }));
    eprintln!("hm search (project resolution) warm p95: {resolution_p95}ms");

    let budget = budget_ms(PROJECT_RESOLUTION_WARM_BUDGET_MS);
    assert!(
        resolution_p95 <= budget,
        "project resolution p95 {resolution_p95}ms exceeded {budget}ms; the slow \
         git shim was likely invoked, meaning resolution is not shell-free"
    );
}

/// Install an executable `git` that sleeps far past the budget, so any exec of
/// it during the test makes the latency assertion fail loudly.
fn install_slow_git_shim(dir: &Path) {
    let shim = dir.join("git");
    fs::write(
        &shim,
        format!("#!/bin/sh\nsleep {SLOW_GIT_SHIM_SLEEP_SECS}\nexit 1\n"),
    )
    .expect("write git shim");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&shim).expect("shim metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&shim, perms).expect("chmod shim");
    }
}

#[test]
#[ignore = "CI runs this explicitly because it creates a 5000-note synthetic store"]
fn semantic_and_supersession_search_stay_within_warm_budget() {
    let fixture = SyntheticStore::new();
    fixture.refresh_index();

    let semantic_p95 = p95_ms(repeat(RUNS, || {
        fixture.hm([
            "search",
            "where are coding agent rules documented",
            "--json",
        ])
    }));
    let supersession_p95 = p95_ms(repeat(RUNS, || {
        fixture.hm(["search", "before committing", "--json"])
    }));
    eprintln!("hm semantic search warm p95: {semantic_p95}ms");
    eprintln!("hm supersession search warm p95: {supersession_p95}ms");

    let search_budget = budget_ms(SEARCH_WARM_BUDGET_MS);
    assert!(
        semantic_p95 <= search_budget,
        "hm semantic search p95 {semantic_p95}ms exceeded {search_budget}ms"
    );
    assert!(
        supersession_p95 <= search_budget,
        "hm supersession search p95 {supersession_p95}ms exceeded {search_budget}ms"
    );
}

#[test]
#[ignore = "CI runs this explicitly because it creates synthetic outbox stores"]
fn flush_100_item_outbox_stays_within_budget() {
    let flush_p95 = p95_ms(
        (0..FLUSH_RUNS)
            .map(|run| {
                let fixture = FlushFixture::new(run);
                let fixture_path = fixture.config.parent().expect("fixture root").to_path_buf();
                let start = Instant::now();
                fixture.hm(["flush", "--json"]);
                let elapsed = start.elapsed();
                drop(fixture);
                assert!(
                    !fixture_path.exists(),
                    "flush fixture was not removed: {}",
                    fixture_path.display()
                );
                elapsed
            })
            .collect(),
    );
    eprintln!("hm flush 100-item p95: {flush_p95}ms");

    let flush_budget = budget_ms(FLUSH_100_ITEM_BUDGET_MS);
    assert!(
        flush_p95 <= flush_budget,
        "hm flush 100-item p95 {flush_p95}ms exceeded {flush_budget}ms"
    );
}

#[test]
#[ignore = "CI runs this explicitly because it measures full hook CLI latency"]
fn hook_prompt_submit_baseline_stays_within_warm_budget() {
    let fixture = SyntheticStore::new();
    fixture.refresh_index();

    let prompt_p95 = p95_ms(repeat(RUNS, || {
        hm_command(
            &fixture.config,
            [
                "--as-agent",
                "codex",
                "hook",
                "prompt-submit",
                "--project",
                "/tmp/hive-memory-perf-project/src/main.rs",
                "--text",
                "Please inspect the project tests.",
                "--json",
            ],
        )
        .env("HIVE_MEMORY_SESSION_ID", "perf-prompt-baseline")
        .assert()
        .success();
    }));
    eprintln!("hm hook prompt-submit baseline warm p95: {prompt_p95}ms");

    let prompt_budget = budget_ms(HOOK_PROMPT_BASELINE_WARM_BUDGET_MS);
    assert!(
        prompt_p95 <= prompt_budget,
        "hm hook prompt-submit baseline p95 {prompt_p95}ms exceeded {prompt_budget}ms"
    );
}

#[test]
#[ignore = "CI runs this explicitly because it measures full hook recall latency"]
fn hook_prompt_submit_recall_stays_within_warm_budget() {
    let fixture = SyntheticStore::new();
    fixture.refresh_index();

    let prompt_p95 = p95_ms(repeat(RUNS, || {
        hm_command(
            &fixture.config,
            [
                "--as-agent",
                "codex",
                "hook",
                "prompt-submit",
                "--project",
                "/tmp/hive-memory-perf-project/src/main.rs",
                "--text",
                "needle-4999",
                "--json",
            ],
        )
        .env("HIVE_MEMORY_SESSION_ID", "perf-prompt-recall")
        .assert()
        .success();
    }));
    eprintln!("hm hook prompt-submit recall warm p95: {prompt_p95}ms");

    let prompt_budget = budget_ms(HOOK_PROMPT_RECALL_WARM_BUDGET_MS);
    assert!(
        prompt_p95 <= prompt_budget,
        "hm hook prompt-submit recall p95 {prompt_p95}ms exceeded {prompt_budget}ms"
    );
}

#[test]
#[ignore = "CI runs timing budgets explicitly in release mode"]
fn supersession_of_long_memories_stays_within_budget() {
    // A full heuristic window in which every record can be either side of a
    // pair. All share one topic but none the two that hiding a record takes, so
    // no pair ends the search early.
    let entries = (0..256)
        .map(|number| {
            let filler = format!("detail{number}x ").repeat(400);
            let body = format!("The harbor used to be old and is now current. {filler}");
            synthetic_entry(number, body)
        })
        .collect::<Vec<_>>();
    let entries = entries.iter().collect::<Vec<_>>();

    let p95 = p95_ms(repeat(RUNS, || {
        let hidden = supersession::suppressed_ids(&entries, Some("which harbor is current"));
        assert!(hidden.is_empty());
    }));
    eprintln!("supersession of 256 long memories p95: {p95}ms");

    let budget = budget_ms(SUPERSESSION_LONG_BODIES_BUDGET_MS);
    assert!(
        p95 <= budget,
        "supersession of long memories p95 {p95}ms exceeded {budget}ms"
    );
}

/// An index row that only the given body and its age tell from the others.
fn synthetic_entry(number: usize, body: String) -> index::IndexEntry {
    index::IndexEntry {
        id: format!("long-{number}"),
        store_id: "perf".to_owned(),
        entry_kind: note::EntryKind::Remember,
        scope: "global".to_owned(),
        project_id: None,
        audience: Vec::new(),
        tags: Vec::new(),
        subject: None,
        confidence: Confidence::High,
        valid_from: None,
        valid_to: None,
        supersedes: Vec::new(),
        kind: None,
        entities: Vec::new(),
        classified: None,
        agent_id: "perf".to_owned(),
        host_id: "perf".to_owned(),
        created_at: format!("2026-06-01T00:{:02}:{:02}Z", number / 60, number % 60),
        body,
        note_path: format!("inbox/notes/long-{number}.md"),
        event_path: None,
    }
}

#[test]
#[ignore = "CI runs this explicitly because it measures broad Tantivy recall over 5000 notes"]
fn tantivy_broad_search_and_hook_recall_stay_within_warm_budget() {
    let fixture = SyntheticStore::new_with_backend("tantivy");
    fixture.refresh_index();

    // Every synthetic record contains both terms. This guards the expensive
    // realistic case where complete BM25 and deterministic lexical streams
    // must be unioned before applying the small user-facing output limit.
    let search_p95 = p95_ms(repeat(RUNS, || {
        fixture.hm(["search", "synthetic memory", "--json"])
    }));
    let prompt_p95 = p95_ms(repeat(RUNS, || {
        hm_command(
            &fixture.config,
            [
                "--as-agent",
                "codex",
                "hook",
                "prompt-submit",
                "--project",
                "/tmp/hive-memory-perf-project/src/main.rs",
                "--text",
                "Find the synthetic memory details.",
                "--json",
            ],
        )
        .env("HIVE_MEMORY_SESSION_ID", "perf-tantivy-broad-recall")
        .assert()
        .success();
    }));
    eprintln!("hm Tantivy broad search warm p95: {search_p95}ms");
    eprintln!("hm Tantivy broad hook recall warm p95: {prompt_p95}ms");

    let search_budget = budget_ms(SEARCH_WARM_BUDGET_MS);
    let prompt_budget = budget_ms(HOOK_PROMPT_RECALL_WARM_BUDGET_MS);
    assert!(
        search_p95 <= search_budget,
        "hm Tantivy broad search p95 {search_p95}ms exceeded {search_budget}ms"
    );
    assert!(
        prompt_p95 <= prompt_budget,
        "hm Tantivy broad hook recall p95 {prompt_p95}ms exceeded {prompt_budget}ms"
    );
}

#[test]
#[ignore = "CI runs this explicitly because it measures full hook recall latency"]
fn hook_prompt_submit_cached_recall_stays_fast_when_store_root_is_unavailable() {
    let fixture = SyntheticStore::new();
    fixture.refresh_index();
    let offline_root = fixture.root.with_extension("offline");
    fs::rename(&fixture.root, &offline_root).expect("move synthetic store offline");

    let prompt_p95 = p95_ms(repeat(RUNS, || {
        hm_command(
            &fixture.config,
            [
                "--as-agent",
                "codex",
                "hook",
                "prompt-submit",
                "--project",
                "/tmp/hive-memory-perf-project/src/main.rs",
                "--text",
                "needle-4999",
                "--json",
            ],
        )
        .env("HIVE_MEMORY_SESSION_ID", "perf-prompt-cached-offline")
        .assert()
        .success();
    }));
    eprintln!("hm hook prompt-submit cached-offline p95: {prompt_p95}ms");

    let prompt_budget = budget_ms(HOOK_PROMPT_CACHED_OFFLINE_BUDGET_MS);
    assert!(
        prompt_p95 <= prompt_budget,
        "hm hook prompt-submit cached-offline p95 {prompt_p95}ms exceeded {prompt_budget}ms"
    );
}

#[test]
#[ignore = "CI runs this explicitly because it measures full session-start hook latency"]
fn hook_session_start_stays_within_warm_budget() {
    let fixture = SyntheticStore::new();
    fixture.refresh_index();

    let session_start_p95 = p95_ms(repeat(RUNS, || {
        hm_command(
            &fixture.config,
            [
                "--as-agent",
                "codex",
                "hook",
                "session-start",
                "--project",
                "/tmp/hive-memory-perf-project/src/main.rs",
                "--json",
            ],
        )
        .env("HIVE_MEMORY_SESSION_ID", "perf-session-start")
        .assert()
        .success();
    }));
    eprintln!("hm hook session-start warm p95: {session_start_p95}ms");

    let budget = budget_ms(HOOK_SESSION_START_WARM_BUDGET_MS);
    assert!(
        session_start_p95 <= budget,
        "hm hook session-start p95 {session_start_p95}ms exceeded {budget}ms"
    );
}

#[test]
#[ignore = "CI runs this explicitly because it measures full hook CLI latency"]
fn hook_tool_complete_without_receipts_stays_within_warm_budget() {
    let fixture = SyntheticStore::new();
    fixture.refresh_index();

    hm_command(
        &fixture.config,
        [
            "--as-agent",
            "codex",
            "hook",
            "session-start",
            "--project",
            "/tmp/hive-memory-perf-project/src/main.rs",
            "--json",
        ],
    )
    .env("HIVE_MEMORY_SESSION_ID", "perf-tool-complete")
    .assert()
    .success();

    let tool_p95 = p95_ms(repeat(RUNS, || {
        hm_command(
            &fixture.config,
            [
                "--as-agent",
                "codex",
                "hook",
                "tool-complete",
                "--project",
                "/tmp",
                "--status",
                "0",
                "--json",
            ],
        )
        .env("HIVE_MEMORY_SESSION_ID", "perf-tool-complete")
        .env("HIVE_MEMORY_PROJECT", "/tmp")
        .assert()
        .success();
    }));
    eprintln!("hm hook tool-complete no-receipt warm p95: {tool_p95}ms");

    let tool_budget = budget_ms(HOOK_TOOL_COMPLETE_NO_RECEIPT_WARM_BUDGET_MS);
    assert!(
        tool_p95 <= tool_budget,
        "hm hook tool-complete no-receipt p95 {tool_p95}ms exceeded {tool_budget}ms"
    );
}

#[test]
#[ignore = "CI runs this explicitly because it measures post-write hook refresh latency"]
fn hook_tool_complete_with_receipt_stays_within_warm_budget() {
    let fixture = SyntheticStore::new();
    fixture.refresh_index();
    let session_id = "perf-tool-complete-receipt";

    hm_command(
        &fixture.config,
        [
            "--as-agent",
            "codex",
            "hook",
            "session-start",
            "--project",
            "/tmp/hive-memory-perf-project/src/main.rs",
            "--json",
        ],
    )
    .env("HIVE_MEMORY_SESSION_ID", session_id)
    .assert()
    .success();

    let tool_p95 = p95_ms(
        (0..HOOK_REFRESH_RUNS)
            .map(|run| {
                let body = format!("Performance receipt fixture {run}");
                hm_command(
                    &fixture.config,
                    [
                        "--as-agent",
                        "codex",
                        "remember",
                        "--scope",
                        "global",
                        "--text",
                        &body,
                        "--json",
                    ],
                )
                .env("HIVE_MEMORY_SESSION_ID", session_id)
                .assert()
                .success();

                let start = Instant::now();
                let assert = hm_command(
                    &fixture.config,
                    [
                        "--as-agent",
                        "codex",
                        "hook",
                        "tool-complete",
                        "--project",
                        "/tmp",
                        "--status",
                        "0",
                        "--json",
                    ],
                )
                .env("HIVE_MEMORY_SESSION_ID", session_id)
                .env("HIVE_MEMORY_PROJECT", "/tmp")
                .assert()
                .success();
                let elapsed = start.elapsed();
                let completion_start = Instant::now();
                let response: serde_json::Value =
                    serde_json::from_slice(&assert.get_output().stdout).expect("hook JSON");
                assert_eq!(
                    response["refresh"],
                    serde_json::Value::Null,
                    "tool-complete performed synchronous maintenance: {response}"
                );
                let state_path = fixture
                    .config
                    .parent()
                    .expect("fixture parent")
                    .join(format!("state/runs/{session_id}/hook-state.json"));
                let expected = run + 1;
                let mut advanced = false;
                for _ in 0..1_200 {
                    if fs::read_to_string(&state_path)
                        .ok()
                        .and_then(|contents| {
                            serde_json::from_str::<serde_json::Value>(&contents).ok()
                        })
                        .and_then(|state| state["refreshed_receipts"].as_u64())
                        == Some(expected as u64)
                    {
                        advanced = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                assert!(
                    advanced,
                    "background refresh did not advance receipt cursor to {expected} within 30s"
                );
                eprintln!(
                    "hm receipt background completion {}: {}ms",
                    expected,
                    completion_start.elapsed().as_millis()
                );
                elapsed
            })
            .collect(),
    );
    eprintln!("hm hook tool-complete with receipt warm p95: {tool_p95}ms");

    let budget = budget_ms(HOOK_TOOL_COMPLETE_RECEIPT_WARM_BUDGET_MS);
    assert!(
        tool_p95 <= budget,
        "hm hook tool-complete with receipt p95 {tool_p95}ms exceeded {budget}ms"
    );
}

fn budget_ms(base_ms: u128) -> u128 {
    let multiplier = std::env::var(PERF_BUDGET_MULTIPLIER_ENV)
        .ok()
        .and_then(|value| value.parse::<u128>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(1);
    base_ms * multiplier
}

struct SyntheticStore {
    // TempDir owns cleanup; a PathBuf alone left every 5k-note fixture in /tmp.
    _dir: TempDir,
    config: PathBuf,
    root: PathBuf,
}

impl SyntheticStore {
    fn new() -> Self {
        Self::new_with_backend("lexical")
    }

    fn new_with_backend(search_backend: &str) -> Self {
        let dir = temp_dir("warm-budget");
        let config = dir.path().join("config.toml");
        let root = dir.path().join("personal");
        let cache = dir.path().join("cache");
        let state = dir.path().join("state");
        let data = dir.path().join("data");
        store::init_store(&StoreInitOptions {
            name: "personal".to_owned(),
            root: root.clone(),
            description: Some("Synthetic performance budget store".to_owned()),
            sensitivity: Sensitivity::Private,
        })
        .expect("init synthetic store");
        write_config(&config, &root, &cache, &state, &data, search_backend);
        write_notes(&root);
        Self {
            _dir: dir,
            config,
            root,
        }
    }

    fn refresh_index(&self) {
        self.hm(["refresh", "--force", "--quiet"]);
    }

    fn hm<const N: usize>(&self, args: [&str; N]) {
        hm_command(&self.config, args).assert().success();
    }
}

struct FlushFixture {
    // Keep cleanup ownership alongside the paths derived from this directory.
    _dir: TempDir,
    config: PathBuf,
}

impl FlushFixture {
    fn new(run: usize) -> Self {
        let dir = temp_dir(&format!("flush-budget-{run}"));
        let config = dir.path().join("config.toml");
        let root = dir.path().join("personal");
        let data = dir.path().join("data");
        store::init_store(&StoreInitOptions {
            name: "personal".to_owned(),
            root: root.clone(),
            description: Some("Synthetic flush performance budget store".to_owned()),
            sensitivity: Sensitivity::Private,
        })
        .expect("init flush store");
        let manifest = store::read_manifest(&root).expect("read manifest");
        write_flush_config(&config, &root, &data);
        for index in 0..SYNTHETIC_OUTBOX_ITEMS {
            write_outbox_note_item(
                &data,
                "personal",
                &format!("flush-item-{index:03}"),
                Some(manifest.store.id.clone()),
                &format!("inbox/notes/2026/05/17/flush-item-{index:03}.md"),
                format!("flush budget note {index}\n").as_bytes(),
            );
        }
        Self { _dir: dir, config }
    }

    fn hm<const N: usize>(&self, args: [&str; N]) {
        hm_command(&self.config, args).assert().success();
    }
}

fn hm_command<const N: usize>(config: &Path, args: [&str; N]) -> assert_cmd::Command {
    let mut command = common::hermetic_hm();
    command.arg("--config").arg(config).args(args);
    command
}

fn write_flush_config(config: &Path, root: &Path, data: &Path) {
    fs::write(
        config,
        format!(
            r#"
            default_store = "personal"
            data_dir = "{}"

            [stores.personal]
            root = "{}"
            "#,
            data.display(),
            root.display()
        ),
    )
    .expect("write flush config");
}

fn write_config(
    config: &Path,
    root: &Path,
    cache: &Path,
    state: &Path,
    data: &Path,
    search_backend: &str,
) {
    fs::write(
        config,
        format!(
            r#"
            default_store = "personal"
            cache_dir = "{}"
            state_dir = "{}"
            data_dir = "{}"

            [stores.personal]
            root = "{}"

            [defaults]
            search_backend = "{}"

            [performance]
            context_warm_p95_ms = {}
            context_store_size_target = {}
            "#,
            cache.display(),
            state.display(),
            data.display(),
            root.display(),
            search_backend,
            CONTEXT_WARM_BUDGET_MS,
            SYNTHETIC_NOTES
        ),
    )
    .expect("write config");
}

fn write_outbox_note_item(
    data_dir: &Path,
    store_name: &str,
    item_id: &str,
    expected_store_id: Option<String>,
    final_note_path: &str,
    note_body: &[u8],
) {
    let item_dir = data_dir.join("outbox").join(store_name).join(item_id);
    fs::create_dir_all(&item_dir).expect("create outbox item");
    fs::write(item_dir.join("note.md"), note_body).expect("write outbox note");
    let meta = outbox::OutboxMeta {
        schema_version: outbox::OUTBOX_SCHEMA_VERSION,
        id: item_id.to_owned(),
        store: store_name.to_owned(),
        expected_store_id,
        final_note_path: final_note_path.to_owned(),
        note_sha256: outbox::payload_sha256(note_body),
        final_event_path: None,
        event_sha256: None,
        created_at: "2026-05-17T00:00:00Z".to_owned(),
        attempt_count: 0,
        last_error: None,
        state: outbox::OutboxState::Pending,
    };
    fs::write(
        item_dir.join("meta.toml"),
        outbox::render_meta(&meta).expect("render outbox meta"),
    )
    .expect("write outbox meta");
}

fn write_notes(root: &Path) {
    let options = AtomicWriteOptions {
        fsync: FsyncPolicy::Never,
        ..AtomicWriteOptions::default()
    };
    for index in 0..SYNTHETIC_NOTES {
        let created_at =
            OffsetDateTime::from_unix_timestamp(1_778_946_153 + i64::try_from(index).unwrap())
                .expect("timestamp");
        note::write_note_with_id_generator(
            root,
            &note::NoteWriteInput {
                entry_kind: note::EntryKind::Remember,
                store_id: "synthetic-store-id".to_owned(),
                store_name: "personal".to_owned(),
                created_at,
                agent_id: "perf".to_owned(),
                host_id: "ci".to_owned(),
                scope: "global".to_owned(),
                confidence: Confidence::High,
                body: format!("Synthetic memory {index} contains needle-{index}."),
                user_id: None,
                session_id: None,
                project_id: None,
                subject: Some(format!("synthetic.{index}")),
                tags: vec!["perf".to_owned()],
                source_kind: Some("benchmark".to_owned()),
                source_ref: None,
                related_event_id: None,
                expires_at: None,
                valid_from: None,
                valid_to: None,
                supersedes: Vec::new(),
                kind: None,
                classified: None,
                audience: Vec::new(),
            },
            &options,
            || format!("synthetic-{index:05}"),
        )
        .expect("write synthetic note");
    }

    for (offset, id, body) in [
        (
            0_i64,
            "feature-agent-rules",
            "Coding agent instructions live in AGENTS.md and define checkrun rules.",
        ),
        (
            1_i64,
            "feature-old-cargo-fmt",
            "Project alpha used to run cargo fmt before committing.",
        ),
        (
            2_i64,
            "feature-new-checkrun",
            "Project alpha now uses checkrun format and checkrun lint before committing.",
        ),
    ] {
        let created_at = OffsetDateTime::from_unix_timestamp(
            1_778_946_153 + i64::try_from(SYNTHETIC_NOTES).unwrap() + offset,
        )
        .expect("timestamp");
        note::write_note_with_id_generator(
            root,
            &note::NoteWriteInput {
                entry_kind: note::EntryKind::Remember,
                store_id: "synthetic-store-id".to_owned(),
                store_name: "personal".to_owned(),
                created_at,
                agent_id: "perf".to_owned(),
                host_id: "ci".to_owned(),
                scope: "global".to_owned(),
                confidence: Confidence::High,
                body: body.to_owned(),
                user_id: None,
                session_id: None,
                project_id: None,
                subject: Some(id.to_owned()),
                tags: vec!["perf".to_owned(), "feature-perf".to_owned()],
                source_kind: Some("benchmark".to_owned()),
                source_ref: None,
                related_event_id: None,
                expires_at: None,
                valid_from: None,
                valid_to: None,
                supersedes: Vec::new(),
                kind: None,
                classified: None,
                audience: Vec::new(),
            },
            &options,
            || id.to_owned(),
        )
        .expect("write feature perf note");
    }
}

fn repeat<F>(runs: usize, mut f: F) -> Vec<Duration>
where
    F: FnMut(),
{
    (0..runs)
        .map(|_| {
            let start = Instant::now();
            f();
            start.elapsed()
        })
        .collect()
}

fn p95_ms(mut durations: Vec<Duration>) -> u128 {
    durations.sort();
    durations[((durations.len() * 95).div_ceil(100)).saturating_sub(1)].as_millis()
}
