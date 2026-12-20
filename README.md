# ms

<div align="center">
  <img src="ms_illustration.webp" alt="ms - Meta Skill CLI: A local-first skill management platform">
</div>

<div align="center">

[![License: MIT](https://img.shields.io/badge/License-MIT%2BOpenAI%2FAnthropic%20Rider-blue.svg)](./LICENSE)

</div>

**Meta Skill (`ms`)** is a local-first skill management platform that turns operational knowledge into structured, searchable, reusable artifacts. It provides dual persistence (SQLite + Git), hybrid search (lexical + semantic), adaptive suggestions with bandit optimization, multi-layer security (prompt injection defense + command safety gates), dependency graph analysis, provenance tracking, and native AI agent integration via MCP.

<div align="center">
<h3>Quick Install</h3>

```bash
cargo install --path .
```

**Or run without installing:**

```bash
cargo run -- <COMMAND>
```

<p><em>Works on Linux, macOS, and Windows. Requires the pinned <code>nightly-2026-08-31</code> toolchain (Edition 2024; manifest API floor Rust 1.89).</em></p>
</div>

To verify signed published binaries and their version/help output, see
[Published release consumer checks](docs/published-release-checks.md).

---

## What ms Actually Is

ms is not just a tool for extracting skills from AI sessions. It's a **complete skill management platform** with these core capabilities:

| Capability | What It Provides |
|-----------|------------------|
| **Skill Storage** | Dual persistence with SQLite for queries and Git for audit trails |
| **Semantic Search** | Hybrid BM25 + hash embeddings fused with Reciprocal Rank Fusion |
| **Adaptive Suggestions** | UCB bandit algorithm that learns from feedback to optimize recommendations |
| **Security** | ACIP prompt injection defense + DCG destructive command safety gates |
| **Graph Analysis** | Dependency insights via bv: cycles, bottlenecks, PageRank, execution plans |
| **Provenance** | Evidence tracking linking skills back to source sessions |
| **Multi-Machine Sync** | Git-based synchronization with conflict resolution strategies |
| **Bundle Distribution** | Portable skill packages with checksums and safe updates |
| **Effectiveness Loop** | Feedback, outcomes, experiments, and quality scoring as first-class data |
| **AI Agent Integration** | MCP server exposing skills as native tools for Claude, Codex, and others |
| **Anti-Pattern Mining** | Automatic detection of failure patterns from session history |
| **Token Packing** | Constrained optimization to fit skills within context budgets |
| **CASS Memory** | Integration with cm for playbook rules and historical context |

Skills can come from anywhere: hand-written `SKILL.md` files, mined from CASS sessions, imported from bundles, or generated through guided workflows. The CASS integration is one input method, not the defining feature.

---

## Quick Example

```bash
# Initialize a local ms root (.ms/)
ms init

# Configure skill paths
ms config skill_paths.project '["./skills"]'

# Index SKILL.md files
ms index

# Search and inspect
ms search "error handling"
ms show rust-error-handling

# Get context-aware suggestions
ms suggest

# Analyze skill dependencies
ms graph insights

# Start MCP server for AI agent integration
ms mcp serve
```

---

## Why This Architecture

### Dual Persistence: Speed + Accountability

Every skill is stored twice:

- **SQLite** for fast queries, filtering, full-text search, and metadata operations
- **Git archive** for immutable history, diffs, and audit trails

This mirrors how production systems balance operational speed with accountability. SQLite handles the "what do I need right now?" questions in milliseconds. Git answers "what happened and why?" when you need provenance.

The split also enables resilience: if the database corrupts, skills can be rebuilt from Git. If Git history is unavailable, the database still serves queries. Neither persistence layer is privileged—they serve different needs equally well.

### Hash Embeddings: Semantic Search Without Dependencies

Semantic search matters because keywords fail on phrasing differences. "Error handling" and "exception management" should match. But external embedding models create dependencies, latency, and reproducibility problems.

ms uses **deterministic hash embeddings**: FNV-1a based, 384 dimensions, computed locally. The same text produces the same vector on any machine, any time, with no model downloads or API calls. Combined with BM25 lexical search and RRF fusion, this gives both precision (exact matches) and recall (conceptual matches) without external dependencies.

Why RRF (Reciprocal Rank Fusion)? Because merging by raw scores is unstable—BM25 scores and embedding similarities have different scales and distributions. RRF uses rank positions instead, which normalizes the signals and produces stable, predictable rankings regardless of query type.

### Bandit Optimization: Learning What Works

Static ranking systems can't adapt. The suggestion engine uses a **Thompson sampling bandit** that learns from feedback:

- Each signal type (BM25 score, semantic similarity, recency, feedback rating, etc.) is an "arm"
- Success/failure feedback updates beta distributions for each arm
- UCB exploration bonus prevents premature convergence
- Context modifiers adjust weights based on project type, time of day, and other factors

Over time, the system learns which signals matter for your workflow. A team that values recency will see recency weighted higher. A codebase where semantic matches outperform keywords will shift accordingly. This isn't magic—it's a well-understood algorithm applied to a problem that benefits from continuous learning.

### Multi-Layer Security: Defense in Depth

AI-assisted workflows create new attack surfaces. ms implements defense at multiple layers:

**ACIP (Agent Content Injection Prevention)**: Classifies content by trust boundary (user/assistant/tool/file) and quarantines prompt injection attempts. Disallowed content is stored with safe excerpts for review, not silently dropped. Replay is opt-in and requires explicit acknowledgment.

**DCG (Destructive Command Guard)**: Evaluates shell commands before execution. Commands are classified into tiers (Safe/Caution/Danger/Critical) with configurable approval requirements. Dangerous commands can require verbatim approval through environment variables.

**Path Policy**: Prevents symlink escapes and directory traversal attacks. All file operations validate paths against allowed roots.

**Secret Scanning**: Detects and redacts credentials, API keys, and PII before content enters the system.

### Graph Analysis via bv: Use the Right Tool

Skill dependencies form a graph. Rather than implement graph algorithms from scratch, ms converts skills to a beads-style JSONL format and delegates to `bv` (beads_viewer):

- **PageRank** identifies keystone skills that anchor many others
- **Betweenness centrality** finds bottlenecks that block progress
- **Cycle detection** surfaces circular dependencies
- **Critical path analysis** generates execution plans with parallel tracks
- **HITS algorithm** distinguishes authoritative skills from hubs

This is the same philosophy as using SQLite for queries: use battle-tested tools for what they do best, keep the core focused. bv has the graph algorithms; ms has the skill semantics.

### Effectiveness as Data, Not Anecdotes

Usage feedback, outcomes, experiments, and quality scores are stored as structured data:

- **Feedback**: Explicit signals (helpful/unhelpful, ratings, comments) linked to skills
- **Outcomes**: Success/failure markers for suggestions that were acted upon
- **Experiments**: A/B test records tracking variant performance
- **Quality Scores**: Session quality signals (tests passed, clear resolution, backtracking, abandonment)

This transforms "this skill seems useful" into measurable evidence. The bandit learns from it. Prune commands can use it. Graph analysis can weight by it. Quality signals inform which sessions are worth mining.

### MCP Server: Native AI Agent Integration

Rather than force AI agents to parse CLI output, ms exposes a proper MCP (Model Context Protocol) server:

```bash
ms mcp serve              # stdio transport for Claude Code
ms mcp serve --port 8080  # HTTP transport for other integrations
```

The server exposes tools for retrieval, learning, and maintenance. Run
`ms mcp tools` to inspect their current schemas:

- Retrieval and prerequisite checks: `search`, `load`, `deps`, `requirements`, `evidence`, `list`, and `show`
- Learning: `suggest` and `feedback`
- Maintenance: `index`, `lint`, `validate`, `doctor`, and `dedup`
- Configuration and policy: `config`, `safety`, and `security`

This means Claude, Codex, and other MCP-aware agents can use ms as a native tool, not a string-parsing exercise.

Both `show` and `load` return `origin_path` (the indexed source `SKILL.md` file),
`origin_root` (the discovery root), `skill_dir`, and a compact manifest of all
visible companion files. The manifest separates `references` and `scripts` but
also includes root-level script probes and other non-`SKILL.md` files. It omits
hidden files and `.git`/`node_modules` trees. After searching, pass the result's
ID to either tool and call `list_files` when a package is large; it returns paginated
metadata without reading file contents. Call `read_file` only for the reference or
script you need. `read_file` streams bounded `start_line`/`max_lines` slices, so a
large companion remains discoverable and can be read incrementally instead of being
inlined into `load`.
The skill ID need not match the directory name. Both fields are `null` when no
filesystem origin was recorded, such as for some imported or bundled skills.
These are recorded paths, not a guarantee that the files still exist; report a
missing source and re-index its new location if it moved. `read_file` resolves
the requested relative path beneath the canonical `skill_dir` and rejects
absolute paths, traversal components, and symlinks that escape the directory.
MCP `content` remains indexed content, not a live read of the source. Archive
paths are not substituted for missing origins. Paths refer to the server's
filesystem, so the agent needs access to that filesystem to read source files
and resources.

---

## Skill Sources

Skills can enter the system through multiple paths:

### 1. Hand-Written SKILL.md Files

Write skills directly as markdown:

````markdown
# Rust Error Handling

Best practices for error handling in Rust projects.

## Overview

Use `Result<T, E>` and propagate errors with `?`. Define custom error types for domain logic.

## Examples

```rust
fn read_config(path: &str) -> Result<Config, ConfigError> {
    let contents = std::fs::read_to_string(path)?;
    toml::from_str(&contents).map_err(ConfigError::Parse)
}
```

## Guidelines

- Prefer `thiserror` for library errors, `anyhow` for application errors
- Always include context when wrapping errors
- Use `expect()` only when panic is the correct response
````

### 2. CASS Session Mining

Extract patterns from prior AI agent sessions:

```bash
# Single-shot extraction
ms build --from-cass "error handling" --since "7 days"

# Guided workflow with checkpoints
ms build --guided --from-cass "authentication"
```

Guided terminal and TUI builds fill `--sessions` with distinct eligible source
paths, following CASS pagination and refilling after ignored or anti-pattern
sources are excluded. Supplemental CM queries use the same source policy,
including aliases discovered on later pages. Discovery does not export
transcripts; exports happen when you confirm the selected sources. Search and
pagination failures preserve the checkpoint for retry, while a saved selection
can be resumed without searching CASS again.

The extraction pipeline:
1. Searches CASS for relevant sessions
2. Applies quality filters (clear resolution, tests passed, no backtracking)
3. Extracts patterns with uncertainty quantification
4. Synthesizes into structured skill format
5. Links evidence back to source sessions

Generalization follows additional search pages until its budget contains distinct
corroborating sessions or the source is exhausted. Duplicate hits, copied
transcripts, and observations that fail the evidence checks do not consume that
budget. Later exclusion aliases retract earlier candidates, and discovery or
export failures remain explicit errors instead of becoming insufficient-evidence
results. Command recipes still require observed invocations in the exact order.

#### Inspect and resume saved builds

```bash
ms --robot build list --limit 20
ms --robot build status SESSION_ID
ms build --resume SESSION_ID
```

Inspection validates the saved checkpoint and reports its phase, cached-work
counts, output destination, diagnostics, and separate resume arguments and
environment. Automatic builds include weighted saved progress; guided builds
report their actual step. Invalid or legacy checkpoints remain visible in the
catalog with diagnostics. Use `--offset` to page through the newest saved builds.

CLI inspection works without initializing stores, reading build configuration,
or contacting CASS, so a broken database does not prevent checkpoint discovery.
Reports exclude cached source text and generated publication payloads. They
describe saved state; process activity is not tracked, and completed builds
normally remove their checkpoint. Multi-topic batches retain their per-topic
outcomes for inspection. Resume revalidates publication conditions.

#### Build a library across topics

Queue several focused skills in one autonomous run:

```bash
ms --robot build --auto \
  --topics "rust error handling,async cancellation,release validation" \
  --sessions 10 --duration 30m

# Inspect the whole queue and resume its unfinished work
ms --robot build status BATCH_ID
ms --robot build --resume BATCH_ID --duration 30m
```

`--topics` accepts comma-separated values or repeated flags. The saved queue
assigns each topic its own stable build ID, skill identity, and output directory
before processing begins. Each topic uses the existing source selection,
quality gates, evidence capture, model review when configured, and publication
pipeline; completed skills are immediately indexed and loadable.

The duration is one budget for the whole invocation. A timeout or operational
failure preserves the current child build and the remaining queue. Resume gives
the queue a fresh budget while retaining its saved options and completed work.
Topics without enough usable evidence are recorded as failed and the queue
continues to later topics. Robot output reports `completed`, `failed`, `pending`,
and each job's publication result; a finished queue with rejected topics has
status `partial`. Completed topics are never rebuilt by resuming the same batch.

`build status` shows per-topic progress and published skill IDs without exposing
cached transcripts or invoking CASS. A child checkpoint points back to its
parent batch for resumption, so queue advancement remains coordinated.

#### Recurring builds from changed sessions

Run `ms build --auto --from-cass '*'` to process new and changed CASS exports.
Each batch gets a separate skill ID and output directory by default. A scan
with no work returns `no_new_sessions`. If another build processes part of a
batch before publication, the unstarted batch returns `superseded`. Run the
same command again to pick up the remaining changes. A retry that already
started writing its package finishes the saved version and preserves any
newer session fingerprints.

Automatic topic and incremental builds identify transcripts by their exact source
paths. Sessions with the same filename in different projects remain separate in
checkpoints, counters, and published evidence. Marks on a specific source path do
not exclude other files with that basename; explicitly marking a shared basename
still applies to every matching source. Resuming an older checkpoint preserves
the identity rules recorded by that build.

#### Model review of generated guidance

`--generalize llm` and `--llm-critique` use an explicitly configured model to review the proposed guidance and its observations. Configure a Chat Completions endpoint that supports JSON-object responses in your user configuration, or in a file selected with `--config`:

```toml
[cass.refinement]
endpoint = "https://api.openai.com/v1/chat/completions"
model = "YOUR_MODEL_ID"
api_key_env = "OPENAI_API_KEY"
timeout_secs = 60
max_retries = 2
max_output_tokens = 2048
```

Set the named environment variable to your provider credential, then run:

```bash
ms --config ./ms-user.toml build --auto --from-cass "error handling" --generalize llm
ms --config ./ms-user.toml build --guided --from-cass "authentication" --llm-critique
```

Project configuration cannot choose the model endpoint or credential variable. HTTPS is required except for loopback HTTP providers; omit `api_key_env` for a local provider that needs no credential. The client bounds and redacts the observations before sending them, validates the returned critique, and retains model advice separately from CASS evidence. The default `heuristic` mode requires no model provider.

Model extraction and review retry explicit temporary HTTP failures (408, 429, 500,
502, 503, and 504) with exponential backoff and jitter. `max_retries` controls
additional attempts (default 2, allowed 0–5; 0 disables retries). The client honors
`Retry-After` seconds or dates. All attempts and waits share `timeout_secs` and the
remaining build duration; a delay that cannot fit returns immediately so the build
can be resumed later. Authentication errors, malformed completions, redirects,
and ambiguous connection or response-read failures are not retried automatically.

Automatic model builds freeze the complete proposed skill before review, including CM rules and pitfalls, then record a decision for every guidance block. Only accepted blocks can enter the published package; model suggestions never silently rewrite the reviewed content. Guidance flagged for overgeneralization, missing reviewable evidence, or exceeding the complete-rule input limit remains in the uncertainty queue. External CM provenance stays separate from observed CASS evidence, and the build's quality gates apply to the accepted patterns.

Every completed automatic or guided review is checkpointed before the next request. A failed provider request leaves the build resumable without repeating completed judgments; automatic review resumes from its frozen CASS and CM inputs. `build status` includes automatic review totals and accepted/deferred counts. Changed guidance or evidence cannot reuse an old verdict. Older automatic model checkpoints that recorded only one review remain inspectable with a diagnostic, but require a new build for complete review coverage.

#### Model-assisted extraction from natural-language sessions

Use `--llm-extract` when the deterministic detectors miss useful guidance in the
selected sessions. This explicit automatic-build option uses the same configured
provider to extract additional constraints, workflows, decisions, and error
resolution patterns, then reviews every proposed publication rule:

```bash
ms --config ./ms-user.toml build --auto --from-cass "component initialization" --llm-extract
ms build status <build-id>
ms build --resume <build-id>
```

The provider receives bounded batches of filtered, redacted transcript messages.
Source IDs, filesystem paths, and credentials are excluded from the request
envelope. Filtering and redaction at this boundary still apply when local build
safety bypasses are selected. Each proposal must cite exact excerpts from messages
in its batch; unknown message indices and invented excerpts reject the response.
Saved evidence retains the complete sanitized cited message, so a short selected
quote cannot hide that message's qualifications from subsequent review.
The application assigns pattern IDs, frequency, and confidence itself. Model
output cannot declare its own confidence or manufacture successful executions.

Model observations start at confidence `0.6`, with the existing `0.1` increment
for each additional independent session containing the same typed pattern, capped
at `0.95`. Repetition in one session does not supply independent support. Normal
session and pattern gates still apply, and low-confidence candidates remain in
the uncertainty queue. Passing these gates leads to a separate review of the
complete guidance against its evidence; a matching excerpt alone does not prove
that the model's interpretation is correct.
Guidance whose complete evidence or scope exceeds the review input limits is
deferred for explicit review instead of approving a truncated input.

Completed extraction batches, including empty responses, are checkpointed before
the next request. Resume uses the saved sources and settings, retries only
unfinished requests, and preserves completed review judgments. The new option is
available for CLI automatic builds; exact `--pattern-id` selections and guided
builds retain their existing extraction behavior. Existing `--generalize llm` and
`--llm-critique` builds continue to request critique only.

#### Review and publish deferred candidates

Candidates with insufficient evidence or unresolved review concerns remain in a durable queue. Inspect the candidate, its source references, suggested searches, and decision history:

```bash
ms uncertainties list
ms uncertainties list --status needs-human
ms uncertainties show <id>
ms uncertainties resolve <id> --mine
ms uncertainties resolve <id> --mine --query "targeted corroborating workflow"
```

Mining counts matching patterns extracted from actual source sessions. Search hits alone do not increase confidence, repeated sources are counted once, and negative or boundary evidence remains distinct from positive support. Conflicts and scope concerns require human review even when a pattern occurs frequently. To record a decision after reviewing the evidence:

```bash
ms uncertainties resolve <id> --accept --reason "Verified this workflow within the stated project scope"
# Alternatively, reject an unsuitable candidate:
ms uncertainties resolve <id> --reject --reason "The source does not support the proposed scope"
```

Explicit acceptance preserves the recorded confidence and review reason. Preview an accepted candidate as a new skill, then publish the displayed package:

```bash
ms uncertainties publish <id> --name reviewed-workflow --output ./reviewed-workflow
ms uncertainties publish <id> --name reviewed-workflow --output ./reviewed-workflow --approve
ms load reviewed-workflow
```

Publication registers the canonical spec, source evidence, archive package, and search entry together. Existing skill IDs, aliases, and unrelated output files are protected. An interrupted approved publication retains its exact package and destination; repeat the same command to finish it. Guided builds preserve deferred items before removing their completed checkpoints. The older `ms build --resolve-uncertainties` command uses the same evidence-mining workflow. All uncertainty commands support the global `--robot` flag for structured output.

A canonical spec also compiles to agent-specific documents without initializing `ms`. The default `generic-md` target reproduces the package’s `SKILL.md`. The Claude and OpenAI targets use the normalized skill ID as the frontmatter name. Place the file in a skill directory with that name. The Cursor target emits an on-demand project rule.

```bash
ms compile skill.spec.json --target claude --out SKILL.md
ms compile skill.spec.json --target openai --out SKILL.md
ms compile skill.spec.json --target cursor --out review.mdc --context-dir .
```

For an agent export with conditional blocks, pass `--context-dir` to choose the project whose files and dependencies determine the exported instructions. Add `--lens spec.lens.json` to write each emitted block’s ID and UTF-8 byte range alongside the document. Regenerate a conditional export when the context changes. For a skill that extends or includes others, pass each referenced canonical file with `--with-spec FILE`. For example, `ms compile child.json --with-spec parent.json --with-spec common.json --target claude --out SKILL.md` resolves nested references by skill ID.

### 3. Bundle Import

Install pre-packaged skill sets:

```bash
ms install https://example.com/team-skills.msb
ms bundle install ./local-bundle.msb
```

Bundles are verified with checksums and per-file hashes. Updates are gated by local modification detection so user edits are not overwritten by surprise.

### 4. Text and Prompt Import

Convert existing prompts or documents into skill files, with optional validation
and publication into the searchable store:

```bash
ms import ./prompt.txt --output ./prompt.skill.md --lint --fix --index

# Preview every selected source and its lint results before writing
ms --robot import ./prompts --batch --pattern '**/*.txt' \
  --output ./converted --lint --fix --index --dry-run

# Preserve relative directories and publish each valid skill
ms --robot import ./prompts --batch --pattern '**/*.txt' \
  --output ./converted --lint --fix --index
```

Batch imports preserve source-relative directories. For example,
`alpha/prompt.txt` and `beta/prompt.txt` become `alpha/prompt.skill.md` and
`beta/prompt.skill.md`, with distinct fallback IDs `alpha-prompt` and
`beta-prompt`. Explicit IDs in source metadata are retained. Use
`--skill-format yaml` or `--skill-format toml` to select the output encoding and
extension. The default `*` pattern selects the input directory only; `**` enables
recursive discovery. Generated `.skill` files and a nested output directory are
excluded from subsequent discovery.

`--lint` blocks files that still have validation errors; `--lint --fix` applies
available fixes and validates the result before writing. The complete batch is
checked for conflicting output paths and skill IDs before publication. Every
member of a collision is rejected, and existing outputs or indexed identities
are never replaced. Unrelated valid entries can still succeed. A partial failure
returns a nonzero exit status and one JSON report with per-file errors, lint
diagnostics, and separate `written` and `indexed` outcomes. Dry runs report
`ready` entries without writing output files or indexing skills.

### 5. Multi-Machine Sync

Pull skills from configured remotes:

```bash
ms remote add origin git@github.com:team/skills.git --remote-type git --auth ssh
ms sync
```

Sync with JeffreysPrompts Premium Cloud:

```bash
ms remote add jfp https://pro.jeffreysprompts.com/api/ms/sync \
  --remote-type jfp-cloud \
  --auth token \
  --token-env JFP_CLOUD_TOKEN
ms sync
```

---

## Core Commands

Global flags work with all commands:

```bash
--robot     # JSON output to stdout (for automation)
--verbose   # Increase logging verbosity
--quiet     # Suppress non-error output
--config    # Explicit config path
```

### Initialization and Configuration

```bash
ms init                              # Create .ms/ in current directory
ms init --global                     # Create in ~/.local/share/ms/
ms config                            # Show current config
ms config skill_paths.project '["./skills"]'
ms config search.use_embeddings true
```

### Indexing and Discovery

```bash
ms index                             # Index all configured skill paths
ms index ./skills /other/path        # Index specific paths
ms list                              # List all indexed skills
ms list --tags rust --layer project  # Filter by tags/layer
ms show rust-error-handling          # Full skill details
ms show rust-error-handling --meta   # Metadata only
```

### Search

```bash
ms search "error handling"           # Hybrid search (BM25 + semantic + RRF)
ms search "async" --search-type bm25 # Lexical only
ms search "async" --search-type semantic  # Semantic only
```

Hybrid search combines full rankings before applying the result limit. A
long-running server reuses query vectors across searches and refreshes rankings
when the text index changes. Set `cache.enabled = false` to disable retention,
or set `cache.ttl_seconds` and `cache.max_size_mb` to limit it. Zero for either
limit disables retention. The size budget covers cached payloads and reserves
half for rankings, three eighths for embeddings and one eighth for fingerprints.
`ms --robot search "async" --explain` reports cache sizes and hit rates.

### Loading and Suggestions

```bash
ms deps rust-error-handling                  # Inspect prerequisite load order
ms deps rust-error-handling --graph --format json  # Include providers and capability edges
ms load rust-error-handling --level overview  # Progressive disclosure
ms load rust-error-handling --level auto      # Adapt to recorded task outcomes
ms load next-routing --package-version next=16.1.0  # Select guidance for the installed release
ms load rust-error-handling --pack 2000       # Token-constrained packing
ms load rust-error-handling --pack 800 --contract debug   # Contracted packing (debug/refactor/learn/quickref/codegen)
ms suggest                           # Context-aware recommendations
ms suggest --cwd /path/to/project    # Explicit context
ms suggest --file ui/new.tsx         # Rank skills for the active file, including unsaved files
ms suggest --query "review the database migration" --explain
```

With `--level auto`, a successful task with the same instructions, session and
project lets the next direct load use standard detail. A failure brings full
instructions back. Reading an overview alone never counts as familiarity.

By default, package version predicates use the nearest `Cargo.toml` or `package.json` and
include guidance only when every matching dependency declaration guarantees the
comparison. Cargo requirements follow Cargo semver rules. npm requirements
support exact and partial versions, comparison operators, caret and tilde ranges,
wildcards, hyphen ranges, whitespace conjunctions, and `||` alternatives.
Ambiguous ranges, missing dependencies, and unsupported nonversion sources do
not enable a slice. Cargo members resolve explicitly inherited workspace
dependencies and Rust editions, including renamed and development/build
dependencies. These checks use manifest constraints.

When a manifest permits multiple releases, pass the resolved version with
`--package-version next=16.1.0` to `ms load` or `ms experiment load`. Repeat
the flag for distinct packages. MCP `load`, `pack` and `experiment_load` accept
`"package_versions": ["next=16.1.0", "@org/lib=2.3.0"]`. These exact versions
override the corresponding manifest entries only for the current request,
including its prerequisites and meta-skill sources.

File conditions such as `::: if file:src/**/*.tsx :::` match within the
requested project directory. Absolute paths, parent traversal and symlinks
are excluded. Wildcard searches stop after 20,000 entries or 32 levels.

### NTM Team Planning

Build complementary content packs for a team from the normal context-aware
suggestions:

```bash
ms suggest --for-ntm --query "review the database migration" \
  --agents 3 --budget 1200 --objective coverage-first
ms --robot suggest --for-ntm --domain rust --agents 4 --budget 1200 \
  --objective safety-first
```

`--for-ntm` defaults to three agents: a leader, worker, and reviewer. Larger teams
add workers. `--budget` is the estimated token allowance **per agent**, including
rendered headings and separators; it defaults to the configured disclosure budget.
`--pack` can also supply this allowance, but conflicting `--budget` and `--pack`
values are rejected. `--mode` and `--max-per-group` control slice scoring and each
pack's group limits.

| Objective | Allocation behavior |
|-----------|---------------------|
| `coverage-first` | Gives roles complementary assignments and favors new guidance and coverage groups. |
| `redundancy-min` | Penalizes repeated prerequisite content and allows work to consolidate on fewer agents. |
| `safety-first` | Requires the selected sources' policies, critical rules, and active pitfalls in every agent's pack before allocating other guidance. |

`--replicate-pitfalls` requires active pitfalls in every pack with either other
objective. An ordinary skill's required safety guidance that cannot fit produces
an actionable budget or group-limit error. A pack always includes its own source
policies and transitive prerequisites; another agent's context cannot satisfy
them. Canonical composition, aliases, overlays, conditions, and learned rule
utilities use the same resolver as normal skill loading.

Task kits also participate in team planning. A kit is one coherent assignment:
its selected slices, required context, and transitive prerequisites stay together
on an agent. Its original recipe, pins, source eligibility, and conditions are
checked again before rendering. When a kit carries guidance that must be
replicated, the entire kit must fit on every agent. A kit that cannot fit is
skipped so later feasible suggestions can still be considered.

The JSON `swarm_plan` includes each agent's role, assigned skill and slice IDs,
actual packed `content`, `token_estimate`, and rationale. `assigned_roots`
distinguishes ordinary skills from task kits and records each assignment's exact
source slices; a kit and a skill can share an ID without being conflated. Plan
totals distinguish unique slices from repeated copies, and `uncovered` and
`warnings` explain omitted guidance or empty packs. The MCP `suggest` tool accepts
the same options using `for_ntm`, `agents`, `objective`, and `replicate_pitfalls`.

Planning is a deterministic preview for the same sources and context. It creates
no usage receipts, suggestion exposure rounds, cooldown updates, or learning
rewards. `--load`, state-reset flags, and exploration overrides are incompatible
with this mode. Plans support up to 32 agents, 64 requested skills or task kits,
and 256 candidate assignments; narrow `--query`, `--domain`, or `--limit` for larger
libraries.

### Composing Skills

Save a selection of indexed slices as one skill that can be loaded by name.
Pass a source ID to select all its current slices, or quote a list of slice ID
patterns. Each pattern must match. The definition stores the matching IDs and
saves a reproducible source baseline. By default, content pins detect changes to
effective inherited and overlaid guidance, selected slices, and prerequisite
providers, including sources without semantic versions.

```bash
ms meta create frontend-polish --from 'ui-guidelines:rule-*,checklist-*' --from accessibility
ms meta edit frontend-polish --remove ui-guidelines:rule-obsolete --add 'ui-guidelines:rule-focus*' --refresh-pins
ms meta show frontend-polish
ms meta doctor frontend-polish  # Check source pins and slice IDs after reindexing
ms meta pin frontend-polish     # Verify the saved baseline without changing it
ms meta pin frontend-polish --refresh  # Accept reviewed source changes
ms load frontend-polish --pack 1200
```

Edits remove saved references first, then add slices from the current index.
This lets you replace a retired source in one command. A bare `--remove SOURCE`
removes its entire entry. The command preserves the definition if a selector
fails or the edit would leave it empty. Use `--refresh-pins` when adding a new
source or accepting drift as part of an edit; comments and custom TOML fields
are preserved.

Choose a policy with `meta create --pin`, or `meta pin --policy` for an existing
definition:

| Policy | Accepted source changes |
|--------|-------------------------|
| `content` (default) | The saved effective content must match exactly. |
| `compatible` | Newer semantic versions within the baseline's caret range. |
| `major` | Newer semantic versions within the baseline's major version. |
| `local` | Use currently installed sources without a saved baseline. |

Version policies reject downgrades and require unchanged content at the same
version. Selected slices and pinned provider identities must still exist. Changing
a saved policy requires `--refresh`, except an explicit switch to `local`.
Legacy floating definitions without saved baselines still load with a warning;
run `ms meta pin <id> --policy compatible` or `--policy major` to capture one.

### Context-Aware Auto-Loading

Automatically load relevant skills and task kits based on your current project context:

```bash
ms load --auto                       # Auto-detect and load relevant skills
ms load --auto --threshold 0.5       # Only load skills scoring above 0.5
ms load --auto --dry-run             # Preview what would be loaded
ms load --auto --confirm             # Prompt before loading each skill
```

Task kits participate in the same contextual ranking as ordinary skills. Their
sources must satisfy the current project conditions, package versions, pins,
and automatic-loading eligibility. `--pack` applies one token budget across
all selected roots; an inactive or oversized kit leaves room for later candidates.
Dry runs preview the sources that actually fit the remaining budget and record
no usage. Tracked loads attribute usage to the emitted source skills.

Robot output identifies roots with `kind: "skill"` or `kind: "meta_skill"`, so a
task kit and an ordinary skill can share an ID without becoming interchangeable.
Task-kit results include the source IDs and usage receipts; skipped roots retain
their type in `skipped_roots`.

Auto-loading analyzes your project to determine relevant skills:

- **Project detection**: Identifies Rust, Node.js, Python, Go, etc. from marker files
- **File patterns**: Matches recently modified files against skill file patterns
- **Tool detection**: Checks for installed tools (cargo, npm, pip, etc.)
- **Context signals**: Scans file content for framework/library patterns

Skills can specify context requirements in their frontmatter:

```yaml
---
name: rust-error-handling
context:
  project_types: [rust]
  file_patterns: ["*.rs"]
  tools: [cargo, rustc]
  signals:
    - pattern: "use thiserror"
      weight: 0.8
---
```

Configuration options in `config.toml`:

```toml
[auto_load]
learning_enabled = true      # Enable bandit learning from feedback
exploration_rate = 0.1       # Rate of exploration for new skills
bandit_blend = 0.3           # Blend factor for learned vs computed scores
cold_start_threshold = 10    # Min uses before trusting learned weights
persist_state = true         # Save bandit state between sessions
```

### Pack Contracts

Pack contracts let you persist custom packing rules (required groups, weights, max-per-group)
and reuse them across sessions.

```bash
ms contract list                             # Show built-in + custom contracts
ms contract create debug-lite \
  --description "Slim debug pack" \
  --required pitfalls,rules \
  --group-weight pitfalls:2.0 \
  --group-weight rules:1.2

ms load rust-error-handling --pack 800 --contract debug   # Built-in preset
# (Custom contracts are persisted for future use and can be listed via ms contract list.)
```

### Templates and Authoring

```bash
ms template list                     # Discover curated templates
ms template show debugging           # Preview template markdown
ms template apply debugging \
  --id debug-rust-builds \
  --name "Debug Rust Builds" \
  --description "Diagnose Rust build failures and compiler errors." \
  --tag rust,build                   # Create a skill from a template
```

### Graph Analysis

Analyze skill dependencies via bv (beads_viewer):

```bash
ms graph insights                    # Full analysis (cycles, keystones, bottlenecks)
ms graph plan                        # Execution plan with parallel tracks
ms graph triage                      # Best next picks
ms graph export --format mermaid     # Export as mermaid/dot/json
ms graph cycles --limit 10           # Show dependency cycles
ms graph keystones --limit 10        # Top PageRank skills
ms graph bottlenecks --limit 10      # Top betweenness skills
ms graph health                      # Label health summary
```

### Security

```bash
# Prompt injection defense (ACIP)
ms security status                   # ACIP health check
ms security scan --input "text" --session-id sess_1
ms security quarantine list          # Review quarantined content
ms security quarantine show <id>
ms security quarantine review <id> --confirm-injection
ms security quarantine replay <id> --i-understand-the-risks

# Command safety (DCG)
ms safety status                     # DCG availability
ms safety log --limit 20             # Recent safety decisions
ms safety check "rm -rf /tmp"        # Test command classification
```

### Effectiveness Tracking

```bash
# Feedback
ms feedback add rust-error-handling --positive --comment "saved hours"
ms feedback add rust-error-handling --rating 4
ms feedback list --skill rust-error-handling

# Outcomes
ms outcome rust-error-handling --success
ms outcome rust-error-handling --failure

# Recompute quality using observed outcomes and explicit feedback
ms quality rust-error-handling --update
ms quality --all --update

# Experiments (index both source skills first)
ms experiment create rust-error-handling --variant control --variant concise \
  --variant-skill concise=rust-error-handling-concise
ms experiment list
ms experiment status <experiment-id> --metric task_success
ms experiment assign <experiment-id> --context ./context.json
ms experiment load <experiment-id> --context ./context.json --pack 800 --contract debug
ms experiment load <experiment-id> --variant control --complete
ms experiment record <experiment-id> control --usage <usage-id> --metric task_success=true
ms load rust-error-handling --experiment-id <experiment-id> --variant-id control
ms experiment conclude <experiment-id> --winner control
```

Tracked loads return a UUID `usage_id` and their `session_id`. Give concurrent
agents distinct sessions, then target the returned receipt when reporting a
delayed result:

```bash
ms --robot load rust-error-handling --session agent-a
ms --robot outcome rust-error-handling --success --session agent-a --usage <UUID>
ms --robot feedback add rust-error-handling --positive --session agent-a --usage <UUID>
```

When the session ID identifies an indexed CASS transcript, you can review
test results for that load before recording an outcome.

```bash
ms --robot load rust-error-handling --session "$CASS_SESSION_ID"
# After running tests and indexing the session, use the receipt from load.
ms feedback reconcile --usage "$USAGE_ID"
ms feedback reconcile --usage "$USAGE_ID" --apply
```

The MCP `reconcile` tool accepts the same `usage_id` and optional `apply` flag.
The preview locates the structured load result and checks linked test runs
before the next request or load. It reports runners and message positions
without exposing output. Pending checks or ambiguous evidence can yield
`inconclusive`, which records nothing even with `--apply`. A green test run is
only a signal about the task. Review it before applying it to recommendations
or experiment results. Repeating the same outcome is safe. A conflicting
outcome leaves the previous judgment intact.

Composed loads expose `usage_receipts`, one per canonical source actually included
in the output, including loaded prerequisites. Both load commands accept the
session selector:

```bash
ms --robot load frontend-polish --session agent-a
ms --robot meta load frontend-polish --session agent-a
```

Use a receipt's `skill_id` and `usage_id` when reporting its result. Omitted
sources and the kit definition itself do not count as loads.

`--session` overrides `MS_SESSION_ID`; `suggest --session` uses the same scope.
A receipt preserves the context and signal attribution from that exact load,
so a later load or another agent cannot claim its result. Without `--usage`,
lookup stays within the selected session. An explicit receipt can identify its
original session when no session is supplied; a supplied session must match.
Delayed results do not settle a newer active load. Repeating the same observation
returns `replayed: true`; conflicting retries are rejected.

Named sessions keep separate pending suggestions and cooldowns while sharing the
learned recommendation model. Existing unassigned usage remains in the unnamed
compatibility scope. `--no-track`, dry runs, and the MCP `pack` tool create no
receipts. In MCP, `load` and `suggest` accept `session_id`; `feedback` and
`outcome` accept both `session_id` and `usage_id`. For example:

```json
{"skill_id":"rust-error-handling","success":true,"session_id":"agent-a","usage_id":"<UUID>"}
```

#### Rule Outcomes and Calibration

Loads also expose `rule_exposures`: the IDs and content fingerprints of complete
rules actually delivered. A composed load groups these identities by source
skill. Overview summaries, inactive conditions, and slices omitted by the budget
do not establish exposure. Use a reported rule ID and its source usage receipt
to record how that particular instruction worked:

```bash
ms --robot load rust-error-handling --full --session agent-a
ms --robot outcome rust-error-handling --rule <RULE_ID> --success --usage <UUID>
# For a separate tracked load where this rule was skipped:
ms --robot outcome rust-error-handling --rule <RULE_ID> --failure --not-followed --usage <OTHER_UUID>
ms --robot calibrate rust-error-handling --dry-run
ms calibrate rust-error-handling
```

Each rule accepts one judgment per receipt. An identical retry is idempotent;
a conflicting judgment is rejected. Use a new tracked load for a new trial.
`--not-followed` records the task result without treating it as evidence about
that rule's effectiveness. Whole-skill outcomes remain separate from these
explicit observations. Older receipts without captured rule identities cannot
be used for rule feedback.

Calibration requires five followed-rule observations by default; override that
threshold with `--min-observations`. For each current rule it reports successes,
failures, not-followed counts, and the proposed strength. The estimate is
`(successes + 1) / (followed observations + 2)`, which avoids absolute confidence
from a small sample. Preview does not replace learned weights. Applying the
report atomically stores weights used by token packing, while policy guards,
prerequisites, and explicit packing contracts remain required. Curated meta-skill
priorities remain authoritative; learned utility participates in constrained
packing. Calibration changes learned preferences, leaving canonical guidance
intact.

Rule identity includes its content and applicability. Delayed feedback stays
attached to the version that was actually loaded; revised rules do not inherit
older strengths or evidence. Reports count excluded historical observations and
identify removed stale calibrations. Repeating an unchanged calibration leaves
its timestamps and weights unchanged.

MCP exposes the same workflow through `outcome` with `rule_id`, `usage_id`, and
optional `followed`, plus `calibrate` with `skill_id`, `min_observations`, and
`dry_run`. Rule outcomes always require an explicit usage receipt.

Quality scoring reads canonical indexed packages, including archive-only skills.
Successful uses, failed uses, and explicit feedback affect the usage component;
loads without an outcome remain unknown. `ms quality --update` stores the new
scores for search and recommendation filters, and reindexing retains these
observations. The breakdown reports the observed counts, success rate, feedback
score, and their weight. Explicit file paths can preview unindexed packages, but
updating a registered score requires that the source match its canonical package.

`--variant-skill variant=skill` binds a variant to a canonical indexed skill ID
(aliases are resolved when the experiment is created). Unmapped variants use the
base skill, so labels alone do not create different content. Newly created
skill-scope experiments pin each variant's resolved spec, including inheritance
and includes, and its captured companion files. Changed or missing content is rejected before
recording a load or assignment; create a new experiment to compare a revision.
Runtime overlays and prerequisite loading retain the normal `ms load` behavior.
`--variant` selects a specific variant for reproducible loading; omitting it uses
the allocation strategy. Paused or concluded experiments cannot assign or load
variants.

MCP agents can run a trial with `experiment_load`. Supply `experiment_id` and
optionally `variant_id`, `metric`, `session_id`, an assignment `context` object,
and ordinary disclosure options such as `cwd`, `level`, `pack`, and `deps`.
Omitting `variant_id` uses the configured allocation strategy. The assignment
and its usage receipt are committed together. Report success through `outcome`
using `data.skill_id` and `data.usage_id` from the result. For custom metrics,
pass `experiment_id`, `experiment.variant.id` as `variant_id`, `data.usage_id`
as `usage_id`, and a `metrics` object to `experiment_record`. Inspect the
committed results with `experiment_status` and an optional `metric`.
Trials require applicable instructions. Metadata, overviews, and empty packs
cannot earn an assignment receipt. Allocation recovers interrupted feedback
before selecting a variant, and conclusion saves the winner and final status
in one transaction.

Slice experiments replace a single canonical block while retaining the base
skill's metadata, companions, and all other blocks. Use a block ID that exists in
both indexed specs:

```bash
ms experiment create rust-error-handling --scope slice --scope-id rules-block-1 \
  --variant control --variant concise \
  --variant-skill concise=rust-error-handling-concise
ms experiment load <experiment-id> --variant concise
ms experiment load <experiment-id> --variant concise --pack 800
ms load rust-error-handling --experiment-id <experiment-id> --variant-id concise --full

```

The slice pin covers the resolved base, its captured companions, and the selected
donor block. Changes elsewhere in the donor skill do not affect the trial.
Missing or ambiguous block IDs and unsatisfied slice prerequisites fail at
creation. Slice loads default to full disclosure; explicit minimal, overview,
and standard views are rejected because they can omit or truncate the treatment.
Packing adds the selected ID to any existing contract's mandatory slices and
includes its prerequisite closure. An insufficient budget, a false condition, or
an overlay that changes the tested block fails before recording usage or an
assignment. Other overlays and dependency loading retain normal behavior.

Metrics and outcomes:

- Ordinary `ms outcome <loaded-skill> --usage <usage-id> --success` or `--failure`
  reports feed experiment status and adaptive allocation automatically. MCP
  `outcome` uses the same receipts. Loads without an observed outcome remain unknown.
- Use `ms experiment record <experiment-id> <variant> --usage <usage-id>` with
  `--metric key=value` pairs for explicit trial metrics. The receipt must come from
  an actual load of that experiment and variant, and any supplied session must match.
  Values can be booleans, numbers, or strings.
- Each receipt contributes at most one observation for a metric. Identical retries
  return the original report; changing an already recorded metric set is rejected.
  Include the complete metric set in the first report. Ordinary outcomes and
  explicit `task_success` metrics for the same receipt are merged, and contradictory
  values are rejected before recording learning feedback.
- Success is inferred from the metric key you select (default: `task_success`), where:
  - `true` / `success` / numeric > 0.5 => success
  - `false` / `failure` / numeric <= 0.5 => failure
- `ms experiment status` aggregates assignment and receipt-backed outcome counts
  per variant and reports a simple two-proportion z-test p-value. Historical reports
  without a trial receipt remain stored but are excluded from evidence; status
  reports their count as `unattributed_outcomes`.

Valid receipts still accept delayed observations after the source changes or the
experiment concludes. A concluded experiment's recorded winner stays fixed, and
it cannot issue new assignments or loads.

Robot payloads:

- `ms experiment load --robot` returns the usual `ms load` JSON plus an `experiment` block:
  - `experiment.id`, `experiment.scope`, `experiment.scope_id`, `experiment.metric`,
    `experiment.variant`, the assignment `event`, and `experiment.allocation_stats`.
  - Variants include `skill_id` and `content_hash`; usage records attribute the
    actual loaded skill to the selected experiment and variant. For slice trials,
    the loaded skill is the base and the variant's `skill_id` identifies the donor.
- `ms experiment assign --robot` includes `allocation_stats`, the exact observed
  counts used for allocation. Explicit metric reports include `usage_id` and
  `replayed` so callers can distinguish a new report from an idempotent retry.

# Bandit state
```bash
ms bandit stats                      # Current arm weights
ms bandit reset                      # Reset learning
```

### Evidence and Provenance

```bash
ms evidence show rust-error-handling           # All evidence for skill
ms evidence show rust-error-handling --rule overview --excerpts
ms evidence verify rust-error-handling        # Check live CASS sources and recorded contents
ms evidence verify rust-error-handling --rule overview
ms evidence list --limit 100
ms evidence export --format dot --output graph.dot
```

Verification checks cached and pointer-only citations against live CASS sources.
New builds record a SHA-256 digest of the filtered messages in each cited range
when the build has the source snapshot. Changing a cited command, argument,
result or message causes a `source_changed` failure and blocks live expansion.
Appending messages outside the range leaves the citation valid. Cached excerpts
remain available offline. Use `--robot` for per-citation results. The report
distinguishes `verified` matches from `location_only` checks on older or external
references without a digest. Those citations can be `reachable` without a content
match. Failed checks and empty selections return a nonzero exit status.

### Anti-Patterns

```bash
ms antipatterns mine --from-cass "authentication"  # Mine failure patterns
ms antipatterns list                 # All detected anti-patterns
ms antipatterns show <id>            # Details with linked skills
ms antipatterns link <pattern-id> <skill-id>      # Manual linking
```

### Cross-Project Learning

```bash
ms cross-project summary                      # Sessions by project
ms cross-project summary --query "error"      # Filter sessions with CASS query
ms cross-project summary --top 10             # Top N projects

ms cross-project patterns                     # Aggregate patterns across projects
ms cross-project patterns --min-occurrences 3 --min-projects 2
ms cross-project patterns --query "rust"      # Pattern mining scoped by query

ms cross-project gaps                         # Patterns with weak/no skill matches
ms cross-project gaps --min-score 1.0         # Treat low-scoring matches as gaps
```

Cross-project reports group common command operations such as `cargo test`
and `cargo fmt` separately. Each pattern includes the exact transcript paths,
a `build_argv` array and its build requirements. Check
`additional_sessions_needed` before launching a build. Retired skills do not
count as coverage.

Cross-project recommendations set `--pattern-id` and `--min-patterns=1`
explicitly so the resulting skill covers the selected operation or recipe.
The builder checks that the pattern still occurs in enough qualified sources.
Unrelated setup commands and other patterns cannot satisfy those checks.
The ordinary session quality, confidence and minimum session gates still
apply. To mine the whole selection, omit both options. The MCP equivalents
are `pattern_id` and `min_patterns`.

The MCP `cross_project` tool provides the same three views. Start with
`{"view":"summary"}` for a metadata scan or
`{"view":"gaps","min_projects":2,"top":5}` to inspect eligible transcripts.
The `patterns` and `gaps` views report shared command sequences even when
each project has different setup steps. A recipe needs successful results
for each step in at least two distinct transcripts. Repeated hits in one
transcript count once. The miner considers sequences of two to eight steps
and retains up to 32 non-overlapping recipes, prioritizing broader support.
MCP omits transcript examples and local shell arguments. Use a returned
`build_arguments` object with the `build` tool to publish from that selection.

`ms coverage gaps` lists topics with eligible CASS sessions and no active indexed
skill carrying the topic tag. `ms --robot coverage suggest` ranks them by distinct
eligible sessions, breaking ties by exemplary sessions and then topic. It returns
the best topic by default. Use `--top 0` for all candidates. Each suggestion
contains `source_paths` and `build_argv`, an argument array for running a build with
those exact CASS paths. The build rechecks the catalog and session marks, uses
the normal quality gates, and tags the published skill so it counts toward coverage.
Unresolved offline marks remain visible in the coverage summary.

The MCP tool `coverage` runs the same metadata scan without exporting transcripts.
For example, `{"view":"suggest","min_sessions":3,"top":5}` returns up to five
topics. The default view is `summary`. If automatic discovery cannot find CASS,
the tool flags the report as partial. A broken configured executable or a failed
scan returns an error, so clients can distinguish missing data from zero gaps.

To publish a skill, pass the selected topic's `build_arguments` object to the
MCP `build` tool. Each source is checked against the server's CASS catalog and
session marks. Heuristic refinement reuses the qualified transcripts in that
selection. Builds use the CLI quality gates by default and publish into the
server's archive and search index. The new skill is available immediately to
`search` and `load`.

You can also start with `{"query":"release engineering","sessions":12}` or
use `{"query":"*"}` to mine changed sessions. Each attempt has a 60-second
budget by default, adjustable with `duration_seconds` from 1 to 600. After a
timeout, send the returned `mcp_build_arguments` to `build`. The same arguments
are available from `build_status` after reconnecting. Resume accepts only
the saved ID and a new time budget. CLI and guided builds remain resumable
from the CLI. MCP callers cannot redirect output, change executables, disable
redaction or disable injection filtering.

Session counts and occurrence thresholds use distinct transcript paths, so repeated
message hits do not inflate the evidence. Search cursors are followed to fill the
requested source limit. Ignored sessions are excluded; anti-pattern sessions are
kept out of positive pattern learning and identified separately in coverage.
Limits count scanned sources, including excluded sources. Incomplete scans and
failed transcript exports return errors instead of presenting partial learning
as complete.

### Personalization from Session History

```bash
ms personalize extract --sessions 100
ms personalize extract --project "my-project" --output ./style.json
```

Extraction uses the configured CASS binary (`cass.cass_path` or `MS_CASS_PATH`),
deduplicates transcript sources, and respects ignored and anti-pattern session
marks. It analyzes every eligible source within the requested limit, removes
tainted messages, and redacts secrets before examining assistant code samples.
The JSON result reports the actual `sessions_analyzed` and `code_samples` counts.
Unavailable CASS, failed exports, and scans without usable code return a failure
and preserve the existing style profile. A successful extraction replaces the
profile atomically.

### Bundles and Distribution

```bash
ms bundle create my-bundle --from-dir ./skills
ms bundle install ./my-bundle.msb
ms bundle list
ms bundle show my-bundle
ms bundle conflicts                  # Check for local modifications
ms bundle update --check             # Preview updates
ms bundle update --all --dry-run      # Preview the coordinated upgrade
ms bundle update --all               # Apply compatible releases together
ms bundle update my-bundle --dry-run # Preview one bundle and its prerequisites
ms bundle update my-bundle --force   # Apply with backup
```

Create a portable bundle directly from indexed skill IDs or aliases:

```bash
ms bundle create my-bundle --skills release-workflow
ms bundle install ./my-bundle.msb --skills release-workflow
```

Ship an authored task kit with all of its source skills:

```bash
ms bundle create team-standards --meta-skills shipping-kit --output team-standards.msb
ms install ./team-standards.msb --meta-skills shipping-kit
ms load shipping-kit --kind meta-skill
```

Task-kit definitions are covered by the bundle's checksum and signatures. Export
includes every authored source branch, even when its condition is inactive on
the producer, and validates existing version and content pins before transport.
Import checks source versions, selected slices, and prerequisites before making
the kit visible. Definitions and source skills share the same recoverable
publication. `--meta-skills` and `--skills` may be combined; an ordinary
`--skills` selection does not implicitly install task kits. Selected updates
follow the installed kits and their new prerequisites, and bundle removal
unregisters the installed definitions. Local authored TOML overrides remain
independently editable and take precedence over installed definitions.

To publish a curated collection, select roots by indexed tags and minimum quality,
or export the entire active index and available task kits:

```bash
ms bundle create rust-toolkit --tags rust,systems --min-quality 0.8
ms bundle create team-library --all
```

Tag matching is case-insensitive and accepts any requested tag. The quality
threshold is inclusive. Automatic selection skips deprecated roots and still
includes prerequisites outside the selected tags or quality range.

Indexed creation includes transitive parents, includes, and skill or capability
prerequisites from the committed archive, together with their companion files.
Database-only aliases are rewritten to canonical references so the bundle works
on a clean recipient. Missing required skills and dependency cycles fail before
export; missing includes retain the resolver's warnings. JSON creation reports
list `skills`, `included_dependencies`, and `warnings`.

Selective installs and updates expand the selected skills to their in-bundle
prerequisites while leaving unrelated members uninstalled. Newly introduced
prerequisites are included on update. All-skills installs and updates also
validate every member's prerequisites before publication. Existing signature
checks, ownership checks, local-change conflicts, and dry-run behavior still apply.
When a dependent needs another member of an unchanged selective prerequisite
bundle, installs, reinstalls, and updates add the required members while preserving
that bundle's installed files, including local edits. This expansion uses the
configured source and checks its saved package checksum to reject changed content
under the installed version. Newly added members inherit the prerequisite bundle's
existing layer; unrelated members stay uninstalled.

An unnamed update preview and `update --all` resolve the final dependency graph
using each installed bundle's configured source. A prerequisite and its dependent
can move to compatible new major versions together, regardless of their names.
Incompatible requirements or source pins reject the complete plan before staging;
local conflicts block every selected update unless explicitly overridden with
`--force`. Forced replacements retain the original directories in backup and
still enforce version compatibility and ownership.

Every install, forced reinstall, named update, and `update --all` publishes the
root bundles and their changing prerequisites in one transaction. All sources,
selections, composition references, and local conflicts are checked against the
complete proposed graph before publication. `--force` applies only to explicitly
targeted bundles; a dependent cannot overwrite an implicit prerequisite's local
edits or replace its configured source.

A durable group journal records the exact packages and deployment state so
interrupted directory and registry updates can finish on recovery even when the
original sources are unavailable. Recovery preserves files edited after the
interruption and reports the conflict instead of overwriting them.

### Multi-Machine Sync

```bash
ms remote add origin /path/to/archive --type filesystem
ms remote add origin https://github.com/user/skills.git --type git --auth token --token-env GIT_TOKEN
ms remote add origin git@github.com:user/skills.git --type git --auth ssh --ssh-key ~/.ssh/id_rsa
ms remote list
ms sync                              # Bidirectional sync
ms sync origin --dry-run             # Preview changes
ms sync --status                     # Current sync state
ms conflicts list                    # Unresolved conflicts
ms conflicts resolve <skill> --strategy prefer-local --apply
ms machine info                      # Machine identity
```

Select which skills a remote exchanges with repeatable skill-ID globs:

```bash
ms remote add team /path/to/team-archive --type filesystem \
  --include 'rust-*' --include 'shared-*' --exclude '*-private'
ms sync team --dry-run
```

An empty include list selects all skill IDs; exclusions take precedence. The
selection applies to pushes, pulls, deletions, and queued cloud uploads. Excluded
skills stay untouched on both sides, and their queued changes remain paused until
they are included again. These filters work with filesystem, Git, and JFP Cloud
remotes; RU operates on whole repositories and rejects skill filters.

Git sync prepares each upload from the freshly fetched upstream branch. Cached
or interrupted upload proposals cannot be mistaken for remote content, and their
old commits are not included in a later upload. A rejected or interrupted push
leaves the outgoing sync baseline unchanged. Retry `ms sync` after resolving the
transport problem; it fetches current upstream changes and applies the current
selection and local content again. Pulls already published locally remain
available, with their common baseline and search refresh recorded for recovery.

Set `sync_skills = false` under `[sync]` in `sync.toml` to pause skill sync before
contacting a remote. Cloud cursors, revisions, and offline queues belong to a
remote name and URL; use a new remote name when switching cloud destinations.

`conflicts resolve SKILL --strategy prefer-local --apply` applies the strategy to
that exact skill across the enabled remotes that select it. Add `--remote NAME`
to choose one remote. Resolution respects each remote's selection and direction,
refreshes search after local publication, and preserves unrelated pending work
and cloud sync positions. JSON output reports `applied` and the actual `outcome`;
an unchanged skill is not reported as newly applied, and an unresolved or blocked
resolution returns an error.

Cloud delete/modify conflicts retain the remote deletion until it is resolved,
even after later incremental pulls stop returning that event. Local edits and
unreadable packages hold the deletion, and pending uploads cannot silently undo
it. Automatic deletion also requires a matching local package fingerprint from
an acknowledged synchronization, so edits made only to evidence or companion
files remain protected. Older checkpoints without that fingerprint require an
explicit resolution. Choosing the remote version deletes the accepted local
package through the normal publication transaction. Choosing the local version
requires a conditional upload against the deletion revision and a successful
server acknowledgment. Push results are matched by skill ID and checked against
the submitted batch before acknowledging any package; incomplete or mismatched
responses keep the batch queued for retry.

#### RU (Repo Updater) Backend

If you use `ru` for repo sync, configure it in `config.toml`:

```toml
[ru]
enabled = true
ru_path = "/usr/local/bin/ru" # optional
skill_repos = ["org/skills", "org/internal-skills@main"]
auto_index = true
parallel = 4
```

### CASS Memory Integration

```bash
ms cm status                         # CM availability
ms cm context "implement auth"       # Get relevant playbook context
ms cm rules --category debugging     # List playbook rules
ms cm similar "error handling"       # Find similar rules
```

### MCP Server

Configure an installed agent to start the stdio server automatically:

```bash
ms setup --detect-only               # Inspect installed agents and integration status
ms setup --codex --dry-run           # Preview changes for one agent
ms setup --codex                     # Configure Codex (or use --claude-code, --gemini-cli, --cursor)
```

Setup uses each agent's native user configuration:

| Agent | Configuration file | Server entry |
|-------|--------------------|--------------|
| [Codex](https://developers.openai.com/codex/mcp/) | `~/.codex/config.toml` (or `$CODEX_HOME/config.toml`) | `mcp_servers.ms` |
| [Claude Code](https://code.claude.com/docs/en/mcp) | `~/.claude.json` | `mcpServers.ms` |
| [Gemini CLI](https://geminicli.com/docs/tools/mcp-server/) | `~/.gemini/settings.json` | `mcpServers.ms` |
| [Cursor](https://cursor.com/guides/coding-agent-mcp) | `~/.cursor/mcp.json` | `mcpServers.ms` |

Existing server entries are retained unless you pass `--force`. Other settings
and servers are preserved; Codex's TOML comments are preserved too. Malformed
configuration files are reported without changing them, including in dry-run mode.
`ms setup --status` checks the actual server command and arguments, so a reference
to `ms` in unrelated settings does not count as a configured integration.

Expose skills as native tools for AI agents:

```bash
ms mcp serve                         # Start MCP server (stdio transport)
ms mcp serve --port 8080              # Streamable HTTP on localhost
ms mcp serve --tcp-port 9847          # Newline-delimited JSON-RPC over raw TCP
ms mcp tools                         # Inspect available tool schemas
```

Use `pack` to assemble several explicit skills under one shared token budget:

```json
{"skill_ids":["rust-error-handling","testing-workflow"],"budget_tokens":2000,"mode":"balanced"}
```

Roots receive the remaining budget in caller order. Aliases resolve to canonical
IDs, duplicate roots are charged once, and shared prerequisite views are emitted
and counted once. The response includes each request's outcome, packed root
content, prerequisite content, and total token use. Failed or omitted roots keep
their diagnostics while successful roots remain available; partial results set
`isError: true`. Optional `cwd`, `deps`, and packing contracts use the same loading
rules as `load`. Packing does not record usage, train suggestions, or write the
resolution cache. Use `load` for meta-skills.

Agents can discover saved builds with `build_status` and `{}`, or inspect one with
`{"session_id":"SESSION_ID"}`. List arguments `limit` (1–1000) and `offset` provide
pagination. Exact status rejects a nonzero offset. The tool uses the same
checkpoint validation and summaries as `ms build status`, without running CASS or
returning saved source content.

Agents can inspect a skill before loading it with `deps` and `requirements`.
Call `deps` with `{"skill":"my-skill","graph":true}` to get the canonical
prerequisite order, missing capabilities, cycles, and dependency edges. Call
`requirements` with `{"skill":"my-skill","cwd":"/path/to/project"}` for
tool, environment, platform, composition, and provider diagnostics, or with
`{"all":true}` to inspect the whole indexed catalog. Aliases resolve through the
same rules as the CLI. Unresolved dependencies and unmet requirements retain
their structured reports and set `isError: true`; optional block conditions do
not make a skill unusable. These checks do not record usage or train suggestions.

The `evidence` tool resolves aliases and returns the same provenance report as
the CLI. Request `{"skill":"my-skill","excerpts":true}` to retrieve missing
excerpts, or `{"skill":"my-skill","expand_context":3}` to read three messages
on each side of the original evidence range. `rule_id` selects one rule; context
is bounded to 0–50 messages per side. Cached excerpts remain available offline,
while positive context expansion requires the current source and reports export
or stale-range failures. Both cached and fresh excerpts are redacted, and these
requests do not rewrite stored evidence or record skill usage.

Use `{"action":"verify","skill":"my-skill"}` to audit live citation locations, or add `rule_id` to check one rule. The result contains per-citation statuses and counts. Broken citations and empty selections set the MCP tool error flag and include the complete diagnostic report. Use the default `show` action to request excerpts.

The `doctor` tool runs the same detailed checks and repairs as the CLI. Use
`{"check":"recovery"}` to diagnose interrupted publications, missing SQLite
projections of committed packages, empty search indexes, and stale temporary
cache entries. Add `"fix":true` to recover the supported issues under the global
publication and search-writer locks, or use `{"comprehensive":true}` to include
recovery diagnostics with the default checks. Reports retain each check's
messages and counts; unresolved issues set `isError: true`. Diagnostic requests
do not initialize stores, replay journals, or perform repairs, including when a
running server follows a replacement store. Interrupted backup restores remain
the responsibility of `ms backup recover`.

Indexing records rejected source files and directory-discovery failures even
when other skills were imported successfully. `ms doctor --check indexing`
(or the MCP request `{"check":"indexing"}`) reports their paths, reasons, and
index roots. These failures are included in the default health check. Correct
the affected files and rerun `ms index <root>` to clear resolved failures;
indexing an unrelated directory preserves failures elsewhere. `doctor --fix`
does not rewrite external skill sources. An absent source root also preserves
its previous diagnostics until it can be scanned again.

HTTP listens at `http://127.0.0.1:8080/mcp`. It binds to the loopback interface,
validates Host and Origin, and bounds request sizes and connection admission.
Each accepted request receives a JSON response; legacy notifications receive an
empty HTTP 202 response. `--port` and `--tcp-port` select mutually exclusive
transports. Use `--port 0 --debug` to choose a free port and print its endpoint
to stderr.

The stateless MCP `2026-07-28` profile works over all three transports. Clients
can call `server/discover` directly, and every request supplies its protocol
version and client capabilities in `params._meta`. HTTP also requires matching
`MCP-Protocol-Version` and `Mcp-Method` headers, plus `Mcp-Name` for named
operations such as `tools/call`. For example:

```bash
curl http://127.0.0.1:8080/mcp \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2026-07-28' \
  -H 'Mcp-Method: server/discover' \
  --data '{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}'
```

Clients using the initialization handshake can negotiate `2025-11-25` over
HTTP or `2024-11-05` over stdio and raw TCP. Tool behavior is shared across the
transports, including refreshing long-running servers after external writes.

### Maintenance

```bash
ms doctor                            # Health checks
ms doctor --fix                      # Recover pending transactions and publications
ms doctor --comprehensive --fix      # Also restore committed packages and derived search
ms backup create                     # Snapshot ms state
ms backup list                       # List backups
ms backup diff before                # Preview archived packages a restore would add, replace, or remove
ms backup restore --latest --approve # Restore latest snapshot
ms backup recover                    # Preview an interrupted restore's recovery
ms backup recover --approve          # Complete the recorded restore or rollback
ms compile skill.spec.json --out SKILL.md  # Render a canonical spec without a workspace
ms edit ./skills/my-skill --import-markdown  # Adopt edits to a generated SKILL.md
ms fmt                               # Normalize skill formatting
ms diff my-skill --semantic          # Compare the working skill with its last archived spec
ms diff old.json new.json            # Compare canonical specs without opening a workspace
ms diff skill-a skill-b              # Compare two skills by ID, file, or package directory
ms version history rust-error-handling --limit 10  # Inspect archived package revisions
ms version diff rust-error-handling <revision>     # Compare an archived revision with HEAD
ms version restore rust-error-handling <revision> # Preview one package's historical restoration
ms version restore rust-error-handling <revision> --approve # Restore that complete package
ms migrate                           # Upgrade skill spec versions
ms prune list                        # List prunable data
ms prune analyze                     # Analyze pruning candidates
ms prune proposals                   # Propose merge/deprecate/split actions
ms prune proposals --emit-beads      # Emit beads issues for proposals
ms prune review                      # Interactive proposal review
ms prune apply merge:a,b --approve   # Publish an approved merge
ms prune apply split:broad-skill --approve # Publish reviewed, focused children
ms prune purge all --older-than 30 --approve
ms validate rust-error-handling      # Schema validation
ms validate rust-error-handling --ubs  # With static analysis
ms requirements rust-error-handling  # Check effective prerequisites and composition
ms requirements --all --format json  # Diagnose the catalog; nonzero on unmet requirements
ms test rust-error-handling          # Run skill tests
ms update --check                    # Check for CLI updates
```

Skill tests can exercise actual retrieval before checking loaded guidance:

```yaml
name: error-handling-retrieval
skill: rust-error-handling
steps:
  - search:
      query: "error handling patterns"
      search_type: bm25
      limit: 10
  - assert:
      retrieval_rank_le: 3
  - load_skill:
      level: standard
      budget: 700
  - assert:
      skill_loaded: true
      tokens_used_lt: 701
```

`search` uses the normal CLI ranking pipeline and records the canonical target's
one-based rank. The target defaults to the skill under test; an explicit `target`
may use an ID or alias. Search filters and `cwd` work inside conditional steps,
and each search clears the previous observation before attempting the query.
An unretrieved target reports the query and returned IDs. Test searches and loads
do not record usage. Test documents require nonempty `steps`; unsupported
`type`/`tests` suite documents, misspelled assertions, and multi-action step maps
fail validation instead of becoming passing tests.

The test's `timeout` (or `ms test --timeout 30s`) is one shared deadline for
safety initialization, setup, and all main steps, including nested conditionals,
sleeps, and command input/output. A command's own `timeout` can shorten that
deadline. Cleanup is still attempted after failure or timeout, with a separate
shared grace period of at most five seconds (or the test timeout, if shorter).
Cleanup failures are reported. Invalid, zero, or overflowing CLI timeouts are
rejected. Local registry and filesystem operations are checked before and after
execution; an individual blocking local operation is not preempted.

Merge proposals include a canonical snapshot and an editable Markdown draft.
Review the reported `draft_path`, then use the proposal's source IDs and target to
preview and publish the reviewed result:

```bash
ms prune --dry-run apply merge:a,b --target a-merged
ms prune apply merge:a,b --target a-merged --approve
ms load a-merged --complete
```

The target is a new skill ID, defaulting to `<first-source>-merged`. Publication
preserves distinct guidance from sections with the same title, reconciles source
evidence with your draft edits, and captures all compatible companion files.
Original packages remain available as retired sources, with their IDs and aliases
redirected to the result. Search and complete loads use the published package,
including after reindexing. Repeated proposal generation preserves your draft;
an interrupted publication can resume with the same apply command. Changed
sources, changed results, incompatible companions, and broken dependencies or
composition block publication instead of being silently overwritten.

Split proposals also include frozen canonical snapshots and editable Markdown
drafts. Review the reported child drafts, then publish the entire set together:

```bash
ms prune proposals
ms prune --dry-run apply split:broad-skill
ms prune apply split:broad-skill --approve
ms load broad-skill-part-1 --complete
```

For a new split, `--children 4` requests four focused packages; a saved proposal
keeps its original child count. Children retain prerequisite instructions, policy
guards, inherited composition, applicable evidence, and companion files. Their
capabilities can be reviewed independently. Publication validates all children
and their dependency graph before committing them in one transaction, then
refreshes search. Source or composition changes, occupied child IDs, and invalid
review drafts block the batch. Interrupted publication resumes the frozen batch;
retries preserve later edits and never recreate deliberately deleted children.

The original skill stays active, so its aliases and existing dependents keep
working. JSON reports `source_retained: true` and the published child IDs. After
migrating consumers to the focused children, use the separate retirement command
when an appropriate single replacement exists.

Retire a skill with `ms prune apply deprecate:old-skill --replacement new-skill
--approve`. Replacement aliases resolve to their canonical target. Retirement
preserves the original package, publishes the retirement flag and redirect
together, and refreshes affected composed skills in lexical search, semantic
search, and resolution caches. Self-replacements, broken targets, and dependency
cycles are rejected. Interrupted publication is recoverable through the normal
transaction recovery path. Add `--dry-run` before `apply` to preview the action.

Skill requirement checks resolve committed canonical packages, inheritance,
includes, overlays, and aliases before evaluating prerequisites. An unusable or
retired provider cannot make a downstream skill or capability appear available.
Missing composition sources and corrupt packages remain visible in the catalog
report. Skill checks return a nonzero exit status when a required condition fails;
JSON mode emits one complete report, including failures. Optional context hints
do not fail a check, and executable version diagnostics retain the command safety
gate.

Skill tests use the same canonical loader as `ms load`, including nested `if`
branches, disclosure levels, token budgets, prerequisites, and captured companion
files. Test loads leave usage tracking and resolution-cache persistence disabled.
Content assertions inspect the disclosed text; omitted sections or unrecorded
measurements cannot produce a passing assertion. For example:

```yaml
steps:
  - load_skill:
      level: full
      budget: 800
      context:
        cwd: ./example-project
  - assert:
      skill_loaded: true
      content_contains: "Run the validation command"
      content_not_contains: "Obsolete workaround"
      sections_present: [rules]
      tokens_used_lt: 801
```

Use `level: complete` to include captured scripts and references. Prerequisites
use the loader's default overview disclosure. `context.cwd` selects the project
directory used for conditional content without changing the test process directory.

Backups contain a self-contained database snapshot and checksums for their
payloads. Format 3 snapshots also capture workspace meta-skills, build
checkpoints and default build outputs, prune proposals, tombstones, anti-pattern
definitions, and session marks. Restoring a format 1 or 2 snapshot preserves
those live authoring files because older backups did not capture them.

Restore validates and stages the complete snapshot before replacing
live files, refuses to run while another database connection is open, and
retains the previous generation with recovery paths recorded in its journal.
Close other `ms` commands and MCP servers before restoring. Failed file
installation attempts roll back the replacement; an interrupted restore leaves a journal
that blocks normal store opening until the retained state is recovered.
Run `ms backup recover` to inspect that journal without opening the database or
changing files. After closing other `ms` commands and MCP servers, use
`ms backup recover --approve` to finish the recorded restore or rollback.
Recovery verifies paths, file types, checksums, and both database generations
before continuing; ambiguous or altered files remain untouched for manual
inspection. It can resume a restore interrupted while the live `ms.db` is absent,
and retains the journal and staged files if another interruption occurs.
Journals created before this recovery format lack the required integrity
fingerprints and still require manual recovery. Starting a new restore currently
requires the live `ms.db` file to exist (it may be corrupt).

`ms version bump <id> --minor --message "Add recovery examples"` publishes the
active authoring source and its companions as a new skill version. Choose one of
`--major`, `--minor`, `--patch`, or `--to 2.0.0-rc.1`. An unversioned package
starts from `0.0.0`. Use `--dry-run` to preview the release, `--from 1.2.0` to
guard a retry, and repeated `--breaking` flags to record changes in history.
The command updates the source used by the next index and rejects reuse of an
already published version of the same skill.

`ms version history` reports changes to the exact skill ID along the archive's
first-parent history, including provenance, companion-only updates, and deleted
packages. Use its revision IDs with `ms version diff <skill-id> <from> [to]`;
`to` defaults to the archive's `HEAD`. Diffs show canonical metadata and block
changes, provenance, and companion paths, hashes, and executable permissions.
MCP clients can inspect the same committed snapshots with the read-only
`version_history` and `version_diff` tools. Both tools require an exact skill ID.
Both diff and restore also accept an exact skill version, for example
`ms version diff rust-patterns v1.0.0 v2.0.0`. A version selects the latest
first-parent change to that skill's package carrying the requested version,
including companion-only or provenance-only changes. Use a history revision
to select an earlier publication of the same version, or `refs/tags/<name>`
to explicitly select an archive-wide Git tag.
These commands inspect committed archive objects, so unsaved source edits do
not affect the result. Aliases are not followed, which keeps retired IDs and
their replacements independently inspectable. Missing legacy companion
snapshots are reported as unknown (`null`), distinct from a captured empty
package. Add `--robot` for structured history or field changes with JSON Pointer
paths.

`ms version restore <skill-id> <revision>` previews restoring one complete
archived package. Add `--approve` to publish its canonical specification,
provenance, and captured companion files as a new revision, and refresh search
for the skill and its dependents. Other skills and the existing archive history
are preserved. The command validates the historical package and dependency
resolution before publication, and refuses unpublished changes in the selected
archive package. Historical revisions without explicit provenance or companion
snapshots cannot be restored as complete packages.

Restoration updates the managed store. A later `ms index` imports the authoring
source again, including when a watcher detects a new source change. To keep the
restored content through future imports, update that source to the intended
version. Restoring a package does not pin its version or alter its existing
deprecation and alias policy.

---

## Storage Architecture

```
.ms/
├── ms.db           # SQLite database (queries, metadata, search)
├── archive/        # Git repository (audit trail, history)
├── index/          # Tantivy search index
├── backups/        # Backup snapshots
├── sync/           # Sync state and remote caches
└── config.toml     # Local configuration
```

Global storage: `~/.local/share/ms/`

The separation is intentional:
- **ms.db**: Fast reads, transactions, FTS5, concurrent access
- **archive/**: Immutable history, blame, diff, merge
- **index/**: Tantivy for sub-millisecond full-text search

---

## Search Architecture

```
Query
  ├── BM25 (SQLite FTS5)     → Keyword precision
  ├── Hash Embeddings (384d) → Semantic recall
  └── RRF Fusion             → Stable ranking
```

Neither signal dominates. RRF (Reciprocal Rank Fusion) merges results by rank position rather than raw scores, which stabilizes rankings across different query types.

Hash embeddings use FNV-1a hashing to project tokens into a fixed-dimension space. No model weights, no API calls, fully deterministic. The same text produces the same embedding on any machine.

---

## Security Model

### Trust Boundaries (ACIP)

Content is classified by source:
- **User**: Direct human input (highest trust)
- **Assistant**: AI-generated content (high trust)
- **Tool**: External tool output (medium trust)
- **File**: File contents (variable trust)

Injection patterns are detected across boundaries. Suspicious content is quarantined with safe excerpts, not silently dropped. The quarantine system:
1. Records the detection context (session, message index, content hash)
2. Stores a safe excerpt for review
3. Logs the classification decision
4. Allows review/replay with explicit acknowledgment

### Command Safety (DCG)

Shell commands are evaluated before execution:
- **Safe**: No restrictions (ls, cat, echo)
- **Caution**: Logged, allowed (git commit, npm install)
- **Danger**: Requires acknowledgment (rm -r, chmod)
- **Critical**: Requires verbatim approval (rm -rf /, format)

Approval works via environment variable:
```bash
MS_APPROVE_COMMAND="rm -rf /tmp/test" ms build ...
```

---

## Skill Format

Skills are stored as `SKILL.md` with deterministic round-tripping to a canonical spec:

````markdown
# Skill Name

Description paragraph.

## Overview

High-level explanation.

## Examples

```language
code examples
```

## Guidelines

- Rule 1
- Rule 2
````

Parsing rules:
- `#` title → skill name
- First paragraph → description
- `##` sections → structured sections with blocks
- Code fences → typed code blocks with metadata

The spec can be serialized to JSON for tooling:
```bash
ms show skill-name --robot
```

---

## Configuration

Config precedence (lowest to highest):
1. Built-in defaults
2. Global config (`~/.config/ms/config.toml`)
3. Project config (`.ms/config.toml`)
4. Environment variables (`MS_*`)
5. CLI flags

Key environment variables:
- `MS_ROOT` — explicit ms root
- `MS_CONFIG` — explicit config path
- `MS_ROBOT` — force robot mode
- `MS_SEARCH_USE_EMBEDDINGS` — toggle semantic search

---

## Prepared Blurb for AGENTS.md Files

````
## ms — Meta Skill CLI

Local-first skill management platform with dual persistence (SQLite + Git), hybrid search (BM25 + hash embeddings via RRF), multi-layer security (ACIP injection defense + DCG command safety), adaptive suggestions (Thompson sampling bandit), and native AI agent integration (MCP server).

### Core Workflow

```bash
ms init                              # Initialize
ms config skill_paths.project '["./skills"]'
ms index                             # Index skills
ms search "query"                    # Hybrid search
ms suggest                           # Context-aware recommendations
ms load skill-name --pack 2000       # Token-constrained loading
```

### For AI Agents

```bash
ms mcp serve                         # Start MCP server
ms search "query" --robot            # JSON output
ms load skill --level overview --robot
```

### Key Commands

| Command | Purpose |
|---------|---------|
| `ms search` | Hybrid search (BM25 + semantic) |
| `ms suggest` | Context-aware suggestions with bandit optimization |
| `ms load` | Progressive disclosure with token packing |
| `ms graph` | Dependency analysis via bv |
| `ms security` | ACIP prompt injection defense |
| `ms safety` | DCG command safety gates |
| `ms evidence` | Provenance tracking |
| `ms antipatterns` | Failure pattern detection |
| `ms template` | Curated authoring templates |
| `ms bundle` | Portable skill packages |
| `ms backup` | Snapshot and restore ms state |
| `ms sync` | Multi-machine synchronization |
| `ms mcp` | MCP server for AI agents |
````

---

## How ms Compares

| Feature | ms | Manual Wiki | Raw CASS | Ad-hoc Notes |
|---------|----|-------------|----------|--------------|
| Structured skills | ✅ | ⚠️ Depends | ❌ | ❌ |
| Queryable | ✅ SQLite + FTS | ⚠️ Search only | ⚠️ CLI grep | ❌ |
| Audit trail | ✅ Git archive | ⚠️ If tracked | ❌ | ❌ |
| Safety filters | ✅ ACIP + DCG | ❌ | ❌ | ❌ |
| Hybrid search | ✅ BM25 + semantic | ❌ | ❌ | ❌ |
| CLI automation | ✅ Robot mode | ⚠️ | ⚠️ | ❌ |
| AI agent native | ✅ MCP server | ❌ | ❌ | ❌ |
| Effectiveness data | ✅ Bandit + feedback | ❌ | ❌ | ❌ |

---

## Troubleshooting

### "No skill paths configured"

```bash
ms config skill_paths.project '["./skills"]'
```

### "bv is not available"

Graph commands require bv (beads_viewer):

```bash
# Install beads_viewer
cargo install --git https://github.com/Dicklesworthstone/beads_viewer
```

### "Search returns no results"

```bash
ms index          # Re-index skills
ms doctor --fix   # Check for issues
```

### "ACIP not enabled"

```bash
ms security status
ms config security.acip.enabled true
```

---

## Origins

Created by **Jeffrey Emanuel** to systematize operational knowledge with the same rigor applied to production code. The goal: turn hard-won workflows into durable, searchable, reusable artifacts that improve over time through measured feedback.

---

## Contributing

*About Contributions:* Please don't take this the wrong way, but I do not accept outside contributions for any of my projects. I simply don't have the mental bandwidth to review anything, and it's my name on the thing, so I'm responsible for any problems it causes; thus, the risk-reward is highly asymmetric from my perspective. I'd also have to worry about other "stakeholders," which seems unwise for tools I mostly make for myself for free. Feel free to submit issues, and even PRs if you want to illustrate a proposed fix, but know I won't merge them directly. Instead, I'll have Claude or Codex review submissions via `gh` and independently decide whether and how to address them. Bug reports in particular are welcome. Sorry if this offends, but I want to avoid wasted time and hurt feelings.

---

## License

MIT License (with OpenAI/Anthropic Rider) — see [LICENSE](LICENSE) for details.

---

Built with Rust, SQLite, Tantivy, and deterministic hash embeddings. Local-first by design, safety-aware by default.
