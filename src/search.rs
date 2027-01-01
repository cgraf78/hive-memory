//! Deterministic text search over curated files and the local triage index.
//!
//! Curated files are read directly because they are small human-maintained
//! Markdown documents. Inbox records use the fresh local index for metadata and
//! body matching; older cache entries without a body fall back to canonical
//! Markdown so stale indexes remain recoverable.

use crate::curated::CuratedFile;
use crate::index::IndexEntry;
use crate::retrieval::{SearchDocument, SearchIndex};
use crate::{entity, note, project, supersession, validity, visibility};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;
use std::fmt::{self, Display};
use std::fs;
use std::path::{Path, PathBuf};
use time::OffsetDateTime;

/// Search request over one store's index entries.
#[derive(Debug, Clone)]
pub struct SearchInput<'a> {
    /// Store root containing canonical note and curated files.
    pub store_root: &'a Path,
    /// Candidate metadata entries.
    pub entries: &'a [IndexEntry],
    /// ASCII-case-insensitive text query. Exact phrase matches rank highest.
    /// Otherwise, after stopword removal, 1-3-term queries need every term and
    /// longer queries need at least 60% of terms (minimum 3); terms match via
    /// inflections and concept aliases, negation/intent terms are always
    /// required, and entity aliases can recall hits without term matches.
    pub query: &'a str,
    /// Optional scope filter. Empty means all scopes allowed by source policy.
    pub scopes: &'a [String],
    /// Selected source classes: `curated`, `remembered`, `inbox`, and `all`.
    ///
    /// Empty means remembered indexed entries only. CLI callers normally pass
    /// config defaults so curated memory participates by default.
    pub sources: &'a [String],
    /// Whether lower-confidence raw `hm note` entries are included.
    pub include_inbox: bool,
    /// Active agent identity for agent-private audience filtering.
    pub agent_id: Option<&'a str>,
    /// Active project identity used as a ranking preference.
    pub project_id: Option<&'a str>,
    /// Maximum hits to return.
    pub limit: usize,
}

/// One search hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    /// Matched metadata.
    ///
    /// Curated hits use a synthetic entry so existing callers can keep one
    /// output shape while the canonical text remains the curated Markdown file.
    pub entry: IndexEntry,
    /// Simple occurrence count used for deterministic ranking.
    pub score: usize,
    /// Structured scoring components used to produce `score`.
    pub trace: SearchScoreTrace,
    /// First matching line, trimmed for display.
    pub snippet: String,
}

/// Topic evidence for automatic injection, independent of retrieval rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RecallEvidence {
    /// No evidence connecting this entry to the task.
    None,
    /// A partial retrieval still names the query's leading subject.
    /// This tier is usable only for a real retrieval hit, never context backfill.
    Anchored,
    /// Registered entities support an alias-only match.
    Entity,
    /// Existing phrase or term-coverage semantics support the whole subject.
    Lexical,
}

/// Parsed topic used to qualify automatic recall candidates.
///
/// Interactive search can offer broad discovery results. An automatic hook
/// needs evidence before it spends context on them, and must not mistake a
/// project boost or an already-delivered best hit for evidence about other hits.
pub struct RecallQuery(SearchQuery);

impl RecallQuery {
    /// Parse with the same morphology, aliases, and required terms as search.
    pub fn parse(input: &str, registry: &entity::EntityRegistry) -> Result<Self, SearchError> {
        Ok(Self(SearchQuery::parse(input, registry)?))
    }

    /// Assess cached body and metadata without reading canonical storage.
    #[must_use]
    pub fn evidence(&self, entry: &IndexEntry) -> RecallEvidence {
        let query = &self.0;
        let combined = format!("{} {}", searchable_metadata(entry), entry.body);
        let lower = combined.to_ascii_lowercase();
        let score = score_entry(entry, &entry.body, query);
        // A host or repository alias alone must not qualify incidental notes
        // when a full subject match exists, even if that best answer was already
        // delivered. Alias-only recall remains available when it is the best
        // evidence the complete candidate set has.
        if score.total() > score.entity {
            RecallEvidence::Lexical
        } else if score.entity > 0 {
            RecallEvidence::Entity
        } else if !query.has_required_terms()
            && query
                .terms
                .first()
                .is_some_and(|term| term_score(&lower, term) > 0)
        {
            // Required negation/intent terms must be satisfied by the ordinary
            // full-match path; a partial subject cannot bypass them.
            RecallEvidence::Anchored
        } else {
            RecallEvidence::None
        }
    }
}

/// Normalize meaningful query terms for automatic topic construction.
///
/// Sharing search's stopwords and inflections prevents a hook from counting
/// "memory" and "memories" as independent evidence for the same body word.
#[must_use]
pub fn query_terms(input: &str) -> Vec<String> {
    // Each word with its alternatives; nothing is searched here.
    let mut terms: Vec<(String, Vec<String>)> = Vec::new();
    for value in input
        .split_whitespace()
        .filter_map(normalize_query_token)
        .filter(|term| !is_query_stopword(term))
    {
        let alternatives = term_alternatives(&value);
        if !terms.iter().any(|(known, known_alternatives)| {
            *known == value || known_alternatives.contains(&value) || alternatives.contains(known)
        }) {
            terms.push((value, alternatives));
        }
    }
    terms.into_iter().map(|(value, _)| value).collect()
}

/// Whether normalized recall terms name a subject beyond required intent.
///
/// Negation and preference constrain a subject; on their own they cannot replace
/// the topic of a generic follow-up such as a request to check for side effects.
#[must_use]
pub fn query_has_subject(input: &str) -> bool {
    query_terms(input)
        .iter()
        .any(|term| !is_required_query_term(term) && !is_required_intent_term(term))
}

/// Search hits plus non-fatal diagnostics from curated-file collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchReport {
    /// Ranked search hits.
    pub hits: Vec<SearchHit>,
    /// Curated files skipped while collecting (oversized, unreadable, or over
    /// the depth bound), rendered for display. Hits are complete for everything
    /// readable; these name the memory that could not be searched.
    pub warnings: Vec<String>,
}

/// Structured scoring components for one search hit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchScoreTrace {
    /// Persistent-retrieval score (for example scaled BM25).
    pub retrieval: usize,
    /// Phrase match score from canonical body text.
    pub body_phrase: usize,
    /// Term/alias match score from canonical body text.
    pub body_terms: usize,
    /// Phrase match score from subject/tags metadata.
    pub metadata_phrase: usize,
    /// Term/alias match score from subject/tags metadata.
    pub metadata_terms: usize,
    /// Phrase match score from the combined metadata/body fallback.
    pub combined_phrase: usize,
    /// Term/alias match score from the combined metadata/body fallback.
    pub combined_terms: usize,
    /// Entity overlap boost.
    pub entity: usize,
    /// Active-project ranking boost.
    pub project: usize,
}

impl SearchScoreTrace {
    /// Total deterministic score used for ranking.
    #[must_use]
    pub fn total(&self) -> usize {
        self.retrieval
            + self.body_phrase
            + self.body_terms
            + self.metadata_phrase
            + self.metadata_terms
            + self.combined_phrase
            + self.combined_terms
            + self.entity
            + self.project
    }
}

/// Search failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchError {
    /// Query was empty after trimming.
    EmptyQuery,
    /// Candidate note could not be read.
    ReadNote {
        /// Note path that failed.
        path: PathBuf,
        /// Original error rendered for CLI diagnostics.
        message: String,
    },
    /// Candidate note could not be parsed.
    ParseNote {
        /// Note path that failed.
        path: PathBuf,
        /// Parse error.
        message: String,
    },
    /// Curated file discovery failed.
    Curated {
        /// Path that failed.
        path: PathBuf,
        /// Original error rendered for diagnostics.
        message: String,
    },
    /// Project alias metadata could not be read.
    ProjectAlias {
        /// Alias file or directory path that failed.
        path: PathBuf,
        /// Original error rendered for diagnostics.
        message: String,
    },
    /// Entity registry could not be loaded.
    EntityRegistry(String),
    /// The full-text retrieval backend failed. Callers should fall back to the
    /// lexical path so a degraded index never strips search results entirely.
    Retrieval(String),
}

impl Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyQuery => write!(f, "search query must not be empty"),
            Self::ReadNote { path, message } => {
                write!(f, "failed to read note {}: {message}", path.display())
            }
            Self::ParseNote { path, message } => {
                write!(f, "failed to parse note {}: {message}", path.display())
            }
            Self::Curated { path, message } => {
                write!(
                    f,
                    "failed to read curated memory {}: {message}",
                    path.display()
                )
            }
            Self::ProjectAlias { path, message } => {
                write!(
                    f,
                    "failed to read project aliases {}: {message}",
                    path.display()
                )
            }
            Self::EntityRegistry(message) => write!(f, "{message}"),
            Self::Retrieval(message) => write!(f, "full-text retrieval failed: {message}"),
        }
    }
}

impl Error for SearchError {}

impl From<crate::curated::CuratedError> for SearchError {
    fn from(value: crate::curated::CuratedError) -> Self {
        match value {
            crate::curated::CuratedError::ReadFile { path, message } => {
                Self::Curated { path, message }
            }
            crate::curated::CuratedError::ProjectAlias { path, message } => {
                Self::ProjectAlias { path, message }
            }
        }
    }
}

/// Search curated files and indexed notes by deterministic text matching.
///
/// Ranking is intentionally simple and stable for v1: exact phrase occurrences
/// outrank all-term matches, then newer timestamps, then lexical note path.
/// This keeps behavior easy to debug before any future scoring/index backend is
/// introduced while still supporting the loose keyword queries agents naturally
/// issue during recall. Curated files score only body text; indexed entries also
/// score subject/tags so metadata searches do not need to parse every note
/// twice.
pub fn search(input: SearchInput<'_>) -> Result<Vec<SearchHit>, SearchError> {
    Ok(search_report(input)?.hits)
}

/// Search curated files and indexed notes, keeping collection diagnostics.
///
/// This is the warning-preserving counterpart to [`search`]; prefer it when
/// the caller can surface diagnostics to the user.
pub fn search_report(input: SearchInput<'_>) -> Result<SearchReport, SearchError> {
    search_with_mode(input, false)
}

/// Search only memory owned by the active project.
///
/// This is an explicit narrowing surface. Ordinary search is cross-project and
/// uses project identity only to rank related results higher.
pub fn search_project_only(input: SearchInput<'_>) -> Result<Vec<SearchHit>, SearchError> {
    Ok(search_project_only_report(input)?.hits)
}

/// Search only memory owned by the active project, keeping diagnostics.
///
/// This is the warning-preserving counterpart to [`search_project_only`].
pub fn search_project_only_report(input: SearchInput<'_>) -> Result<SearchReport, SearchError> {
    search_with_mode(input, true)
}

/// Search only cached index bodies without consulting canonical store paths.
///
/// Lifecycle hooks use this when a cloud-backed store may be cold or blocked.
/// The supplied registry and entries come from the same atomic projection, so
/// curated files, user entity aliases, normalized project families, and current
/// visibility/validity/scope/source policy all remain available locally.
pub fn search_local_index(
    input: SearchInput<'_>,
    registry: &entity::EntityRegistry,
    project_aliases: &BTreeMap<String, String>,
) -> Result<Vec<SearchHit>, SearchError> {
    let query = SearchQuery::parse(input.query, registry)?;
    let project_ids = input
        .project_id
        .map(|project_id| local_project_family_ids(project_id, project_aliases));
    let mut hits = Vec::new();

    for entry in input.entries {
        if !source_allowed(entry, input.sources, input.include_inbox)
            || !scope_allowed(entry, input.scopes)
            || !visibility::audience_allows(entry, input.agent_id)
            || !validity_allows(entry, &query)
            || entry.body.is_empty()
        {
            continue;
        }

        let body = Cow::Borrowed(entry.body.as_str());
        let mut trace = score_entry(entry, &body, &query);
        trace.project = project_boost(trace.total(), entry, project_ids.as_ref());
        let score = trace.total();
        if score == 0 {
            continue;
        }
        hits.push(SearchHit {
            entry: entry.clone(),
            score,
            trace,
            snippet: snippet(entry, &body, &query),
        });
    }

    finish_local_hits(
        &mut hits,
        &query.phrase.text,
        query.temporal_intent(),
        input.limit,
        project_aliases,
    );
    Ok(hits)
}

fn search_with_mode(
    input: SearchInput<'_>,
    project_only: bool,
) -> Result<SearchReport, SearchError> {
    let registry = entity::EntityRegistry::load_for_store(input.store_root)
        .map_err(|err| SearchError::EntityRegistry(err.to_string()))?;
    let query = SearchQuery::parse(input.query, &registry)?;
    let project_ids = project_filter_ids(input.store_root, input.project_id)?;

    let (mut hits, warnings) = curated_hits(&input, &query, &registry, project_only)?;

    for entry in input.entries {
        if !source_allowed(entry, input.sources, input.include_inbox) {
            continue;
        }
        if !scope_allowed(entry, input.scopes) {
            continue;
        }
        if !project_allowed(entry, project_ids.as_ref(), project_only) {
            continue;
        }
        if !visibility::audience_allows(entry, input.agent_id) {
            continue;
        }
        if !validity_allows(entry, &query) {
            continue;
        }

        let body = indexed_body(input.store_root, entry)?;
        let mut trace = score_entry(entry, &body, &query);
        trace.project = project_boost(trace.total(), entry, project_ids.as_ref());
        let score = trace.total();
        if score == 0 {
            continue;
        }
        hits.push(SearchHit {
            entry: entry.clone(),
            score,
            trace,
            snippet: snippet(entry, &body, &query),
        });
    }

    finish_hits(
        &mut hits,
        input.store_root,
        &query.phrase.text,
        query.temporal_intent(),
        input.limit,
    );
    Ok(SearchReport { hits, warnings })
}

