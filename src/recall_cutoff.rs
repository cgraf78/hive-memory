//! Trial of a relevance cutoff for memories delivered at a prompt.
//!
//! Prompt recall qualifies a memory by the few subject words of a prompt, so an
//! incidental word can bring in an unrelated memory. A cutoff that compares the
//! whole prompt with the whole memory may tell the two apart. This module
//! computes such a cutoff and writes down what it would keep and drop, so that
//! it can be judged on real deliveries before it decides anything.
//!
//! Boundaries:
//! - It never changes a delivery. The caller runs it after the hook's answer
//!   was written, and no result of it flows back.
//! - The log holds memory ids, scores, and the agent's name. It never holds
//!   text of a prompt or of a memory, nor a word of either.
//! - The score comes from the rebuildable BM25 index. Without that index there
//!   is nothing to compute and nothing is written.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::retrieval::{RetrievalError, SearchIndex, WordFrequencies};

/// Lowest score that keeps a memory of the project the agent works in.
const SAME_PROJECT_CUTOFF: f64 = 0.07;
/// Lowest score that keeps any other memory.
///
/// Both limits come from one judged sample of deliveries. The log keeps the
/// raw score and the project match, so other limits can be tried on it.
const CUTOFF: f64 = 0.10;

/// How much of a prompt counts. Pasted text beyond it did not improve the
/// separation in the sample and would only cost time.
const PROMPT_CHARS: usize = 2_500;
/// Shorter words are rarely a subject, and splitting code yields many of them.
const MIN_WORD_CHARS: usize = 3;

/// Log folder below the state directory.
const LOG_DIR: &str = "recall-cutoff";
/// A day's log stops growing here; later deliveries of the day are not logged.
const MAX_DAY_BYTES: u64 = 1024 * 1024;

/// Which selection delivered a memory at a prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Selection {
    /// Prompt recall: the memory matched the prompt's subject.
    Recall,
    /// The session's context, sent because project, store, or epoch changed.
    Context,
}

/// One memory that the hook delivered whole.
#[derive(Debug, Clone)]
pub struct Delivered {
    /// Memory id.
    pub id: String,
    /// Owning project identity, when the memory has one.
    pub project_id: Option<String>,
    /// Text the agent received.
    pub body: String,
    /// Selection it came from.
    pub selection: Selection,
}

/// What the cutoff says about one delivered memory.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Verdict {
    /// Memory id.
    pub id: String,
    /// Selection it came from.
    pub selection: Selection,
    /// Similarity of prompt and memory, from 0 to 1.
    pub score: f64,
    /// Whether the memory belongs to the project the agent works in.
    pub same_project: bool,
    /// Whether the cutoff would have delivered it.
    pub keep: bool,
}

/// One log line: the verdicts for one answer of the hook.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Record {
    /// RFC3339 time in UTC.
    pub at: String,
    /// Agent the memories went to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Time the scoring took.
    pub elapsed_us: u128,
    /// The time limit ended the scoring; `memories` is empty then.
    pub timed_out: bool,
    /// One verdict per delivered memory, in delivery order.
    pub memories: Vec<Verdict>,
}

/// Judge the memories of one delivery.
///
/// Returns `None` when there is nothing to judge: no memory was delivered or
/// no usable index exists at `index_dir`. Scoring gives up after `limit`.
pub fn judge(
    index_dir: &Path,
    agent: Option<String>,
    prompt: &str,
    project_id: Option<&str>,
    delivered: &[Delivered],
    limit: Duration,
) -> Result<Option<Record>, RetrievalError> {
    let started = Instant::now();
    if delivered.is_empty() {
        return Ok(None);
    }
    let Some(index) = SearchIndex::open_existing_in_dir(index_dir)? else {
        return Ok(None);
    };
    let verdicts = verdicts(
        &mut index.word_frequencies()?,
        prompt,
        project_id,
        delivered,
        started + limit,
    )?;
    Ok(Some(Record {
        at: OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .unwrap_or_default(),
        agent,
        elapsed_us: started.elapsed().as_micros(),
        timed_out: verdicts.is_none(),
        memories: verdicts.unwrap_or_default(),
    }))
}

