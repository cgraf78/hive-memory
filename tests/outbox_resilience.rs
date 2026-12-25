//! Black-box resilience tests for `hm flush`.
//!
//! These exercise the durability contract of the outbox: a single corrupt or
//! unflushable item must never strand the rest of the queued offline writes, and
//! the per-item safety gates (manifest identity, path traversal, payload hash,
//! event completeness) must keep refusing unsafe writes while the batch as a
//! whole keeps making progress.
//!
//! The suite is intentionally separate from `tests/cli.rs` to avoid the conflict
//! hotspot there; it re-implements the minimal config/store/outbox fixtures it
//! needs against the public `hive_memory` API.
//!
//! The second half covers what publishes the queue without a user: detached
//! hook refreshes, which may be killed at any step of a flush.

use hive_memory::{outbox, store};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

mod common;
use common::temp_dir;

/// Layout shared by every test: a config file, a data dir, and a store root.
struct Fixture {
    config: PathBuf,
    data: PathBuf,
    store_root: PathBuf,
}

/// Write a single-store config and return the paths it references.
///
/// The store root is NOT initialized here so callers can choose between a
/// reachable store (init it) and an unreachable one (leave it missing).
fn fixture(name: &str) -> Fixture {
    let dir = temp_dir(name);
    let config = dir.join("config.toml");
    let data = dir.join("data");
    let store_root = dir.join("store");
    fs::write(
        &config,
        format!(
            r#"
            default_store = "personal"
            data_dir = "{}"

            [stores.personal]
            root = "{}"
            "#,
            data.display(),
            store_root.display()
        ),
    )
    .expect("write config");
    Fixture {
        config,
        data,
        store_root,
    }
}

/// Initialize the store root via `hm stores init` and return its manifest id.
fn init_store(store_root: &Path) -> String {
    common::hermetic_hm()
        .args([
            "stores",
            "init",
            "personal",
            "--root",
            store_root.to_str().expect("utf8 store root"),
        ])
        .assert()
        .success();
    store::read_manifest(store_root)
        .expect("read manifest")
        .store
        .id
}

