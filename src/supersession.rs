//! Conservative stale-memory suppression.
//!
//! This module does not rewrite canonical memory. It only answers whether a
//! newer indexed record is strong enough evidence to hide an older record from
//! broad recall results. There are two clearly separated layers:
//!
//! 1. **Explicit `supersedes` links** are authoritative. When one record's
//!    `supersedes` list names another record, the named target is suppressed
//!    regardless of scope or entry kind. This is the durable contract a writer
//!    opts into; a correction written as a `note`, or one that moves scope or
//!    project, still hides the fact it explicitly replaces.
//! 2. **The natural-language heuristic** is a strictly lower-confidence
//!    fallback used only when there is no explicit link. It stays narrow
//!    (same scope AND both records `Remember`, plus stale/replacement markers
//!    and topic-word overlap) so it never silently rewrites memory on a guess.
//!    The heuristic MUST NOT relax the explicit-link rules; it only adds
//!    suppression the explicit layer did not already provide.
//!
//! Both layers keep one shared exception: when a query explicitly names a token
//! that lives only in the older fact, historical recall wins and the older
//! record stays visible. Context has no query, so that exception is always
//! inactive there and current truth is always what gets injected.

use crate::{index::IndexEntry, note};
use std::cell::OnceCell;
use std::collections::{BTreeSet, HashMap};
use time::OffsetDateTime;

/// Upper bound on how many candidates the natural-language heuristic compares
/// pairwise. Explicit `supersedes` links are always resolved across the full set
/// (an O(n) id lookup); only the inherently O(n²) heuristic is windowed, mirroring
/// how `hm search` already caps its scan. Without this bound, `hm context` over a
/// large store ran the full O(n²) heuristic over every candidate (≈9.6s at 5000
/// notes). The window is generous enough to cover search's own ≤128 pre-window.
const HEURISTIC_SCAN_WINDOW: usize = 256;

/// Compute the set of record ids that should be hidden from broad recall.
///
/// This is the single source of truth shared by `hm search` and `hm context`.
/// Search passes the lowercased query phrase so the historical-recall exception
/// can keep an explicitly named old fact visible; context passes `None` because
/// broad context must always reflect current truth.
///
/// The returned ids are a subset of the input entries' ids. Callers filter
/// their own result lists against this set, so the function never reorders or
/// clones the caller's records.
#[must_use]
pub fn suppressed_ids(entries: &[&IndexEntry], query: Option<&str>) -> BTreeSet<String> {
    let mut suppressed = explicit_suppressed_ids(entries, query);

    // Phase 2 — natural-language heuristic: inherently pairwise, so it is bounded
    // to the top window of candidates (already priority/recency ordered by the
    // caller). This is a best-effort lower-confidence layer; the authoritative
    // explicit links above are unaffected by the bound. Pairs already joined by
    // an explicit link are skipped here since Phase 1 owns them.
    //
    // Each body is read once per record, and only when a pair needs it. The
    // prompt hook runs this on every turn, and reading both bodies again for
    // each pair took most of its time once a store held long memories.
    let terms = historical_terms(query);
    let window = entries[..entries.len().min(HEURISTIC_SCAN_WINDOW)]
        .iter()
        .filter(|entry| entry.entry_kind == note::EntryKind::Remember)
        .map(|entry| HeuristicFacts::new(entry, &terms))
        .collect::<Vec<_>>();
    for older in &window {
        if suppressed.contains(&older.entry.id) {
            continue;
        }
        if window
            .iter()
            .any(|newer| !newer.entry.supersedes.contains(&older.entry.id) && newer.replaces(older))
        {
            suppressed.insert(older.entry.id.clone());
        }
    }

    suppressed
}

/// Compute only the records hidden by explicit `supersedes` links, with no
/// historical-recall exception.
///
/// This is phase 1 of [`suppressed_ids`] with no query. It is O(n + links), so
/// a hot path that must honor every explicit correction across a whole store
/// (hook prompt recall) can afford it where the pairwise natural-language
/// heuristic would not be. Input order does not matter.
#[must_use]
pub fn explicitly_suppressed_ids(entries: &[&IndexEntry]) -> BTreeSet<String> {
    explicit_suppressed_ids(entries, None)
}

/// Phase 1 — explicit `supersedes` links: authoritative and resolved across the
/// FULL set via direct id lookup, so a superseded record is hidden no matter
/// how large the store is or where the records rank. O(n + links).
fn explicit_suppressed_ids(entries: &[&IndexEntry], query: Option<&str>) -> BTreeSet<String> {
    let mut suppressed = BTreeSet::new();
    let by_id: HashMap<&str, &IndexEntry> = entries
        .iter()
        .map(|entry| (entry.id.as_str(), *entry))
        .collect();
    // Map every node that participates in an explicit-supersedes cycle (an SCC of
    // size >= 2, or a self-loop) to that cycle's single deterministic winner.
    // Cycles of any length must keep exactly one member, never erase all of them.
    // Every cycle member links to another member, so cycles live entirely among
    // the entries that carry links; searching only those keeps a mostly unlinked
    // store from paying for a graph walk over every record on each prompt.
    let linked = entries
        .iter()
        .copied()
        .filter(|entry| !entry.supersedes.is_empty())
        .collect::<Vec<_>>();
    let linked_by_id: HashMap<&str, &IndexEntry> = linked
        .iter()
        .map(|entry| (entry.id.as_str(), *entry))
        .collect();
    let cycle_winners = cycle_winners(&linked, &linked_by_id);
    for newer in &linked {
        for target_id in &newer.supersedes {
            if let Some(older) = by_id.get(target_id.as_str()) {
                if query.is_some()
                    && explicitly_searches_old_fact(
                        &older.body.to_ascii_lowercase(),
                        &newer.body.to_ascii_lowercase(),
                        query,
                    )
                {
                    continue;
                }
                // A node in a cycle is suppressed iff it is not its cycle's
                // winner; this generalizes the reciprocal A<->B special case to
                // cycles of any length. Acyclic links suppress their target.
                if let Some(winner) = cycle_winners.get(older.id.as_str()) {
                    if older.id.as_str() != *winner {
                        suppressed.insert(older.id.clone());
                    }
                } else {
                    suppressed.insert(older.id.clone());
                }
            }
        }
    }
    suppressed
}