fn curated_hits(
    input: &SearchInput<'_>,
    query: &SearchQuery,
    registry: &entity::EntityRegistry,
    project_only: bool,
) -> Result<(Vec<SearchHit>, Vec<String>), SearchError> {
    let mut hits = Vec::new();
    if !curated_source_allowed(input.sources) {
        return Ok((hits, Vec::new()));
    }

    // Use the report-returning collectors so oversized/unreadable curated
    // files surface as warnings instead of silently missing from results.
    let collection = if project_only {
        crate::curated::collect_report(input.store_root, input.project_id)?
    } else {
        crate::curated::collect_all_report(input.store_root)
    };
    let warnings = collection
        .warnings
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let project_ids = project_filter_ids(input.store_root, input.project_id)?;
    for curated in &collection.files {
        if !curated_scope_allowed(curated, input.scopes) {
            continue;
        }
        let entry = curated_entry(curated, registry);
        if !project_allowed(&entry, project_ids.as_ref(), project_only) {
            continue;
        }
        let text_score = score_text_trace(&curated.body, query);
        let mut trace = SearchScoreTrace {
            body_phrase: text_score.phrase,
            body_terms: text_score.terms,
            ..SearchScoreTrace::default()
        };
        trace.project = project_boost(trace.total(), &entry, project_ids.as_ref());
        let score = trace.total();
        if score == 0 {
            continue;
        }
        hits.push(SearchHit {
            entry,
            score,
            trace,
            snippet: curated_snippet(&curated.body, query),
        });
    }

    Ok((hits, warnings))
}

fn finish_hits(
    hits: &mut Vec<SearchHit>,
    store_root: &Path,
    phrase: &str,
    temporal_intent: Option<TemporalIntent>,
    limit: usize,
) {
    hits.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| {
                confidence_rank(right.entry.confidence).cmp(&confidence_rank(left.entry.confidence))
            })
            .then_with(|| {
                temporal_rank(temporal_intent, &right.entry.created_at)
                    .cmp(&temporal_rank(temporal_intent, &left.entry.created_at))
            })
            .then_with(|| {
                timestamp_rank(&right.entry.created_at).cmp(&timestamp_rank(&left.entry.created_at))
            })
            .then_with(|| left.entry.note_path.cmp(&right.entry.note_path))
    });
    let suppressed = suppress_superseded_hits(hits, phrase);
    hits.retain(|hit| !suppressed.contains(&hit.entry.id));
    collapse_duplicate_hits(hits, store_root);
    hits.truncate(limit);
}

fn finish_local_hits(
    hits: &mut Vec<SearchHit>,
    phrase: &str,
    temporal_intent: Option<TemporalIntent>,
    limit: usize,
    project_aliases: &BTreeMap<String, String>,
) {
    hits.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| {
                confidence_rank(right.entry.confidence).cmp(&confidence_rank(left.entry.confidence))
            })
            .then_with(|| {
                temporal_rank(temporal_intent, &right.entry.created_at)
                    .cmp(&temporal_rank(temporal_intent, &left.entry.created_at))
            })
            .then_with(|| {
                timestamp_rank(&right.entry.created_at).cmp(&timestamp_rank(&left.entry.created_at))
            })
            .then_with(|| left.entry.note_path.cmp(&right.entry.note_path))
    });
    let suppressed = suppress_superseded_hits(hits, phrase);
    hits.retain(|hit| !suppressed.contains(&hit.entry.id));

    let project_keys = hits
        .iter()
        .filter_map(|hit| hit.entry.project_id.as_ref())
        .map(|project_id| {
            (
                project_id.clone(),
                project_aliases
                    .get(project_id)
                    .cloned()
                    .unwrap_or_else(|| project_id.clone()),
            )
        })
        .collect::<HashMap<_, _>>();
    let mut seen = BTreeSet::new();
    hits.retain(|hit| seen.insert(duplicate_key(&hit.entry, &hit.snippet, &project_keys)));
    hits.truncate(limit);
}

fn local_project_family_ids(
    project_id: &str,
    aliases: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    let family = aliases
        .get(project_id)
        .map(String::as_str)
        .unwrap_or(project_id);
    let mut ids = aliases
        .iter()
        .filter(|(_, candidate_family)| candidate_family.as_str() == family)
        .map(|(id, _)| id.clone())
        .collect::<BTreeSet<_>>();
    ids.insert(project_id.to_owned());
    ids
}

fn suppress_superseded_hits(hits: &[SearchHit], phrase: &str) -> BTreeSet<String> {
    // Feed the FULL query-matched, audience/scope/validity-filtered hit set to
    // the shared resolver. Project filtering applies only in explicit
    // project-only mode. Pre-windowing by rank would let an explicit `supersedes`
    // correction ranked beyond the window miss its target, violating the frozen
    // contract that explicit links are authoritative in both surfaces. The
    // resolver keeps explicit-link resolution O(n) over the full set and bounds
    // only the inherently O(n^2) NL heuristic internally, so feeding everything
    // is cheap. Search inherently sees only query-matched hits — that is the
    // legitimate search scope; the fix is about not dropping explicit links
    // among the matches by rank.
    let entries = hits.iter().map(|hit| &hit.entry).collect::<Vec<_>>();
    supersession::suppressed_ids(&entries, Some(phrase))
}

fn collapse_duplicate_hits(hits: &mut Vec<SearchHit>, store_root: &Path) {
    let mut seen = BTreeSet::new();
    let project_keys = project_family_keys(hits, store_root);
    hits.retain(|hit| {
        let key = duplicate_key(&hit.entry, &hit.snippet, &project_keys);
        seen.insert(key)
    });
}

fn project_family_keys(hits: &[SearchHit], store_root: &Path) -> HashMap<String, String> {
    let mut keys = HashMap::new();
    for hit in hits {
        let Some(project_id) = hit.entry.project_id.as_ref() else {
            continue;
        };
        if keys.contains_key(project_id) {
            continue;
        }
        let related = project::related_project_ids(store_root, project_id)
            .unwrap_or_else(|_| BTreeSet::from([project_id.clone()]));
        let family_key = related
            .iter()
            .next()
            .cloned()
            .unwrap_or_else(|| project_id.clone());
        for related_id in related {
            keys.insert(related_id, family_key.clone());
        }
    }
    keys
}

fn duplicate_key(
    entry: &IndexEntry,
    fallback: &str,
    project_keys: &HashMap<String, String>,
) -> String {
    let body = if entry.body.is_empty() {
        fallback
    } else {
        entry.body.as_str()
    };
    let normalized = normalize_duplicate_text(body);
    if entry.scope == "project" {
        // Identical wording in two projects can represent two independently
        // owned facts. Cross-project search must not collapse one merely
        // because their bodies match byte-for-byte.
        let project_key = entry
            .project_id
            .as_deref()
            .and_then(|project_id| project_keys.get(project_id).cloned())
            .or_else(|| entry.project_id.clone())
            .unwrap_or_default();
        return format!("project:{project_key}:{normalized}");
    }
    normalized
}

fn normalize_duplicate_text(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn indexed_body<'a>(store_root: &Path, entry: &'a IndexEntry) -> Result<Cow<'a, str>, SearchError> {
    if !entry.body.is_empty() {
        return Ok(Cow::Borrowed(entry.body.as_str()));
    }

    let note_path = store_root.join(&entry.note_path);
    let contents = fs::read_to_string(&note_path).map_err(|err| SearchError::ReadNote {
        path: note_path.clone(),
        message: err.to_string(),
    })?;
    let note = note::parse_note(&contents).map_err(|err| SearchError::ParseNote {
        path: note_path,
        message: err.to_string(),
    })?;
    Ok(Cow::Owned(note.body))
}

fn curated_source_allowed(sources: &[String]) -> bool {
    sources
        .iter()
        .any(|source| source == "curated" || source == "all")
}

fn source_allowed(entry: &IndexEntry, sources: &[String], include_inbox: bool) -> bool {
    if sources.iter().any(|source| source == "all") {
        return true;
    }
    if entry.id.starts_with("curated:") {
        return sources.iter().any(|source| source == "curated");
    }

    match entry.entry_kind {
        note::EntryKind::Remember => {
            sources.is_empty() || sources.iter().any(|source| source == "remembered")
        }
        note::EntryKind::Note => include_inbox || sources.iter().any(|source| source == "inbox"),
    }
}

fn scope_allowed(entry: &IndexEntry, scopes: &[String]) -> bool {
    scopes.is_empty() || scopes.iter().any(|scope| scope == &entry.scope)
}

fn curated_scope_allowed(candidate: &CuratedFile, scopes: &[String]) -> bool {
    scopes.is_empty() || scopes.iter().any(|scope| scope == &candidate.scope)
}

fn project_filter_ids(
    store_root: &Path,
    project_id: Option<&str>,
) -> Result<Option<BTreeSet<String>>, SearchError> {
    // Search needs the same project-identity continuity as prompt context:
    // indexed notes keep their original project_id, while aliases declare that
    // old and current ids should be queried as one logical project.
    project_id
        .map(|project_id| {
            project::related_project_ids(store_root, project_id).map_err(project_alias_error)
        })
        .transpose()
}

fn project_alias_error(err: project::ProjectError) -> SearchError {
    match err {
        project::ProjectError::Alias { path, message } => {
            SearchError::ProjectAlias { path, message }
        }
        other => SearchError::ProjectAlias {
            path: PathBuf::new(),
            message: other.to_string(),
        },
    }
}

fn project_allowed(
    entry: &IndexEntry,
    project_ids: Option<&BTreeSet<String>>,
    project_only: bool,
) -> bool {
    if !project_only {
        return true;
    }
    let Some(project_ids) = project_ids else {
        return false;
    };
    entry.scope == "project" && project_matches(entry, project_ids)
}

/// Keep what a project-only search may return, by the project aliases of the
/// local projection instead of those in the store.
pub fn retain_project_entries(
    entries: &mut Vec<IndexEntry>,
    project_id: Option<&str>,
    project_aliases: &BTreeMap<String, String>,
) {
    let project_ids = project_id.map(|id| local_project_family_ids(id, project_aliases));
    entries.retain(|entry| project_allowed(entry, project_ids.as_ref(), true));
}

fn project_matches(entry: &IndexEntry, project_ids: &BTreeSet<String>) -> bool {
    entry
        .project_id
        .as_deref()
        .is_some_and(|project_id| project_ids.contains(project_id))
}

fn project_boost(
    base_score: usize,
    entry: &IndexEntry,
    project_ids: Option<&BTreeSet<String>>,
) -> usize {
    if base_score == 0
        || !project_ids.is_some_and(|project_ids| project_matches(entry, project_ids))
    {
        return 0;
    }
    base_score.saturating_div(10).max(1)
}

fn validity_allows(entry: &IndexEntry, query: &SearchQuery) -> bool {
    validity::allows_search(
        entry,
        query.temporal_intent() == Some(TemporalIntent::Oldest),
    )
}

#[derive(Debug, Clone)]
struct SearchQuery {
    phrase: Pattern,
    terms: Vec<QueryTerm>,
    entities: Vec<entity::EntityId>,
}

#[derive(Debug, Clone)]
struct QueryTerm {
    value: Pattern,
    alternatives: Vec<Pattern>,
    required: bool,
}

/// A text to look for in every memory. Preparing the search costs more than
/// searching a short text, so it is done once for each query.
#[derive(Debug, Clone)]
struct Pattern {
    text: String,
    finder: memchr::memmem::Finder<'static>,
}

impl Pattern {
    fn new(text: String) -> Self {
        #[cfg(test)]
        PREPARED_PATTERNS.with(|count| count.set(count.get() + 1));
        let finder = memchr::memmem::Finder::new(&text).into_owned();
        Self { text, finder }
    }
}

#[cfg(test)]
thread_local! {
    /// How many searches this test thread has prepared.
    static PREPARED_PATTERNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl SearchQuery {
    fn parse(input: &str, registry: &entity::EntityRegistry) -> Result<Self, SearchError> {
        let phrase = input.trim().to_ascii_lowercase();
        if phrase.is_empty() {
            return Err(SearchError::EmptyQuery);
        }

        let raw_terms = phrase
            .split_whitespace()
            .filter_map(normalize_query_token)
            .collect::<Vec<_>>();
        if raw_terms.is_empty() {
            return Err(SearchError::EmptyQuery);
        }
        let meaningful_terms = raw_terms
            .iter()
            .filter(|term| !is_query_stopword(term))
            .cloned()
            .collect::<Vec<_>>();
        let terms = meaningful_terms
            .into_iter()
            .filter(|term| !term.is_empty())
            .map(QueryTerm::new)
            .collect::<Vec<_>>();
        let terms = if terms.is_empty() {
            raw_terms
                .into_iter()
                .map(QueryTerm::new)
                .collect::<Vec<_>>()
        } else {
            terms
        };

        let entities = entity::extract_with_registry(input, registry);

        Ok(Self {
            phrase: Pattern::new(phrase),
            terms,
            entities,
        })
    }

    fn min_matching_terms(&self) -> usize {
        match self.terms.len() {
            0 => 0,
            1..=3 => self.terms.len(),
            len => ((len * 3).div_ceil(5)).max(3),
        }
    }

    fn temporal_intent(&self) -> Option<TemporalIntent> {
        if contains_temporal_indicator(&self.phrase.text, NEWEST_TERMS) {
            return Some(TemporalIntent::Newest);
        }
        if contains_temporal_indicator(&self.phrase.text, OLDEST_TERMS) {
            return Some(TemporalIntent::Oldest);
        }
        None
    }

    fn has_required_terms(&self) -> bool {
        self.terms.iter().any(|term| term.required)
    }

    fn has_entities(&self) -> bool {
        !self.entities.is_empty()
    }
}

impl QueryTerm {
    fn new(value: String) -> Self {
        let alternatives = term_alternatives(&value);
        Self {
            required: is_required_query_term(&value) || is_required_intent_term(&value),
            value: Pattern::new(value),
            alternatives: alternatives.into_iter().map(Pattern::new).collect(),
        }
    }
}

/// Other words that count as the query word `value`, without `value` itself.
fn term_alternatives(value: &str) -> Vec<String> {
    let mut alternatives = Vec::new();
    alternatives.extend(concept_aliases(value).into_iter().map(str::to_owned));
    alternatives.extend(morphological_alternatives(value));
    alternatives.sort();
    alternatives.dedup();
    alternatives.retain(|alternative| alternative != value);
    alternatives
}

fn score_text(body: &str, query: &SearchQuery) -> usize {
    score_text_trace(body, query).total()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TextScoreTrace {
    phrase: usize,
    terms: usize,
}

impl TextScoreTrace {
    fn total(&self) -> usize {
        self.phrase + self.terms
    }
}

fn score_text_trace(body: &str, query: &SearchQuery) -> TextScoreTrace {
    let lower = body.to_ascii_lowercase();
    let exact = count_pattern_matches(&lower, &query.phrase, query.has_required_terms());
    if exact > 0 {
        // Keep phrase hits clearly above keyword-only hits without making the
        // scoring model clever. Exact recall should remain the most predictable
        // path for humans, while agents can still use natural token queries.
        return TextScoreTrace {
            phrase: exact * (query.terms.len() * 20 + 100),
            terms: 0,
        };
    }

    let coverage = term_coverage(&lower, query);
    if coverage.required_matched == coverage.required_total
        && coverage.matched >= query.min_matching_terms()
    {
        return TextScoreTrace {
            phrase: 0,
            terms: coverage.matched * 10 + coverage.score,
        };
    }

    TextScoreTrace::default()
}

fn normalize_query_token(token: &str) -> Option<String> {
    let normalized = token
        .trim_matches(|ch: char| {
            !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '/' | '#'))
        })
        .to_ascii_lowercase();
    (!normalized.is_empty()).then_some(normalized)
}