/// Enqueue a pending note-only outbox item by writing files directly.
fn write_note_item(
    data_dir: &Path,
    item_id: &str,
    expected_store_id: Option<String>,
    final_note_path: &str,
    note_body: &[u8],
) {
    let item_dir = data_dir.join("outbox").join("personal").join(item_id);
    fs::create_dir_all(&item_dir).expect("create outbox item");
    fs::write(item_dir.join("note.md"), note_body).expect("write outbox note");
    let meta = outbox::OutboxMeta {
        schema_version: outbox::OUTBOX_SCHEMA_VERSION,
        id: item_id.to_owned(),
        store: "personal".to_owned(),
        expected_store_id,
        final_note_path: final_note_path.to_owned(),
        note_sha256: outbox::payload_sha256(note_body),
        final_event_path: None,
        event_sha256: None,
        created_at: "2999-01-01T00:00:00Z".to_owned(),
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

/// Run `hm flush --json` and return (success, stdout).
fn run_flush(config: &Path) -> (bool, String) {
    let output = common::hermetic_hm()
        .args([
            "--config",
            config.to_str().expect("utf8 config"),
            "flush",
            "--json",
        ])
        .output()
        .expect("run hm flush");
    (
        output.status.success(),
        String::from_utf8(output.stdout).expect("utf8 stdout"),
    )
}

/// Locate one item's result block in the pretty-printed JSON report.
///
/// The report serializes items in scan order with `id`/`result` keys; we assert
/// on the textual association rather than parsing JSON to keep the test free of
/// extra deps, matching how `tests/cli.rs` checks flush output.
fn item_result(stdout: &str, id: &str) -> String {
    let lines: Vec<&str> = stdout.lines().collect();
    let id_line = lines
        .iter()
        .position(|line| line.contains(&format!("\"id\": \"{id}\"")))
        .unwrap_or_else(|| panic!("item id {id} not found in report:\n{stdout}"));
    // `result` follows `id` within the same item object in pretty output.
    lines[id_line..]
        .iter()
        .find_map(|line| {
            line.trim()
                .strip_prefix("\"result\": \"")
                .and_then(|rest| rest.strip_suffix("\","))
        })
        .unwrap_or_else(|| panic!("no result after id {id} in report:\n{stdout}"))
        .to_owned()
}

/// Primary fix: one corrupt item must not strand a healthy sibling.
///
/// Before the fix, the corrupt `meta.toml` propagated as a hard `Err` from the
/// per-item loop, so the whole batch aborted and the reachable, valid item B was
/// never flushed -- the exact durability hole the outbox exists to prevent.
/// After the fix, A is bucketed as `failed` and B still lands in the store. The
/// process still exits non-zero because `failed > 0` is the existing CLI
/// contract (owned by `main.rs`, out of scope here); the property under test is
/// that B survived A.
#[test]
fn corrupt_item_does_not_strand_healthy_sibling() {
    let fx = fixture("corrupt-sibling");
    let store_id = init_store(&fx.store_root);

    let a_final = "inbox/notes/2026/05/16/item-a.md";
    let b_final = "inbox/notes/2026/05/16/item-b.md";
    let b_body = b"healthy note body\n";
    write_note_item(
        &fx.data,
        "item-a",
        Some(store_id.clone()),
        a_final,
        b"corrupt sibling body\n",
    );
    write_note_item(&fx.data, "item-b", Some(store_id), b_final, b_body);

    // Corrupt A's metadata so it cannot be parsed.
    fs::write(
        fx.data.join("outbox/personal/item-a/meta.toml"),
        b"this is not valid toml = = =\n",
    )
    .expect("corrupt meta");

    let (success, stdout) = run_flush(&fx.config);
    assert!(!success, "exit is non-zero while a failed item remains");
    assert!(stdout.contains("\"flushed\": 1"), "report:\n{stdout}");
    assert!(stdout.contains("\"failed\": 1"), "report:\n{stdout}");
    assert_eq!(item_result(&stdout, "item-a"), "failed");
    assert_eq!(item_result(&stdout, "item-b"), "flushed");

    // The healthy item B reached the store despite A being unparsable.
    assert_eq!(
        fs::read(fx.store_root.join(b_final)).expect("read flushed B"),
        b_body
    );
    // A is left in place for human repair; nothing was written for it.
    assert!(fx.data.join("outbox/personal/item-a").is_dir());
    assert!(!fx.store_root.join(a_final).exists());
}

/// Identity-mismatch rejection: a wrong manifest id must refuse to flush.
#[test]
fn identity_mismatch_refuses_and_retains_item() {
    let fx = fixture("identity-mismatch");
    init_store(&fx.store_root);

    let final_note = "inbox/notes/2026/05/16/mismatch.md";
    write_note_item(
        &fx.data,
        "mismatch",
        Some("store-id-that-does-not-match".to_owned()),
        final_note,
        b"mismatch body\n",
    );

    let (success, stdout) = run_flush(&fx.config);
    assert!(!success, "identity mismatch is a failure");
    assert!(stdout.contains("\"failed\": 1"), "report:\n{stdout}");
    assert!(
        stdout.contains("manifest id does not match"),
        "report:\n{stdout}"
    );
    assert_eq!(item_result(&stdout, "mismatch"), "failed");

    // Nothing written, item retained for inspection.
    assert!(!fx.store_root.join(final_note).exists());
    assert!(fx.data.join("outbox/personal/mismatch").is_dir());
}

/// Path-traversal guard: a `..` final path must be refused and write nothing
/// outside the store root.
#[test]
fn path_traversal_is_refused() {
    let fx = fixture("path-traversal");
    let store_id = init_store(&fx.store_root);

    // `../escape.md` would land a sibling of the store root if unguarded.
    write_note_item(
        &fx.data,
        "traversal",
        Some(store_id),
        "../escape.md",
        b"escape attempt\n",
    );

    let (success, stdout) = run_flush(&fx.config);
    assert!(!success, "path traversal is a failure");
    assert!(stdout.contains("\"failed\": 1"), "report:\n{stdout}");
    assert_eq!(item_result(&stdout, "traversal"), "failed");

    // The escape target, computed relative to the store root, must not exist.
    let escape_target = fx
        .store_root
        .parent()
        .expect("store parent")
        .join("escape.md");
    assert!(!escape_target.exists(), "traversal escaped the store root");
    assert!(fx.data.join("outbox/personal/traversal").is_dir());
}

/// Payload hash mismatch: tampering with the queued note bytes must be caught.
#[test]
fn payload_hash_mismatch_is_refused() {
    let fx = fixture("hash-mismatch");
    let store_id = init_store(&fx.store_root);

    let final_note = "inbox/notes/2026/05/16/tampered.md";
    write_note_item(
        &fx.data,
        "tampered",
        Some(store_id),
        final_note,
        b"original body\n",
    );
    // Mutate the queued payload so its hash no longer matches the metadata.
    fs::write(
        fx.data.join("outbox/personal/tampered/note.md"),
        b"tampered body\n",
    )
    .expect("tamper note");

    let (success, stdout) = run_flush(&fx.config);
    assert!(!success, "hash mismatch is a failure");
    assert!(stdout.contains("\"failed\": 1"), "report:\n{stdout}");
    assert!(
        stdout.contains("payload hash does not match"),
        "report:\n{stdout}"
    );
    assert_eq!(item_result(&stdout, "tampered"), "failed");

    // Destination untouched.
    assert!(!fx.store_root.join(final_note).exists());
    assert!(fx.data.join("outbox/personal/tampered").is_dir());
}

/// Event payload happy path: a note + event item writes and archives both.
#[test]
fn event_payload_is_written_and_archived() {
    let fx = fixture("event-ok");
    let store_id = init_store(&fx.store_root);

    let final_note = "inbox/notes/2026/05/16/with-event.md";
    let final_event = "inbox/events/2026/05/16/with-event.json";
    let note_body = b"note with event\n";
    let event_body = b"{\"kind\":\"test\"}\n";

    let item_dir = fx.data.join("outbox/personal/with-event");
    fs::create_dir_all(&item_dir).expect("create item");
    fs::write(item_dir.join("note.md"), note_body).expect("write note");
    fs::write(item_dir.join("event.json"), event_body).expect("write event");
    let meta = outbox::OutboxMeta {
        schema_version: outbox::OUTBOX_SCHEMA_VERSION,
        id: "with-event".to_owned(),
        store: "personal".to_owned(),
        expected_store_id: Some(store_id),
        final_note_path: final_note.to_owned(),
        note_sha256: outbox::payload_sha256(note_body),
        final_event_path: Some(final_event.to_owned()),
        event_sha256: Some(outbox::payload_sha256(event_body)),
        created_at: "2999-01-01T00:00:00Z".to_owned(),
        attempt_count: 0,
        last_error: None,
        state: outbox::OutboxState::Pending,
    };
    fs::write(
        item_dir.join("meta.toml"),
        outbox::render_meta(&meta).expect("render meta"),
    )
    .expect("write meta");

    let (success, stdout) = run_flush(&fx.config);
    assert!(success, "clean event flush should succeed:\n{stdout}");
    assert!(stdout.contains("\"flushed\": 1"), "report:\n{stdout}");
    assert!(stdout.contains("\"failed\": 0"), "report:\n{stdout}");
    assert_eq!(item_result(&stdout, "with-event"), "flushed");

    assert_eq!(
        fs::read(fx.store_root.join(final_note)).expect("read note"),
        note_body
    );
    assert_eq!(
        fs::read(fx.store_root.join(final_event)).expect("read event"),
        event_body
    );

    // Both payloads were archived under the per-host snapshot tree.
    let archive_root = fx.store_root.join(".outbox-archive");
    let archived_event = fs::read_dir(&archive_root)
        .expect("archive hosts")
        .flat_map(|host| fs::read_dir(host.expect("host").path()).expect("archive dates"))
        .map(|date| {
            date.expect("date")
                .path()
                .join("with-event")
                .join("event.json")
        })
        .find(|path| path.is_file())
        .expect("archived event");
    assert_eq!(
        fs::read(archived_event).expect("read archived event"),
        event_body
    );
}

/// Incomplete event metadata: an event path with no hash must be refused.
#[test]
fn incomplete_event_metadata_is_refused() {
    let fx = fixture("event-incomplete");
    let store_id = init_store(&fx.store_root);

    let final_note = "inbox/notes/2026/05/16/incomplete.md";
    let note_body = b"note body\n";
    let item_dir = fx.data.join("outbox/personal/incomplete");
    fs::create_dir_all(&item_dir).expect("create item");
    fs::write(item_dir.join("note.md"), note_body).expect("write note");
    fs::write(item_dir.join("event.json"), b"{}\n").expect("write event");
    let meta = outbox::OutboxMeta {
        schema_version: outbox::OUTBOX_SCHEMA_VERSION,
        id: "incomplete".to_owned(),
        store: "personal".to_owned(),
        expected_store_id: Some(store_id),
        final_note_path: final_note.to_owned(),
        note_sha256: outbox::payload_sha256(note_body),
        // Path present but hash missing: the (Some, None) incomplete case.
        final_event_path: Some("inbox/events/2026/05/16/incomplete.json".to_owned()),
        event_sha256: None,
        created_at: "2999-01-01T00:00:00Z".to_owned(),
        attempt_count: 0,
        last_error: None,
        state: outbox::OutboxState::Pending,
    };
    fs::write(
        item_dir.join("meta.toml"),
        outbox::render_meta(&meta).expect("render meta"),
    )
    .expect("write meta");

    let (success, stdout) = run_flush(&fx.config);
    assert!(!success, "incomplete event metadata is a failure");
    assert!(stdout.contains("\"failed\": 1"), "report:\n{stdout}");
    assert!(
        stdout.contains("event path/hash metadata is incomplete"),
        "report:\n{stdout}"
    );
    assert_eq!(item_result(&stdout, "incomplete"), "failed");
    assert!(!fx.store_root.join(final_note).exists());
    assert!(fx.data.join("outbox/personal/incomplete").is_dir());
}

/// Pending on unreachable store: a missing store root must leave the item
/// pending (not failed) and exit success so hook-time flush is safe.
#[test]
fn unreachable_store_leaves_item_pending() {
    // Do NOT init the store root: it stays missing/unreachable.
    let fx = fixture("unreachable");

    let final_note = "inbox/notes/2026/05/16/pending.md";
    write_note_item(
        &fx.data,
        "pending-item",
        // A known identity is required for a pending (vs unbound) item.
        Some("any-known-store-id".to_owned()),
        final_note,
        b"pending body\n",
    );

    let (success, stdout) = run_flush(&fx.config);
    assert!(success, "pending is non-fatal:\n{stdout}");
    assert!(stdout.contains("\"pending\": 1"), "report:\n{stdout}");
    assert!(stdout.contains("\"failed\": 0"), "report:\n{stdout}");
    assert_eq!(item_result(&stdout, "pending-item"), "pending");

    // Item retained unchanged for a later retry.
    assert!(fx.data.join("outbox/personal/pending-item").is_dir());
}

/// A store that comes and goes, with a second one and every local root pinned.
struct Offline {
    dir: PathBuf,
    config: PathBuf,
}

impl Offline {
    fn new(name: &str) -> Self {
        let dir = temp_dir(name);
        let config = dir.join("config.toml");
        fs::write(
            &config,
            format!(
                r#"
                default_store = "personal"
                data_dir = "{0}/data"
                state_dir = "{0}/state"
                cache_dir = "{0}/cache"

                [stores.personal]
                root = "{0}/personal"

                [stores.work]
                root = "{0}/work"

                [agents.writer]
                default_store = "personal"
                read_stores = ["personal", "work"]
                write_stores = ["personal", "work"]
                "#,
                dir.display()
            ),
        )
        .expect("write config");
        let offline = Self { dir, config };
        for store in ["personal", "work"] {
            let root = offline.root(store);
            offline.run(&[
                "stores",
                "init",
                store,
                "--root",
                root.to_str().expect("utf8"),
            ]);
        }
        offline
    }

    fn root(&self, store: &str) -> PathBuf {
        self.dir.join(store)
    }

    fn away(&self, store: &str) -> PathBuf {
        self.dir.join(format!("{store}-away"))
    }

    fn unmount(&self, store: &str) {
        fs::rename(self.root(store), self.away(store)).expect("take the store away");
    }

    fn mount(&self, store: &str) {
        fs::rename(self.away(store), self.root(store)).expect("bring the store back");
    }

    /// Run `hm` and return its stdout; any failure fails the test.
    fn run(&self, args: &[&str]) -> String {
        self.run_in("offline-session", args)
    }

    /// [`Offline::run`] in another agent session.
    fn run_in(&self, session: &str, args: &[&str]) -> String {
        let output = common::hermetic_hm()
            .env("HIVE_MEMORY_SESSION_ID", session)
            .args(["--config", self.config.to_str().expect("utf8 config")])
            .args(["--as-agent", "writer"])
            .args(args)
            .output()
            .expect("run hm");
        assert!(output.status.success(), "hm {args:?} failed: {output:?}");
        String::from_utf8(output.stdout).expect("utf8 stdout")
    }

    /// Queue one memory while `store` is away, bring it back, and return the id.
    fn queue(&self, store: &str, text: &str) -> String {
        self.run(&["refresh", "--force"]);
        self.unmount(store);
        let output = self.run(&["--store", store, "remember", "--text", text]);
        self.mount(store);
        let id = output
            .lines()
            .find_map(|line| line.strip_prefix("id: "))
            .expect("id line")
            .to_owned();
        assert!(self.item(store, &id).is_dir(), "not queued:\n{output}");
        id
    }

    fn item(&self, store: &str, id: &str) -> PathBuf {
        self.dir.join("data/outbox").join(store).join(id)
    }

    fn meta(&self, store: &str, id: &str) -> outbox::OutboxMeta {
        let contents =
            fs::read_to_string(self.item(store, id).join("meta.toml")).expect("read item metadata");
        toml::from_str(&contents).expect("parse item metadata")
    }

    /// Final note and event path of a queued item.
    fn finals(&self, store: &str, id: &str) -> [PathBuf; 2] {
        let meta = self.meta(store, id);
        [Some(meta.final_note_path), meta.final_event_path]
            .map(|path| self.root(store).join(path.expect("final path")))
    }

    /// Both payloads as they were queued, in the order of `finals`.
    fn payloads(&self, store: &str, id: &str) -> [Vec<u8>; 2] {
        ["note.md", "event.json"]
            .map(|name| fs::read(self.item(store, id).join(name)).expect("read payload"))
    }

    fn index(&self, store: &str) -> PathBuf {
        hive_memory::index::scoped_index_path(&self.dir.join("cache"), store, &self.root(store))
    }

    fn refresh_in_background(&self) -> String {
        self.run(&["--store", "personal", "refresh", "--background", "--json"])
    }
}

/// Put `bytes` where a flush would have published them.
fn put(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().expect("parent")).expect("create final directory");
    fs::write(path, bytes).expect("write final file");
}

/// The whole promise: normal agent work publishes what was written offline.
#[test]
fn hooks_publish_offline_write_after_store_returns() {
    let hm = Offline::new("hooks-publish");
    let id = hm.queue("personal", "Giraffes sleep standing up.");
    let finals = hm.finals("personal", &id);

    hm.run(&["hook", "prompt-submit", "--text", "fix the build", "--json"]);

    let deadline = Instant::now() + Duration::from_secs(20);
    while hm.item("personal", &id).exists() {
        assert!(Instant::now() < deadline, "item still queued after 20 s");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(finals.iter().all(|path| path.is_file()), "{finals:?}");
    assert!(hm.run(&["context"]).contains("Giraffes sleep standing up."));
}

/// The refresh that publishes an item also indexes it.
#[test]
fn background_refresh_indexes_what_it_published() {
    let hm = Offline::new("background-order");
    let id = hm.queue("personal", "Otters hold hands.");

    let report = hm.refresh_in_background();

    assert!(report.contains("\"flushed\": 1"), "{report}");
    assert!(report.contains("\"refreshed\": true"), "{report}");
    let index = fs::read_to_string(hm.index("personal")).expect("read index");
    assert!(index.contains(&id), "published item is not indexed");
}

/// Hooks on this machine may never select the store an item belongs to.
#[test]
fn background_refresh_of_one_store_publishes_items_of_another() {
    let hm = Offline::new("background-other-store");
    let id = hm.queue("work", "Badgers dig.");
    let finals = hm.finals("work", &id);

    let report = hm.refresh_in_background();

    assert!(report.contains("\"flushed\": 1"), "{report}");
    assert!(finals.iter().all(|path| path.is_file()), "{finals:?}");
    // No later refresh of this session would index that store.
    let index = fs::read_to_string(hm.index("work")).expect("read index");
    assert!(index.contains("Badgers dig."), "{index}");
}

/// A mistake in one store must not keep the writes of all others here.
#[test]
fn background_refresh_publishes_despite_a_broken_store() {
    let hm = Offline::new("background-broken-store");
    let id = hm.queue("work", "Badgers dig.");
    let finals = hm.finals("work", &id);
    fs::write(hm.root("personal").join("manifest.toml"), "garbage").expect("break store");

    let output = common::hermetic_hm()
        .args(["--config", hm.config.to_str().expect("utf8 config")])
        .args(["--store", "personal", "refresh", "--background"])
        .output()
        .expect("run hm");

    assert!(!output.status.success(), "{output:?}");
    assert!(finals.iter().all(|path| path.is_file()), "{output:?}");
}

/// Another session's rebuild gives up when files appear under it. Leaving the
/// index to it would hide the published memory until the next periodic refresh.
#[test]
fn background_refresh_waits_to_index_what_it_published() {
    let hm = Offline::new("background-busy-index");
    let id = hm.queue("personal", "Otters hold hands.");
    let lock = hive_memory::index::try_rebuild_lock(
        &hm.dir.join("cache"),
        "personal",
        &hm.root("personal"),
    )
    .expect("lock")
    .expect("free lock");

    std::thread::scope(|scope| {
        let refresh = scope.spawn(|| hm.refresh_in_background());
        let deadline = Instant::now() + Duration::from_secs(20);
        while hm.item("personal", &id).exists() {
            assert!(Instant::now() < deadline, "not published after 20 s");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Time for a refresh that does not wait to give up.
        std::thread::sleep(Duration::from_millis(300));
        drop(lock);
        refresh.join().expect("refresh");
    });

    let index = fs::read_to_string(hm.index("personal")).expect("read index");
    assert!(index.contains("Otters hold hands."), "{index}");
}

#[test]
fn background_refresh_keeps_item_while_store_is_away() {
    let hm = Offline::new("background-away");
    let id = hm.queue("work", "Badgers dig.");
    hm.unmount("work");

    let report = hm.refresh_in_background();

    assert!(report.contains("\"pending\": 1"), "{report}");
    assert!(report.contains("\"refreshed\": true"), "{report}");
    assert!(hm.item("work", &id).is_dir());
    assert!(!hm.root("work").exists(), "a store folder was made up");
}

/// An item nobody can publish must cost neither the index nor the exit status.
#[test]
fn background_refresh_indexes_despite_a_conflicting_item() {
    let hm = Offline::new("background-conflict");
    let id = hm.queue("personal", "Otters hold hands.");
    let [note, _] = hm.finals("personal", &id);
    put(&note, b"something else entirely");

    let report = hm.refresh_in_background();

    assert!(report.contains("\"failed\": 1"), "{report}");
    assert!(report.contains("\"indexes\": 1"), "{report}");
    assert!(hm.item("personal", &id).is_dir());
    assert_eq!(
        fs::read(&note).expect("read note"),
        b"something else entirely"
    );
}

#[test]
fn background_refresh_indexes_despite_an_unreadable_outbox() {
    let hm = Offline::new("background-bad-outbox");
    put(&hm.dir.join("data/outbox"), b"not a directory");

    let report = hm.refresh_in_background();

    assert!(report.contains("\"refreshed\": true"), "{report}");
}

/// The store identity is unknown, so only a person may decide where it goes.
#[test]
fn background_refresh_leaves_unbound_item() {
    let hm = Offline::new("background-unbound");
    let id = hm.queue("personal", "Otters hold hands.");
    let mut meta = hm.meta("personal", &id);
    meta.state = outbox::OutboxState::Unbound;
    fs::write(
        hm.item("personal", &id).join("meta.toml"),
        outbox::render_meta(&meta).expect("render meta"),
    )
    .expect("write meta");

    let report = hm.refresh_in_background();

    assert!(report.contains("\"unbound\": 1"), "{report}");
    assert!(report.contains("\"flushed\": 0"), "{report}");
    assert!(hm.item("personal", &id).is_dir());
}

/// Killed while copying into the final file: the start of a payload is there.
#[test]
fn flush_completes_a_half_copied_payload() {
    for (which, name) in ["note", "event"].iter().enumerate() {
        for part in ["empty", "half", "almost"] {
            let hm = Offline::new(&format!("half-{name}-{part}"));
            let id = hm.queue("personal", "Otters hold hands.");
            let finals = hm.finals("personal", &id);
            let payloads = hm.payloads("personal", &id);
            let length = match part {
                "empty" => 0,
                "half" => payloads[which].len() / 2,
                _ => payloads[which].len() - 1,
            };
            if which == 1 {
                put(&finals[0], &payloads[0]);
            }
            put(&finals[which], &payloads[which][..length]);

            let report = hm.run(&["flush"]);

            assert!(report.contains("flushed=1"), "{name} {part}: {report}");
            for (path, payload) in finals.iter().zip(&payloads) {
                assert_eq!(
                    &fs::read(path).expect("read final"),
                    payload,
                    "{name} {part}"
                );
            }
            assert!(!hm.item("personal", &id).exists(), "{name} {part}");
        }
    }
}

/// Killed while removing the item: both payloads are published already.
#[test]
fn flush_finishes_a_half_removed_item() {
    for removed in [
        &["note.md"][..],
        &["note.md", "event.json"],
        &["note.md", "event.json", "meta.toml"],
    ] {
        let hm = Offline::new(&format!("half-removed-{}", removed.len()));
        let id = hm.queue("personal", "Otters hold hands.");
        let finals = hm.finals("personal", &id);
        let payloads = hm.payloads("personal", &id);
        for (path, payload) in finals.iter().zip(&payloads) {
            put(path, payload);
        }
        let item = hm.item("personal", &id);
        for name in removed {
            fs::remove_file(item.join(name)).expect("remove payload");
        }
        // An empty item directory is a leftover only after a while.
        let earlier = SystemTime::now() - Duration::from_secs(120);
        fs::File::open(&item)
            .and_then(|dir| dir.set_times(fs::FileTimes::new().set_modified(earlier)))
            .expect("age the item directory");

        hm.run(&["flush"]);

        assert!(!hm.item("personal", &id).exists(), "{removed:?}");
        for (path, payload) in finals.iter().zip(&payloads) {
            assert_eq!(&fs::read(path).expect("read final"), payload, "{removed:?}");
        }
    }
}

/// A payload that is gone without having been published is a real loss.
#[test]
fn flush_reports_a_missing_payload_that_was_never_published() {
    let hm = Offline::new("missing-payload");
    let id = hm.queue("personal", "Otters hold hands.");
    fs::remove_file(hm.item("personal", &id).join("note.md")).expect("remove payload");

    let (success, stdout) = run_flush(&hm.config);

    assert!(!success, "{stdout}");
    assert_eq!(item_result(&stdout, &id), "failed");
    assert!(hm.item("personal", &id).join("event.json").is_file());
}

/// Killed before the removal, then retagged: the store's version is the newer.
#[test]
fn flush_keeps_a_record_rewritten_after_it_was_published() {
    let hm = Offline::new("retagged");
    let id = hm.queue("personal", "Otters hold hands.");
    let finals = hm.finals("personal", &id);
    let payloads = hm.payloads("personal", &id);
    for (path, payload) in finals.iter().zip(&payloads) {
        put(path, payload);
    }
    hm.run(&["retag", &id, "--kind", "preference"]);
    let retagged = finals
        .clone()
        .map(|path| fs::read(path).expect("read final"));
    assert!(retagged.iter().zip(&payloads).all(|(new, old)| new != old));

    hm.run(&["flush"]);

    assert!(!hm.item("personal", &id).exists());
    assert_eq!(
        finals.map(|path| fs::read(path).expect("read final")),
        retagged
    );
}

/// Whoever deleted the end of a published note must not get it back.
#[test]
fn flush_does_not_undo_a_deletion_at_the_end() {
    let hm = Offline::new("shortened");
    let id = hm.queue("personal", "Otters hold hands.\n\nBadgers dig.");
    let [note, _] = hm.finals("personal", &id);
    let [payload, _] = hm.payloads("personal", &id);
    let payload = String::from_utf8(payload).expect("utf8 note");
    let shortened = &payload[..payload.find("Badgers").expect("second paragraph")];
    put(&note, shortened.as_bytes());

    let (success, stdout) = run_flush(&hm.config);

    assert!(!success, "{stdout}");
    assert_eq!(item_result(&stdout, &id), "failed");
    assert_eq!(fs::read_to_string(&note).expect("read note"), shortened);
}

/// The lock is a safeguard; without it, a flush still has to publish.
#[test]
fn flush_works_without_a_writable_state_directory() {
    let hm = Offline::new("no-lock-directory");
    let id = hm.queue("personal", "Otters hold hands.");
    let finals = hm.finals("personal", &id);
    let locks = hm.dir.join("state/locks/outbox-flush");
    let _ = fs::remove_dir_all(&locks);
    put(&locks, b"no directory");

    let report = hm.run(&["flush"]);

    assert!(report.contains("flushed=1"), "{report}");
    assert!(finals.iter().all(|path| path.is_file()), "{finals:?}");
}

/// Whatever keeps a payload out of the store, the queued copy must stay.
#[test]
fn flush_keeps_item_when_a_payload_cannot_be_written() {
    for tree in ["inbox/notes", "inbox/events"] {
        let hm = Offline::new("unwritable");
        let id = hm.queue("personal", "Otters hold hands.");
        let payloads = hm.payloads("personal", &id);
        let blocked = hm.root("personal").join(tree);
        fs::remove_dir_all(&blocked).expect("remove tree");
        // A dead link reads as "nothing there", and nothing can be made below it.
        std::os::unix::fs::symlink("nowhere", &blocked).expect("block tree");

        let (success, stdout) = run_flush(&hm.config);

        assert!(!success, "{tree}: {stdout}");
        assert_eq!(item_result(&stdout, &id), "failed", "{tree}");
        assert_eq!(hm.payloads("personal", &id), payloads, "{tree}");
    }
}

/// Put a pipe in place of a file: who reads it waits for a writer.
fn replace_by_pipe(path: &Path) {
    fs::remove_file(path).expect("remove file");
    let made = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("run mkfifo");
    assert!(made.success());
}

/// Open a pipe for writing if somebody reads it right now.
fn try_open_read_pipe(path: &Path) -> Option<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    // Without a reader this fails at once instead of waiting for ever.
    fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()
}

/// Open a pipe for writing once somebody reads it, or `None` after 20 s.
fn open_read_pipe(path: &Path) -> Option<fs::File> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Some(pipe) = try_open_read_pipe(path) {
            return Some(pipe);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

/// A directory that a writer is about to fill looks like a leftover.
#[test]
fn flush_leaves_a_new_empty_item_alone() {
    let hm = Offline::new("new-empty-item");
    let item = hm.item("personal", "being-written");
    fs::create_dir_all(&item).expect("create item directory");

    hm.run(&["flush"]);

    assert!(item.is_dir());
}

/// The mount of another store hangs, and an item waits for it: this session's
/// memories must still reach the index, one after the other.
#[test]
fn background_refresh_is_not_held_up_by_a_hanging_other_store() {
    for (session, texts) in [
        // This session wrote to both stores, so one refresh serves both. It
        // hangs after its first memory, as it did before it published items.
        ("offline-session", &["Otters hold hands."][..]),
        (
            "other-session",
            &["Otters hold hands.", "Giraffes sleep standing up."],
        ),
    ] {
        index_beside_a_hanging_store(session, texts);
    }
}

/// The store of the session comes first, wherever the other one is configured.
#[test]
fn background_refresh_publishes_its_own_store_first() {
    let hm = Offline::new("own-store-first");
    let other = hm.queue("personal", "Otters hold hands.");
    // Queueing publishes what it can; the first item must outlast the second.
    hm.unmount("personal");
    let own = hm.queue("work", "Badgers dig.");
    hm.mount("personal");
    let manifest = hm.root("personal").join("manifest.toml");
    replace_by_pipe(&manifest);

    std::thread::scope(|scope| {
        let refresh = scope.spawn(|| hm.run(&["--store", "work", "refresh", "--background"]));
        let deadline = Instant::now() + Duration::from_secs(20);
        while hm.item("work", &own).exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let published = !hm.item("work", &own).exists();
        // Every read of the empty manifest ends, and with them, the refresh.
        while !refresh.is_finished() {
            drop(try_open_read_pipe(&manifest));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(published, "waited for the other store");
    });
    assert!(hm.item("personal", &other).exists());
}

fn index_beside_a_hanging_store(session: &str, texts: &[&str]) {
    let hm = Offline::new("other-store-hangs");
    hm.queue("work", "Badgers dig.");
    let manifest = hm.root("work").join("manifest.toml");
    replace_by_pipe(&manifest);
    let index = hm.index("personal");

    for text in texts {
        hm.run_in(
            session,
            &["--store", "personal", "remember", "--text", text],
        );
        hm.run_in(
            session,
            &["hook", "tool-complete", "--status", "0", "--json"],
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        while !fs::read_to_string(&index).is_ok_and(|index| index.contains(text)) {
            assert!(
                Instant::now() < deadline,
                "{session}: not indexed after 20 s: {text}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    // Let the waiting process read an empty manifest, and with it, end.
    drop(open_read_pipe(&manifest).expect("no refresh tried the other store"));
}

/// The store vanishes after the identity check: the writes then build a plain
/// folder on local disk, and the queued copy is the only real one.
#[test]
fn flush_keeps_item_when_the_store_goes_away_meanwhile() {
    let hm = Offline::new("gone-meanwhile");
    let id = hm.queue("personal", "Otters hold hands.");
    let [note, _] = hm.finals("personal", &id);
    let source = hm.item("personal", &id).join("note.md");
    let payload = fs::read(&source).expect("read payload");
    // A pipe stops the flush at its first read, which follows the check.
    replace_by_pipe(&source);

    let config = hm.config.clone();
    let flush = std::thread::spawn(move || run_flush(&config));
    let mut pipe = open_read_pipe(&source).expect("the flush never read its payload");
    hm.unmount("personal");
    std::io::Write::write_all(&mut pipe, &payload).expect("feed payload");
    drop(pipe);
    let (success, stdout) = flush.join().expect("flush thread");

    assert!(success, "{stdout}");
    assert_eq!(item_result(&stdout, &id), "pending");
    fs::remove_file(&source).expect("remove pipe");
    fs::write(&source, &payload).expect("restore payload");
    fs::remove_dir_all(hm.root("personal")).expect("remove made-up folder");
    hm.mount("personal");
    assert!(!note.exists());
    hm.run(&["flush"]);
    assert_eq!(fs::read(&note).expect("read note"), payload);
}

/// A full disk must not look like a stored memory.
#[test]
fn remember_fails_when_the_note_cannot_be_written() {
    let hm = Offline::new("full-disk");
    let program = common::hermetic_hm_process().get_program().to_owned();
    // A file size limit of zero fails every write, as a full disk does.
    let output = common::hermetic_hm_process_at(Path::new("sh"))
        .args(["-c", "trap '' XFSZ; ulimit -f 0; exec \"$@\"", "sh"])
        .arg(program)
        .args(["--config", hm.config.to_str().expect("utf8 config")])
        .args(["remember", "--text", "Otters hold hands."])
        .output()
        .expect("run hm");

    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
}

/// Only the item's own record may stand in for it, not any valid note.
#[test]
fn flush_refuses_another_record_at_the_final_path() {
    let hm = Offline::new("another-record");
    let id = hm.queue("personal", "Otters hold hands.");
    let [note, _] = hm.finals("personal", &id);
    let [payload, _] = hm.payloads("personal", &id);
    let other = String::from_utf8(payload)
        .expect("utf8 note")
        .replace(&id, "another-id")
        .replace("Otters", "Badgers");
    put(&note, other.as_bytes());

    let (success, stdout) = run_flush(&hm.config);

    assert!(!success, "{stdout}");
    assert_eq!(item_result(&stdout, &id), "failed");
    assert!(hm.item("personal", &id).is_dir());
    assert_eq!(fs::read(&note).expect("read note"), other.as_bytes());
}