/// Return whether `older` should be suppressed when `newer` is also present.
///
/// Resolution order:
///
/// 1. An explicit `supersedes` link is authoritative across scope and entry
///    kind, subject only to the historical-query exception and to cycle
///    resolution (a reciprocal A↔B link suppresses only the deterministic
///    loser, never both members).
/// 2. Otherwise the conservative natural-language heuristic applies, gated on
///    same scope, both records being `Remember`, stale/replacement markers, and
///    topic-word overlap.
#[must_use]
pub fn should_suppress_older(older: &IndexEntry, newer: &IndexEntry, query: Option<&str>) -> bool {
    if older.id == newer.id {
        return false;
    }

    if newer.supersedes.iter().any(|id| id == &older.id) {
        return suppress_for_explicit_link(older, newer, query);
    }

    suppress_for_heuristic(older, newer, query)
}

/// Decide suppression for an explicit `supersedes` link.
///
/// Authoritative across scope and entry kind. Two guards apply:
///
/// - the historical-query exception keeps the older record when the query names
///   a token unique to it; and
/// - cycle resolution: when the link is reciprocal (`older` also supersedes
///   `newer`), suppress only the deterministic loser so a hand-edited or
///   imported A↔B cycle can never erase both records.
fn suppress_for_explicit_link(older: &IndexEntry, newer: &IndexEntry, query: Option<&str>) -> bool {
    if explicitly_searches_old_fact(
        &older.body.to_ascii_lowercase(),
        &newer.body.to_ascii_lowercase(),
        query,
    ) {
        return false;
    }

    let reciprocal = older.supersedes.iter().any(|id| id == &newer.id);
    if reciprocal {
        // A cycle would otherwise make this true in both directions and drop
        // every member. Keep exactly one deterministic winner: the newer record
        // by timestamp, tie-broken by larger id. Suppress only the loser.
        return &older.id != cycle_winner_id(older, newer);
    }

    true
}

/// Map each entry that participates in an explicit-supersedes cycle to that
/// cycle's single surviving id.
///
/// The cycle is taken over the explicit `supersedes` graph restricted to the
/// present entries: an edge `newer -> older` exists when `newer.supersedes`
/// names a present `older`. A node is "in a cycle" when it belongs to a strongly
/// connected component of size >= 2, or it supersedes itself (a self-loop). The
/// winner is the maximum member by `(created_at, id)` — newest wins, ties broken
/// by the lexicographically larger id — so the choice is deterministic
/// regardless of input ordering. Acyclic nodes are absent from the map.
///
/// This generalizes the reciprocal A<->B guard to cycles of any length so a
/// hand-edited or imported cycle (A->B->C->A) can never erase all its members.
/// The graph is sparse, so this is cheap even at large entry counts.
fn cycle_winners(
    entries: &[&IndexEntry],
    by_id: &HashMap<&str, &IndexEntry>,
) -> HashMap<String, String> {
    let sccs = strongly_connected_components(entries, by_id);
    let mut winners = HashMap::new();
    for scc in sccs {
        // A trivial SCC (single node) is only a cycle when it has a self-loop.
        let is_cycle = scc.len() >= 2 || {
            let id = scc[0];
            by_id
                .get(id)
                .is_some_and(|entry| entry.supersedes.iter().any(|target| target == id))
        };
        if !is_cycle {
            continue;
        }
        let winner = scc
            .iter()
            .filter_map(|id| by_id.get(*id).copied())
            .max_by(|left, right| {
                timestamp_rank(&left.created_at)
                    .cmp(&timestamp_rank(&right.created_at))
                    .then_with(|| left.id.cmp(&right.id))
            })
            .map(|entry| entry.id.clone());
        if let Some(winner) = winner {
            for id in scc {
                winners.insert(id.to_owned(), winner.clone());
            }
        }
    }
    winners
}

/// Compute strongly connected components of the present-entry explicit-supersedes
/// graph using an iterative Tarjan to avoid recursion blowups on deep chains.
///
/// Returns one `Vec` of node ids per component. Only edges into present entries
/// are followed, so the graph is exactly the subgraph the resolver can act on.
fn strongly_connected_components<'a>(
    entries: &[&'a IndexEntry],
    by_id: &HashMap<&str, &'a IndexEntry>,
) -> Vec<Vec<&'a str>> {
    #[derive(Clone, Copy)]
    struct NodeState {
        index: usize,
        lowlink: usize,
        on_stack: bool,
    }

    // Stable node ordering keeps SCC output deterministic across runs.
    let nodes: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
    let mut state: HashMap<&str, NodeState> = HashMap::with_capacity(nodes.len());
    let mut stack: Vec<&str> = Vec::new();
    let mut next_index = 0usize;
    let mut components: Vec<Vec<&str>> = Vec::new();

    // Successors of `node`: the present records it explicitly supersedes.
    let successors = |node: &str| -> Vec<&'a str> {
        by_id
            .get(node)
            .map(|entry| {
                entry
                    .supersedes
                    .iter()
                    .filter_map(|target| by_id.get(target.as_str()).map(|found| found.id.as_str()))
                    .collect()
            })
            .unwrap_or_default()
    };

    // Explicit DFS frame stack: `(node, next successor index)`.
    for &root in &nodes {
        if state.contains_key(root) {
            continue;
        }
        let mut frames: Vec<(&str, usize, Vec<&str>)> = vec![(root, 0, successors(root))];
        state.insert(
            root,
            NodeState {
                index: next_index,
                lowlink: next_index,
                on_stack: true,
            },
        );
        next_index += 1;
        stack.push(root);

        while let Some((node, child_idx, succs)) = frames.last_mut() {
            if *child_idx < succs.len() {
                let child = succs[*child_idx];
                *child_idx += 1;
                if let Some(child_state) = state.get(child).copied() {
                    if child_state.on_stack {
                        let node_index = state[*node].index;
                        let candidate = child_state.index.min(node_index);
                        let entry = state.get_mut(node).expect("node state present");
                        entry.lowlink = entry.lowlink.min(candidate);
                    }
                } else {
                    state.insert(
                        child,
                        NodeState {
                            index: next_index,
                            lowlink: next_index,
                            on_stack: true,
                        },
                    );
                    next_index += 1;
                    stack.push(child);
                    let child_succs = successors(child);
                    frames.push((child, 0, child_succs));
                }
            } else {
                let node = *node;
                let node_state = state[node];
                if node_state.lowlink == node_state.index {
                    let mut component = Vec::new();
                    while let Some(top) = stack.pop() {
                        if let Some(entry) = state.get_mut(top) {
                            entry.on_stack = false;
                        }
                        component.push(top);
                        if top == node {
                            break;
                        }
                    }
                    components.push(component);
                }
                frames.pop();
                // Propagate this node's lowlink up to its parent frame.
                if let Some((parent, _, _)) = frames.last() {
                    let parent = *parent;
                    let node_lowlink = state[node].lowlink;
                    let parent_entry = state.get_mut(parent).expect("parent state present");
                    parent_entry.lowlink = parent_entry.lowlink.min(node_lowlink);
                }
            }
        }
    }

    components
}

