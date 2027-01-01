//! What is known locally about index refreshes that did not finish.
//!
//! Nobody reads the exit status or the output of a detached refresh, so one
//! that fails, or is stopped half way, leaves no other trace. The command layer
//! notes a refresh here once it holds the index lock and before it touches the
//! store, and removes the note when the index is up to date. A note that stays
//! while nobody holds the lock is a refresh that did not get there, whatever
//! ended it. `hm doctor` reports it.
//!
//! The note lies in the state directory and is advisory: losing it loses a
//! diagnosis, never a memory.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::write::{self, AtomicWriteOptions};

/// Folder below the state directory that holds refresh stamps.
pub const REFRESH_DIR: &str = "background-refresh";

/// A refresh that has not brought the index up to date yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnfinishedRefresh {
    /// When the first refresh since the last complete one started (RFC3339).
    pub since: String,
    /// Refreshes since the last complete one.
    pub attempts: u32,
    /// Why the latest refresh did not finish. Absent while it runs, and after
    /// it was stopped from outside or by its own time limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One noted refresh. Dropping it without a verdict leaves the note as that of
/// a refresh that was stopped.
#[derive(Debug)]
pub struct Attempt<'a> {
    state_dir: &'a Path,
    store_key: &'a str,
    options: AtomicWriteOptions,
    earlier: Option<UnfinishedRefresh>,
    note: UnfinishedRefresh,
}

/// Note that a refresh of this index begins. The caller holds the index lock.
pub fn start<'a>(
    state_dir: &'a Path,
    store_key: &'a str,
    options: AtomicWriteOptions,
) -> Attempt<'a> {
    let earlier = load(state_dir, store_key);
    let (since, attempts) = earlier.as_ref().map_or_else(
        || (now(), 1),
        |earlier| (earlier.since.clone(), earlier.attempts.saturating_add(1)),
    );
    let note = UnfinishedRefresh {
        since,
        attempts,
        reason: None,
    };
    save(state_dir, store_key, &note, &options);
    Attempt {
        state_dir,
        store_key,
        options,
        earlier,
        note,
    }
}

impl Attempt<'_> {
    /// The index is up to date.
    pub fn finish(self) {
        finish(self.state_dir, self.store_key);
    }

    /// The refresh ended without bringing the index up to date.
    pub fn fail(mut self, reason: &str) {
        self.note.reason = Some(reason.to_owned());
        save(self.state_dir, self.store_key, &self.note, &self.options);
    }

    /// There was nothing to try: leave what was known before.
    pub fn withdraw(self) {
        match &self.earlier {
            Some(earlier) => save(self.state_dir, self.store_key, earlier, &self.options),
            None => finish(self.state_dir, self.store_key),
        }
    }
}

/// Forget earlier refreshes: the index is up to date.
pub fn finish(state_dir: &Path, store_key: &str) {
    let path = note_path(state_dir, store_key);
    // Nearly always there is none, and a read-only folder refuses the removal
    // even then.
    if !path.exists() {
        return;
    }
    if let Err(err) = fs::remove_file(&path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("warning: {}: {err}", path.display());
    }
}

/// Path of the stamp whose time says when a refresh last found the index up to
/// date or brought it there.
pub fn success_stamp(state_dir: &Path, store_key: &str) -> PathBuf {
    state_dir
        .join(REFRESH_DIR)
        .join(format!("{store_key}.last-success"))
}

/// The refresh that did not finish, if the last one did not. An unreadable note
/// counts as none.
pub fn load(state_dir: &Path, store_key: &str) -> Option<UnfinishedRefresh> {
    let contents = fs::read(note_path(state_dir, store_key)).ok()?;
    serde_json::from_slice(&contents).ok()
}

fn note_path(state_dir: &Path, store_key: &str) -> PathBuf {
    state_dir
        .join(REFRESH_DIR)
        .join(format!("{store_key}.unfinished.json"))
}

fn save(state_dir: &Path, store_key: &str, note: &UnfinishedRefresh, options: &AtomicWriteOptions) {
    let path = note_path(state_dir, store_key);
    let contents = match serde_json::to_vec(note) {
        Ok(contents) => contents,
        Err(err) => {
            eprintln!("warning: refresh note skipped: {err}");
            return;
        }
    };
    // The refresh matters more than its note, so a full disk only warns.
    if let Err(err) = write::write_atomic(&path, &contents, options) {
        eprintln!("warning: refresh note skipped: {err}");
    }
}

fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "unknown".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;

    const KEY: &str = "personal-0123";

    fn options() -> AtomicWriteOptions {
        AtomicWriteOptions::default()
    }

    #[test]
    fn a_refresh_that_finishes_leaves_nothing() {
        let dir = temp_dir("refresh-state-finish");
        let attempt = start(&dir, KEY, options());
        assert!(load(&dir, KEY).is_some());
        attempt.finish();
        assert_eq!(load(&dir, KEY), None);
        // A second time is no error.
        finish(&dir, KEY);
    }

    #[test]
    fn a_refresh_without_a_verdict_stays_noted() {
        let dir = temp_dir("refresh-state-stopped");
        drop(start(&dir, KEY, options()));
        let note = load(&dir, KEY).expect("note");
        assert_eq!((note.attempts, note.reason), (1, None));
    }

    #[test]
    fn attempts_add_up_and_the_first_start_stays() {
        let dir = temp_dir("refresh-state-attempts");
        start(&dir, KEY, options()).fail("the store went away");
        let first = load(&dir, KEY).expect("note");
        assert_eq!(first.reason.as_deref(), Some("the store went away"));
        drop(start(&dir, KEY, options()));
        let second = load(&dir, KEY).expect("note");
        assert_eq!(second.attempts, 2);
        assert_eq!(second.since, first.since);
        assert_eq!(second.reason, None, "the new one may still succeed");
    }

    #[test]
    fn a_withdrawn_attempt_changes_nothing() {
        let dir = temp_dir("refresh-state-withdraw");
        start(&dir, KEY, options()).withdraw();
        assert_eq!(load(&dir, KEY), None);
        start(&dir, KEY, options()).fail("the store went away");
        let before = load(&dir, KEY);
        start(&dir, KEY, options()).withdraw();
        assert_eq!(load(&dir, KEY), before);
    }

    #[test]
    fn stores_do_not_share_a_note() {
        let dir = temp_dir("refresh-state-stores");
        drop(start(&dir, KEY, options()));
        assert_eq!(load(&dir, "work-4567"), None);
        finish(&dir, "work-4567");
        assert!(load(&dir, KEY).is_some());
    }

    #[test]
    fn a_damaged_note_is_no_note() {
        let dir = temp_dir("refresh-state-damaged");
        drop(start(&dir, KEY, options()));
        fs::write(note_path(&dir, KEY), b"{\"since\":").expect("damage note");
        assert_eq!(load(&dir, KEY), None);
        drop(start(&dir, KEY, options()));
        assert_eq!(load(&dir, KEY).expect("note").attempts, 1);
    }
}