/// Verdicts for `delivered`, or `None` once `deadline` has passed.
fn verdicts(
    frequencies: &mut WordFrequencies,
    prompt: &str,
    project_id: Option<&str>,
    delivered: &[Delivered],
    deadline: Instant,
) -> Result<Option<Vec<Verdict>>, RetrievalError> {
    let prompt_end = prompt
        .char_indices()
        .nth(PROMPT_CHARS)
        .map_or(prompt.len(), |(end, _)| end);
    let prompt_words = words(frequencies, &prompt[..prompt_end]);
    let Some(prompt_weight) = weight(frequencies, prompt_words.iter(), deadline)? else {
        return Ok(None);
    };
    let mut verdicts = Vec::with_capacity(delivered.len());
    for memory in delivered {
        let memory_words = words(frequencies, &memory.body);
        let Some(memory_weight) = weight(frequencies, memory_words.iter(), deadline)? else {
            return Ok(None);
        };
        let shared = prompt_words.intersection(&memory_words);
        let Some(shared_weight) = weight(frequencies, shared, deadline)? else {
            return Ok(None);
        };
        // Cosine of two sets whose words weigh more the rarer they are. A long
        // memory shares some words with any prompt; its length counts against it.
        let norm = (prompt_weight * memory_weight).sqrt();
        let score = if norm > 0.0 {
            shared_weight / norm
        } else {
            0.0
        };
        let same_project = project_id.is_some() && memory.project_id.as_deref() == project_id;
        verdicts.push(Verdict {
            id: memory.id.clone(),
            selection: memory.selection,
            // Four digits are far finer than the limits and keep the line short.
            score: (score * 10_000.0).round() / 10_000.0,
            same_project,
            keep: score >= cutoff(same_project),
        });
    }
    Ok(Some(verdicts))
}

fn cutoff(same_project: bool) -> f64 {
    if same_project {
        SAME_PROJECT_CUTOFF
    } else {
        CUTOFF
    }
}

/// Distinct words of `text`, split the way the index splits a memory.
fn words(frequencies: &mut WordFrequencies, text: &str) -> BTreeSet<String> {
    let mut words = frequencies.words(text);
    words.retain(|word| word.chars().count() >= MIN_WORD_CHARS);
    words
}

/// Summed rarity of `words`, or `None` once `deadline` has passed.
///
/// A word that no indexed memory holds says nothing about how rare it is. It
/// counts nowhere, which also keeps a memory newer than the index comparable.
fn weight<'a>(
    frequencies: &mut WordFrequencies,
    words: impl Iterator<Item = &'a String>,
    deadline: Instant,
) -> Result<Option<f64>, RetrievalError> {
    let mut sum = 0.0;
    for word in words {
        if Instant::now() >= deadline {
            return Ok(None);
        }
        let holding = frequencies.memories_with(word)?;
        if holding > 0 {
            sum += (frequencies.memories() as f64 / holding as f64).ln();
        }
    }
    Ok(Some(sum))
}

/// Append `record` to the log of the current day (UTC).
///
/// Concurrent sessions share the file. Each line goes out in one append, so
/// lines never mix. A full day log is left as it is.
pub fn append(state_dir: &Path, record: &Record) -> io::Result<()> {
    append_to(&day_path(state_dir, OffsetDateTime::now_utc()), record)
}

fn day_path(state_dir: &Path, now: OffsetDateTime) -> PathBuf {
    state_dir
        .join(LOG_DIR)
        .join(format!("{}.jsonl", now.date()))
}

fn append_to(path: &Path, record: &Record) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    if let Some(dir) = path.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let mut file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    if file.metadata()?.len() + line.len() as u64 > MAX_DAY_BYTES {
        return Ok(());
    }
    file.write_all(&line)
}