/// Pick the surviving record id for a reciprocal explicit cycle.
///
/// Newer-by-timestamp wins; ties break toward the lexicographically larger id
/// so the choice is deterministic regardless of input ordering.
fn cycle_winner_id<'a>(left: &'a IndexEntry, right: &'a IndexEntry) -> &'a String {
    let left_rank = timestamp_rank(&left.created_at);
    let right_rank = timestamp_rank(&right.created_at);
    match left_rank.cmp(&right_rank) {
        std::cmp::Ordering::Greater => &left.id,
        std::cmp::Ordering::Less => &right.id,
        std::cmp::Ordering::Equal => {
            if left.id >= right.id {
                &left.id
            } else {
                &right.id
            }
        }
    }
}

/// Decide suppression for the lower-confidence natural-language heuristic.
///
/// This path never fires when an explicit link exists; it only adds suppression
/// the explicit layer could not. It stays deliberately conservative so a guess
/// from prose markers cannot hide a fact across scope or entry-kind boundaries.
fn suppress_for_heuristic(older: &IndexEntry, newer: &IndexEntry, query: Option<&str>) -> bool {
    let terms = historical_terms(query);
    older.entry_kind == note::EntryKind::Remember
        && newer.entry_kind == note::EntryKind::Remember
        && HeuristicFacts::new(newer, &terms).replaces(&HeuristicFacts::new(older, &terms))
}

/// What the natural-language heuristic needs to know about one record. The
/// parts that read the body are worked out at most once, when first needed.
struct HeuristicFacts<'a> {
    entry: &'a IndexEntry,
    rank: i128,
    terms: &'a [String],
    markers: OnceCell<Markers>,
    words: OnceCell<Words>,
}

struct Markers {
    /// The body speaks of a former state, so a newer record may replace it.
    stale: bool,
    /// The body speaks of a present state, so it may replace an older record.
    replacement: bool,
}

struct Words {
    /// For each historical term of the query, whether the body contains it.
    named: Vec<bool>,
    topics: BTreeSet<String>,
}

impl<'a> HeuristicFacts<'a> {
    fn new(entry: &'a IndexEntry, terms: &'a [String]) -> Self {
        Self {
            entry,
            rank: timestamp_rank(&entry.created_at),
            terms,
            markers: OnceCell::new(),
            words: OnceCell::new(),
        }
    }

    fn markers(&self) -> &Markers {
        self.markers.get_or_init(|| {
            let body = self.entry.body.to_ascii_lowercase();
            Markers {
                stale: has_stale_marker(&body),
                replacement: has_replacement_marker(&body),
            }
        })
    }

    fn words(&self) -> &Words {
        self.words.get_or_init(|| {
            let body = self.entry.body.to_ascii_lowercase();
            Words {
                named: self.terms.iter().map(|term| body.contains(term)).collect(),
                topics: topic_tokens(&body),
            }
        })
    }

    /// Whether this record is strong enough evidence to hide `older`. The
    /// checks that read no body come first: most pairs end there.
    fn replaces(&self, older: &Self) -> bool {
        self.rank > older.rank
            && self.entry.id != older.entry.id
            && same_scope(older.entry, self.entry)
            && older.markers().stale
            && self.markers().replacement
            && !self.lacks_named_fact_of(older)
            && self
                .words()
                .topics
                .intersection(&older.words().topics)
                .nth(1)
                .is_some()
    }

    /// Whether the query names a word that only `older` contains, which keeps
    /// the older record visible.
    fn lacks_named_fact_of(&self, older: &Self) -> bool {
        older
            .words()
            .named
            .iter()
            .zip(&self.words().named)
            .any(|(in_older, in_newer)| *in_older && !*in_newer)
    }
}

fn same_scope(left: &IndexEntry, right: &IndexEntry) -> bool {
    left.scope == right.scope && left.project_id == right.project_id
}

fn timestamp_rank(value: &str) -> i128 {
    // An unparsable `created_at` must rank BELOW every genuinely-dated record,
    // not at the epoch. Using `unwrap_or_default()` (0 = 1970-01-01) conflated
    // "junk timestamp" with "written at the epoch", so a cycle/heuristic winner
    // could be chosen as a record with a malformed date over a real one. A
    // distinct minimum sentinel keeps "newest wins" honest: junk always loses,
    // and the deterministic id tie-break still resolves all-junk cycles.
    OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .map(|timestamp| timestamp.unix_timestamp_nanos())
        .unwrap_or(i128::MIN)
}

