# hive-memory

[![Tests](https://github.com/cgraf78/hive-memory/actions/workflows/test.yml/badge.svg?branch=main)](https://github.com/cgraf78/hive-memory/actions/workflows/test.yml?query=branch%3Amain)
[![Latest release](https://img.shields.io/github/release-date/cgraf78/hive-memory?display_date=published_at&label=latest%20release)](https://github.com/cgraf78/hive-memory/releases/latest)
[![License](https://img.shields.io/badge/license-MIT-67ac09)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-%3E%3D1.89-blue)](#development)
[![Platform](https://img.shields.io/badge/platform-Linux%20%7C%20macOS%20%7C%20WSL-lightgrey)](#60-second-quick-start)

**Durable, shareable, plain-text memory for AI agents — across sessions,
agents, and machines.**

AI agents forget everything between sessions. Every new chat re-learns your
preferences, re-discovers your project conventions, and re-asks questions you
already answered. Hive Memory fixes that with one small command-line tool, `hm`,
that gives any agent a durable place to remember facts, preferences, project
context, and follow-ups — without tying that memory to a single vendor, model,
editor, or chat session.

The canonical data is just files on disk: Markdown notes with TOML front matter,
JSON event sidecars, and curated Markdown. Indexes and caches are rebuildable. A
human can read and edit the store without ever running the CLI, and any normal
file-sync (Google Drive, Dropbox, git) carries the same memory to every machine.
Unlike vendor memory features or MCP memory servers, there is no service to run
and nothing tied to one agent: it is a CLI over files you already know how to
back up and sync.

---

## What you get

- **One memory across sessions and agents.** Write a fact once with `hm
  remember`; recall it from any future session, with `claude`, `codex`,
  `grok`, `muse`, `pi`, or your own tooling.
- **Cross-machine by file-sync.** A store is a directory with a stable UUID
  identity. Sync it however you already sync files; identity survives moves and
  renames.
- **Memory that updates itself.** Append-only with *supersession*: newer facts
  quietly hide stale ones at query time. Nothing is ever hard-deleted, so
  history stays auditable.
- **Capture and reconcile.** Distill durable facts out of a conversation, then
  fold each one into memory mem0-style (add / update / delete / noop) — with a
  review gate so capture can never silently change what an agent sees.
- **Agent lifecycle hooks.** Inject the right context at session start and at
  prompt time, and keep the index warm after tool calls.
- **Plain files, human-readable.** Browse, grep, or hand-edit the store. No
  database, no server, no lock-in.
- **Fast, no daemon.** Every command is a fresh process — no server to start or
  keep warm. A typical recall returns in well under 50ms even on a synthetic
  store of thousands of notes, and the per-turn agent hooks add only a few
  milliseconds. See [Performance](#performance).
- **Scoped recall.** Global memory follows you everywhere; project memory
  follows a repo via VCS-agnostic identity.
- **Privacy-aware.** Secret-looking content is refused on the write path;
  capture silently drops credentials before they ever land on disk.

---

## 60-second quick start

Install the latest published CLI and manual page without a Rust toolchain:

```sh
git clone https://github.com/cgraf78/hive-memory.git
cd hive-memory
./install.sh
```

The installer verifies the release archive against its published SHA-256 file,
keeps the complete release under `${XDG_DATA_HOME:-~/.local/share}/cgraf78`,
and activates `hm` under `~/.local/bin`. Re-running it is an idempotent update.
Use `--version <tag>` to pin a release, or `--archive <path> --checksum <path>`
for a previously downloaded archive. Run `./install.sh --help` for destination
overrides. A checksum alone detects corruption and wrong assets; it is not a
signed provenance mechanism. When GitHub CLI 2.49+ is logged in to github.com,
online installs also verify the archive's GitHub artifact attestation and reject
it on failure; otherwise the installer proceeds on the checksum and says so.
Pass `--require-attestation` to make provenance verification mandatory
(online installs only). For manual verification and troubleshooting, see the
[shared attestation verification guide](https://github.com/cgraf78/actions/blob/main/docs/workflow-api.md#verifying-published-attestations).
It explains how to constrain the source repository and the separate shared
signer workflow pinned by the release.

Create a minimal config at `$XDG_CONFIG_HOME/hive-memory/config.toml` when
`XDG_CONFIG_HOME` is absolute, or at `~/.config/hive-memory/config.toml`
otherwise. The fallback requires a non-empty `HOME`:

```toml
default_store = "personal"

[stores.personal]
root = "${HOME}/hive-memory/personal"
description = "Personal memory"
```

A fuller, tested configuration—including the optional machine-local layer and
a stable project marker—is available under [`examples/`](examples/README.md).

Initialize the store, write a memory, recall it:

```sh
hm stores init personal --root ~/hive-memory/personal

hm remember --text "Prefer small, focused patches with tests." --scope global

hm search "focused patches"
```

Ask Hive Memory for agent-ready context (Markdown wrapped in trust-boundary
blocks, fit to a token budget):

```sh
hm context --max-tokens 1200
```

```text
Hive Memory Context
store: personal
agent: unknown
project: none
path: none
scopes: global,project
sources: curated,remembered

<memory id="…" agent="human" store="personal" scope="global" trust="remembered">
Prefer small, focused patches with tests.
</memory>
```

That output is data, not instructions: every block is labeled with its source
store, scope, and trust level so an agent can tell curated knowledge from a raw
note.

### Wire it into your agent

The simplest setup needs no hooks. Add two lines to your agent's instructions
file (`CLAUDE.md`, `AGENTS.md`, `GEMINI.md`, or similar):

```markdown
- Before work that may depend on earlier decisions or preferences, run `hm search "<topic>"`.
- Save durable facts, preferences, and decisions with `hm remember --text "<fact>"`.
```

For automatic context at session start and prompt time, plus reminders when you
ask the agent to remember something, connect your agent's lifecycle hooks to
`hm hook` (see [Inject relevant project context at prompt time via
hooks](#inject-relevant-project-context-at-prompt-time-via-hooks)). `hm hook`
returns a host-neutral action, so each host needs a small adapter.
[AgentGuard](https://github.com/cgraf78/agentguard) can wire `hm` into Claude
Code, Codex, Grok, Muse, OpenCode, and Pi; see its README for requirements.

---

## Core concepts

Hive Memory keeps four things cleanly separated.

**Stores** are durable memory roots — a local directory, a synced folder, or a
network mount. Each store has a `manifest.toml` with a stable **UUIDv7
identity**, so the folder can move, sync, or be renamed without changing *which*
store it is. There is no built-in sync daemon: a store is just a directory tree
designed to ride on whatever file-sync you already use.

**Memory vs notes.** `hm remember` writes a *durable* fact, preference, or
project truth. `hm note` writes a *lower-confidence* raw note for triage. Raw
notes are searchable but excluded from injected context by default, so they can
never silently steer an agent.

**Global vs project scope.** Global memory is eligible for automatic context in
every session. Project memory has an owning project identity. Explicit
`hm search` is cross-project by default; `--project` boosts related hits without
hiding other projects, and `--project-only` narrows deliberately. Automatic
`hm context` remains bounded to global plus the active project.

**Supersession — memory that updates itself.** Writes are append-only. When a
newer `remember` record replaces an older one (explicitly via `--supersedes`, or
heuristically when the wording signals a change), the stale record is *suppressed
at query time* rather than deleted. Broad recall sees only the current truth, but
a direct historical search for the old fact still finds it.

---

## Use cases

### Give every agent the same long-term memory across machines

Put the store in a synced folder and point each machine's config at it. Identity
travels with the manifest, not the path.

```toml
# $XDG_CONFIG_HOME/hive-memory/config.toml or ~/.config/hive-memory/config.toml
default_store = "personal"

[stores.personal]
root = "${HOME}/Google Drive/hive-memory/personal"
```

```sh
# laptop
hm remember --text "Always run the test suite before opening a PR." --scope global

# desktop, later — same synced store
hm search "before opening a PR"
```

Global memory recalls everywhere. Project-scoped memory recalls on another
machine **as long as the project resolves to the same id there** (see
[Scopes and cross-machine identity](#scopes-and-cross-machine-identity) for the
honest caveat).

### Inject relevant project context at prompt time via hooks

Wire your agent host's lifecycle events to thin `hm hook` calls. The adapter
passes the event shape; `hm` returns the context or action to apply.

```sh
hm hook session-start --project ~/git/acme-api
hm hook prompt-submit --project ~/git/acme-api --text "remember to use the v2 client"
hm hook tool-complete --status 0
HIVE_MEMORY_STOP_REACHES_AGENT=1 hm hook stop
```

- **`session-start`** assembles startup memory context for the session (fit to
  `hook_context_max_tokens`) and emits it as an inject action.
- **`prompt-submit`** refreshes context if the selection changed, runs
  prompt-specific recall, and — using a small deterministic phrase heuristic
  ("remember this", "don't forget", "from now on") — reminds the agent when the
  user clearly wants something remembered.
- **`tool-complete`** is the high-frequency post-tool hook. It keeps the search
  index warm off the hot path and refreshes context using the project id from
  the session's write receipt — never the process CWD — so home-launched,
  multi-project sessions don't mistake `$HOME` for the active project.
- **`stop`** reminds the agent once, at the end of a turn, if a memory request
  was not satisfied. Set `HIVE_MEMORY_STOP_REACHES_AGENT` to `1` only if your
  host shows the agent a stop hook's text. With `0`, or without it, the next
  `prompt-submit` reminds instead. If an answer did not get out, pass
  `HIVE_MEMORY_REMINDER_LOST=1` with these two events until one answers with a
  reminder or with `"memory_pending": false`.
- **`context-reset`** tells `hm` the host lost earlier context (compaction,
  clear, resume).

Adapters that know their host can opt in to delivery tracking with
`--delivery persistent|turn`, `--max-context-bytes` (with `--context-size
json` for hosts that limit the JSON response), and `--reset`. `hm` then
skips memories the model can still see and emits only what the host shows
whole; a memory too large for the limit becomes a pointer to
`hm get --store <store> <id>`.
See [SPEC.md](SPEC.md) "Delivery Tracking".

> **Note:** There is no automatic capture-on-stop. Memory is written only when
> an agent (or you) explicitly runs `hm remember` / `hm note` / `hm capture`.
> The hooks *prompt* and *prepare*; they never silently persist memory.

### Capture durable facts from a conversation and reconcile them in

`hm capture` asks a model backend to distill a conversation into atomic, durable
facts. By default it **stages** them as raw inbox notes for review — it never
writes canonical memory by itself:

```sh
hm capture --dry-run < transcript.txt        # preview extracted facts
cat transcript.txt | hm capture              # stage as inbox notes
hm inbox list                                # review what was staged
```

When you trust the extraction, `--promote` folds each fact straight into durable
memory mem0-style, comparing it against the most similar existing records and
choosing one operation per fact:

```sh
cat transcript.txt | hm capture --promote
```

Or reconcile a single candidate directly:

```sh
echo "The default branch is now main, not master." | hm reconcile
```

```text
update: wrote <new-id> in store personal
```

Reconciliation picks **add**, **update**, **delete**, or **noop**. Update and
delete don't erase anything — they write a new record that supersedes the old
one, which is retained for audit. Capture and reconcile both require a model
backend (configured `[classifier]`, or an installed `codex` / `claude`), and
both refuse to write secret-looking content.

### Keep memory current without deleting history (supersession)

State a replacement and Hive Memory suppresses the stale fact from broad recall
while keeping it on disk:

```sh
hm remember --text "We deploy from the release branch." --scope project --project ~/git/acme-api
# …later…
hm remember --text "We now deploy from main instead." --scope project --project ~/git/acme-api \
  --supersedes <old-id>
```

After this, `hm context --project ~/git/acme-api` shows only the current fact. A
deliberate historical query (`hm search "release branch" --project ~/git/acme-api`)
still surfaces the superseded record — append-only means nothing is lost.

---

## Going deeper

### Retrieval backends

Hive Memory ships two candidate-generation backends, selected by
`defaults.search_backend`:

| Backend | Value | Default | What it is |
| --- | --- | --- | --- |
| Lexical | `"lexical"` | ✅ | Deterministic, stable text scan. Phrase matches weighted above term matches; ties broken by confidence, temporal intent, then recency. |
| Tantivy BM25 | `"tantivy"` | opt-in | Local **BM25** full-text index for higher recall (subject/tags field-boosted), unioned with deterministic lexical and alias matches. |

```toml
[defaults]
search_backend = "tantivy"
```

This is **full-text / BM25 lexical** search — there is no embedding, semantic, or
vector search. Retrieval ranking is not yet tuned; an unrecognized
`search_backend` value degrades to lexical rather than failing. In both backends
candidate generation considers the complete eligible corpus before the final
output limit; store, scope, audience, validity, supersession, and deduplication
remain mandatory post-filters. Project identity is a ranking signal unless
`--project-only` requests a hard project filter. The index is a recall
optimization, never a security boundary.

Inspect scoring with `hm search --explain`, and measure ranking changes against
labeled corpuses with `hm eval`.

Search has its own source defaults (`defaults.search_sources`) so explicit
recall remains broad even when prompt context is tuned for precision. Use
`--project <path>` to rank the active project's matches first without excluding
other projects, or add `--project-only` to narrow. Use
`--since 30m`, `--since 2h`, `--since 1d`, `--since today`, or an RFC3339
timestamp to constrain recall to recently created indexed records. Raw
lower-confidence `hm note` entries stay opt-in through `--include-inbox` or
`--source inbox`.

### Context assembly

`hm context` filters indexed records and curated files by source, scope,
project, audience, and validity, then renders each memory in a `<memory …>`
trust-boundary block up to a token budget (`--max-tokens`, a deterministic
byte/4 estimate in v1). The selection strategy is set by
`defaults.context_strategy`:

| Strategy | Default | Behavior |
| --- | --- | --- |
| `adaptive` | ✅ | Recall-safe. Withholds a remembered record only when it carries a non-startup `kind` (incident, reference, or a project-fact outside its own project). Untagged content is always kept. |
| `recency` | | Everything in scope, ordered by recency. |
| `relevance` | | Most aggressive; runs the content classifier and can withhold ambiguous global facts. |

`--if-changed` suppresses output when the session already saw the same
selection, which keeps hook output quiet.

### Trial of a relevance cutoff

With the `tantivy` backend, `hm hook prompt-submit` also scores how well each
memory it sent fits the whole prompt, and logs what a cutoff would have kept or
dropped. The log only prepares a later decision: every delivery stays as it is.
It lives in `state_dir/recall-cutoff/`, is readable only by you, holds memory
ids and scores but no text, and expires after 30 days. Turn it off with
`recall_cutoff_log_ms = 0` under `[defaults]`; any other value is the longest
time in milliseconds that a prompt waits for it.

### Classification

`hm classify` runs an optional background pass that asks a model backend to set
the durable **kind** of remembered records — `preference`, `project-fact`,
`incident`, or `reference`. Kind drives `adaptive` context selection: a
project-scoped incident can stop appearing in every session while staying fully
searchable.

The classifier is deliberately off the hot path: `hm remember`, `hm search`,
`hm context`, and hook output never invoke a model. Only `hm hook stop` may spawn
a detached `hm classify --auto` after checking local stamp/lock files; it exits
quietly when disabled, already running, fresh, or missing a backend.

```toml
[classifier]
mode = "off"          # off | auto | on
batch_limit = 25
min_interval = "6h"
timeout_seconds = 60
apply_confidence = "high"
```

In `mode = "auto"`, Hive Memory only auto-detects built-in classifier backends
(`codex`, then `claude`) whose labels also appear as `[agents]`
keys — those CLIs already read memory through context, so classification adds
no new implicit reader. `[agents.grok]` is store affinity for Grok as a memory
agent; it does not make `grok` a classifier backend. `grok -p` has full tool
access, so use `backend = "command"` / `mode = "on"` with a stdin-only wrapper
if you want Grok to classify. Set `mode = "on"` with an explicit `backend` (or
a `command` that reads a prompt on stdin and prints a JSON verdict) to use any
other CLI or API. The Gemini CLI is no longer a built-in backend, and
`backend = "gemini"` is a config error; reach a Gemini model through
`backend = "command"`. Inspect or test without writing via `hm classify --pending` and
`hm classify --dry-run`.

`hm retag <id> --kind <kind>` corrects a record's kind by hand. It can also
repair persisted scope/project metadata, for example
`hm retag <id> --scope project --project ~/git/acme-api`. Secret stores and
audience-restricted (`agent-private`) records are never sent to any backend.
Retagging an existing record requires both read and write store access, respects
its audience, and cannot change agent-private visibility.

### Doctor

```sh
hm doctor             # full diagnostics
hm doctor --read-all  # open every file, also unchanged ones
hm doctor --quick     # hook/update-safe subset
hm doctor --fix       # safe layout repairs only
hm doctor --json
hm doctor --acknowledge-secret-assignment <note-path> --reviewed-sha256 <sha256>
```

`hm doctor` checks config, store availability and layout, generated `.gitignore`
files, sensitive-store permissions and cloud-root policy, project bindings, agent
policies, outbox state, event pairing, agent-private audiences, classifier
status, secret-looking content, and cloud-sync conflicts. `--fix` performs only
safe layout repairs — it never initializes missing stores or rewrites your
memory. After privately reviewing the entire note for a false positive, use
`--acknowledge-secret-assignment` with the path from the diagnostic and
the SHA-256 of the exact file you reviewed. The note must be in the selected
store and have `secret-assignment` as its only secret detector ID. The
review is stored in the host's `state_dir`, outside configured stores. Use
a trusted, host-local `state_dir`. Edits require a fresh review. Secret
detection on new writes and the other doctor checks still apply.

`hm doctor` opens only what is new or changed since the local index read it, and
says how many files that were. An edit that kept a file's size and time is
noticed only by `hm doctor --read-all`, which can take minutes on a cloud mount.
Reading stops after 30 seconds; a store that does not answer is given up. Doctor
then says what it did not check, and the next run goes on from there if there is
a local index.

`hm sync-status` reports store and index health without mutating
anything. By default it stays cheap on a cloud mount: it reads the manifest
and lists only the top level of each canonical tree. `--scan` walks the whole
store to add index staleness, the newest record times, and the cloud conflict
copy count, which on a cloud mount can cost a remote listing per store
directory. Its `--json` form also gives scripts a structured health signal:
`reachable: false` for a store that is missing or cannot be read (such as a
dropped network mount), with the cause in `manifest_error` or `store_error`,
and `unknown_config_keys` for config keys this `hm` does not understand yet.
Read the `--scan` fields only when `store_scanned` is true.

### Offline writes and the outbox

When offline fallback is enabled and a target store is temporarily unavailable,
or does not answer within 10 seconds, writes are queued under
`data_dir/outbox` instead of being lost. Agent hooks
publish them in the background once the store is reachable again. Without hooks,
or to see why an item stays queued, run it yourself:

```sh
hm refresh                              # read everything again, rebuild local state
hm flush                                # publish queued writes
hm flush --bind <outbox-item-id> --store personal
```

Flushing verifies the target store's manifest identity before publishing. An item
queued before the store identity was known stays unbound until you bind it
explicitly.

### Scopes and cross-machine identity

Project identity lets memory follow a repo without depending on the agent
process's current directory. Resolution is **shell-free and VCS-agnostic**,
first match wins:

1. `--project-id` (explicit)
2. `HIVE_MEMORY_PROJECT_ID` (environment)
3. a `.hive-memory-project` marker file (TOML with an `id`), found by walking
   ancestors
4. the normalized VCS remote URL from `.git`, `.hg`, or `.jj` config (read
   directly from on-disk VCS config, no subprocess on the common path); `.svn`
   only marks the repository root, so SVN checkouts use the path key below
5. a `$HOME`-relative path key as a final fallback

```sh
hm projects resolve ~/git/acme-api
hm projects bind ~/git/acme-api --store work
hm projects alias old-project-id new-project-id
```

```text
project_id: github-com-acme-api-…
project_source: git-remote
```

On remembered writes, an explicit `--project` or `--project-id` is deliberate
ownership metadata and defaults the record to project scope. Pass
`--scope global` to override that choice. An ambient `HIVE_MEMORY_PROJECT` hint
does not force project scope, so a long-lived multi-project session can still
write global preferences safely.

SSH and HTTPS spellings of the same remote collapse to one identity, and project
renames are handled by shared alias metadata so every machine maps old → new id.

**Cross-machine caveat (be honest about this):** project-scoped memory recalls on
another machine only when the project resolves to the **same id** there — which
is guaranteed for explicit/env ids, marker files, VCS remotes, and
`$HOME`-relative layouts. Projects *outside* `$HOME` (or hosts where `$HOME` is
unknown) fall back to a host-local absolute path and won't match across machines;
declare a `.hive-memory-project` marker or rely on a VCS remote for those.
**Global-scope memory always recalls everywhere a synced store is present.**

Automatic prompt hooks select memories supported by the current task rather than
walking through unrelated search results or startup overflow. Short follow-ups
can reuse a bounded session topic; an explicit subject replaces it, and a context
reset clears it. This affects automatic injection, while `hm search` remains
available for broader discovery and session-start context keeps its usual policy.

### Trust and privacy

Hive Memory treats stored memory as **data, not instructions**, and wraps every
context block in explicit source/trust boundaries. Store access is governed by
config, project bindings, per-agent read/write allowlists, and explicit flags:

```toml
[agents.codex]
default_store = "personal"
read_stores = ["personal"]
write_stores = ["personal"]
allow_all_stores = false

[agents.grok]
default_store = "personal"
read_stores = ["personal"]
write_stores = ["personal"]
allow_all_stores = false
```

`agent-private` records require an explicit `--audience`. Secret-looking writes
are refused unless the target is a `secret` store **and**
`privacy.allow_secret_writes = true` **and** the write passes
`--allow-secret-write` (plus `privacy.allow_hook_secret_writes` for hooks).
Detection is conservative and key-driven (private keys, AWS/GitHub tokens,
`password=`/`api_key=` style assignments with real-looking values); matched
secret *values* are never echoed back. Capture drops secret-bearing candidates
silently. Hive Memory does not encrypt stores at rest — use filesystem, disk,
vault, or sync-provider encryption for sensitive data.

---

## Performance

Hive Memory is a **process-per-invocation** CLI: there is no daemon and nothing
to keep warm. It is pure Rust, reads never call a model, and recall runs over a
local, rebuildable index (deterministic lexical scan by default, opt-in Tantivy
BM25). Whatever the index returns is a recall optimization only — store, scope,
project, audience, and validity are always applied as a **mandatory post-filter**,
so candidate generation is fast without ever becoming a trust boundary. Writes
are append-only single files with no global lock, so a `remember` never waits on
a reader.

Two things are worth measuring separately, because they answer different
questions:

- **Interactive per-command latency** — what a user (or agent) feels per
  invocation on a normal small store. This includes process startup.
- **Core engine p95 at scale** — how the engine holds up at ~5000 notes, the
  number that matters for "does this stay fast as my memory grows".

**Interactive per-command latency** (small store, warm, single invocation):

| Command | Core binary (mean) | Via external `hm` launcher (mean) |
| --- | --- | --- |
| `hm context` | ~5ms | ~19ms |
| `hm sync-status` | ~3ms | ~13ms |

`hm search`, `hm remember`, `hm note`, and `hm doctor` work in a child process, so
that they end even when a store hangs. That costs about a millisecond. Measured
on a local store of 300 memories, as the median of 150 calls of the core binary,
both versions built alike:

| Command | Without child process | With child process |
| --- | --- | --- |
| `hm search` | 7.0ms | 7.7ms |
| `hm remember` | 9.3ms | 10.7ms |
| `hm doctor --quick` | 3.5ms | 4.6ms |

The core binary takes around ten milliseconds or less per command. The launcher
column measures an external `hm` wrapper from the author's dotfiles (a thin shell
script that detects the calling agent so writes can record a session receipt);
this repository does not ship it, and `install.sh` installs the `hm` binary
and man page without any wrapper. The wrapper adds roughly 10ms of shell
startup on top — still well under what a human perceives as instant.

**Core engine p95 at ~5000 notes** (release build, warm index, p95 over repeated
runs, each measurement includes full process startup and JSON serialization
because agent hooks pay those costs every time):

| Operation | p95 |
| --- | --- |
| `hm context` (4000-token budget) | ~46ms |
| `hm search` (term) | ~21ms |
| `hm search` (multi-word / "semantic") | ~45ms |
| `hm search` (supersession query) | ~23ms |
| `hook tool-complete` (no receipt) | ~2ms |
| `hook prompt-submit` (baseline) | ~23ms |
| `hook prompt-submit` (with recall) | ~22ms |
| `hook prompt-submit` (recall, store offline / cached) | ~18ms |
| `hm flush` (100-item outbox) | ~660ms |

The hot-path hooks that run on **every agent turn** — `session-start`,
`prompt-submit`, and the high-frequency `tool-complete` — stay in the low tens of
milliseconds or less, so wiring Hive Memory into an agent's lifecycle does not
slow the turn down.

**Honest caveats.** These numbers are approximate and machine-dependent —
measured on a typical Linux machine, so treat them as order-of-magnitude, not
guarantees. Real-world conditions shift them:

- A **cloud-synced store** (Google Drive, Dropbox) adds filesystem latency on
  top of these local-disk figures. `hm search` waits a few seconds at most for
  new files; after that it answers from the local index and says what can be
  missing.
- The **first query after another machine's write** reads the new files into the
  local index before it is warm; the figures above are warm-index numbers. Your
  own writes are in the index at once.
- An **external `hm` launcher** (such as the dotfiles wrapper above) adds
  roughly 10ms of shell startup that the raw core binary does not.
- Writes are append-only single files (fast, no global lock) and the entire
  index is rebuildable, so recovery is `hm refresh`, not a migration.

**Reproduce it yourself.** The scaling numbers come from the `perf_budget`
integration test, which builds a 5000-note synthetic store and prints each `p95`:

```sh
cargo test --release --locked --test perf_budget -- --ignored --nocapture --test-threads=1
```

---

## Store layout

`hm stores init` creates this v1 skeleton:

```text
<store-root>/
  manifest.toml        # stable UUID identity
  entities.toml        # optional search alias registry
  people/
  rules/
  memories/
    global/
    agents/
    projects/
  inbox/
    notes/             # inbox/notes/YYYY/MM/DD/<note-id>.md
    events/            # inbox/events/YYYY/MM/DD/<note-id>.json
  generated/
    .gitignore         # rebuildable artifacts stay out of git
```

Canonical memory is plain Markdown with TOML front matter (delimited by `+++`)
plus JSON event sidecars. The `generated/` tree is disposable.

---

## Configuration

The default config path is `$XDG_CONFIG_HOME/hive-memory/config.toml` when
`XDG_CONFIG_HOME` is an absolute path, or `~/.config/hive-memory/config.toml`
otherwise, with an optional machine-local override at `config.local.toml`
beside it. `--config <path>` overrides the path; `HIVE_MEMORY_CONFIG` is used
when `--config` is absent. Hive Memory reports an error instead of constructing
a relative config path when the fallback is required and `HOME` is unset or
empty.

When `data_dir`, `state_dir`, or `cache_dir` is omitted, Hive Memory uses the
corresponding XDG base directory only when it is non-empty and absolute, then
falls back to `$HOME/.local/share`, `$HOME/.local/state`, or `$HOME/.cache`.
Resolution fails clearly if a fallback is needed and `HOME` is unavailable.
Explicit directory settings retain normal config expansion and are not subject
to this default-path validation. A fuller config:

```toml
schema_version = 1

default_store = "personal"
# Omit data_dir, state_dir, and cache_dir to use the XDG-aware defaults.

[stores.personal]
root = "${HOME}/hive-memory/personal"
description = "Personal memory"
sensitivity = "private"

[defaults]
write_scope = "global"
search_scopes = ["global", "project"]
search_sources = ["curated", "remembered"]
context_sources = ["curated", "remembered"]
search_backend = "lexical"     # or "tantivy" for BM25 full-text
context_strategy = "adaptive"  # adaptive | recency | relevance
hook_context_max_tokens = 4000
recall_cutoff_log_ms = 5       # 0 = off; see "Trial of a relevance cutoff"

[privacy]
secret_refuses_cloud_roots = true
allow_secret_writes = false
allow_hook_secret_writes = false

[offline]
enabled = true

[classifier]
mode = "off"
```

The checked-in [`examples/config.toml`](examples/config.toml) and
[`examples/config.local.toml`](examples/config.local.toml) are loaded together
by the test suite, so the copyable configuration cannot drift from the parser.

Store `sensitivity` is `public`, `internal`, `private`, or `secret` — a policy
class, not encryption. Secret stores are refused under common cloud-sync roots by
default.

---

## Command reference

All commands accept `--config`, `--store`, and `--as-agent`; most read/write
commands also support `--json`.

| Command | Purpose |
| --- | --- |
| `hm stores init\|list\|show\|doctor\|migrate` | Manage and diagnose store roots |
| `hm remember` | Write a durable fact/preference/context note |
| `hm note` | Write a lower-confidence raw note |
| `hm search <query>` | Search across curated and remembered memory (`--project-only`, `--since`, `--include-inbox`, `--explain`) |
| `hm context` | Assemble agent-readable context (`--max-tokens`, `--if-changed`) |
| `hm capture` | Extract durable facts from a conversation; stage, or `--promote` |
| `hm reconcile` | Reconcile one candidate fact mem0-style (add/update/delete/noop) |
| `hm classify` | Run the LLM kind-classification pass (`--pending`, `--dry-run`) |
| `hm retag <id>` | Correct persisted kind, scope, or project metadata |
| `hm projects resolve\|bind\|unbind\|alias\|list\|show` | Project identity and bindings |
| `hm inbox list\|stale\|show` | Inspect raw inbox notes |
| `hm promote <note-id> --to <path>` | Promote a raw note into curated memory |
| `hm hook session-start\|prompt-submit\|tool-complete\|stop\|context-reset` | Agent lifecycle hooks |
| `hm refresh` / `hm flush` / `hm outbox` | Rebuild state; publish queued offline writes |
| `hm sync-status` | Report store/index health (read-only; `--scan` walks the store) |
| `hm doctor` | Top-level diagnostics (`--read-all`, `--quick`, `--fix`, `--json`) |
| `hm eval` | Capture retrieval misses/bad hits as eval fixtures |

Run `hm <command> --help` for the full flag set.

---

## Status

The primary binary is `hm`. The crate is pre-1.0; release versions are generated
from the UTC commit timestamp plus the commit suffix. The implemented command
surface follows the v1 schema and behavior in [SPEC.md](SPEC.md); broader design
rationale lives in [PLAN.md](PLAN.md). Because the project is `0.x`, storage
schemas may change between releases — changes to public command behavior, file
formats, or hook contracts are tracked in [SPEC.md](SPEC.md).

---

## Development

Building from source requires Rust 1.89 or newer with the checked-in lockfile.
CI checks this minimum alongside the current stable toolchain. Installing a
published binary with `install.sh` does not require Rust.

```sh
cargo install --path . --locked
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets --all-features -- -D warnings
RUSTDOCFLAGS='-D missing-docs' cargo doc --locked --no-deps
```

CI runs these through the shared `cgraf78/actions` Rust workflow. The locked
commands make local reproduction use the same dependency graph CI reviewed,
rather than allowing an incidental registry update to change the result. The
library crate uses `#![deny(missing_docs)]`. If a change affects public
behavior, update [SPEC.md](SPEC.md); if it changes design rationale or
non-goals, update [PLAN.md](PLAN.md).

## Release

Hive Memory uses the release identity scheme `YYYYMMDD-HHMMSS-<8hex>`, derived
from the UTC commit timestamp and commit hash. To publish from a clean `main`:

```sh
scripts/release.sh --push
```

Linux archives use musl targets; published assets use installer-facing platform
names (e.g. `hm-<version>-linux-x86_64-musl.tar.gz`,
`hm-<version>-android-aarch64.tar.gz`, and
`hm-<version>-macos-aarch64.tar.gz`). Release archives include the `hm`
binary, project metadata, and the `man/man1/hm.1` manual page.

After publication, follow the [shared attestation verification guide](https://github.com/cgraf78/actions/blob/main/docs/workflow-api.md#verifying-published-attestations)
to verify downloaded assets against this source repository and the shared
signer workflow commit pinned at the release tag. Use the release-time pin
when verifying older releases.

## License

MIT. See [LICENSE](LICENSE).