/// Remove day logs last written more than `retention` ago.
///
/// Runs whether or not the log is switched on, so switching it off also lets
/// the existing files expire. Returns how many files were removed.
pub fn prune(state_dir: &Path, retention: Duration) -> io::Result<usize> {
    let entries = match fs::read_dir(state_dir.join(LOG_DIR)) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let now = SystemTime::now();
    let mut removed = 0;
    for entry in entries {
        let path = entry?.path();
        let expired = path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
            && fs::symlink_metadata(&path).is_ok_and(|metadata| {
                metadata.is_file()
                    && metadata
                        .modified()
                        .ok()
                        .and_then(|modified| now.duration_since(modified).ok())
                        .is_some_and(|age| age > retention)
            });
        if !expired {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => removed += 1,
            // Another refresh was faster.
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retrieval::SearchDocument;
    use crate::test_support::temp_dir;
    use std::os::unix::fs::PermissionsExt;

    const LAUNCH: &str = "The rocket launch needs a signed checklist";
    const GARDEN: &str = "The garden needs water";

    fn index(dir: &Path, bodies: &[&str]) {
        let documents = bodies
            .iter()
            .enumerate()
            .map(|(number, body)| SearchDocument {
                id: number.to_string(),
                subject: None,
                tags: Vec::new(),
                body: (*body).to_owned(),
            })
            .collect::<Vec<_>>();
        SearchIndex::open_or_create_in_dir(dir)
            .and_then(|index| index.rebuild(&documents))
            .expect("build index");
    }

    fn memory(id: &str, project_id: Option<&str>, body: &str) -> Delivered {
        Delivered {
            id: id.to_owned(),
            project_id: project_id.map(str::to_owned),
            body: body.to_owned(),
            selection: Selection::Recall,
        }
    }

    /// Enough time for any machine, so that only the limit's own test meets it.
    const AMPLE: Duration = Duration::from_secs(60);

    fn verdicts_of(dir: &Path, prompt: &str, delivered: &[Delivered]) -> Vec<Verdict> {
        let record = judge(dir, None, prompt, Some("repo-a"), delivered, AMPLE)
            .expect("judge")
            .expect("record");
        assert!(!record.timed_out);
        record.memories
    }

    fn record(memories: Vec<Verdict>) -> Record {
        Record {
            at: "2030-01-02T03:04:05Z".to_owned(),
            agent: Some("codex".to_owned()),
            elapsed_us: 7,
            timed_out: false,
            memories,
        }
    }

    #[test]
    fn score_is_the_cosine_of_rarity_weighted_words() {
        let dir = temp_dir("cutoff-score");
        index(
            &dir,
            &["alpha beta", "alpha gamma", "alpha delta", "omega delta"],
        );
        // Of four memories: alpha in three, beta and gamma in one, delta in two.
        let (alpha, beta, gamma) = ((4.0f64 / 3.0).ln(), 4.0f64.ln(), 4.0f64.ln());
        let expected = alpha / ((alpha + gamma) * (alpha + beta)).sqrt();

        let verdicts = verdicts_of(
            &dir,
            "Alpha, gamma!",
            &[memory("m", None, "beta alpha beta")],
        );

        assert!(
            (verdicts[0].score - expected).abs() < 0.0001,
            "{verdicts:?}"
        );
    }

    #[test]
    fn keeps_the_related_memory_and_drops_the_unrelated_one() {
        let dir = temp_dir("cutoff-related");
        index(&dir, &[LAUNCH, GARDEN, "The parser reads one line"]);

        let verdicts = verdicts_of(
            &dir,
            "Who signed the rocket checklist?",
            &[
                memory("launch", None, LAUNCH),
                memory("garden", None, GARDEN),
            ],
        );

        assert_eq!(
            verdicts
                .iter()
                .map(|verdict| (verdict.id.as_str(), verdict.keep))
                .collect::<Vec<_>>(),
            [("launch", true), ("garden", false)]
        );
    }

    #[test]
    fn the_project_in_work_gets_the_lower_limit() {
        // One shared word among sixteen others of the same rarity on each side
        // scores 1/17 = 0.06; twelve others give 1/13 = 0.08.
        let dir = temp_dir("cutoff-project");
        let side = |prefix: char, count: u32| {
            (0..count)
                .map(|number| format!("{prefix}word{number}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let prompt = format!("shared {}", side('p', 12));
        let near = format!("shared {}", side('m', 12));
        let far = format!("shared {}", side('n', 24));
        // Every word but `shared` occurs once, and `shared` as often as they do.
        index(&dir, &[&prompt, &side('m', 12), &side('n', 24)]);

        let verdicts = verdicts_of(
            &dir,
            &prompt,
            &[
                memory("near-here", Some("repo-a"), &near),
                memory("near-other", Some("repo-b"), &near),
                memory("near-global", None, &near),
                memory("far-here", Some("repo-a"), &far),
            ],
        );

        assert_eq!(
            verdicts
                .iter()
                .map(|verdict| (verdict.id.as_str(), verdict.same_project, verdict.keep))
                .collect::<Vec<_>>(),
            [
                ("near-here", true, true),
                ("near-other", false, false),
                ("near-global", false, false),
                ("far-here", true, false),
            ]
        );
    }

    #[test]
    fn a_memory_without_project_is_not_of_an_unknown_project() {
        let dir = temp_dir("cutoff-no-project");
        index(&dir, &[LAUNCH, GARDEN]);

        let record = judge(
            &dir,
            None,
            "rocket",
            None,
            &[memory("m", None, LAUNCH)],
            AMPLE,
        )
        .expect("judge")
        .expect("record");

        assert!(!record.memories[0].same_project);
    }

    #[test]
    fn words_that_say_nothing_score_zero() {
        let dir = temp_dir("cutoff-zero");
        index(&dir, &["common words", "common phrase"]);

        for (prompt, body) in [
            ("", "common words"),
            ("...", "common words"),
            ("common words", ""),
            // In every memory, so without any weight.
            ("common", "common"),
            // Unknown to the index, on one side and on both.
            ("neologism", "common words"),
            ("neologism", "neologism"),
            // Too short to be a subject.
            ("ab", "ab"),
        ] {
            let verdicts = verdicts_of(&dir, prompt, &[memory("m", None, body)]);
            assert_eq!(
                (verdicts[0].score, verdicts[0].keep),
                (0.0, false),
                "{prompt:?} and {body:?}"
            );
        }
    }

    #[test]
    fn only_the_start_of_a_long_prompt_counts() {
        let dir = temp_dir("cutoff-long-prompt");
        index(&dir, &[LAUNCH, GARDEN, "The parser reads one line"]);
        // Two bytes each: a limit in bytes would cut inside a character.
        let filler = "é ".repeat(PROMPT_CHARS / 2);
        let launch = [memory("m", None, LAUNCH)];

        let before = verdicts_of(&dir, &format!("rocket {filler}"), &launch);
        let beyond = verdicts_of(&dir, &format!("{filler}rocket"), &launch);

        assert!(before[0].keep, "{before:?}");
        assert_eq!(beyond[0].score, 0.0, "{beyond:?}");
    }

    #[test]
    fn scoring_gives_up_at_the_limit_and_says_so() {
        let dir = temp_dir("cutoff-limit");
        index(&dir, &[LAUNCH, GARDEN]);
        let launch = [memory("m", None, LAUNCH)];

        let record = judge(&dir, None, "rocket", None, &launch, Duration::ZERO)
            .expect("judge")
            .expect("record");

        assert!(record.timed_out);
        assert_eq!(record.memories, []);
    }

    #[test]
    fn nothing_to_judge_gives_no_record() {
        let dir = temp_dir("cutoff-nothing");
        let missing = dir.join("never-built");
        let launch = [memory("m", None, LAUNCH)];
        assert_eq!(
            judge(&missing, None, "rocket", None, &launch, AMPLE),
            Ok(None)
        );
        assert!(!missing.exists());

        index(&dir, &[LAUNCH]);
        assert_eq!(judge(&dir, None, "rocket", None, &[], AMPLE), Ok(None));
    }

    #[test]
    fn log_is_private_and_has_one_line_per_delivery() {
        let state = temp_dir("cutoff-log");
        let now = OffsetDateTime::from_unix_timestamp(1_893_553_445).expect("time");
        let path = day_path(&state, now);
        assert_eq!(path, state.join("recall-cutoff/2030-01-02.jsonl"));
        let verdict = Verdict {
            id: "m".to_owned(),
            selection: Selection::Context,
            score: 0.1234,
            same_project: true,
            keep: true,
        };

        append_to(&path, &record(vec![verdict])).expect("append");
        append_to(&path, &record(Vec::new())).expect("append again");

        let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode();
        assert_eq!(mode(&path) & 0o777, 0o600);
        assert_eq!(mode(path.parent().expect("folder")) & 0o777, 0o700);
        assert_eq!(
            fs::read_to_string(&path).expect("log"),
            concat!(
                r#"{"at":"2030-01-02T03:04:05Z","agent":"codex","elapsed_us":7,"timed_out":false,"#,
                r#""memories":[{"id":"m","selection":"context","score":0.1234,"#,
                r#""same_project":true,"keep":true}]}"#,
                "\n",
                r#"{"at":"2030-01-02T03:04:05Z","agent":"codex","elapsed_us":7,"timed_out":false,"#,
                r#""memories":[]}"#,
                "\n",
            )
        );
    }

    #[test]
    fn a_full_day_log_stops_growing() {
        let path = temp_dir("cutoff-full").join("day.jsonl");
        let full = vec![b'x'; usize::try_from(MAX_DAY_BYTES).expect("size") - 10];
        fs::write(&path, &full).expect("full log");

        append_to(&path, &record(Vec::new())).expect("append");

        assert_eq!(fs::metadata(&path).expect("metadata").len(), 1_048_566);
    }

    #[test]
    fn concurrent_sessions_do_not_mix_their_lines() {
        let path = temp_dir("cutoff-concurrent").join("day.jsonl");
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..50 {
                        append_to(&path, &record(Vec::new())).expect("append");
                    }
                });
            }
        });

        let log = fs::read_to_string(&path).expect("log");
        assert_eq!(log.lines().count(), 400);
        for line in log.lines() {
            serde_json::from_str::<serde_json::Value>(line).expect("one whole record");
        }
    }

    #[test]
    fn prune_removes_only_expired_day_logs() {
        let state = temp_dir("cutoff-prune");
        let day = Duration::from_secs(24 * 60 * 60);
        assert_eq!(prune(&state, 30 * day).expect("no log yet"), 0);
        let dir = state.join(LOG_DIR);
        fs::create_dir(&dir).expect("log folder");
        for (name, age) in [("old.jsonl", 31), ("recent.jsonl", 29), ("old.txt", 31)] {
            fs::File::create(dir.join(name))
                .and_then(|file| file.set_modified(SystemTime::now() - age * day))
                .expect("log file");
        }
        fs::create_dir(dir.join("folder.jsonl")).expect("folder");

        assert_eq!(prune(&state, 30 * day).expect("prune"), 1);

        let mut left = fs::read_dir(&dir)
            .expect("log folder")
            .map(|entry| entry.expect("entry").file_name())
            .collect::<Vec<_>>();
        left.sort();
        assert_eq!(left, ["folder.jsonl", "old.txt", "recent.jsonl"]);
    }
}