fn has_stale_marker(body: &str) -> bool {
    contains_phrase(body, &["used", "to"])
        || contains_word(body, "previously")
        || contains_word(body, "formerly")
        || contains_word(body, "old")
        || contains_phrase(body, &["no", "longer"])
}

fn has_replacement_marker(body: &str) -> bool {
    contains_word(body, "now")
        || contains_word(body, "instead")
        || contains_word(body, "replaces")
        || contains_word(body, "replaced")
        || contains_word(body, "current")
}

fn contains_word(body: &str, word: &str) -> bool {
    body_tokens(body).any(|token| token == word)
}

fn contains_phrase(body: &str, words: &[&str]) -> bool {
    if words.is_empty() {
        return false;
    }
    let tokens = body_tokens(body).collect::<Vec<_>>();
    tokens.windows(words.len()).any(|window| window == words)
}

fn body_tokens(body: &str) -> impl Iterator<Item = &str> {
    body.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'))
        .filter(|token| !token.is_empty())
}

fn explicitly_searches_old_fact(old_body: &str, new_body: &str, query: Option<&str>) -> bool {
    historical_terms(query)
        .iter()
        .any(|term| old_body.contains(term) && !new_body.contains(term))
}

/// Query words that can ask for an old fact by name.
fn historical_terms(query: Option<&str>) -> Vec<String> {
    query
        .map(query_tokens)
        .unwrap_or_default()
        .into_iter()
        .filter(|term| !is_query_stopword(term))
        .collect()
}

fn topic_tokens(input: &str) -> BTreeSet<String> {
    query_tokens(input)
        .into_iter()
        .filter(|term| term.len() >= 4 && !is_query_stopword(term) && !is_marker_word(term))
        .collect()
}