fn is_query_stopword(term: &str) -> bool {
    matches!(
        term,
        "a" | "am"
            | "an"
            | "and"
            | "are"
            | "as"
            | "at"
            | "be"
            | "before"
            | "can"
            | "could"
            | "did"
            | "do"
            | "does"
            | "for"
            | "from"
            | "had"
            | "has"
            | "have"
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
            | "after"
            | "current"
            | "currently"
            | "earliest"
            | "first"
            | "former"
            | "formerly"
            | "initial"
            | "last"
            | "latest"
            | "later"
            | "newest"
            | "now"
            | "old"
            | "oldest"
            | "original"
            | "previous"
            | "previously"
            | "recent"
            | "recently"
            | "was"
            | "were"
            | "which"
            | "with"
            | "would"
    )
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum TemporalIntent {
    Newest,
    Oldest,
}

const NEWEST_TERMS: &[&str] = &[
    "current",
    "currently",
    "last",
    "latest",
    "later",
    "newest",
    "now",
    "recent",
    "recently",
];
const OLDEST_TERMS: &[&str] = &[
    "earliest",
    "first",
    "former",
    "formerly",
    "initial",
    "old",
    "oldest",
    "original",
    "previous",
    "previously",
];

fn contains_temporal_indicator(phrase: &str, terms: &[&str]) -> bool {
    phrase
        .split_whitespace()
        .filter_map(normalize_query_token)
        .any(|term| terms.iter().any(|candidate| *candidate == term))
}

fn is_required_query_term(term: &str) -> bool {
    matches!(
        term,
        "not" | "no" | "never" | "without" | "except" | "exclude"
    )
}

fn is_required_intent_term(term: &str) -> bool {
    matches!(
        term,
        "buy"
            | "bought"
            | "favorite"
            | "favourite"
            | "order"
            | "ordered"
            | "prefer"
            | "preferred"
            | "prefers"
            | "preference"
            | "preferences"
            | "purchase"
            | "purchased"
    )
}

fn concept_aliases(term: &str) -> Vec<&'static str> {
    match term {
        "agent" | "agents" | "coding" => vec!["agents.md", "agent instructions"],
        "documented" | "documentation" | "docs" => vec!["agents.md", "instructions"],
        "rules" | "guidelines" | "policy" | "policies" => vec!["instructions", "agents.md"],
        "ship" | "shipping" | "commit" | "commits" | "committing" => vec!["checkrun", "lint"],
        "validate" | "validates" | "validation" | "verify" | "verifies" => {
            vec!["checkrun", "lint", "format"]
        }
        "buy" | "bought" | "order" | "ordered" | "purchase" | "purchased" => {
            vec!["shopping", "payment"]
        }
        "favorite" | "favourite" | "prefer" | "preferred" | "prefers" | "preference"
        | "preferences" => vec![
            "likes",
            "like",
            "favorite",
            "prefer",
            "prefers",
            "preferred",
            "preference",
            "preferences",
        ],
        "recommend" | "recommendation" | "recommendations" | "recommended" | "suggest"
        | "suggested" | "suggestion" | "suggestions" => {
            vec!["recommend", "suggest", "advice"]
        }
        "tell" | "told" | "said" | "say" => vec!["mentioned", "said"],
        _ => Vec::new(),
    }
}

fn term_score(lower: &str, term: &QueryTerm) -> usize {
    let score = count_pattern_matches(lower, &term.value, term.required)
        + term
            .alternatives
            .iter()
            .map(|alternative| count_pattern_matches(lower, alternative, term.required))
            .sum::<usize>();
    score.min(3)
}

#[derive(Debug, Clone, Copy)]
struct TermCoverage {
    matched: usize,
    required_matched: usize,
    required_total: usize,
    score: usize,
}

fn term_coverage(lower: &str, query: &SearchQuery) -> TermCoverage {
    query.terms.iter().fold(
        TermCoverage {
            matched: 0,
            required_matched: 0,
            required_total: 0,
            score: 0,
        },
        |coverage, term| {
            let score = term_score(lower, term);
            let required_total = coverage.required_total + usize::from(term.required);
            if score == 0 {
                TermCoverage {
                    required_total,
                    ..coverage
                }
            } else {
                TermCoverage {
                    matched: coverage.matched + 1,
                    required_matched: coverage.required_matched + usize::from(term.required),
                    required_total,
                    score: coverage.score + score,
                }
            }
        },
    )
}

fn morphological_alternatives(term: &str) -> Vec<String> {
    let mut alternatives = Vec::new();
    if term.len() >= 4 {
        alternatives.push(format!("{term}s"));
        alternatives.push(format!("{term}ed"));
        alternatives.push(format!("{term}ing"));
        if let Some(stem) = term.strip_suffix('y').filter(|stem| !stem.is_empty()) {
            alternatives.push(format!("{stem}ies"));
        } else {
            alternatives.push(format!("{term}es"));
        }
        if let Some(stem) = term.strip_suffix('e').filter(|stem| stem.len() >= 3) {
            alternatives.push(format!("{stem}ed"));
            alternatives.push(format!("{stem}ing"));
        }
    }
    if let Some(stem) = term.strip_suffix("ies").filter(|stem| stem.len() >= 3) {
        alternatives.push(format!("{stem}y"));
    }
    if let Some(stem) = term.strip_suffix("es").filter(|stem| stem.len() >= 4) {
        alternatives.push(stem.to_owned());
    }
    if let Some(stem) = term.strip_suffix('s').filter(|stem| stem.len() >= 4) {
        alternatives.push(stem.to_owned());
    }
    if let Some(stem) = term.strip_suffix("ed").filter(|stem| stem.len() >= 4) {
        alternatives.push(stem.to_owned());
        alternatives.push(format!("{stem}e"));
    }
    if let Some(stem) = term.strip_suffix("ing").filter(|stem| stem.len() >= 4) {
        alternatives.push(stem.to_owned());
        alternatives.push(format!("{stem}e"));
    }
    alternatives
}

fn count_pattern_matches(lower: &str, pattern: &Pattern, require_right_boundary: bool) -> usize {
    if pattern.text.is_empty() {
        return 0;
    }

    // Recall scans every body for every query word, so this is the hot loop of
    // each prompt. `memmem` finds the same matches as `str::find`, left to right
    // and without overlap, and is faster once the search is prepared.
    pattern
        .finder
        .find_iter(lower.as_bytes())
        .filter(|&start| {
            let end = start + pattern.text.len();
            pattern_boundary_allows(lower.as_bytes(), start, end, require_right_boundary)
        })
        .count()
}

fn pattern_boundary_allows(
    bytes: &[u8],
    start: usize,
    end: usize,
    require_right_boundary: bool,
) -> bool {
    let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
    let right_ok =
        !require_right_boundary || end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
    left_ok && right_ok
}

fn score_entry(entry: &IndexEntry, body: &str, query: &SearchQuery) -> SearchScoreTrace {
    let metadata = searchable_metadata(entry);
    let body_score = score_text_trace(body, query);
    let metadata_score = score_text_trace(&metadata, query);
    // Natural recall queries can span metadata and body text, for example a
    // subject naming the workflow and a body naming the concrete preference.
    // Only use the combined view as a fallback so ordinary body/metadata hits
    // are not double-counted.
    let combined_score =
        if body_score.total() == 0 && metadata_score.total() == 0 && !query.has_required_terms() {
            score_text_trace(&format!("{metadata} {body}"), query)
        } else {
            TextScoreTrace::default()
        };
    SearchScoreTrace {
        retrieval: 0,
        body_phrase: body_score.phrase,
        body_terms: body_score.terms,
        metadata_phrase: metadata_score.phrase,
        metadata_terms: metadata_score.terms,
        combined_phrase: combined_score.phrase,
        combined_terms: combined_score.terms,
        entity: score_entities(entry, query),
        project: 0,
    }
}

fn searchable_metadata(entry: &IndexEntry) -> String {
    entry
        .subject
        .as_deref()
        .into_iter()
        .chain(entry.tags.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

fn score_entities(entry: &IndexEntry, query: &SearchQuery) -> usize {
    if !query.has_entities() || entry.entities.is_empty() || query.has_required_terms() {
        return 0;
    }

    let overlap = query
        .entities
        .iter()
        .filter(|entity| entry.entities.contains(*entity))
        .count();
    if overlap == 0 {
        return 0;
    }

    // Entity overlap is strong enough to recall an alias-only hit, but still
    // below exact phrase matches. This lets "pre landing verification" recover
    // a `sley ready` memory without allowing one broad entity to dominate
    // obvious textual matches.
    overlap * 45
}

fn curated_entry(curated: &CuratedFile, registry: &entity::EntityRegistry) -> IndexEntry {
    IndexEntry {
        id: curated.id.clone(),
        store_id: String::new(),
        entry_kind: note::EntryKind::Remember,
        scope: curated.scope.clone(),
        project_id: curated.project_id.clone(),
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
        body: curated.body.clone(),
        note_path: curated.relative_path.clone(),
        event_path: None,
    }
}

fn snippet(entry: &IndexEntry, body: &str, query: &SearchQuery) -> String {
    if let Some(line) = matching_body_line(body, query) {
        return line.chars().take(160).collect();
    }

    if let Some(subject) = entry
        .subject
        .as_deref()
        .filter(|subject| score_text(subject, query) > 0)
    {
        return format!("subject: {subject}");
    }

    let tags = entry.tags.join(",");
    if score_text(&tags, query) > 0 {
        return format!("tags: {tags}");
    }

    body.trim().chars().take(160).collect()
}

fn curated_snippet(body: &str, query: &SearchQuery) -> String {
    matching_body_line(body, query)
        .unwrap_or_else(|| body.trim())
        .chars()
        .take(160)
        .collect()
}

fn matching_body_line<'a>(body: &'a str, query: &SearchQuery) -> Option<&'a str> {
    body.lines()
        .find(|line| line.to_ascii_lowercase().contains(&query.phrase.text))
        .or_else(|| {
            body.lines().find(|line| {
                let lower = line.to_ascii_lowercase();
                term_coverage(&lower, query).matched >= query.min_matching_terms()
            })
        })
        .map(str::trim)
}

fn timestamp_rank(value: &str) -> i128 {
    OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .map(|timestamp| timestamp.unix_timestamp_nanos())
        .unwrap_or_default()
}

fn temporal_rank(intent: Option<TemporalIntent>, created_at: &str) -> i128 {
    match intent {
        Some(TemporalIntent::Newest) => timestamp_rank(created_at),
        Some(TemporalIntent::Oldest) => -timestamp_rank(created_at),
        None => 0,
    }
}

fn confidence_rank(confidence: note::Confidence) -> u8 {
    match confidence {
        note::Confidence::High => 3,
        note::Confidence::Medium => 2,
        note::Confidence::Low => 1,
    }
}

/// Search over a prebuilt Tantivy index instead of the lexical scan.
///
/// Candidate generation is BM25 (high recall on paraphrased/multi-session
/// queries); `hm` policy is then applied as a mandatory post-filter exactly as
/// in the lexical path — the index is a recall optimization, never a security
/// boundary. The caller is responsible for building/refreshing `index` from the
/// same `entries`; `search_documents` and `entries_fingerprint` support that.
///
/// On any retrieval-engine failure this returns [`SearchError::Retrieval`] so
/// the caller can fall back to [`search`] rather than show no results.
pub fn search_indexed(
    input: SearchInput<'_>,
    index: &SearchIndex,
) -> Result<Vec<SearchHit>, SearchError> {
    Ok(search_indexed_report(input, index)?.hits)
}

/// Search the prebuilt index, keeping curated-collection diagnostics.
pub fn search_indexed_report(
    input: SearchInput<'_>,
    index: &SearchIndex,
) -> Result<SearchReport, SearchError> {
    search_indexed_with_mode(input, index, false)
}

