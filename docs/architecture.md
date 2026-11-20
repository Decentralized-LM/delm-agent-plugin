# Architecture

DeLM adds parallel execution to an explicitly requested Codex or Claude Code task. Two peers contribute to one result through a shared task queue, publications, and recorded checks. By default the peers collaborate with SpecLM; `--classic` selects the DeLM behavior of earlier releases. See [collaboration modes](#collaboration-modes).

```mermaid
flowchart LR
  User["$delm:run or /delm:run"] --> Adapter[Native host adapter]
  Adapter --> Runtime[DeLM runtime]
  Original[Current project] -->|Saved COW snapshot| Runtime
  Runtime --> W1[Worker 1 native fork]
  Runtime --> W2[Worker 2 native fork]
  W1 <--> Board[Tasks, contributions, check receipts]
  W2 <--> Board
  Board --> Result[One assembled result]
  Result --> Delivery[Guarded delivery to current project]
  Delivery --> Cleanup[Remove both temporary workspaces]
```

## Source layout

| Area | Responsibility |
| --- | --- |
| `plugin/worker.md`, `plugin/worker-classic.md` | Collaboration instructions for SpecLM and for classic DeLM, shared by the hosts. |
| `src/mode.rs` | The run's collaboration mode and how the run command selects it. |
| `src/board/`, `src/evidence.rs`, `src/completion.rs`, `src/services.rs` | Task ownership, contributions, observed checks, completion, and preview coordination. For SpecLM, `board/versions.rs` records file versions and merges imports, and `board/messages.rs` queues and renders board messages. |
| `src/workspace/`, `src/run/state.rs`, `src/supervisor.rs` | Project capture, delivery, recovery, durable ownership, and process checks. `workspace/text.rs` performs three-way merges and diffs through Git. |
| `hooks/`, `skills/`, `src/run/`, `src/workers.rs`, `src/worker_tools.rs` | Codex hooks, skill, native app-server execution, and coordination transport. |
| `hosts/claude/`, `src/claude/` | Claude skills, plugin module, native MCP sidecar, and lifecycle controller. |
| `hosts/pi/` | Pi extensions (parent and worker), RPC worker supervision, and the ticket bridge; the controller and sidecar are shared with Claude through `delm pi`. |
| `packages/installer/`, `scripts/` | Host selection, native installation, package assembly, and qualification. |
| `src/diagnostics.rs` | Local run inventory, privacy-safe timing reports, and guarded diagnostic cleanup. |

Host adapters translate native identities, permissions, events, and command outcomes into shared runtime inputs. They do not implement separate task-board or delivery algorithms.

## Invocation and native inheritance

### Codex

The trusted UserPromptSubmit hook recognizes an explicit invocation, captures its exact text and native identity, and starts the runtime. Duplicate delivery reconnects to the same capture. The parent follows an event stream rather than regenerating the request or issuing a separate startup-admission command. Native-bound launches establish their control ownership during startup; the separate unbound CLI retains its explicit control admission.

The runtime forks the parent thread through Codex's native app-server interface. It supplies a private working directory and DeLM coordination instructions while retaining ordinary saved configuration, native permission settings, authentication, and process environment. Project-relative configuration is rebound to the copied project. DeLM's worker marker prevents recursive DeLM hooks without disabling other hooks or plugins.

The source and worker skill inventories include content hashes. MCP inventories and returned native settings are compared during admission. A missing or changed capability produces an error instead of silently reducing the worker's tools.

Exact live-session parity is not met: a native fixture demonstrates a parent-process CLI override missing from a separate fork host. The current host also does not export every active tool connection or live instruction-provider state. The capability report records `exact_live_session_parity: false` and names those gaps. Native fork support and saved-configuration matching must not be advertised as a guarantee that every live integration has been cloned.

### Claude Code

Claude resources live in `hosts/claude/`. The official plugin module intercepts `/delm:run`, confirms its native MCP connection, and starts the shared Rust runtime before model work. The runtime captures the project and prepares two private working directories. A short parent model turn issues two native `fork` Agent calls together; spawn middleware assigns the prepared directories and binds the returned native identities. Both forks inherit the complete conversation and the shared worker policy. The parent passes a short instruction pointer instead of emitting that policy twice.

This launch turn is necessary in the qualified Auto permission mode: a plugin-origin direct spawn has no model-response classifier verdict. DeLM uses ordinary native Agent and SendMessage calls rather than overriding permissions. The parent handles launch, resume, and final handoff; peers do the implementation and checks.

User updates follow one delivery path per peer. Active peers receive native session append with plugin provenance, then a fresh native turn before acknowledging the new revision. This prevents an already captured model input from being treated as if it contained a later update. SendMessage resumes peers under their existing identities; a peer bound after an update receives the cumulative request before acknowledging it. Pending delivery prevents stale completion from ending the run.

The official MCP sidecar starts no workers when loaded. Middleware reserves a one-use ticket bound to the native worker, turn, request revision, tool name, exact arguments, and the call's native identity. It then calls the native tool path with the input unchanged, including permissions and approvals. The host names the call to the sidecar in the request's metadata, and only that approved MCP invocation can consume the ticket. Duplicate, modified, stale, and unbound requests cannot mutate the board. A failed bridge does not authorize a fallback tool call.

`src/claude/controller.rs` owns lifecycle state; `src/claude/mod.rs` supplies the authenticated local control transport and MCP sidecar. The board, services, workspace capture, delivery, evidence validation, and `plugin/worker.md` policy are shared with Codex. Native wire events remain in their host adapters. See [native Claude integration](claude-integration.md) for the qualification boundary.

## Collaboration modes

A run has one mode, chosen when it starts and recorded with the run.

| Mode | Selected by | Worker policy |
| --- | --- | --- |
| SpecLM | `$delm:run <task>` in Codex, `/delm:run <task>` in Claude Code | `plugin/worker.md` |
| Classic DeLM | `--classic` as the first word after the run command | `plugin/worker-classic.md` |

`--classic` is recognized only as the first word of the arguments. Both hosts pass the arguments to the runtime as typed, and `src/mode.rs` separates the mode from the task. A run saved by an earlier release has no recorded mode and is treated as classic. Pi runs classic DeLM.

### SpecLM

SpecLM lets a peer build on its peer's unfinished work instead of waiting for the finished result, and revises that work when the draft changes instead of redoing it.

- **Drafts.** A peer publishes its output as soon as it builds and states what remains in the publication's `unfinished` field. The other peer imports the latest publication and builds on it.
- **File versions.** Each file in a publication is a version. The board records the publication its author held for that path as the version's parent, and records which publication each worker holds for each path after publishing or importing it.
- **Merging imports.** `delm_apply` decides each file separately. A file the worker has not changed is replaced. A file whose copy already descends from the incoming version, or whose incoming version changed nothing since the two diverged, is kept. When both sides changed, the board merges the worker's copy with the incoming version against their common ancestor, or against the starting project state when they share no published version. A file whose changes overlap, a deletion, or a file that is not text is left unchanged and reported as a conflict with its regions or the reason. Files that were written or merged are installed even when another file conflicts.
- **Board messages.** When a peer creates a task, reports a failure, or publishes files, the board queues a message for the other peer. A publication's message names the files the recipient has not imported, up to eight of them, and for each file the recipient holds at another version it carries a unified diff from the held version, with each hunk named by its enclosing definition. A worker that imports an older version is told when its peer has already published a newer one. A message is rendered when it is delivered, against the versions the recipient holds at that moment, and one with nothing new is dropped. One file's diff is limited to 80 lines and one delivery to 400.
- **Delivery.** Each host hands a worker its messages after one of that worker's tool calls. Codex steers the worker's active turn when a tool item completes. Claude Code returns the messages as additional context from its post-tool-use events. Delivery never fails a tool call, and messages that could not be delivered stay queued. A worker that has declared the whole result complete receives no further messages in that turn. A worker waiting for a dependency is resumed when the board has messages for it.
- **Failures.** A peer that finds a failure in the other's work publishes it with the `failure` field of `delm_publish`, attaching its fix when it has one. The other peer is told at once and can import the fix.

The worker policy states the matching rules: divide work by function, publish drafts early, split a peer's unstarted work instead of waiting, test only your own changes, and run the full check once on the assembled result.

### Classic DeLM

Classic runs behave as earlier releases did. `delm_apply` imports whole files and refuses the import when a local file diverged from the baseline and every published version. The board records no file versions and sends no messages; a peer learns about changes from the board returned by its own coordination calls, or when the runtime resumes it from a declared wait.

### Tool definitions

Codex workers receive the tool definitions for their run's mode. The SpecLM definitions add `failure` to `delm_publish` and describe the merging import. Claude Code's MCP sidecar lists its tools before any run exists, so it always lists the SpecLM definitions, and a classic run accepts the same calls. Pi lists the classic definitions.

## Workspaces and coordination

Saved project files, including admitted staged, unstaged, and untracked changes, form a copy-on-write baseline. Each worker receives an independent tree and private Git administration. Ignored inputs and recognized credentials are recorded as exclusions. Existing account storage stays outside project copies.

Private working directories separate edits; they do not replace the user's native permission policy. Board transfers enforce their own contained-path and permission checks. This is trusted local development, not a hostile-code or network-isolation boundary.

When a worker declares a dependency wait, the runtime records the board position internally and checks readiness again after the native turn ends. Task creation, released work, and relevant peer contributions can resume the existing worker. Event ordering cannot discard a useful change between the declaration and the end of the turn, and duplicate events cannot start duplicate resumptions. These internal cursors do not alter the shared board returned to agents. Worker instructions require useful independent work before yielding, prohibit shell sleeps for peer dependencies, and cap necessary timed polling intervals at 30 seconds. Runtime dependency wake-ups are event-driven.

Both workers claim useful implementation work and expose follow-on tasks. Claims are versioned; updates, releases, and splits cannot let stale owners finish reassigned work. Either worker can temporarily own integration, with at most one active integration owner. The team owes one complete result, without a permanent manager or a requirement that both independently finish the whole task.

Compact board responses include collection totals and truncation indicators. `delm_list` provides bounded worker discovery with cursors and optional task filters; it does not expand every record into every turn. A request revision change invalidates old cursors, and changed task ownership invalidates filtered task cursors. Stable task display numbers are separate from event-backed mutation IDs. Task dependencies refer to immutable publications.

Codex matches each per-worker MCP request against its native call, thread, turn, revision, tool, and arguments. Claude uses the one-use native invocation tickets described above. Neither adapter trusts a worker identity supplied by the model. SQLite transactions protect queue mutations and retries. Publications freeze selected files. An import never overwrites local edits: SpecLM merges them with the incoming version, and classic DeLM refuses the import.

## Verification and previews

Component checks can run concurrently with implementation. `src/evidence.rs` distinguishes Codex process exit records from Claude native tool results; Claude receipts never invent a numeric exit code. Background, interrupted, timed-out, or unobserved tool results do not establish completed checks. Check receipts bind a native command outcome to its scope, snapshot, worker, and request revision. The integrating worker can reuse applicable evidence; changed scoped files invalidate it. Peer evidence retains its original provenance rather than becoming a fabricated local command ID. There is no mandatory second full-suite pass or verifier approval gate.

The snapshot is captured before the native command begins and compared again when the check finishes. A scope must include relevant source, tests, and configuration. A receipt establishes the observed outcome for those recorded inputs; it does not prove coverage, undeclared dependencies, ambient environment state, or the absence of transient changes between observations.

Both hosts validate receipt inputs separately from deliverables, using the board's confined file access. They check the named inputs when capturing a candidate and again after owned writers stop, including dependencies omitted from delivery and paths recorded as absent. Overlapping scopes are checked once per unique path at each validation step; conflicting recorded versions are rejected. Files outside the declared scopes do not invalidate those receipts.

A service claim coordinates preview ownership before a worker starts a server through its normal native execution tools. Readiness records the actual loopback URL and owned process identity. The runtime verifies that the process owns the reported listener and binds the registration to fingerprints of its declared inputs. A repeated claim does not authorize a duplicate launch. Check ownership coordinates mutable preview scenarios; ordinary tool permissions still apply. A service declaration alone does not prove that all served source is immutable.

## Delivery, recovery, and shutdown

The selected folder is the project boundary. If it has no Git administration, preparation initializes an independent repository there through an atomic no-replace publication; it never discovers an ancestor or replaces an existing `.git` entry. Partial capture failures clean only identity-checked directories recorded in the preparation journal.

Updates and answers reach both existing worker sessions. Native interruption, explicit stop, owner exit, and the task deadline cancel work. Cleanup requires confirmed shutdown of owned execution. Unresolved shutdown preserves work and reports the cleanup limitation.

Codex owns separate app-server processes. Its supervisor stops the owned native turns, terminals, private hosts, and observed descendants before workspace removal. Claude shares the user's native host and does not terminate it. Its module stops recorded agents and background tasks through native APIs; terminal states and exact stop acknowledgments precede a scoped process-reference fence. That fence checks processes created since runtime startup and explicitly tracked processes, including registered services, without deriving kill authority from a working directory. It is a DeLM-scoped check, not a guarantee against arbitrary pre-existing external writers.

A durable Claude run record supports recovery after module reload or host exit. The shared project lock refuses a new Codex or Claude run over an unfinished Claude run; recovery may bypass only its own run record. An inconclusive ownership or shutdown check preserves the workspaces.

Before first delivery, Claude recovery reloads shared check receipts from the board and rechecks their inputs under the worker's saved native file permissions. Older saved candidates with shared receipts but no saved permissions are preserved for recovery rather than granted inferred access. Candidates without shared receipts retain their existing recovery path. A completed delivery is reconciled from its durable journal without reopening removed worker files or overwriting later user edits.

Claude finalization records its generation, request revision and delivery or cancellation intent. The controller closes update admission before native stops begin; an accepted newer revision invalidates older finalizers. Retryable shutdown failure does not erase a selected result. Conversation input routing is independent: only healthy working runs intercept updates. Normal Claude input remains available during finishing, failure and recovery, even when the old runtime is unreachable. Retained ownership still prevents unsafe worker activity and workspace deletion.

Completion captures one accepted file contract: source changes plus project-relative requested artifacts declared by the worker. Capture, post-shutdown verification and delivery use the same selection. Requested ignored outputs are included. An explicit `artifacts: []` accounts for a source-only result; an omitted declaration remains distinguishable and cannot imply that all requested outputs were delivered. Additional custom files are preserved for review without invalidating an explicitly accounted-for result. Operational caches and dependency trees are omitted before content hashing when they are not accepted source or artifacts. Real changes to accepted output still invalidate completion.

After confirming the selected result, delivery compares that delta against the captured starting working tree. It preserves the original Git index and unrelated files, merges compatible concurrent text edits, and reports conflicting edits without overwriting them. Binary files, contained symlinks, executable modes, and deletions are represented explicitly. Incompatible file/directory type transitions require recovery.

A durable per-path journal precedes writes. Guarded replacements retain displaced original inodes in durable recovery, including after successful delivery, so writes through already-open descriptors are not discarded. Changed displaced entries detected before completion produce a recovery outcome. This does not provide global transaction isolation from external editors. Interrupted application never rolls back later user edits automatically. Conflict and cancellation recovery saves changed file blobs, before/after manifests, and any delivery journal before removing both worker trees and the baseline.

Source delivery excludes newly created dependency environments. Changed dependency manifests, omitted worker-local dependency environments, or files merged with concurrent user edits set `verification_required`. The report lists omitted environments in `environment_directories_omitted`; their presence in a worker does not prove readiness in the original project. The parent must perform the necessary native setup or focused check in the original project before presenting it as ready. Matching transferred bytes alone does not certify relocation.

Ordinary omitted Python environments do not require inspection of external interpreters. When legacy result inspection does validate an interpreter, Codex uses its actual native policy rather than its narrower board-transfer profile. Claude's explicit DeLM capability validates a real virtual environment's configuration, executable and link structure. Neither route admits general external source links; original-project and private-run storage exclusions remain in force.

`recover` verifies saved blobs and exports a chosen worker's delta into a new folder. It exposes changed files and their bases; it does not invent unchanged baseline files or apply deletions automatically. Symlink targets and privileged metadata remain inert in its manifest. Source activation and the common installer block unsafe maintenance; a completed verified recovery bundle with confirmed shutdown and no temporary workspaces does not prevent maintenance indefinitely.

Runtime metadata, usage, board evidence, completion records, and needed recovery data remain in private run storage. Temporary preview processes stop with the run. A requested final preview must start from the original project.

## Installation and qualification

Each host's native plugin manager installs its own self-contained DeLM package. The common installer detects the available host and offers Codex, Claude Code, or both when both are present. Scripts can select explicitly with `--host codex`, `--host claude`, or `--host both`. Codex uses its explicit-only skill and trusted hooks; Claude uses its explicit-only skill, plugin module, and MCP sidecar. DeLM does not replace either host executable or manage account login. A run retains a hash-verified copy of its runtime so later control commands do not depend on an unchanged installed package.

Codex compatibility checks validate the app-server methods and response fields in use. Claude packages are validated through its official CLI, with adapter tests and native checks for the required plugin APIs. Deterministic fixtures exercise ownership, cancellation, delivery, and cleanup without model calls. Native inheritance and real-task behavior need separate qualification; fixture success does not close the live-session parity gaps above or establish support on an untested release architecture. See [development](development.md) and [release qualification](releases.md).