fn query_tokens(input: &str) -> BTreeSet<String> {
    input
        .split_whitespace()
        .filter_map(|token| {
            let normalized = token
                .trim_matches(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'))
                .to_ascii_lowercase();
            (!normalized.is_empty()).then_some(normalized)
        })
        .collect()
}

fn is_marker_word(term: &str) -> bool {
    matches!(
        term,
        "current"
            | "instead"
            | "longer"
            | "now"
            | "old"
            | "previously"
            | "replaced"
            | "replaces"
            | "used"
    )
}

fn is_query_stopword(term: &str) -> bool {
    matches!(
        term,
        "a" | "an"
            | "and"
            | "are"
            | "as"
            | "at"
            | "be"
            | "before"
            | "for"
            | "from"
            | "how"
            | "i"
            | "in"
            | "is"
            | "it"
            | "of"
            | "on"
            | "or"
            | "should"
            | "the"
            | "to"
            | "what"
            | "when"
            | "where"
            | "which"
            | "with"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::IndexEntry;

    fn entry(id: &str, body: &str, created_at: &str) -> IndexEntry {
        IndexEntry {
            id: id.to_owned(),
            store_id: "store".to_owned(),
            entry_kind: note::EntryKind::Remember,
            scope: "project".to_owned(),
            project_id: Some("project-alpha".to_owned()),
            audience: Vec::new(),
            tags: Vec::new(),
            subject: Some(id.to_owned()),
            confidence: note::Confidence::High,
            valid_from: None,
            valid_to: None,
            supersedes: Vec::new(),
            kind: Some(note::MemoryKind::ProjectFact),
            entities: Vec::new(),
            classified: None,
            agent_id: "eval".to_owned(),
            host_id: "ci".to_owned(),
            created_at: created_at.to_owned(),
            body: body.to_owned(),
            note_path: format!("inbox/notes/{id}.md"),
            event_path: None,
        }
    }

    #[test]
    fn suppresses_broad_recall_of_clear_replacement() {
        let old = entry(
            "old",
            "Project alpha used to run cargo fmt before committing.",
            "2026-06-01T00:00:00Z",
        );
        let new = entry(
            "new",
            "Project alpha now uses checkrun format and checkrun lint before committing.",
            "2026-06-02T00:00:00Z",
        );

        assert!(should_suppress_older(&old, &new, Some("before committing")));
    }

    #[test]
    fn keeps_old_record_when_query_names_old_fact() {
        let old = entry(
            "old",
            "Project alpha used to run cargo fmt before committing.",
            "2026-06-01T00:00:00Z",
        );
        let new = entry(
            "new",
            "Project alpha now uses checkrun format and checkrun lint before committing.",
            "2026-06-02T00:00:00Z",
        );

        assert!(!should_suppress_older(&old, &new, Some("cargo fmt")));
    }

    #[test]
    fn ignores_marker_substrings_inside_unrelated_words() {
        let old = entry(
            "old",
            "Project alpha told maintainers to run cargo fmt before committing.",
            "2026-06-01T00:00:00Z",
        );
        let new = entry(
            "new",
            "Project alpha currently asks maintainers to run checkrun format before committing.",
            "2026-06-02T00:00:00Z",
        );

        assert!(!should_suppress_older(
            &old,
            &new,
            Some("before committing")
        ));
    }

    #[test]
    fn explicit_link_suppresses_across_scope() {
        // The older record lives in a different scope/project than the newer
        // one. The natural-language heuristic would refuse (different scope),
        // but an explicit link is authoritative and must still suppress.
        let mut old = entry(
            "old",
            "Deploys use the manual checklist.",
            "2026-06-01T00:00:00Z",
        );
        old.scope = "global".to_owned();
        old.project_id = None;
        let mut new = entry(
            "new",
            "Deploys use the checkrun gate.",
            "2026-06-02T00:00:00Z",
        );
        new.supersedes = vec!["old".to_owned()];

        assert!(should_suppress_older(&old, &new, Some("deploys")));
    }

    #[test]
    fn explicit_link_suppresses_across_entry_kind() {
        // A correction written as a `note` (not `remember`) must still suppress
        // its explicit target. The heuristic would refuse on entry kind alone.
        let mut old = entry("old", "Release uses cargo-dist.", "2026-06-01T00:00:00Z");
        old.entry_kind = note::EntryKind::Remember;
        let mut new = entry("new", "Release uses cargo-release.", "2026-06-02T00:00:00Z");
        new.entry_kind = note::EntryKind::Note;
        new.supersedes = vec!["old".to_owned()];

        assert!(should_suppress_older(&old, &new, Some("release")));
    }

    #[test]
    fn explicit_cycle_keeps_deterministic_winner() {
        // Reciprocal A↔B links from a hand-edit/import. Exactly one record must
        // survive: the newer by timestamp.
        let mut older = entry("a", "Fact A.", "2026-06-01T00:00:00Z");
        let mut newer = entry("b", "Fact B.", "2026-06-02T00:00:00Z");
        older.supersedes = vec!["b".to_owned()];
        newer.supersedes = vec!["a".to_owned()];

        // The older loses to the newer winner.
        assert!(should_suppress_older(&older, &newer, None));
        // The newer winner is never suppressed by the older loser.
        assert!(!should_suppress_older(&newer, &older, None));
    }

    #[test]
    fn explicit_cycle_tie_breaks_on_id() {
        // Identical timestamps: the larger id wins deterministically so the
        // cycle still drops exactly one record.
        let mut a = entry("a", "Fact A.", "2026-06-01T00:00:00Z");
        let mut b = entry("b", "Fact B.", "2026-06-01T00:00:00Z");
        a.supersedes = vec!["b".to_owned()];
        b.supersedes = vec!["a".to_owned()];

        // "b" > "a", so "b" wins and "a" is suppressed.
        assert!(should_suppress_older(&a, &b, None));
        assert!(!should_suppress_older(&b, &a, None));
    }

    #[test]
    fn suppressed_ids_drops_only_cycle_loser() {
        let mut a = entry("a", "Fact A.", "2026-06-01T00:00:00Z");
        let mut b = entry("b", "Fact B.", "2026-06-02T00:00:00Z");
        a.supersedes = vec!["b".to_owned()];
        b.supersedes = vec!["a".to_owned()];
        let entries = [&a, &b];

        let suppressed = suppressed_ids(&entries, None);

        assert_eq!(suppressed.len(), 1);
        assert!(suppressed.contains("a"));
        assert!(!suppressed.contains("b"));
    }

    #[test]
    fn three_cycle_keeps_exactly_one_deterministic_winner() {
        // A 3-node explicit cycle A->B->C->A must not erase every member; the
        // pairwise reciprocal guard only caught 2-cycles. Exactly one survives:
        // the newest by (created_at, id) over the whole cycle.
        let mut a = entry("a", "Fact A.", "2026-06-01T00:00:00Z");
        let mut b = entry("b", "Fact B.", "2026-06-02T00:00:00Z");
        let mut c = entry("c", "Fact C.", "2026-06-03T00:00:00Z");
        a.supersedes = vec!["b".to_owned()];
        b.supersedes = vec!["c".to_owned()];
        c.supersedes = vec!["a".to_owned()];
        let entries = [&a, &b, &c];

        let suppressed = suppressed_ids(&entries, None);

        // "c" is newest, so it wins; "a" and "b" are suppressed.
        assert_eq!(suppressed.len(), 2);
        assert!(suppressed.contains("a"));
        assert!(suppressed.contains("b"));
        assert!(!suppressed.contains("c"));
    }

    #[test]
    fn three_chain_suppresses_all_but_head() {
        // An acyclic chain A->B->C (A supersedes B, B supersedes C) is NOT a
        // cycle: A is the live head and both B and C are superseded.
        let mut a = entry("a", "Fact A.", "2026-06-03T00:00:00Z");
        let mut b = entry("b", "Fact B.", "2026-06-02T00:00:00Z");
        let c = entry("c", "Fact C.", "2026-06-01T00:00:00Z");
        a.supersedes = vec!["b".to_owned()];
        b.supersedes = vec!["c".to_owned()];
        let entries = [&a, &b, &c];

        let suppressed = suppressed_ids(&entries, None);

        assert_eq!(suppressed.len(), 2);
        assert!(suppressed.contains("b"));
        assert!(suppressed.contains("c"));
        assert!(!suppressed.contains("a"));
    }

    #[test]
    fn self_loop_node_survives() {
        // A self-loop (A supersedes A) is a degenerate cycle. It must keep its
        // single member, never erase it: a record cannot retire itself.
        let mut a = entry("a", "Fact A.", "2026-06-01T00:00:00Z");
        a.supersedes = vec!["a".to_owned()];
        let entries = [&a];

        let suppressed = suppressed_ids(&entries, None);

        assert!(suppressed.is_empty());
    }

    #[test]
    fn two_disjoint_cycles_each_keep_their_own_winner() {
        // Independent cycles must be resolved independently; one cycle's winner
        // must not influence the other. Cycle 1: a<->b (b newer wins). Cycle 2:
        // c<->d (d newer wins).
        let mut a = entry("a", "Fact A.", "2026-06-01T00:00:00Z");
        let mut b = entry("b", "Fact B.", "2026-06-02T00:00:00Z");
        let mut c = entry("c", "Fact C.", "2026-06-01T00:00:00Z");
        let mut d = entry("d", "Fact D.", "2026-06-02T00:00:00Z");
        a.supersedes = vec!["b".to_owned()];
        b.supersedes = vec!["a".to_owned()];
        c.supersedes = vec!["d".to_owned()];
        d.supersedes = vec!["c".to_owned()];
        let entries = [&a, &b, &c, &d];

        let suppressed = suppressed_ids(&entries, None);

        // Each cycle drops exactly its older loser; both winners survive.
        assert_eq!(suppressed.len(), 2);
        assert!(suppressed.contains("a"));
        assert!(suppressed.contains("c"));
        assert!(!suppressed.contains("b"));
        assert!(!suppressed.contains("d"));
    }

    #[test]
    fn cycle_with_acyclic_in_edge_suppresses_whole_cycle() {
        // D is an acyclic live head pointing into a 3-cycle A->B->C->A. D is not
        // a cycle member, so D survives and retires A; the cycle's own resolution
        // would keep one of {A,B,C}, but D's explicit acyclic link suppresses A
        // outright, and B,C remain suppressed by the cycle. Net: only D survives.
        let mut a = entry("a", "Fact A.", "2026-06-01T00:00:00Z");
        let mut b = entry("b", "Fact B.", "2026-06-02T00:00:00Z");
        let mut c = entry("c", "Fact C.", "2026-06-03T00:00:00Z");
        let mut d = entry("d", "Fact D.", "2026-06-04T00:00:00Z");
        a.supersedes = vec!["b".to_owned()];
        b.supersedes = vec!["c".to_owned()];
        c.supersedes = vec!["a".to_owned()];
        d.supersedes = vec!["a".to_owned()];
        let entries = [&a, &b, &c, &d];

        let suppressed = suppressed_ids(&entries, None);

        // A is suppressed (acyclic link from D, and it is not the cycle winner C).
        // B and C: the cycle keeps winner C, suppresses A and B. But A is also
        // hit by D's acyclic edge. D has no inbound link, so it survives.
        assert!(suppressed.contains("a"));
        assert!(suppressed.contains("b"));
        assert!(!suppressed.contains("d"));
        // Exactly one of the cycle survives (its winner C); D also survives.
        assert!(!suppressed.contains("c"));
        assert_eq!(suppressed.len(), 2);
    }

    #[test]
    fn four_node_cycle_keeps_exactly_one() {
        // A 4-node explicit cycle A->B->C->D->A keeps exactly one member: the
        // newest by (created_at, id) over the whole SCC.
        let mut a = entry("a", "Fact A.", "2026-06-01T00:00:00Z");
        let mut b = entry("b", "Fact B.", "2026-06-02T00:00:00Z");
        let mut c = entry("c", "Fact C.", "2026-06-03T00:00:00Z");
        let mut d = entry("d", "Fact D.", "2026-06-04T00:00:00Z");
        a.supersedes = vec!["b".to_owned()];
        b.supersedes = vec!["c".to_owned()];
        c.supersedes = vec!["d".to_owned()];
        d.supersedes = vec!["a".to_owned()];
        let entries = [&a, &b, &c, &d];

        let suppressed = suppressed_ids(&entries, None);

        // "d" is newest, so it wins; the other three are suppressed.
        assert_eq!(suppressed.len(), 3);
        assert!(!suppressed.contains("d"));
        assert!(suppressed.contains("a"));
        assert!(suppressed.contains("b"));
        assert!(suppressed.contains("c"));
    }

    #[test]
    fn three_cycle_all_equal_timestamps_keeps_largest_id() {
        // With identical `created_at` across the whole 3-cycle, the winner is the
        // lexicographically-largest id so the choice is deterministic. "c" > "b"
        // > "a", so "c" survives.
        let mut a = entry("a", "Fact A.", "2026-06-01T00:00:00Z");
        let mut b = entry("b", "Fact B.", "2026-06-01T00:00:00Z");
        let mut c = entry("c", "Fact C.", "2026-06-01T00:00:00Z");
        a.supersedes = vec!["b".to_owned()];
        b.supersedes = vec!["c".to_owned()];
        c.supersedes = vec!["a".to_owned()];
        let entries = [&a, &b, &c];

        let suppressed = suppressed_ids(&entries, None);

        assert_eq!(suppressed.len(), 2);
        assert!(suppressed.contains("a"));
        assert!(suppressed.contains("b"));
        assert!(!suppressed.contains("c"));
    }

    #[test]
    fn unparsable_timestamp_loses_to_dated_record_in_cycle() {
        // Fix C: a junk `created_at` must rank below any real date, not at the
        // epoch. In a 2-cycle where one member has a malformed timestamp, the
        // genuinely-dated record must win regardless of id ordering. Here the
        // junk-dated record "z" has the larger id, so if junk mapped to epoch the
        // dated "a" (smaller id) could still win by date — this test instead
        // proves the dated record wins even when junk has the larger id.
        let mut a = entry("a", "Dated fact.", "2026-06-01T00:00:00Z");
        let mut z = entry("z", "Junk-dated fact.", "not-a-timestamp");
        a.supersedes = vec!["z".to_owned()];
        z.supersedes = vec!["a".to_owned()];
        let entries = [&a, &z];

        let suppressed = suppressed_ids(&entries, None);

        // "a" outranks "z" purely because "z"'s timestamp is unparsable, even
        // though "z" has the larger id (id is only a tie-break on equal ranks).
        assert_eq!(suppressed.len(), 1);
        assert!(suppressed.contains("z"));
        assert!(!suppressed.contains("a"));
    }

    #[test]
    fn explicit_link_suppresses_beyond_heuristic_window() {
        // Phase 1 (explicit links) is unbounded: an explicit correction whose
        // target sits past HEURISTIC_SCAN_WINDOW still suppresses it. Build a
        // list where the superseded target is the very last entry, well beyond
        // the window, and the newer record naming it is first.
        let count = HEURISTIC_SCAN_WINDOW + 50;
        let mut owned = Vec::with_capacity(count);
        // index 0 is the newer correction; the last index is its explicit target.
        let target_id = format!("filler-{}", count - 1);
        let mut newer = entry("newer", "Replacement fact.", "2026-06-02T00:00:00Z");
        newer.supersedes = vec![target_id.clone()];
        owned.push(newer);
        for i in 1..count {
            owned.push(entry(
                &format!("filler-{i}"),
                "Unrelated filler body.",
                "2026-06-01T00:00:00Z",
            ));
        }
        let entries: Vec<&IndexEntry> = owned.iter().collect();

        let suppressed = suppressed_ids(&entries, None);

        assert!(suppressed.contains(target_id.as_str()));
    }

    #[test]
    fn heuristic_window_boundary_is_exact() {
        // Phase 2 (NL heuristic) scans exactly `entries[..HEURISTIC_SCAN_WINDOW]`.
        // Place the newer correction at index 0 and the stale older record at a
        // chosen index, padding the gap with unrelated filler. The pair must be
        // suppressed when the older sits at the LAST in-window slot
        // (HEURISTIC_SCAN_WINDOW - 1) and must NOT be suppressed when it sits at
        // the FIRST out-of-window slot (HEURISTIC_SCAN_WINDOW).
        let old_body = "Project alpha used to run cargo fmt before committing.";
        let new_body = "Project alpha now uses checkrun format before committing.";

        // Build a list of `len` entries with `newer` at 0 and `older` at
        // `older_index`, everything else inert filler.
        let build = |older_index: usize, len: usize| -> Vec<IndexEntry> {
            let mut owned = Vec::with_capacity(len);
            owned.push(entry("newer", new_body, "2026-06-02T00:00:00Z"));
            for i in 1..len {
                if i == older_index {
                    owned.push(entry("older", old_body, "2026-06-01T00:00:00Z"));
                } else {
                    owned.push(entry(
                        &format!("filler-{i}"),
                        "Unrelated filler body.",
                        "2026-06-01T00:00:00Z",
                    ));
                }
            }
            owned
        };

        // Older at the last in-window index: suppressed.
        let in_window = build(HEURISTIC_SCAN_WINDOW - 1, HEURISTIC_SCAN_WINDOW + 4);
        let in_refs: Vec<&IndexEntry> = in_window.iter().collect();
        assert!(
            suppressed_ids(&in_refs, None).contains("older"),
            "older at index HEURISTIC_SCAN_WINDOW-1 must be suppressed"
        );

        // Older at the first out-of-window index: NOT suppressed.
        let out_window = build(HEURISTIC_SCAN_WINDOW, HEURISTIC_SCAN_WINDOW + 4);
        let out_refs: Vec<&IndexEntry> = out_window.iter().collect();
        assert!(
            !suppressed_ids(&out_refs, None).contains("older"),
            "older at index HEURISTIC_SCAN_WINDOW must not be suppressed"
        );
    }

    /// The heuristic as it was before each record was read only once: a plain
    /// comparison of every pair, kept to prove that the answers are the same.
    mod pairwise {
        use super::super::*;

        pub(super) fn suppressed_ids(
            entries: &[&IndexEntry],
            query: Option<&str>,
        ) -> BTreeSet<String> {
            let mut suppressed = explicit_suppressed_ids(entries, query);
            let window = &entries[..entries.len().min(HEURISTIC_SCAN_WINDOW)];
            for older in window {
                if suppressed.contains(&older.id) {
                    continue;
                }
                for newer in window {
                    if newer.supersedes.iter().any(|id| id == &older.id) {
                        continue;
                    }
                    if older.id != newer.id && replaces(older, newer, query) {
                        suppressed.insert(older.id.clone());
                        break;
                    }
                }
            }
            suppressed
        }

        fn replaces(older: &IndexEntry, newer: &IndexEntry, query: Option<&str>) -> bool {
            if older.entry_kind != note::EntryKind::Remember
                || newer.entry_kind != note::EntryKind::Remember
                || !same_scope(older, newer)
                || timestamp_rank(&newer.created_at) <= timestamp_rank(&older.created_at)
            {
                return false;
            }
            let old_body = older.body.to_ascii_lowercase();
            let new_body = newer.body.to_ascii_lowercase();
            has_stale_marker(&old_body)
                && has_replacement_marker(&new_body)
                && !query.is_some_and(|query| {
                    query_tokens(query).into_iter().any(|term| {
                        old_body.contains(&term)
                            && !new_body.contains(&term)
                            && !is_query_stopword(&term)
                    })
                })
                && topic_tokens(&old_body)
                    .intersection(&topic_tokens(&new_body))
                    .count()
                    >= 2
        }
    }

    /// A small repeatable generator (SplitMix64), so a failure names its seed.
    struct Choices(u64);

    impl Choices {
        fn below(&mut self, limit: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut value = self.0;
            value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((value ^ (value >> 31)) % limit as u64) as usize
        }

        fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
            from[self.below(from.len())]
        }

        fn text(&mut self, words: usize) -> String {
            // Markers, near misses of markers, topics, stopwords and non-ASCII.
            const WORDS: &[&str] = &[
                "used",
                "to",
                "previously",
                "Formerly",
                "old",
                "OLD",
                "no",
                "longer",
                "now",
                "Now,",
                "instead",
                "replaces",
                "replaced",
                "current",
                "currently",
                "told",
                "know",
                "now-ish",
                "harbor",
                "harbor",
                "Harbor.",
                "lantern",
                "lantern",
                "(lantern)",
                "orchard",
                "kite",
                "the",
                "before",
                "with",
                "größe",
                "GRÖSSE",
                "İstanbul",
                "ſtale",
                "日本語",
                "🪁",
                "é",
                "now\u{2014}",
                "\u{a0}old\u{a0}",
                "_",
                "-",
                "--old",
                "a_b-c",
            ];
            const GAPS: &[&str] = &[" ", " ", " ", " ", "\n", "  ", ", ", "\u{3000}", ""];
            (0..words).fold(String::new(), |mut text, _| {
                text.push_str(self.pick(WORDS));
                text.push_str(self.pick(GAPS));
                text
            })
        }

        fn entries(&mut self) -> Vec<IndexEntry> {
            const TIMES: &[&str] = &[
                "2026-06-01T00:00:00Z",
                "2026-06-01T00:00:00Z",
                "2026-06-01T02:00:00+02:00",
                "2026-06-01T00:00:00.000000001Z",
                "2026-06-02T00:00:00Z",
                "2026-06-03T00:00:00Z",
                "1969-12-31T00:00:00Z",
                "not-a-timestamp",
                "",
            ];
            let count = self.below(24);
            (0..count)
                .map(|_| {
                    // Fewer ids than records: a conflict copy repeats an id.
                    let id = format!("id-{}", self.below(30));
                    let words = match self.below(300) {
                        0 => 5_000,
                        length => [0, 1, 6, 12, 12, 25, 25, 60][length % 8],
                    };
                    let body = self.text(words);
                    let mut entry = entry(&id, &body, self.pick(TIMES));
                    if self.below(6) == 0 {
                        entry.entry_kind = note::EntryKind::Note;
                    }
                    if self.below(5) == 0 {
                        entry.scope = "global".to_owned();
                    }
                    entry.project_id = [Some("alpha"), Some("alpha"), Some("beta"), None]
                        [self.below(4)]
                    .map(str::to_owned);
                    if self.below(8) == 0 {
                        entry.supersedes = vec![format!("id-{}", self.below(30))];
                    }
                    // Neither may influence the heuristic.
                    entry.tags = vec![self.text(2)];
                    entry.subject = Some(self.text(2));
                    entry
                })
                .collect()
        }
    }

    #[test]
    fn same_answers_as_comparing_every_pair() {
        let (mut hidden, mut kept_for_query) = (0, 0);
        for seed in 0..800 {
            let mut choices = Choices(seed);
            let owned = choices.entries();
            let entries = owned.iter().collect::<Vec<_>>();
            let words = choices.below(5);
            let query = choices.text(words);
            let explicit = explicitly_suppressed_ids(&entries);
            let without_query = suppressed_ids(&entries, None);
            for query in [None, Some(""), Some(query.as_str())] {
                let found = suppressed_ids(&entries, query);
                assert_eq!(
                    found,
                    pairwise::suppressed_ids(&entries, query),
                    "seed {seed}, query {query:?}"
                );
                kept_for_query += without_query.difference(&found).count();
            }
            hidden += without_query.difference(&explicit).count();
        }
        // Random texts that never meet the heuristic would prove nothing.
        assert!(hidden > 200, "only {hidden} records hidden");
        assert!(kept_for_query > 40, "only {kept_for_query} records kept");
    }

    #[test]
    fn one_pair_and_whole_list_agree() {
        let mut hidden = 0;
        for seed in 0..800 {
            let mut choices = Choices(seed);
            let owned = choices.entries();
            for pair in owned.windows(2) {
                let entries = [&pair[0], &pair[1]];
                // Cycles are resolved over the list, not in a pair.
                if pair.iter().any(|entry| !entry.supersedes.is_empty()) {
                    continue;
                }
                let found = should_suppress_older(&pair[0], &pair[1], None)
                    || should_suppress_older(&pair[1], &pair[0], None);
                assert_eq!(
                    found,
                    !suppressed_ids(&entries, None).is_empty(),
                    "seed {seed}"
                );
                hidden += usize::from(found);
            }
        }
        assert!(hidden > 20, "only {hidden} pairs");
    }

    #[test]
    fn copies_with_one_id_never_replace_each_other() {
        // A conflict copy keeps the id. Were it to replace the other copy, the
        // shared id would hide both.
        let old = entry(
            "same",
            "Project alpha used to run cargo fmt before committing.",
            "2026-06-01T00:00:00Z",
        );
        let new = entry(
            "same",
            "Project alpha now uses checkrun format before committing.",
            "2026-06-02T00:00:00Z",
        );

        assert!(suppressed_ids(&[&old, &new], None).is_empty());
    }

    #[test]
    fn equal_times_replace_nothing() {
        let old = entry(
            "old",
            "Project alpha used to run cargo fmt before committing.",
            "2026-06-01T00:00:00Z",
        );
        // The same moment, written in another zone.
        let new = entry(
            "new",
            "Project alpha now uses checkrun format before committing.",
            "2026-06-01T02:00:00+02:00",
        );

        assert!(suppressed_ids(&[&old, &new], None).is_empty());
        assert!(suppressed_ids(&[&new, &old], None).is_empty());
    }

    #[test]
    fn explicit_link_yields_only_to_a_word_of_the_old_fact() {
        let old = entry(
            "old",
            "Deploys use the harbor list.",
            "2026-06-01T00:00:00Z",
        );
        let mut new = entry(
            "new",
            "Deploys use the lantern gate.",
            "2026-06-02T00:00:00Z",
        );
        new.supersedes = vec!["old".to_owned()];
        let hidden = |query| suppressed_ids(&[&old, &new], query).contains("old");

        assert!(!hidden(Some("harbor deploys")));
        assert!(hidden(Some("lantern deploys")));
        assert!(hidden(Some("deploys")));
        assert!(hidden(None));
    }

    #[test]
    fn heuristic_needs_the_same_scope_and_the_same_project() {
        let old = entry(
            "old",
            "Project alpha used to run cargo fmt before committing.",
            "2026-06-01T00:00:00Z",
        );
        let new = entry(
            "new",
            "Project alpha now uses checkrun format before committing.",
            "2026-06-02T00:00:00Z",
        );
        let mut other_project = new.clone();
        other_project.project_id = Some("project-beta".to_owned());
        let mut other_scope = new.clone();
        other_scope.scope = "global".to_owned();

        assert!(suppressed_ids(&[&old, &new], None).contains("old"));
        assert!(suppressed_ids(&[&old, &other_project], None).is_empty());
        assert!(suppressed_ids(&[&old, &other_scope], None).is_empty());
    }

    #[test]
    fn unreadable_date_is_older_than_every_date() {
        let old = "Project alpha used to run cargo fmt before committing.";
        let new = "Project alpha now uses checkrun format before committing.";
        let early = "1969-12-31T00:00:00Z";
        let hidden = |old_date, new_date| {
            let (old, new) = (entry("old", old, old_date), entry("new", new, new_date));
            suppressed_ids(&[&old, &new], None).contains("old")
        };

        assert!(hidden("not-a-timestamp", early));
        assert!(!hidden(early, "not-a-timestamp"));
    }
}