/// Search the prebuilt index only for memory owned by the active project.
pub fn search_indexed_project_only(
    input: SearchInput<'_>,
    index: &SearchIndex,
) -> Result<Vec<SearchHit>, SearchError> {
    Ok(search_indexed_project_only_report(input, index)?.hits)
}

/// Search the prebuilt index for project-owned memory, keeping diagnostics.
pub fn search_indexed_project_only_report(
    input: SearchInput<'_>,
    index: &SearchIndex,
) -> Result<SearchReport, SearchError> {
    search_indexed_with_mode(input, index, true)
}

/// Query a fresh local Tantivy index without consulting canonical store paths.
///
/// The supplied projection already contains curated bodies, normalized project
/// aliases, and the entity registry, so the normal policy post-filter remains
/// intact while lifecycle hooks avoid mounted filesystem I/O.
pub fn search_indexed_local(
    input: SearchInput<'_>,
    projection_entries: &[IndexEntry],
    index: &SearchIndex,
    registry: &entity::EntityRegistry,
    project_aliases: &BTreeMap<String, String>,
) -> Result<Vec<SearchHit>, SearchError> {
    let project_ids = input
        .project_id
        .map(|project_id| local_project_family_ids(project_id, project_aliases));
    Ok(search_indexed_with_resources(
        input,
        index,
        false,
        registry,
        project_ids,
        false,
        Some(project_aliases),
        Some(projection_entries),
    )?
    .hits)
}

fn search_indexed_with_mode(
    input: SearchInput<'_>,
    index: &SearchIndex,
    project_only: bool,
) -> Result<SearchReport, SearchError> {
    let registry = entity::EntityRegistry::load_for_store(input.store_root)
        .map_err(|err| SearchError::EntityRegistry(err.to_string()))?;
    let project_ids = project_filter_ids(input.store_root, input.project_id)?;
    search_indexed_with_resources(
        input,
        index,
        project_only,
        &registry,
        project_ids,
        true,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn search_indexed_with_resources(
    input: SearchInput<'_>,
    index: &SearchIndex,
    project_only: bool,
    registry: &entity::EntityRegistry,
    project_ids: Option<BTreeSet<String>>,
    collect_canonical_curated: bool,
    local_project_aliases: Option<&BTreeMap<String, String>>,
    local_projection_entries: Option<&[IndexEntry]>,
) -> Result<SearchReport, SearchError> {
    let query = SearchQuery::parse(input.query, registry)?;
    let by_id: HashMap<&str, &IndexEntry> = input
        .entries
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect();

    // Match the lexical path's temporal handling: an "oldest/first/original"
    // query intends historical data, so expired records must remain eligible.
    // Hardcoding include_expired=false would silently hide them under the
    // Tantivy backend only.
    let include_expired = contains_temporal_indicator(input.query, OLDEST_TERMS);

    // Policy filtering and the bounded active-project boost happen after BM25
    // candidate generation. Query every indexed candidate so filtered records
    // cannot empty the result and an active-project near-tie just outside an
    // arbitrary pre-window cannot be lost before reranking.
    let over_fetch = input.entries.len().max(input.limit);
    let ranked = index
        .query(input.query, over_fetch)
        .map_err(|err| SearchError::Retrieval(err.to_string()))?;

    let mut indexed_hits = Vec::new();
    for ranked_hit in ranked {
        let Some(entry) = by_id.get(ranked_hit.id.as_str()) else {
            continue;
        };
        if !collect_canonical_curated && entry.id.starts_with("curated:") {
            continue;
        }
        if !source_allowed(entry, input.sources, input.include_inbox)
            || !scope_allowed(entry, input.scopes)
            || !project_allowed(entry, project_ids.as_ref(), project_only)
            || !visibility::audience_allows(entry, input.agent_id)
            || !validity::allows_search(entry, include_expired)
        {
            continue;
        }
        let body = indexed_body(input.store_root, entry)?;
        // BM25 scores are small non-negative floats; scale to the integer score
        // contract while preserving rank order. Guard against a non-finite score
        // (NaN/inf) so a pathological corpus cannot mint a `usize::MAX` rank.
        let base_score = if ranked_hit.score.is_finite() && ranked_hit.score >= 0.0 {
            (f64::from(ranked_hit.score) * 1000.0) as usize
        } else {
            0
        };
        let project = project_boost(base_score, entry, project_ids.as_ref());
        indexed_hits.push(SearchHit {
            entry: (*entry).clone(),
            score: base_score.saturating_add(project),
            trace: SearchScoreTrace {
                retrieval: base_score,
                project,
                ..SearchScoreTrace::default()
            },
            snippet: retrieval_snippet(&body),
        });
    }
    let requested_limit = input.limit;
    if !collect_canonical_curated {
        finish_local_hits(
            &mut indexed_hits,
            &query.phrase.text,
            query.temporal_intent(),
            usize::MAX,
            local_project_aliases.expect("local search carries project aliases"),
        );
        let lexical_hits = search_local_index(
            SearchInput {
                store_root: input.store_root,
                entries: local_projection_entries.expect("local search carries projection entries"),
                query: input.query,
                scopes: input.scopes,
                sources: input.sources,
                include_inbox: input.include_inbox,
                agent_id: input.agent_id,
                project_id: input.project_id,
                limit: usize::MAX,
            },
            registry,
            local_project_aliases.expect("local search carries project aliases"),
        )?;
        // Local search never walks canonical curated files (the projection
        // already carries their bodies), so there are no collection warnings.
        return Ok(SearchReport {
            hits: merge_ranked_sources_local(
                vec![indexed_hits, lexical_hits],
                requested_limit,
                local_project_aliases.expect("local search carries project aliases"),
            ),
            warnings: Vec::new(),
        });
    }

    // Tantivy raises semantic recall, but it must complement rather than replace
    // deterministic lexical/entity matching. Retain each complete ranked stream
    // until the final merge so duplicate BM25 hits cannot crowd a lexical-only
    // match beyond an intermediate output window.
    finish_hits(
        &mut indexed_hits,
        input.store_root,
        &query.phrase.text,
        query.temporal_intent(),
        usize::MAX,
    );
    let lexical_input = SearchInput {
        limit: usize::MAX,
        ..input.clone()
    };
    let lexical_report = if project_only {
        search_project_only_report(lexical_input)?
    } else {
        search_report(lexical_input)?
    };
    Ok(SearchReport {
        hits: merge_ranked_sources(
            vec![indexed_hits, lexical_report.hits],
            requested_limit,
            input.store_root,
        ),
        warnings: lexical_report.warnings,
    })
}

fn merge_ranked_sources_local(
    mut sources: Vec<Vec<SearchHit>>,
    limit: usize,
    project_aliases: &BTreeMap<String, String>,
) -> Vec<SearchHit> {
    let project_keys = sources
        .iter()
        .flatten()
        .filter_map(|hit| hit.entry.project_id.as_ref())
        .map(|project_id| {
            (
                project_id.clone(),
                project_aliases
                    .get(project_id)
                    .cloned()
                    .unwrap_or_else(|| project_id.clone()),
            )
        })
        .collect::<HashMap<_, _>>();
    let mut hits = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut seen_content = BTreeSet::new();
    // BM25 and lexical scores have different scales, so a global score sort
    // would let one backend erase the other's useful recall. Preserve each
    // source's internal rank and take candidates round-robin instead. Deduplicate
    // only when admitting a hit so overlap never consumes the caller's limit.
    loop {
        let mut advanced = false;
        for source in &mut sources {
            if source.is_empty() {
                continue;
            }
            advanced = true;
            let hit = source.remove(0);
            let duplicate = duplicate_key(&hit.entry, &hit.snippet, &project_keys);
            if seen_ids.insert(hit.entry.id.clone()) && seen_content.insert(duplicate) {
                hits.push(hit);
                if hits.len() >= limit {
                    return hits;
                }
            }
        }
        if !advanced {
            return hits;
        }
    }
}

fn merge_ranked_sources(
    mut sources: Vec<Vec<SearchHit>>,
    limit: usize,
    store_root: &Path,
) -> Vec<SearchHit> {
    let all_hits = sources.iter().flatten().cloned().collect::<Vec<_>>();
    let project_keys = project_family_keys(&all_hits, store_root);
    let mut hits = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut seen_content = BTreeSet::new();
    // Keep the same round-robin contract as local search. Within one source's
    // turn, skip entries already supplied by an earlier stream so a heavily
    // overlapping backend still gets a chance to contribute one distinct hit.
    loop {
        let mut advanced = false;
        for source in &mut sources {
            while let Some(hit) = source.first() {
                let hit = hit.clone();
                source.remove(0);
                let duplicate = duplicate_key(&hit.entry, &hit.snippet, &project_keys);
                if seen_ids.insert(hit.entry.id.clone()) && seen_content.insert(duplicate) {
                    hits.push(hit);
                    advanced = true;
                    break;
                }
            }
            if hits.len() >= limit {
                return hits;
            }
        }
        if !advanced {
            return hits;
        }
    }
}

/// Map index entries to search documents for indexing. Resolves the canonical
/// body for older cache entries that did not store it inline.
pub fn search_documents(
    store_root: &Path,
    entries: &[IndexEntry],
) -> Result<Vec<SearchDocument>, SearchError> {
    entries
        .iter()
        .map(|entry| {
            let body = indexed_body(store_root, entry)?;
            Ok(SearchDocument {
                id: entry.id.clone(),
                subject: entry.subject.clone(),
                tags: entry.tags.clone(),
                body: body.into_owned(),
            })
        })
        .collect()
}

/// Content fingerprint of an entry set, used to decide whether a cached Tantivy
/// index is still fresh. Stable across entry ordering: ids are sorted before
/// hashing. Includes the indexed text (subject/tags/body) AND the fields that
/// drive post-filtering (scope/project_id/audience), so a metadata-only edit
/// that changes which records a query may return still invalidates the cache.
pub fn entries_fingerprint(entries: &[IndexEntry]) -> String {
    let mut keyed: Vec<&IndexEntry> = entries.iter().collect();
    keyed.sort_by(|left, right| left.id.cmp(&right.id));
    let mut hasher = Sha256::new();
    for entry in keyed {
        for field in [
            entry.id.as_str(),
            entry.subject.as_deref().unwrap_or_default(),
            &entry.tags.join(","),
            entry.scope.as_str(),
            entry.project_id.as_deref().unwrap_or_default(),
            &entry.audience.join(","),
            entry.body.as_str(),
        ] {
            hasher.update(field.as_bytes());
            hasher.update([0u8]);
        }
    }
    crate::hash::lower_hex(&hasher.finalize())
}

/// First non-empty trimmed line of a body, bounded for display.
fn retrieval_snippet(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .chars()
        .take(160)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Sensitivity;
    use crate::index;
    use crate::memory;
    use crate::store::StoreManifest;
    use crate::write::{AtomicWriteOptions, FsyncPolicy};

    use crate::test_support::temp_dir;

    fn manifest() -> StoreManifest {
        StoreManifest::with_identity(
            "personal",
            Some("Personal memory".to_owned()),
            Sensitivity::Private,
            "018f5f57-bd9b-7d33-9e21-1f44f0c5a013".to_owned(),
            "2026-05-16T00:00:00Z".to_owned(),
        )
    }

    fn timestamp(seconds: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(seconds)
            .expect("timestamp")
            .replace_nanosecond(184_921_000)
            .expect("nanos")
    }

    fn options() -> AtomicWriteOptions {
        AtomicWriteOptions {
            fsync: FsyncPolicy::Never,
            ..AtomicWriteOptions::default()
        }
    }

    struct TestRecord<'a> {
        root: &'a Path,
        entry_kind: note::EntryKind,
        scope: &'a str,
        body: &'a str,
        created_at: OffsetDateTime,
        audience: Vec<String>,
        subject: Option<&'a str>,
        tags: Vec<String>,
    }

    fn write_record(
        root: &Path,
        entry_kind: note::EntryKind,
        scope: &str,
        body: &str,
        created_at: OffsetDateTime,
        audience: Vec<String>,
    ) {
        write_record_with_metadata(TestRecord {
            root,
            entry_kind,
            scope,
            body,
            created_at,
            audience,
            subject: None,
            tags: Vec::new(),
        });
    }

    fn write_record_with_metadata(record: TestRecord<'_>) {
        memory::write_record(memory::WriteRecordInput {
            root: record.root,
            manifest: &manifest(),
            entry_kind: record.entry_kind,
            created_at: record.created_at,
            agent_id: "codex".to_owned(),
            host_id: "taylor".to_owned(),
            user_id: "chris".to_owned(),
            session_id: None,
            scope: record.scope.to_owned(),
            confidence: note::Confidence::High,
            body: record.body.to_owned(),
            project_id: None,
            subject: record.subject.map(str::to_owned),
            kind: None,
            valid_from: None,
            valid_to: None,
            supersedes: Vec::new(),
            tags: record.tags,
            audience: record.audience,
            source_kind: None,
            source_ref: None,
            write_event: true,
            options: options(),
        })
        .expect("write memory");
    }

    fn write_project_record(root: &Path, body: &str, project_id: &str) {
        write_project_record_at(root, body, project_id, timestamp(1_778_946_153));
    }

    fn write_project_record_at(
        root: &Path,
        body: &str,
        project_id: &str,
        created_at: OffsetDateTime,
    ) {
        memory::write_record(memory::WriteRecordInput {
            root,
            manifest: &manifest(),
            entry_kind: note::EntryKind::Remember,
            created_at,
            agent_id: "codex".to_owned(),
            host_id: "taylor".to_owned(),
            user_id: "chris".to_owned(),
            session_id: None,
            scope: "project".to_owned(),
            confidence: note::Confidence::High,
            body: body.to_owned(),
            project_id: Some(project_id.to_owned()),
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
        .expect("write project memory");
    }

    fn write_project_record_with_validity(
        root: &Path,
        body: &str,
        project_id: &str,
        valid_from: Option<&str>,
        valid_to: Option<&str>,
        supersedes: Vec<String>,
    ) -> String {
        memory::write_record(memory::WriteRecordInput {
            root,
            manifest: &manifest(),
            entry_kind: note::EntryKind::Remember,
            created_at: timestamp(1_778_946_153),
            agent_id: "codex".to_owned(),
            host_id: "taylor".to_owned(),
            user_id: "chris".to_owned(),
            session_id: None,
            scope: "project".to_owned(),
            confidence: note::Confidence::High,
            body: body.to_owned(),
            project_id: Some(project_id.to_owned()),
            subject: None,
            kind: None,
            valid_from: valid_from.map(str::to_owned),
            valid_to: valid_to.map(str::to_owned),
            supersedes,
            tags: Vec::new(),
            audience: Vec::new(),
            source_kind: None,
            source_ref: None,
            write_event: true,
            options: options(),
        })
        .expect("write project memory")
        .id
    }

    fn entries(root: &Path, cache: &Path) -> Vec<IndexEntry> {
        index_report(root, cache).entries
    }

    fn index_report(root: &Path, cache: &Path) -> index::RebuildIndexReport {
        index::rebuild_index(index::RebuildIndexInput {
            store_name: "personal",
            store_root: root,
            cache_dir: cache,
            options: options(),
            path_case: crate::path::PathCase::Sensitive,
        })
        .expect("rebuild index")
    }

    fn hit_bodies(hits: &[SearchHit]) -> Vec<String> {
        hits.iter().map(|hit| hit.entry.body.clone()).collect()
    }

    fn build_index(root: &Path, entries: &[IndexEntry]) -> SearchIndex {
        let index = SearchIndex::in_memory().expect("create index");
        let documents = search_documents(root, entries).expect("documents");
        index.rebuild(&documents).expect("rebuild");
        index
    }

    fn indexed_input<'a>(
        root: &'a Path,
        entries: &'a [IndexEntry],
        query: &'a str,
        scopes: &'a [String],
        agent_id: Option<&'a str>,
        project_id: Option<&'a str>,
    ) -> SearchInput<'a> {
        SearchInput {
            store_root: root,
            entries,
            query,
            scopes,
            sources: &[],
            include_inbox: false,
            agent_id,
            project_id,
            limit: 20,
        }
    }

    #[test]
    fn indexed_search_returns_body_matches() {
        let dir = temp_dir("indexed-body-match");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "Chris prefers dark roast coffee for mornings.",
            timestamp(1_778_946_153),
            Vec::new(),
        );
        let entries = entries(&root, &cache);
        let index = build_index(&root, &entries);

        let hits = search_indexed(
            indexed_input(&root, &entries, "coffee preference", &[], None, None),
            &index,
        )
        .expect("indexed search");

        assert_eq!(hits.len(), 1);
        assert!(hits[0].snippet.contains("coffee"));
    }

    #[test]
    fn indexed_and_lexical_search_deduplicate_identical_cross_source_memory() {
        let dir = temp_dir("indexed-cross-source-duplicate");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let body = "Policy format guidance compares Cedar and Rego.";
        fs::create_dir_all(root.join("rules")).expect("rules dir");
        fs::write(root.join("rules/policy.md"), format!("{body}\n")).expect("curated memory");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            body,
            timestamp(1_778_946_153),
            Vec::new(),
        );
        let entries = entries(&root, &cache);
        let index = build_index(&root, &entries);
        let sources = ["all".to_owned()];
        let input = SearchInput {
            store_root: &root,
            entries: &entries,
            query: "Cedar Rego",
            scopes: &[],
            sources: &sources,
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        };

        let lexical = search(input.clone()).expect("lexical search");
        let indexed = search_indexed(input, &index).expect("indexed search");

        assert_eq!(lexical.len(), 1);
        assert_eq!(indexed.len(), 1);
    }

    #[test]
    fn local_merge_deduplicates_bodyless_legacy_entry_by_id() {
        let dir = temp_dir("local-bodyless-cross-source-duplicate");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "A long legacy memory can produce different lexical and indexed snippets.",
            timestamp(1_778_946_153),
            Vec::new(),
        );
        let entries = entries(&root, &cache);
        let mut indexed_hit = search(indexed_input(
            &root,
            &entries,
            "legacy memory",
            &[],
            None,
            None,
        ))
        .expect("search")
        .remove(0);
        indexed_hit.entry.body.clear();
        indexed_hit.snippet = "A long legacy memory".to_owned();
        let mut lexical_hit = indexed_hit.clone();
        lexical_hit.snippet = "legacy memory can produce different lexical".to_owned();

        let merged = merge_ranked_sources_local(
            vec![vec![indexed_hit], vec![lexical_hit]],
            20,
            &BTreeMap::new(),
        );

        assert_eq!(merged.len(), 1);
    }

    #[test]
    fn indexed_search_is_broad_and_supports_explicit_project_narrowing() {
        let dir = temp_dir("indexed-project");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_project_record(&root, "Project alpha deploys on tag push.", "proj-alpha");
        let entries = entries(&root, &cache);
        let index = build_index(&root, &entries);

        let broad = search_indexed(
            indexed_input(&root, &entries, "deploy tag push", &[], None, None),
            &index,
        )
        .expect("search");
        assert_eq!(broad.len(), 1);

        let matched = search_indexed_project_only(
            indexed_input(
                &root,
                &entries,
                "deploy tag push",
                &[],
                None,
                Some("proj-alpha"),
            ),
            &index,
        )
        .expect("search");
        assert_eq!(matched.len(), 1);

        let wrong = search_indexed_project_only(
            indexed_input(
                &root,
                &entries,
                "deploy tag push",
                &[],
                None,
                Some("proj-beta"),
            ),
            &index,
        )
        .expect("search");
        assert!(wrong.is_empty());
    }

    #[test]
    fn search_boosts_active_project_without_excluding_other_projects() {
        let dir = temp_dir("project-boost");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_project_record(
            &root,
            "Policy format evaluation compares Cedar and Rego.",
            "proj-alpha",
        );
        write_project_record(
            &root,
            "Policy format evaluation compares Cedar and Rego.",
            "proj-beta",
        );
        let entries = entries(&root, &cache);

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "Cedar Rego",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: Some("proj-alpha"),
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].entry.project_id.as_deref(), Some("proj-alpha"));
        assert!(hits[0].trace.project > 0);
        assert_eq!(hits[1].entry.project_id.as_deref(), Some("proj-beta"));
        assert_eq!(hits[1].trace.project, 0);
    }

    #[test]
    fn indexed_project_boost_reranks_beyond_the_previous_candidate_window() {
        let dir = temp_dir("indexed-project-boost-window");
        let root = dir.join("store");
        let cache = dir.join("cache");
        for _ in 0..25 {
            write_project_record(
                &root,
                "Policy evaluation compares Cedar and Rego.",
                "proj-beta",
            );
        }
        // Equal BM25 text written after more than the old 20-candidate window.
        // The active-project boost must still see and rerank this record.
        write_project_record(
            &root,
            "Policy evaluation compares Cedar and Rego.",
            "proj-alpha",
        );
        let report = index_report(&root, &cache);
        let entries = report.entries;
        let index = build_index(&root, &entries);

        let mut input = indexed_input(&root, &entries, "Cedar Rego", &[], None, Some("proj-alpha"));
        input.limit = 1;
        let hits = search_indexed(input, &index).expect("search");

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.project_id.as_deref(), Some("proj-alpha"));
        assert!(hits[0].trace.retrieval > 0);
        assert!(hits[0].trace.project > 0);
        assert_eq!(hits[0].trace.total(), hits[0].score);

        let mut local_input =
            indexed_input(&root, &entries, "Cedar Rego", &[], None, Some("proj-alpha"));
        local_input.limit = 1;
        let local = search_indexed_local(
            local_input,
            &report.projection.entries,
            &index,
            &report.projection.entity_registry,
            &report.projection.project_aliases,
        )
        .expect("local indexed search");
        assert_eq!(local[0].entry.project_id.as_deref(), Some("proj-alpha"));
    }

    #[test]
    fn warm_local_search_preserves_full_canonical_candidate_set() {
        let dir = temp_dir("local-full-corpus");
        let root = dir.join("store");
        let cache = dir.join("cache");
        fs::create_dir_all(root.join("rules")).expect("rules dir");
        fs::write(
            root.join("rules/full-corpus.md"),
            "Warm corpus sentinel curated memory.\n",
        )
        .expect("curated memory");
        for item in 0..64 {
            write_record(
                &root,
                note::EntryKind::Remember,
                "global",
                &format!("Warm corpus sentinel remembered memory {item:03}."),
                timestamp(1_778_946_153 + i64::from(item)),
                Vec::new(),
            );
        }

        let report = index_report(&root, &cache);
        assert_eq!(report.entries.len(), 64);
        assert_eq!(report.projection.entries.len(), 65);
        let sources = ["curated".to_owned(), "remembered".to_owned()];
        let canonical_input = SearchInput {
            store_root: &root,
            entries: &report.entries,
            query: "warm corpus sentinel",
            scopes: &[],
            sources: &sources,
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 128,
        };
        let local_input = SearchInput {
            entries: &report.projection.entries,
            ..canonical_input.clone()
        };

        let canonical_lexical = search(canonical_input.clone()).expect("canonical lexical");
        let local_lexical = search_local_index(
            local_input,
            &report.projection.entity_registry,
            &report.projection.project_aliases,
        )
        .expect("local lexical");
        assert_eq!(hit_ids(&canonical_lexical), hit_ids(&local_lexical));
        assert_eq!(local_lexical.len(), 65);

        let index = build_index(&root, &report.entries);
        let canonical_indexed =
            search_indexed(canonical_input.clone(), &index).expect("canonical indexed");
        let local_indexed = search_indexed_local(
            canonical_input,
            &report.projection.entries,
            &index,
            &report.projection.entity_registry,
            &report.projection.project_aliases,
        )
        .expect("local indexed");
        assert_eq!(hit_ids(&canonical_indexed), hit_ids(&local_indexed));
        assert_eq!(local_indexed.len(), 65);
    }

    #[test]
    fn local_indexed_search_respects_remembered_only_source_policy() {
        let dir = temp_dir("local-remembered-only");
        let root = dir.join("store");
        let cache = dir.join("cache");
        fs::create_dir_all(root.join("rules")).expect("rules dir");
        fs::write(
            root.join("rules/curated-only.md"),
            "Curated-only zirconium guidance.\n",
        )
        .expect("curated memory");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "Remembered copper guidance.",
            timestamp(1_778_946_153),
            Vec::new(),
        );
        let report = index_report(&root, &cache);
        let index = build_index(&root, &report.entries);
        let sources = ["remembered".to_owned()];
        let hits = search_indexed_local(
            SearchInput {
                store_root: &root,
                entries: &report.entries,
                query: "zirconium",
                scopes: &[],
                sources: &sources,
                include_inbox: false,
                agent_id: None,
                project_id: None,
                limit: 20,
            },
            &report.projection.entries,
            &index,
            &report.projection.entity_registry,
            &report.projection.project_aliases,
        )
        .expect("local indexed search");

        assert!(
            hits.is_empty(),
            "curated source bypassed remembered-only policy"
        );
    }

    #[test]
    fn indexed_search_unions_lexical_alias_recall() {
        let dir = temp_dir("indexed-lexical-alias-union");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "Follow AGENTS.md instructions for every repository.",
            timestamp(1_778_946_153),
            Vec::new(),
        );
        let report = index_report(&root, &cache);
        let index = build_index(&root, &report.entries);
        let input = indexed_input(&root, &report.entries, "guidelines", &[], None, None);

        let canonical = search_indexed(input.clone(), &index).expect("canonical indexed search");
        let local = search_indexed_local(
            input,
            &report.projection.entries,
            &index,
            &report.projection.entity_registry,
            &report.projection.project_aliases,
        )
        .expect("local indexed search");

        assert_eq!(
            canonical.len(),
            1,
            "BM25 must not suppress lexical alias recall"
        );
        assert_eq!(
            local.len(),
            1,
            "local BM25 must preserve lexical alias recall"
        );
    }

    fn hit_ids(hits: &[SearchHit]) -> BTreeSet<&str> {
        hits.iter().map(|hit| hit.entry.id.as_str()).collect()
    }

    #[test]
    fn indexed_search_enforces_audience() {
        let dir = temp_dir("indexed-audience");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "agent-private",
            "Agent-private note about the deploy key rotation.",
            timestamp(1_778_946_153),
            vec!["codex".to_owned()],
        );
        let entries = entries(&root, &cache);
        let index = build_index(&root, &entries);

        let wrong = search_indexed(
            indexed_input(&root, &entries, "deploy key", &[], Some("other"), None),
            &index,
        )
        .expect("search");
        assert!(
            wrong.is_empty(),
            "agent-private record leaked to wrong agent"
        );

        let right = search_indexed(
            indexed_input(&root, &entries, "deploy key", &[], Some("codex"), None),
            &index,
        )
        .expect("search");
        assert_eq!(right.len(), 1);
    }

    #[test]
    fn indexed_search_enforces_audience_for_muse() {
        let dir = temp_dir("indexed-audience-muse");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "agent-private",
            "Agent-private note about the deploy key rotation.",
            timestamp(1_778_946_153),
            vec!["muse".to_owned()],
        );
        let entries = entries(&root, &cache);
        let index = build_index(&root, &entries);

        let wrong = search_indexed(
            indexed_input(&root, &entries, "deploy key", &[], Some("codex"), None),
            &index,
        )
        .expect("search");
        assert!(
            wrong.is_empty(),
            "agent-private record leaked to wrong agent"
        );

        let right = search_indexed(
            indexed_input(&root, &entries, "deploy key", &[], Some("muse"), None),
            &index,
        )
        .expect("search");
        assert_eq!(right.len(), 1);
    }

    #[test]
    fn entries_fingerprint_is_order_independent_and_content_sensitive() {
        let dir = temp_dir("fingerprint");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "first record",
            timestamp(1_778_946_153),
            Vec::new(),
        );
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "second record",
            timestamp(1_778_946_154),
            Vec::new(),
        );
        let baseline_entries = entries(&root, &cache);
        let baseline = entries_fingerprint(&baseline_entries);

        let mut reordered = baseline_entries.clone();
        reordered.reverse();
        assert_eq!(
            baseline,
            entries_fingerprint(&reordered),
            "fingerprint must not depend on entry order"
        );

        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "third record changes the corpus",
            timestamp(1_778_946_155),
            Vec::new(),
        );
        let grown = entries(&root, &cache);
        assert_ne!(
            baseline,
            entries_fingerprint(&grown),
            "a content change must change the fingerprint"
        );
    }

    #[test]
    fn entries_fingerprint_reacts_to_metadata_only_edits() {
        let dir = temp_dir("fingerprint-metadata");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "deploy key rotation policy",
            timestamp(1_778_946_153),
            Vec::new(),
        );
        let base = entries(&root, &cache);
        let baseline = entries_fingerprint(&base);

        // A metadata-only change that alters which queries may return the record
        // (scope/audience/project) must invalidate the cache even though the
        // indexed text is byte-identical.
        let mut scoped = base.clone();
        scoped[0].scope = "agent-private".to_owned();
        assert_ne!(baseline, entries_fingerprint(&scoped), "scope change");

        let mut audienced = base.clone();
        audienced[0].audience = vec!["codex".to_owned()];
        assert_ne!(baseline, entries_fingerprint(&audienced), "audience change");
    }

    /// Build an in-memory `IndexEntry` with a body, id, and created_at so a test
    /// can construct a large ranked hit list without touching the filesystem.
    fn search_entry(id: &str, body: &str, created_at: &str, supersedes: Vec<String>) -> IndexEntry {
        IndexEntry {
            id: id.to_owned(),
            store_id: "store".to_owned(),
            entry_kind: note::EntryKind::Remember,
            scope: "global".to_owned(),
            project_id: None,
            audience: Vec::new(),
            tags: Vec::new(),
            subject: None,
            confidence: note::Confidence::High,
            valid_from: None,
            valid_to: None,
            supersedes,
            kind: None,
            entities: Vec::new(),
            classified: None,
            agent_id: "codex".to_owned(),
            host_id: "taylor".to_owned(),
            created_at: created_at.to_owned(),
            body: body.to_owned(),
            note_path: format!("inbox/notes/{id}.md"),
            event_path: None,
        }
    }

    #[test]
    fn explicit_link_suppresses_target_ranked_beyond_window() {
        // Bug 2: the resolver must see the FULL filtered hit set, not a top-128
        // pre-window. Build > 128 matching hits where the explicit correction and
        // its target both rank at the very bottom (oldest), so the old rank-based
        // pre-window would have dropped them before suppression ran.
        let dir = temp_dir("supersede-beyond-window");
        let root = dir.join("store");

        let mut owned = Vec::new();
        // 130 higher-ranked filler hits (newer => sort above the pair). They all
        // match the query token "deploys" so they become real hits.
        for i in 0..130 {
            owned.push(search_entry(
                &format!("filler-{i:03}"),
                "Team deploys the service.",
                "2026-06-10T00:00:00Z",
                Vec::new(),
            ));
        }
        // The superseded target and its explicit correction, both OLDEST so they
        // rank at the bottom of the hit list (position > 128).
        let target = search_entry(
            "old-target",
            "Team deploys with the legacy gate.",
            "2026-06-01T00:00:00Z",
            Vec::new(),
        );
        owned.push(target);
        owned.push(search_entry(
            "new-correction",
            "Team deploys with the modern gate.",
            "2026-06-02T00:00:00Z",
            vec!["old-target".to_owned()],
        ));

        let hits = search(SearchInput {
            store_root: &root,
            entries: &owned,
            query: "deploys",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 200,
        })
        .expect("search");

        assert!(
            hits.iter().all(|hit| hit.entry.id != "old-target"),
            "explicit-supersedes target must be hidden even when ranked beyond the old window"
        );
        assert!(
            hits.iter().any(|hit| hit.entry.id == "new-correction"),
            "the superseding correction should still be returned"
        );
    }

    #[test]
    fn historical_query_keeps_beyond_window_old_fact_visible() {
        // The historical-recall exception must survive the full-set feed at
        // scale: when the query names a token that lives ONLY in the older fact,
        // that older record stays visible even though an explicit correction
        // supersedes it and both rank far below the old top-128 pre-window. This
        // pairs with `explicit_link_suppresses_target_ranked_beyond_window`: same
        // beyond-window layout, but a historical query flips the outcome.
        let dir = temp_dir("supersede-historical-beyond-window");
        let root = dir.join("store");

        let mut owned = Vec::new();
        // 130 higher-ranked filler hits matching the shared token "deploys".
        for i in 0..130 {
            owned.push(search_entry(
                &format!("filler-{i:03}"),
                "Team deploys the service.",
                "2026-06-10T00:00:00Z",
                Vec::new(),
            ));
        }
        // The older fact carries a unique token ("launchctl") absent from the
        // correction; both records rank at the bottom (oldest).
        owned.push(search_entry(
            "old-target",
            "Team deploys with launchctl.",
            "2026-06-01T00:00:00Z",
            Vec::new(),
        ));
        owned.push(search_entry(
            "new-correction",
            "Team deploys with deployctl.",
            "2026-06-02T00:00:00Z",
            vec!["old-target".to_owned()],
        ));

        let hits = search(SearchInput {
            store_root: &root,
            entries: &owned,
            // Query names the token unique to the old fact, triggering the
            // historical exception even though an explicit link supersedes it.
            query: "launchctl",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 200,
        })
        .expect("search");

        assert!(
            hits.iter().any(|hit| hit.entry.id == "old-target"),
            "historical query naming the old-only token must keep the old fact visible"
        );
    }

    #[test]
    fn indexed_search_suppresses_superseded_records() {
        let dir = temp_dir("indexed-supersede");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let old_id = write_project_record_with_validity(
            &root,
            "Project alpha deploys with the manual checklist.",
            "proj-alpha",
            None,
            None,
            Vec::new(),
        );
        write_project_record_with_validity(
            &root,
            "Project alpha deploys with the checkrun gate.",
            "proj-alpha",
            None,
            None,
            vec![old_id.clone()],
        );
        let entries = entries(&root, &cache);
        let index = build_index(&root, &entries);

        // Both records match "deploys"; the superseded older one must be hidden,
        // matching the lexical path's supersession behavior.
        let hits = search_indexed(
            indexed_input(
                &root,
                &entries,
                "alpha deploys",
                &["project".to_owned()],
                None,
                Some("proj-alpha"),
            ),
            &index,
        )
        .expect("search");
        assert!(
            hits.iter().all(|hit| hit.entry.id != old_id),
            "superseded record must not surface; hits={hits:?}"
        );
        assert!(
            hits.iter()
                .any(|hit| hit.entry.body.contains("checkrun gate")),
            "the superseding record should still be returned"
        );
    }

    #[test]
    fn search_finds_remembered_notes_by_default() {
        let dir = temp_dir("remembered");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "TOML config is preferred.",
            timestamp(1_778_946_153),
            Vec::new(),
        );

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "toml",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 1);
        assert!(hits[0].score > 0);
        assert_eq!(hits[0].snippet, "TOML config is preferred.");
    }

    #[test]
    fn search_uses_indexed_body_without_reopening_note() {
        let dir = temp_dir("indexed-body");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "Indexed bodies keep warm search fast.",
            timestamp(1_778_946_153),
            Vec::new(),
        );
        let entries = entries(&root, &cache);
        fs::remove_dir_all(root.join("inbox")).expect("remove canonical inbox");

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "warm search",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].snippet, "Indexed bodies keep warm search fast.");
    }

    #[test]
    fn search_matches_all_query_terms_without_exact_phrase() {
        let dir = temp_dir("keyword-terms");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "For Hive Memory agent ergonomics, plain `hm` commands should work as the normal path.",
            timestamp(1_778_946_153),
            Vec::new(),
        );

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "agent ergonomics plain hm",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].snippet,
            "For Hive Memory agent ergonomics, plain `hm` commands should work as the normal path."
        );
    }

    #[test]
    fn search_keyword_fallback_requires_all_terms() {
        let dir = temp_dir("keyword-all-terms");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "Plain `hm` commands are the normal path for agent ergonomics.",
            timestamp(1_778_946_153),
            Vec::new(),
        );

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "agent ergonomics missing",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert!(hits.is_empty());
    }

    #[test]
    fn search_long_natural_queries_require_core_term_coverage() {
        let dir = temp_dir("keyword-coverage");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "Chris prefers dark roast coffee for morning brewing.",
            timestamp(1_778_946_153),
            Vec::new(),
        );

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "what kind of coffee does chris usually prefer in the morning",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].snippet,
            "Chris prefers dark roast coffee for morning brewing."
        );
    }

    #[test]
    fn search_long_queries_reject_insufficient_term_coverage() {
        let dir = temp_dir("keyword-insufficient-coverage");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "Plain `hm` commands are the normal path for agent ergonomics.",
            timestamp(1_778_946_153),
            Vec::new(),
        );

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "agent ergonomics missing unrelated banana",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert!(hits.is_empty());
    }

    #[test]
    fn search_long_query_threshold_scales_past_eight_terms() {
        let query = SearchQuery::parse(
            "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima mike november",
            &entity::EntityRegistry::builtin(),
        )
        .expect("query");

        assert_eq!(query.terms.len(), 14);
        assert_eq!(query.min_matching_terms(), 9);
    }

    #[test]
    fn automatic_topic_normalization_deduplicates_inflections_without_losing_negation() {
        assert_eq!(
            query_terms("the memory memories telemetry telemetry without archives"),
            vec!["memory", "telemetry", "without", "archives"]
        );
        assert!(!query_has_subject("no never without"));
        assert!(!query_has_subject("preferred"));
        assert!(query_has_subject("no VMware"));
        assert!(query_has_subject("preferred deployment"));
    }

    #[test]
    fn automatic_topic_evidence_separates_supported_and_subject_only_matches() {
        let dir = temp_dir("automatic-topic-evidence");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "The alpha service uses a manual verification checklist.",
            timestamp(1_778_946_153),
            Vec::new(),
        );
        let records = entries(&root, &cache);
        let entry = records.first().expect("record");
        let registry = entity::EntityRegistry::builtin();
        let partial = RecallQuery::parse("alpha pipeline", &registry).expect("partial query");
        assert_eq!(partial.evidence(entry), RecallEvidence::Anchored);
        let other_subject = RecallQuery::parse("pipeline alpha", &registry).expect("other query");
        assert_eq!(other_subject.evidence(entry), RecallEvidence::None);
        let required = RecallQuery::parse("alpha without pipeline", &registry).expect("required");
        assert_eq!(required.evidence(entry), RecallEvidence::None);
        let supported = RecallQuery::parse("alpha service", &registry).expect("supported query");
        assert_eq!(supported.evidence(entry), RecallEvidence::Lexical);
    }

    #[test]
    fn old_triggers_historical_intent_without_scored_term() {
        let query = SearchQuery::parse("old launch gate", &entity::EntityRegistry::builtin())
            .expect("query");

        assert_eq!(query.temporal_intent(), Some(TemporalIntent::Oldest));
        assert_eq!(
            query
                .terms
                .iter()
                .map(|term| term.value.text.as_str())
                .collect::<Vec<_>>(),
            vec!["launch", "gate"]
        );
    }

    #[test]
    fn more_memories_prepare_no_more_searches() {
        // Counts `Pattern::new` over the whole path of a prompt: neither parsing
        // the query again nor preparing its words again for a memory may return.
        let registry = entity::EntityRegistry::builtin();
        let query = "how do releases of the harbor get verified";
        let prepared = |memories: usize| {
            let entries = (0..memories)
                .flat_map(|number| {
                    let hit = format!("Releases of harbor {number} are verified.\nSecond line.");
                    [hit, format!("Something else {number}.")]
                })
                .enumerate()
                .map(|(id, body)| {
                    search_entry(&id.to_string(), &body, "2026-06-10T00:00:00Z", Vec::new())
                })
                .collect::<Vec<_>>();
            let before = PREPARED_PATTERNS.with(std::cell::Cell::get);
            let hits = search_local_index(
                SearchInput {
                    store_root: Path::new("unused"),
                    entries: &entries,
                    query,
                    scopes: &[],
                    sources: &["remembered".to_owned()],
                    include_inbox: false,
                    agent_id: None,
                    project_id: None,
                    limit: 128,
                },
                &registry,
                &BTreeMap::new(),
            )
            .expect("search");
            assert_eq!(hits.len(), memories);
            let recall = RecallQuery::parse(query, &registry).expect("recall query");
            for hit in &hits {
                assert_eq!(recall.evidence(&hit.entry), RecallEvidence::Lexical);
            }
            PREPARED_PATTERNS.with(std::cell::Cell::get) - before
        };

        let one = prepared(1);
        assert!(one > 0);
        assert_eq!(prepared(50), one);
    }

    #[test]
    fn search_caps_repeated_term_score_contribution() {
        let term = QueryTerm::new("repeat".to_owned());

        assert_eq!(
            term_score(
                "repeat repeat repeat repeat repeat repeat repeat repeat",
                &term
            ),
            3
        );
    }

    #[test]
    fn search_long_queries_require_negation_terms() {
        let dir = temp_dir("keyword-negation");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "Chris prefers Delta airline for regional flights.",
            timestamp(1_778_946_153),
            Vec::new(),
        );

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "which airline does chris not prefer",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert!(hits.is_empty());
    }

    #[test]
    fn search_negation_terms_require_full_token_boundaries() {
        let dir = temp_dir("keyword-negation-boundary");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "Note: Chris prefers Delta airline for regional flights.",
            timestamp(1_778_946_153),
            Vec::new(),
        );
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "Normal preference record: Chris prefers United airline for regional flights.",
            timestamp(1_778_946_154),
            Vec::new(),
        );

        let not_hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "which airline does chris not prefer",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");
        let no_hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "which airline does chris no prefer",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert!(not_hits.is_empty());
        assert!(no_hits.is_empty());
    }

    #[test]
    fn search_does_not_match_positive_preference_inside_dislike() {
        let dir = temp_dir("keyword-dislike");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "Chris dislikes Delta airline for regional flights.",
            timestamp(1_778_946_153),
            Vec::new(),
        );

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "which airline was preferred for regional flights",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert!(hits.is_empty());
    }

    #[test]
    fn search_matches_inflections_without_substring_fallback() {
        let dir = temp_dir("keyword-inflections");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "Chris watched several documentaries and enjoyed replaying the archived talks.",
            timestamp(1_778_946_153),
            Vec::new(),
        );

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "which documentary did chris replay archive talk",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].snippet,
            "Chris watched several documentaries and enjoyed replaying the archived talks."
        );
    }

    #[test]
    fn search_required_terms_cannot_be_satisfied_across_metadata_and_body() {
        let dir = temp_dir("keyword-metadata-required");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record_with_metadata(TestRecord {
            root: &root,
            entry_kind: note::EntryKind::Remember,
            scope: "global",
            body: "Chris dislikes Delta airline for regional flights.",
            created_at: timestamp(1_778_946_153),
            audience: Vec::new(),
            subject: Some("travel.preference"),
            tags: Vec::new(),
        });

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "which airline was preferred for regional flights",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert!(hits.is_empty());
    }

    #[test]
    fn search_prefers_broader_term_coverage_over_repetition() {
        let dir = temp_dir("keyword-coverage-ranking");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "alpha bravo charlie delta alpha bravo charlie delta alpha bravo charlie delta",
            timestamp(1_778_946_153),
            Vec::new(),
        );
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "alpha bravo charlie delta echo foxtrot",
            timestamp(1_778_946_154),
            Vec::new(),
        );

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "alpha bravo charlie delta echo foxtrot",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].snippet, "alpha bravo charlie delta echo foxtrot");
    }

    #[test]
    fn search_preserves_will_as_a_name() {
        let dir = temp_dir("keyword-will-name");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "Ada has a payment status update for the group.",
            timestamp(1_778_946_153),
            Vec::new(),
        );

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "what did Will order for Ada",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert!(hits.is_empty());
    }

    #[test]
    fn search_expands_preference_and_recommendation_terms() {
        let dir = temp_dir("keyword-expansion");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "The user likes Delta for regional flights and asked for advice on window seats.",
            timestamp(1_778_946_153),
            Vec::new(),
        );

        let preference_hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "which airline was preferred for regional flights",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");
        let recommendation_hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "seat recommendation regional flights",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(preference_hits.len(), 1);
        assert_eq!(recommendation_hits.len(), 1);

        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "The user is learning video editing with DaVinci Resolve and wants beginner tutorial resources.",
            timestamp(1_778_946_154),
            Vec::new(),
        );
        let advice_hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "recommend resources for video editing",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert!(
            hit_bodies(&advice_hits)
                .iter()
                .any(|body| body.contains("video editing")),
            "recommendation query should recover topic memories without requiring recommendation language; hits={advice_hits:?}"
        );
    }

    #[test]
    fn search_ranks_newest_hits_for_current_temporal_queries() {
        let dir = temp_dir("temporal-newest");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_project_record_at(
            &root,
            "Project alpha status update says deploys use manual checks.",
            "proj-alpha",
            timestamp(1_778_946_153),
        );
        write_project_record_at(
            &root,
            "Project alpha status update says deploys use checkrun gates.",
            "proj-alpha",
            timestamp(1_778_946_200),
        );
        let entries = entries(&root, &cache);
        let scopes = vec!["project".to_owned()];
        let sources = vec!["remembered".to_owned()];

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "latest status update",
            scopes: &scopes,
            sources: &sources,
            include_inbox: false,
            agent_id: None,
            project_id: Some("proj-alpha"),
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 2);
        assert!(hits[0].entry.body.contains("checkrun gates"));
    }

    #[test]
    fn search_ranks_oldest_hits_for_initial_temporal_queries() {
        let dir = temp_dir("temporal-oldest");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_project_record_at(
            &root,
            "Project alpha status update says deploys use manual checks.",
            "proj-alpha",
            timestamp(1_778_946_153),
        );
        write_project_record_at(
            &root,
            "Project alpha status update says deploys use checkrun gates.",
            "proj-alpha",
            timestamp(1_778_946_200),
        );
        let entries = entries(&root, &cache);
        let scopes = vec!["project".to_owned()];
        let sources = vec!["remembered".to_owned()];

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "first status update",
            scopes: &scopes,
            sources: &sources,
            include_inbox: false,
            agent_id: None,
            project_id: Some("proj-alpha"),
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 2);
        assert!(hits[0].entry.body.contains("manual checks"));
    }

    #[test]
    fn search_matches_indexed_subject_and_tags() {
        let dir = temp_dir("metadata");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record_with_metadata(TestRecord {
            root: &root,
            entry_kind: note::EntryKind::Remember,
            scope: "global",
            body: "Body intentionally does not contain the query.",
            created_at: timestamp(1_778_946_153),
            audience: Vec::new(),
            subject: Some("workflow.preference"),
            tags: vec!["config".to_owned(), "toml".to_owned()],
        });
        let entries = entries(&root, &cache);

        let subject_hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "workflow",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");
        let tag_hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "toml",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(subject_hits.len(), 1);
        assert_eq!(subject_hits[0].snippet, "subject: workflow.preference");
        assert_eq!(tag_hits.len(), 1);
        assert_eq!(tag_hits[0].snippet, "tags: config,toml");
    }

    #[test]
    fn search_excludes_raw_notes_unless_requested() {
        let dir = temp_dir("include-inbox");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Note,
            "global",
            "Raw note mentions TOML.",
            timestamp(1_778_946_153),
            Vec::new(),
        );
        let entries = entries(&root, &cache);

        let default_hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "toml",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");
        let inbox_hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "toml",
            scopes: &[],
            sources: &[],
            include_inbox: true,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert!(default_hits.is_empty());
        assert_eq!(inbox_hits.len(), 1);
    }

    #[test]
    fn search_includes_curated_files_when_source_allows_them() {
        let dir = temp_dir("curated");
        let root = dir.join("store");
        let cache = dir.join("cache");
        fs::create_dir_all(root.join("rules")).expect("rules dir");
        fs::write(
            root.join("rules/preferences.md"),
            "Use TOML for human-editable configuration.\n",
        )
        .expect("curated file");
        let sources = vec!["curated".to_owned()];

        let default_hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "toml",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");
        let curated_hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "toml",
            scopes: &[],
            sources: &sources,
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert!(default_hits.is_empty());
        assert_eq!(curated_hits.len(), 1);
        assert_eq!(curated_hits[0].entry.id, "curated:rules/preferences.md");
        assert_eq!(curated_hits[0].entry.scope, "global");
        assert_eq!(
            curated_hits[0].snippet,
            "Use TOML for human-editable configuration."
        );
    }

    #[test]
    fn search_report_surfaces_skipped_curated_files_as_warnings() {
        let dir = temp_dir("curated-warnings");
        let root = dir.join("store");
        fs::create_dir_all(root.join("rules")).expect("rules dir");
        fs::write(
            root.join("rules/good.md"),
            "Use TOML for human-editable configuration.\n",
        )
        .expect("good curated file");
        fs::write(root.join("rules/broken.md"), [0xff, 0xfe]).expect("invalid utf8 file");
        let oversized =
            vec![b'x'; usize::try_from(crate::curated::MAX_CURATED_FILE_BYTES + 1).expect("size")];
        fs::write(root.join("rules/oversized.md"), oversized).expect("oversized file");
        let sources = vec!["curated".to_owned()];

        let report = search_report(SearchInput {
            store_root: &root,
            entries: &[],
            query: "toml",
            scopes: &[],
            sources: &sources,
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(report.hits.len(), 1);
        assert_eq!(report.hits[0].entry.id, "curated:rules/good.md");
        assert_eq!(report.warnings.len(), 2);
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("broken.md")),
            "unreadable file warns: {:?}",
            report.warnings
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("oversized.md")),
            "oversized file warns: {:?}",
            report.warnings
        );
    }

    #[test]
    fn search_filters_project_curated_files_to_active_project() {
        let dir = temp_dir("curated-project");
        let root = dir.join("store");
        let cache = dir.join("cache");
        fs::create_dir_all(root.join("memories/projects/proj-a")).expect("project a dir");
        fs::create_dir_all(root.join("memories/projects/proj-b")).expect("project b dir");
        fs::write(
            root.join("memories/projects/proj-a/MEMORY.md"),
            "Project A release checklist uses TOML.\n",
        )
        .expect("project a memory");
        fs::write(
            root.join("memories/projects/proj-b/MEMORY.md"),
            "Project B release checklist uses TOML.\n",
        )
        .expect("project b memory");
        let sources = vec!["curated".to_owned()];
        let scopes = vec!["project".to_owned()];

        let hits = search_project_only(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "toml",
            scopes: &scopes,
            sources: &sources,
            include_inbox: false,
            agent_id: None,
            project_id: Some("proj-a"),
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].entry.note_path,
            "memories/projects/proj-a/MEMORY.md"
        );
        assert_eq!(hits[0].entry.project_id.as_deref(), Some("proj-a"));
    }

    #[test]
    fn search_without_project_finds_curated_memory_from_all_projects() {
        let dir = temp_dir("curated-all-projects");
        let root = dir.join("store");
        let cache = dir.join("cache");
        fs::create_dir_all(root.join("memories/projects/proj-a")).expect("project a dir");
        fs::create_dir_all(root.join("memories/projects/proj-b")).expect("project b dir");
        fs::write(
            root.join("memories/projects/proj-a/MEMORY.md"),
            "Project A policy format uses Cedar.\n",
        )
        .expect("project a memory");
        fs::write(
            root.join("memories/projects/proj-b/MEMORY.md"),
            "Project B policy format uses Cedar.\n",
        )
        .expect("project b memory");

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "Cedar",
            scopes: &["project".to_owned()],
            sources: &["curated".to_owned()],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].entry.project_id.as_deref(), Some("proj-a"));
        assert_eq!(hits[1].entry.project_id.as_deref(), Some("proj-b"));
    }

    #[test]
    fn broad_curated_search_skips_a_corrupt_unrelated_project() {
        let dir = temp_dir("curated-corrupt-project");
        let root = dir.join("store");
        let cache = dir.join("cache");
        fs::create_dir_all(root.join("memories/projects/proj-good")).expect("good dir");
        fs::create_dir_all(root.join("memories/projects/proj-broken")).expect("broken dir");
        fs::write(
            root.join("memories/projects/proj-good/MEMORY.md"),
            "Healthy project policy uses Cedar.\n",
        )
        .expect("good memory");
        fs::write(
            root.join("memories/projects/proj-broken/MEMORY.md"),
            [0xff, 0xfe, 0xfd],
        )
        .expect("invalid utf8 memory");

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "Cedar",
            scopes: &["project".to_owned()],
            sources: &["curated".to_owned()],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.project_id.as_deref(), Some("proj-good"));
    }

    #[test]
    fn search_follows_project_aliases_for_curated_files() {
        let dir = temp_dir("curated-project-alias");
        let root = dir.join("store");
        let cache = dir.join("cache");
        fs::create_dir_all(root.join("memories/projects/proj-current")).expect("current dir");
        fs::create_dir_all(root.join("memories/projects/proj-old")).expect("old dir");
        fs::write(
            root.join("memories/projects/proj-current/MEMORY.md"),
            "Current project TOML memory.\n",
        )
        .expect("current memory");
        fs::write(
            root.join("memories/projects/proj-old/MEMORY.md"),
            "Old project TOML memory.\n",
        )
        .expect("old memory");
        fs::write(
            root.join("memories/projects/proj-current/aliases.toml"),
            "schema_version = 1\nproject_id = \"proj-current\"\naliases = [\"proj-old\"]\n",
        )
        .expect("aliases");
        let sources = vec!["curated".to_owned()];
        let scopes = vec!["project".to_owned()];

        let hits = search_project_only(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "toml",
            scopes: &scopes,
            sources: &sources,
            include_inbox: false,
            agent_id: None,
            project_id: Some("proj-current"),
            limit: 20,
        })
        .expect("search");

        let paths = hits
            .iter()
            .map(|hit| hit.entry.note_path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            paths,
            vec![
                "memories/projects/proj-current/MEMORY.md",
                "memories/projects/proj-old/MEMORY.md"
            ]
        );
    }

    #[test]
    fn broad_search_deduplicates_identical_memory_within_project_alias_family() {
        let dir = temp_dir("curated-project-alias-duplicate");
        let root = dir.join("store");
        let cache = dir.join("cache");
        fs::create_dir_all(root.join("memories/projects/proj-current")).expect("current dir");
        fs::create_dir_all(root.join("memories/projects/proj-old")).expect("old dir");
        for project_id in ["proj-current", "proj-old"] {
            fs::write(
                root.join(format!("memories/projects/{project_id}/MEMORY.md")),
                "Shared project policy uses Cedar.\n",
            )
            .expect("project memory");
        }
        fs::write(
            root.join("memories/projects/proj-current/aliases.toml"),
            "schema_version = 1\nproject_id = \"proj-current\"\naliases = [\"proj-old\"]\n",
        )
        .expect("aliases");

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "Cedar",
            scopes: &["project".to_owned()],
            sources: &["curated".to_owned()],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn search_follows_project_aliases_for_indexed_notes() {
        let dir = temp_dir("indexed-project-alias");
        let root = dir.join("store");
        let cache = dir.join("cache");
        fs::create_dir_all(root.join("memories/projects/proj-current")).expect("current dir");
        fs::write(
            root.join("memories/projects/proj-current/aliases.toml"),
            "schema_version = 1\nproject_id = \"proj-current\"\naliases = [\"proj-old\"]\n",
        )
        .expect("aliases");
        write_project_record(&root, "Old project remembered TOML.", "proj-old");
        let sources = vec!["remembered".to_owned()];
        let scopes = vec!["project".to_owned()];

        let hits = search_project_only(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "toml",
            scopes: &scopes,
            sources: &sources,
            include_inbox: false,
            agent_id: None,
            project_id: Some("proj-current"),
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.project_id.as_deref(), Some("proj-old"));
    }

    #[test]
    fn search_filters_agent_private_audience() {
        let dir = temp_dir("audience");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "agent-private",
            "Private TOML note.",
            timestamp(1_778_946_153),
            vec!["codex".to_owned()],
        );
        let entries = entries(&root, &cache);

        let codex_hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "toml",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: Some("codex"),
            project_id: None,
            limit: 20,
        })
        .expect("search");
        let claude_hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "toml",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: Some("claude"),
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(codex_hits.len(), 1);
        assert!(claude_hits.is_empty());
    }

    #[test]
    fn search_filters_agent_private_audience_for_muse() {
        let dir = temp_dir("audience-muse");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "agent-private",
            "Private TOML note.",
            timestamp(1_778_946_153),
            vec!["muse".to_owned()],
        );
        let entries = entries(&root, &cache);

        let muse_hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "toml",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: Some("muse"),
            project_id: None,
            limit: 20,
        })
        .expect("search");
        let codex_hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "toml",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: Some("codex"),
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(muse_hits.len(), 1);
        assert!(codex_hits.is_empty());
    }

    #[test]
    fn search_expands_common_agent_workflow_concepts() {
        let dir = temp_dir("concepts");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_project_record(
            &root,
            "Project alpha keeps coding agent instructions in AGENTS.md.",
            "proj-alpha",
        );
        write_project_record(
            &root,
            "Before committing, run checkrun format and checkrun lint to validate local changes.",
            "proj-alpha",
        );
        let entries = entries(&root, &cache);
        let scopes = vec!["project".to_owned()];
        let sources = vec!["remembered".to_owned()];

        let rule_hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "where are coding agent rules documented",
            scopes: &scopes,
            sources: &sources,
            include_inbox: false,
            agent_id: None,
            project_id: Some("proj-alpha"),
            limit: 20,
        })
        .expect("search");
        let validation_hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "what validates changes before shipping",
            scopes: &scopes,
            sources: &sources,
            include_inbox: false,
            agent_id: None,
            project_id: Some("proj-alpha"),
            limit: 20,
        })
        .expect("search");

        assert_eq!(rule_hits.len(), 1);
        assert!(rule_hits[0].entry.body.contains("AGENTS.md"));
        assert_eq!(validation_hits.len(), 1);
        assert!(validation_hits[0].entry.body.contains("checkrun format"));
    }

    #[test]
    fn search_uses_entity_links_for_alias_only_recall() {
        let dir = temp_dir("entity-links");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_project_record(
            &root,
            "Project alpha requires `sley ready` before landing PRs.",
            "proj-alpha",
        );
        write_project_record(
            &root,
            "Project beta requires `sley ready` before release reviews.",
            "proj-beta",
        );
        let entries = entries(&root, &cache);
        assert!(
            entries
                .iter()
                .any(|entry| entry.entities.contains(&"tool:sley".to_owned())),
            "index should carry extracted sley entity links: {entries:?}"
        );

        let hits = search_project_only(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "pre landing verification gate",
            scopes: &["project".to_owned()],
            sources: &["remembered".to_owned()],
            include_inbox: false,
            agent_id: None,
            project_id: Some("proj-alpha"),
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 1);
        assert!(hits[0].entry.body.contains("sley ready"));
        assert_eq!(hits[0].entry.project_id.as_deref(), Some("proj-alpha"));
        assert_eq!(hits[0].score, hits[0].trace.total());
        assert!(
            hits[0].trace.entity > 0,
            "alias-only recall should expose the entity boost in the score trace: {:?}",
            hits[0].trace
        );
    }

    #[test]
    fn search_uses_dynamic_phrase_entities_for_long_title_queries() {
        let dir = temp_dir("dynamic-phrase-entities");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "I finished 'The Nightingale' after several book club sessions.",
            timestamp(1_778_946_153),
            Vec::new(),
        );
        let entries = entries(&root, &cache);
        assert!(
            entries.iter().any(|entry| entry
                .entities
                .contains(&"phrase:the nightingale".to_owned())),
            "index should carry extracted title phrase entities: {entries:?}"
        );

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "how many days did it take me to finish 'The Nightingale' by Kristin Hannah",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].score, hits[0].trace.total());
        assert!(
            hits[0].trace.entity > 0,
            "title phrase recall should expose the entity boost in the score trace: {:?}",
            hits[0].trace
        );
    }

    #[test]
    fn search_score_trace_explains_body_components() {
        let dir = temp_dir("score-trace");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "Use concise summaries for release notes.",
            timestamp(1_778_946_153),
            Vec::new(),
        );

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "release notes",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].score, hits[0].trace.total());
        assert!(
            hits[0].trace.body_terms > 0 || hits[0].trace.body_phrase > 0,
            "body match should be visible in trace: {:?}",
            hits[0].trace
        );
        assert_eq!(hits[0].trace.entity, 0);
    }

    #[test]
    fn search_uses_store_entity_registry_aliases() {
        let dir = temp_dir("entity-registry");
        let root = dir.join("store");
        let cache = dir.join("cache");
        fs::create_dir_all(&root).expect("create store root");
        fs::write(
            root.join("entities.toml"),
            r#"
schema_version = 1

[[entity]]
id = "tool:deployctl"
aliases = ["deployctl", "release promotion gate"]
"#,
        )
        .expect("write entity registry");
        write_project_record(
            &root,
            "Project alpha uses `deployctl approve` before production release.",
            "proj-alpha",
        );

        let entries = entries(&root, &cache);
        assert!(
            entries
                .iter()
                .any(|entry| entry.entities.contains(&"tool:deployctl".to_owned())),
            "index should carry store-registry entity links: {entries:?}"
        );

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "release promotion gate",
            scopes: &["project".to_owned()],
            sources: &["remembered".to_owned()],
            include_inbox: false,
            agent_id: None,
            project_id: Some("proj-alpha"),
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 1);
        assert!(hits[0].entry.body.contains("deployctl approve"));
        assert_eq!(hits[0].score, hits[0].trace.total());
        assert!(
            hits[0].trace.entity > 0,
            "registry alias should be visible in entity score trace: {:?}",
            hits[0].trace
        );
    }

    #[test]
    fn search_rejects_punctuation_only_queries_after_normalization() {
        let dir = temp_dir("punctuation-query");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_record(
            &root,
            note::EntryKind::Remember,
            "global",
            "TOML config is preferred.",
            timestamp(1_778_946_153),
            Vec::new(),
        );

        let result = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "?!",
            scopes: &[],
            sources: &[],
            include_inbox: false,
            agent_id: None,
            project_id: None,
            limit: 20,
        });

        assert_eq!(result, Err(SearchError::EmptyQuery));
    }

    #[test]
    fn search_suppresses_superseded_records_for_broad_recall() {
        let dir = temp_dir("superseded-broad");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_project_record_at(
            &root,
            "Project alpha used to run cargo fmt before committing.",
            "proj-alpha",
            timestamp(1_778_946_153),
        );
        write_project_record_at(
            &root,
            "Project alpha now uses checkrun format and checkrun lint before committing.",
            "proj-alpha",
            timestamp(1_778_946_154),
        );
        let entries = entries(&root, &cache);
        let scopes = vec!["project".to_owned()];
        let sources = vec!["remembered".to_owned()];

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "before committing",
            scopes: &scopes,
            sources: &sources,
            include_inbox: false,
            agent_id: None,
            project_id: Some("proj-alpha"),
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 1);
        assert!(hits[0].entry.body.contains("now uses checkrun"));
    }

    #[test]
    fn search_suppresses_expired_records_unless_query_is_historical() {
        let dir = temp_dir("validity");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_project_record_with_validity(
            &root,
            "Project alpha deploys with the old launch gate.",
            "proj-alpha",
            None,
            Some("2000-01-01T00:00:00Z"),
            Vec::new(),
        );
        write_project_record_with_validity(
            &root,
            "Project alpha deploys with the current launch gate.",
            "proj-alpha",
            None,
            None,
            Vec::new(),
        );
        write_project_record_with_validity(
            &root,
            "Project alpha will deploy with the future launch gate.",
            "proj-alpha",
            Some("2999-01-01T00:00:00Z"),
            None,
            Vec::new(),
        );
        let entries = entries(&root, &cache);
        let scopes = vec!["project".to_owned()];
        let sources = vec!["remembered".to_owned()];

        let current_hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "launch gate",
            scopes: &scopes,
            sources: &sources,
            include_inbox: false,
            agent_id: None,
            project_id: Some("proj-alpha"),
            limit: 20,
        })
        .expect("search");
        let historical_hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "old launch gate",
            scopes: &scopes,
            sources: &sources,
            include_inbox: false,
            agent_id: None,
            project_id: Some("proj-alpha"),
            limit: 20,
        })
        .expect("search");

        assert_eq!(
            hit_bodies(&current_hits),
            vec!["Project alpha deploys with the current launch gate."]
        );
        assert!(
            hit_bodies(&historical_hits)
                .contains(&"Project alpha deploys with the old launch gate.".to_owned())
        );
        assert!(
            !hit_bodies(&historical_hits)
                .contains(&"Project alpha will deploy with the future launch gate.".to_owned())
        );
    }

    #[test]
    fn search_uses_explicit_supersedes_metadata() {
        let dir = temp_dir("explicit-supersedes");
        let root = dir.join("store");
        let cache = dir.join("cache");
        let old_id = write_project_record_with_validity(
            &root,
            "Project alpha deployment gate is launchctl.",
            "proj-alpha",
            None,
            None,
            Vec::new(),
        );
        write_project_record_with_validity(
            &root,
            "Project alpha deployment gate is deployctl.",
            "proj-alpha",
            None,
            None,
            vec![old_id],
        );

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries(&root, &cache),
            query: "deployment gate",
            scopes: &["project".to_owned()],
            sources: &["remembered".to_owned()],
            include_inbox: false,
            agent_id: None,
            project_id: Some("proj-alpha"),
            limit: 20,
        })
        .expect("search");

        assert_eq!(
            hit_bodies(&hits),
            vec!["Project alpha deployment gate is deployctl."]
        );
    }

    #[test]
    fn search_keeps_superseded_records_for_explicit_historical_query() {
        let dir = temp_dir("superseded-explicit");
        let root = dir.join("store");
        let cache = dir.join("cache");
        write_project_record_at(
            &root,
            "Project alpha used to run cargo fmt before committing.",
            "proj-alpha",
            timestamp(1_778_946_153),
        );
        write_project_record_at(
            &root,
            "Project alpha now uses checkrun format and checkrun lint before committing.",
            "proj-alpha",
            timestamp(1_778_946_154),
        );
        let entries = entries(&root, &cache);
        let scopes = vec!["project".to_owned()];
        let sources = vec!["remembered".to_owned()];

        let hits = search(SearchInput {
            store_root: &root,
            entries: &entries,
            query: "cargo fmt",
            scopes: &scopes,
            sources: &sources,
            include_inbox: false,
            agent_id: None,
            project_id: Some("proj-alpha"),
            limit: 20,
        })
        .expect("search");

        assert_eq!(hits.len(), 1);
        assert!(hits[0].entry.body.contains("used to run cargo fmt"));
    }

    #[test]
    fn counts_the_same_matches_as_a_search_from_match_to_match() {
        fn plain(lower: &str, pattern: &str, whole_word: bool) -> usize {
            let (mut count, mut offset) = (0, 0);
            while let Some(found) = lower[offset..].find(pattern) {
                let start = offset + found;
                offset = start + pattern.len();
                count += usize::from(pattern_boundary_allows(
                    lower.as_bytes(),
                    start,
                    offset,
                    whole_word,
                ));
            }
            count
        }
        let long = format!("{}lint {}", "lintlint-".repeat(3_000), "é".repeat(5_000));
        let texts = [
            "",
            "lint",
            "relint lint linting LINT lint.",
            "aaaaaaa aa aaa",
            "größe größer lint-größe 日本語日本 é",
            "a\0b a\0b",
            &long,
        ];
        let patterns = [
            "lint",
            "a",
            "aa",
            "aaa",
            "größe",
            "é",
            "日本",
            "a\0b",
            " ",
            "-",
            "lintlint-lint",
        ];
        let mut matches = 0;
        for text in texts {
            assert_eq!(
                count_pattern_matches(text, &Pattern::new(String::new()), false),
                0
            );
            for pattern in patterns {
                let prepared = Pattern::new(pattern.to_owned());
                for whole_word in [false, true] {
                    let count = count_pattern_matches(text, &prepared, whole_word);
                    assert_eq!(count, plain(text, pattern, whole_word), "{pattern:?}");
                    matches += count;
                }
            }
        }
        assert!(matches > 3_000, "only {matches} matches");
    }
}
