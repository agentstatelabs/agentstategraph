# Changelog

All notable changes to AgentStateGraph are documented here.

Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)
Versioning: [Semantic Versioning](https://semver.org/spec/v2.0.0.html)

## [Unreleased]

## [v1.11.0] — 2026-12-09

The MCP server moves to rmcp 3 and oxtel 0.4, and Claude Code loads its tools again. The same 83 tools give the same results; a call whose arguments don't fit now answers an error the model can read and retry. The storage crate's `oxtel_sql` re-export is oxtel-sql 0.4, so a Rust program that uses it moves to oxtel 0.4 too. There's no storage or binding change: SQLite stays at schema 4 and Postgres at 11.

### Changed
- **The MCP server is on rmcp 3 and oxtel 0.4.** `agentstategraph-mcp` moves from rmcp 1 to rmcp 3 (3.12 in the lockfile) and from oxtel 0.3 to 0.4, together, since oxtel-rmcp 0.4 wraps rmcp 3's own types. The core crates' `oxtel-sdk` dev-dependency and `agentstategraph-storage`'s optional `oxtel-sql` move to 0.4 too, so the storage crate's `oxtel_sql` re-export is oxtel-sql 0.4. The same 83 tools answer the same results. What rmcp 3 and oxtel 0.4 change, as a client sees it:
  - Tool arguments that don't fit the input schema, such as a missing required field, answer an error result (`isError`) with the same text, `failed to deserialize parameters: …`, rather than a JSON-RPC `-32602` error, as MCP 2025-11-25 asks, so the model can read it and retry. An unknown tool is still `-32602`.
  - Each tool's `inputSchema` no longer carries a top-level `title`, which was the Rust type's name, such as `SetParams`. Names, descriptions and properties are unchanged.
  - `initialize` reports rmcp's version, now 3.12.1, as `serverInfo.version`.
  - An MCP request span without the client's trace starts a trace of its own, rather than joining one long trace for the whole stdio session.

### Fixed
- **Claude Code loads the MCP server's tools.** `agentstategraph_policy_evaluate_change_with_taints` declared its `proposal` argument with the bare JSON Schema `true`, which Claude Code refuses (2.1.231 was tried), so it loaded none of the server's tools: `claude mcp list` said `tools fetch failed`. The argument now has a description, as `agentstategraph_policy_evaluate_change`'s already did, and a test checks that every tool's properties are schema objects.

## [v1.10.0] — 2026-12-03

Checked handles reach the C ABI and every binding. A host opens a guarded repository from JSON options, and the handles it makes are checked by an authorizer. `own_namespace` keeps a handle to its own namespace's commits. `policy` judges every call by the store's ratified policies, with Cedar in process. No handle can delete the ref the policies are read from, or create a branch by its name. A bounded audit buffer holds every decision and outcome until the host drains it. CI now runs the WASM binding's wasm32 tests. Storage is unchanged: SQLite stays at schema 4 and Postgres at 11.

### Added
- **Checked handles in the C ABI and every binding** (DESIGN.md Plan F, "checked handles in the bindings"). Since 1.9.0 a binding's handles were plain, so a handle bound to one namespace could read another namespace's commit by id. A host now opens a guarded repository and makes checked handles from it.
  - **Two authorizers.** `own_namespace` refuses only reading across: another namespace's commit by id or prefix reads as not found, as through the HTTP server. `policy` judges every call by the store's ratified policies, with Cedar evaluated in process, and refuses a call no policy decides unless `allow_unmatched` is set. `policy_ref`, `policy_prefix` (`/policies` or a path inside it, where handles can't write) and `tenant` choose the policies.
  - **The policy ref stays put.** Under `policy`, a handle in the namespace the policies are read from can't delete `policy_ref` or create a branch by its name, whatever the policies say: `branch.delete` and `branch.create` of it answer `denied`. With a `policy_ref` other than `main` (which can't be deleted), a handle could otherwise delete it, locking out every caller, and anything outside the guard that re-created it from an older commit would rewind the policies. Branching from it, and writing to it outside `/policies`, are left to the policies.
  - **Audit, drained by the host.** With `audit`, every decision and outcome is held in memory until the host drains it as `{"events": [...], "dropped": n}`. When `audit_capacity` events (default 10,000) are waiting, an allowed operation fails with `audit_failed`, or under `audit_mode: "best_effort"` runs and is counted as dropped. Refusals and outcomes get twice the room.
  - **Strict options.** An unknown option, or one that doesn't go with the authorizer, is refused, so a typo can't weaken the checks.
  - **C ABI:** `agentstategraph_guarded(repo, options_json, error_out)`, `agentstategraph_guarded_scoped(guarded, context_json, error_out)` (an ordinary scoped handle), `agentstategraph_guarded_audit_drain` and `agentstategraph_guarded_free`, in both shipped headers.
  - **Bindings:** `guarded(options)` gives a guarded repository with `scoped(context)` and an audit drain, in Python (`GuardedRepository.audit_drain()`), TypeScript (`GuardedRepository.auditDrain()`), Go (`Guarded`, `GuardOptions`, typed `AuditDrain`), Swift (`GuardedRepository`, `GuardOptions`, typed `AuditDrain`), .NET (`GuardedRepository`, `GuardOptions`, typed `AuditDrain`) and WASM (`WasmGuardedRepository.audit_drain()`).
  - **Rust:** `agentstategraph_policy::Guarded` opens one from the same JSON options; `agentstategraph_policy_cedar::registry()` gives a registry with Cedar in it. `OwnNamespaceOnly` moved from the MCP server to the core, and `MemoryAuditSink::bounded(capacity)`, `drain`, `drain_counting` and `dropped` are new. `ops::audit_event_json` and `ops::audit_drain_json` give the events' JSON.
  - `bindings/capabilities.json` gains `checked_handles`, full in every binding, and the release check requires the four new symbols in both headers.

### Fixed
- **Go: a scoped call answering `null` was taken for a failure.** `Scoped.Call("commit.get", ...)` for a commit the handle can't see, and any other operation whose result is `null`, returned an error with no code. It now returns `null`.
- **CI runs the WASM binding's wasm32 tests,** under Node, on GitLab and GitHub. Nothing ran them before, and three had stopped compiling: `parity.rs` and `policy.rs` built their repository on `SqliteStorage`, which wasm32 doesn't have, and `taint.rs` and `policy.rs` still called `set` and `SessionManager::create` with their old arguments. They now use the binding's own `IndexedDbStorage`, in memory until the JS bridge drains it, and the current signatures; all 33 pass. `.ci/wasm-test.sh` runs them with a wasm-bindgen test runner pinned, with its checksum, to Cargo.lock's wasm-bindgen version, and fails with what to update when the lockfile moves.

## [v1.9.0] — 2026-12-01

Plan F is complete. Every language binding and the C ABI can now make a scoped handle for one caller, through one shared JSON operation set. Taints and reminders belong to a namespace: a handle lists, changes and is blocked by only its namespace's, and records without one stay store-wide. Merge bases and the seal check on a rewind of `main` read only the commits that changed, not the whole history, using stored commit generations and a sealed-commit index. On Postgres at 100,000 commits, a merge base now takes milliseconds instead of 15 s. `AsyncRepository` runs calls on tokio's blocking pool, behind the new `async` feature. SQLite schema 4 and Postgres schema 11 are expand migrations: a 1.8.0 build keeps working on a database this release has upgraded.

### Added
- **`AsyncRepository` and `AsyncScopedRepo`, behind the `async` feature** (DESIGN.md Plan F t-006). They run calls on tokio's blocking pool, so a tokio host's worker threads don't wait on storage. `run(|repo| ...)` takes any call; `get_json`, `set_json`, `delete`, `merge` and `log` have async methods, and a scoped handle's `call` runs the shared JSON operations. A panic in a call resumes in the awaiting task.
- **Scoped handles in the C ABI and every binding** (DESIGN.md Plan F t-012). A binding makes one caller's handle from a context (`agent_id`, and optionally `principal`, `namespace`, `session`, `epoch`, `device`, `request_id`, `groups`, `attributes`, `delegation`) and acts through it. The handle works in the context's namespace and stamps the caller on every commit.
  - **One operation set, written once.** `agentstategraph::ops` holds it: state, branches, merges, history, the explorer, speculations, epochs, taints, quarantines and watches, sessions, namespaces and GC (`ops::OPERATIONS`). `ops::context_from_json` reads a context, `ops::call` runs an operation, and `ops::reply` wraps the answer as `{"ok": ...}` or `{"error": ..., "code": ...}`. A request's `category` of `migrate` stays `Custom("Migrate-requested")`, as through the C ABI.
  - **C ABI:** `agentstategraph_scoped(repo, context_json, error_out)`, `agentstategraph_scoped_call`, `agentstategraph_scoped_operations` and `agentstategraph_scoped_free`, in both shipped headers.
  - **Bindings:** `scoped(context)` gives a handle with `call(operation, request)` and typed `get`, `set` and `delete`, in Python (`ScopedRepository`, raising `ScopedCallError(code, message)`), TypeScript (`ScopedRepository`, errors starting with the code), Go (`Scoped`, `*ScopedError`), Swift (`ScopedRepository`, `ScopedCallError`), .NET (`ScopedRepository`, `ScopedCallException`) and WASM (`WasmScopedRepository`).
  - **Plain handles only** (decided 2026-12-01). A binding's handles allow every operation, as a plain repository's do, so one can read another namespace's commit by id. Policy-checked handles from bindings are a later task.
  - **WASM's namespace methods use handles.** The nine methods that take a `namespace` act through a handle for it instead of a fork per call, so a speculation made in a namespace is found again by its id; it used to be lost with the fork.
  - `bindings/capabilities.json` gains `scoped_handles`, full in every binding, and the release check requires the four symbols in both headers.
- **Taints and reminders have a namespace** (DESIGN.md Plan F t-011). `Taint` and `Reminder` gain `namespace: Option<String>`, left out of their JSON when `None`. A struct literal needs `namespace: None`.
  - **A handle's are its namespace's.** A taint, quarantine, watch or reminder made through a `ScopedRepo` records its namespace. A taint applies to writes in its namespace. A handle lists and reads its namespace's taints and reminders, and another namespace's read as missing: it can't resolve, change or delete them.
  - **No namespace means store-wide.** That's every taint and reminder from before, and every one a plain repository makes. A store-wide taint applies in every namespace, and every handle lists store-wide records. A handle resolves a store-wide taint, or changes or deletes a store-wide reminder, only as `Action::Admin`.
  - **Plain calls are unchanged,** but for one thing: a plain write is checked against its own namespace's taints and the store-wide ones, so another namespace's taint doesn't block it. Plain calls still list every namespace's records.
  - **One active taint of a name per namespace.** Two namespaces can each have an active `stale` on `/apps`, beside a store-wide one. A handle resolves its namespace's first, and a plain call the store-wide one first.
  - **`ScopedReminders`** saves a reminder in the handle's namespace and refuses one naming another. An update keeps a reminder's namespace.
  - **The MCP taint tools** (`agentstategraph_taint`, `_untaint`, `_quarantine`, `_unquarantine`, `_watch`, `_unwatch`, `_list_taints`, `_check_taint`, `_policy_evaluate_change_with_taints`) take an optional `namespace`.
  - **Schema.** SQLite moves to schema 3 and Postgres to schema 10. Each adds `namespace` columns to the taints and reminders tables, and makes the active-taint index per namespace under the same name. Both are expand migrations: a build of 1.8.0 keeps working on the result, and makes store-wide records. Until a newer build reconciles the control ref again, an older build's reconcile rebuilds namespaced taints as store-wide.

### Changed
- **Merge bases and seal checks read what changed, not the whole history** (DESIGN.md Plan F t-006). On a history of 100,000 commits:

  | | Before, every time | First call | After that |
  |---|---|---|---|
  | merge base of two short branches, SQLite | 0.66 s | 1.3–1.8 s | 0.1 ms |
  | merge base, Postgres | 14.8 s | 4–6 s | 6–19 ms |
  | refusing a rewind of `main` that orphans sealed commits, SQLite | 0.59 s | 0.2 s | 30 ms |
  | the same, Postgres | 15.1 s | 0.5–1 s | 60–110 ms |

  - **Commit generations.** Each commit's generation (its longest path back to a root) is kept in a derived table. A merge base is found by a walk in generation order that stops at the first commit both sides reach, the one the full search picked, ties included. The first walk over an unfilled history fills it, in one bulk walk past 512 commits. A commit above one the store doesn't hold (a shallow boundary) gets no stored generation. `CommitStore` gains `commit_generations_supported`, `commit_generations` and `set_commit_generations`, whose defaults keep none, so a custom backend still compiles and walks whole histories.
  - **A bounded seal check.** A rewind of `main` checks only the commits it would orphan: the walk stops once everything left is reachable from the new head. It looks them up in a sealed-commit index, which indexes any epoch sealed since it was last asked (by an older build too). A sealed commit that the old head didn't reach either was orphaned before, not by this move, and isn't reported. `EpochStore` gains `sealed_index_supported` and `sealed_epochs_of`, with defaults that keep no index, and then the full check runs.
  - **Bulk reachability.** Sealing an epoch and the full seal check walk the history in one query (`list_commits_dag`) rather than a read per commit: on Postgres, sealing at 100,000 commits went from 16 s to 3 s. A seal's set, and its hash, are unchanged.
  - **Schema.** SQLite moves to schema 4 and Postgres to schema 11, adding `commit_generations`, `epoch_sealed_commits` and `epoch_sealed_indexed`. Both are expand migrations. On Postgres the three are tenant tables, with the tenant policy.
  - `MemoryStorage::without_host_indexes()` makes a memory store without either, as a custom backend behaves.

## [v1.8.0] — 2026-12-01

One repository can now serve many callers (DESIGN.md Plan F). `ScopedRepo` is one caller's handle: it acts in the caller's namespace and records the caller on every commit. `GuardedRepository` sends every handle's call through an authorizer and an audit sink, and `PolicyAuthorizer` decides from the policy store, with Cedar evaluated in-process. The MCP and HTTP servers act through a handle per call. Postgres history walks and lookups by key no longer depend on the table's statistics. Postgres schema version 9 is a contract migration: builds up to 1.7.0 refuse a database this release has upgraded.

### Added
- **`Repository::scoped(context)` returns a `ScopedRepo`, one caller's handle on a shared repository** (DESIGN.md Plan F t-001). A host serving many users and agents from one process builds a `CallContext` from what it has verified, and makes a handle per call or per caller. The handle is cheap, and shares the repository's storage and speculations.
  - **Where it acts.** A handle works in the context's namespace. Without one, it uses the session's namespace when the session has one, else the repository's configured namespace. Its commits join the context's session and epoch. The repository's active session and epoch, set with `set_active_session` and `set_active_epoch`, are now only the default for plain calls: no scoped call sees them. Two callers' handles don't affect each other's reads, writes or speculations.
  - **Who a commit is from.** Every commit a handle makes records the context's agent, principal, delegation chain and device. This replaces whatever the call's `CommitOptions` named, and is done before the taint check, so a call can't name another agent to get past a quarantine. Merges, speculation commits, taints, epochs and reminders are stamped the same way. This wires the delegation model in (Plan C t-004): commits record the chain, and a handle refuses one that doesn't hold.
  - **Speculations are the caller's own.** One made through a handle belongs to its principal in its namespace. Any handle for that principal and namespace can reach it, so a namespaced speculation outlives the call that made it. No other caller can reach it, and neither can a plain call. A plain call's speculations are likewise invisible to handles. The limit of 1,024 live speculations now counts each owner separately. Another caller's failed `discard_speculation` or `commit_speculation` on a handle no longer drops the speculation's GC pins.
  - **Operations.** A handle covers:
    - state reads and writes;
    - branches and merges;
    - speculations;
    - history: log, query, blame, commit graph, intent tree;
    - epochs (`create_epoch`, `seal_epoch` and `archive_epoch` commit as the caller);
    - taints, quarantines and watches;
    - `reminders()`, a `ReminderStore` (`ScopedReminders`) for the caller;
    - sessions: `create_session` (scoped to the handle's namespace), `get_session` and `end_session`;
    - the history report, for the handle's namespace;
    - store-wide work: namespaces, `stats`, history extraction, and GC.

    `list_speculations` returns a `Result`. Sync and `cross_namespace_merge` (still refused) stay on `Repository`.
- **Authorization and audit for every scoped call** (DESIGN.md Plan F t-002). `Repository::guarded(authorizer)` returns a `GuardedRepository`. Its only way in is `scoped(ctx)`, so a call that skips the authorizer doesn't compile. Add a sink with `with_audit_sink`. Every `ScopedRepo` operation, and every operation of its reminder store, goes through one choke point, in this order:
  1. the context's delegation must hold;
  2. the built-in rules: writes under `/_meta` and reads under `/_meta/_secret` need a `Migrate` intent, the `_control…` refs are refused to every operation, and the `remotes/…` refs to writes, whatever the authorizer says;
  3. the `Authorizer` is asked;
  4. the decision is recorded before the operation runs;
  5. an operation that changes state records its outcome after, with the commit it made.

  The parts:
  - **`Authorizer::check(ctx, action, target) -> Decision`.** An `Action` is read, write, speculate, branch, merge, delete-ref, epoch, taint, reminder, session, admin or read-across (t-005). A `Target` is a namespace, plus a ref, path and id where the operation has them.
  - **`Decision::AllowExcept(prefixes)`.** JSON reads, path lists, search hits, diffs, merge previews and taint lists come back without the excepted subtrees. An operation that can't redact (a read of a whole `Object`, a write over an excepted path, a merge, `stats`) is refused when it would touch one. `AllowAll` and `DenyAll` are provided.
  - **`AuditSink::record(event)`.** It receives an `AuditEvent` holding the operation, action, target, context (with its request id), decision and outcome. The outcome is `Allowed`, `Denied`, `Succeeded { commit }` or `Failed { code }`. `NoAudit` and `MemoryAuditSink` are provided.
  - **No audit, no operation** (decided 2026-10-29). If the sink can't record an allowed operation, the operation doesn't run and fails with `RepoError::AuditFailed`. `with_best_effort_audit` runs it anyway and logs the failure. A failure to record an outcome is logged, since the change has happened.
  - **Errors.** `RepoError::Denied { action, reason }` (code `denied`) and `RepoError::AuditFailed` (code `audit_failed`). A built-in rule refuses with the error a plain call gets: `ReservedPath` or `ReservedRef`.

  A plain `Repository`'s handles go through the same choke point, allowing everything and recording nothing, so plain use is unchanged. A test reads `scoped.rs` for every operation and requires each to fail under `DenyAll`, change nothing, and leave a `Denied` record, so a new operation without a check fails CI.
- **A handle's reads stay in its namespace** (DESIGN.md Plan F t-005).
  - **Commit ids and prefixes.** A handle resolves a commit id or prefix only to a commit its namespace's refs reach, or once reached. That covers every way of naming one: `get` and `get_json`, `head`, `log`, `diff`, a branch's base, a merge's source, a speculation's base, `get_commit` and `commit_trace`. A prefix counts only the namespace's commits, so one elsewhere doesn't make it ambiguous. Plain calls resolve over the whole store, as before.
  - **`Action::ReadAcross`.** A commit outside the namespace resolves only if the authorizer allows `ReadAcross`. Refused, it reads as not found (`CommitNotFound`, or `None` from `get_commit` and `commit_trace`), and the refusal is recorded. A plain repository's handles allow it, as they allow everything.
  - **The namespace commit index.** Each namespace's set of commits is kept in the store, so a lookup is one query, not a walk of the history: a walk over 100,000 commits took 0.43 s on SQLite and 175 s on Postgres. The first handle in a namespace builds the set with one walk. After that, every ref move through the repository adds to it, and a ref moved any other way (sync, an older build) is taken in by the next lookup that misses. `delete_namespace` drops the set. `RefStore` gains `namespace_index_supported`, `namespace_index_is_built`, `namespace_index_missing`, `namespace_index_add` and `namespace_index_prefix`. Their defaults keep no index, so a custom backend still compiles, and the repository walks the namespace's refs for it. `MemoryStorage::without_namespace_index()` makes a store that behaves that way.
  - **Schema.** SQLite version 2 and Postgres version 8 add `namespace_commits` and `namespace_commits_built` (on Postgres, with the tenant policy). Both are expand migrations, so an older build keeps working on the database.
  - **Epochs.** A handle's `get_epoch`, `export_epoch`, `seal_epoch` and `archive_epoch` take only an epoch of its namespace. Another namespace's reads as not found.
- **`PolicyAuthorizer`: the policy store decides every scoped call** (DESIGN.md Plan F t-004). `PolicyAuthorizer::new(store, ref)` is an `Authorizer` over a `PolicyStore`. Guard a repository with it, and each handle's call is judged by the ratified policies on that ref.
  - **What a policy sees.** The action is the call's `Action` name (`read`, `write`, `merge`, `admin`, `read_across` and so on). The situation has `namespace`, plus `ref`, `path` and `id` when the call names them.
  - **Decisions.** Allow allows and Deny refuses. `RequireApproval` refuses, naming the approvers. No matching policy refuses, unless `allow_when_no_policy_matches()` is set; `with_tenant` filters policies as `evaluate_scoped` does.
  - **Failing closed.** Policies that can't be read refuse. So does an external engine that fails, where an advisory `evaluate` skips its policy.
  - **Kept until the ref moves.** The policies are read once per commit of the ref, so a check costs one ref lookup and the evaluation.
  - **New store methods.** `PolicyStore::head`, `list_at`, `evaluate_as` and `evaluate_policies_as`.
- **`ExternalEvaluator::evaluate_as(source, situation, action, caller)`.** It gives an engine the whole `CallContext`. The default passes the agent id to `evaluate`, so existing runners are unchanged.
- **`CallContext` gains `groups` and `attributes`** (`with_groups`, `with_attribute`): the principal's groups and the caller's attributes, verified by the host, for an authorizer. Nothing stores them on a commit.
- **`POLICIES_PATH` (`/policies`) is the policy store's.** A handle can't change anything under it, by any write, delete, merge or speculation, whatever its intent: a caller can't rewrite the policies it's judged by. Plain calls are unchanged.
- **`CallContext` gains `namespace`, `session`, `epoch` and `request_id`,** with `with_namespace`, `with_session`, `with_epoch` and `with_request_id`. `request_id` is only carried for now, for the audit sink to come (Plan F t-002).
- **`CallContext::stamp(options)`** puts a context's agent, authority and device on any `CommitOptions`. The intent, reasoning, confidence and tool calls are kept. `commit_options` now uses it.
- **`CallContext::check_delegation(now)` and `RepoError::InvalidContext` (code `invalid_context`).** A delegation chain must lead from the principal to the agent with every link connected and none expired. A handle checks this when it's made and before each operation, reads included. A context that names a namespace other than its session's is refused the same way. Only the chain's shape and expiry are checked. Whether a link's scope allows an operation is for the authorizer (t-002).

### Changed
- **`CedarEvaluator` evaluates Cedar in-process** with the `cedar-policy` crate, instead of running the `cedar` binary for each evaluation, and parses each policy text once.
  - **What a policy sees.** The principal `Agent::"<agent>"` carries the caller's attributes and device. It's in `Principal::"<principal>"`, which is in a `Group::"<name>"` for each of the caller's groups. The resource and context are as before: `Situation::"default"` and `context.situation`.
  - **No `permit` applying now means no decision** (`NoPolicyMatch`); the CLI runner returned a deny. A `forbid` that errors fails the evaluation. A `permit` that errors is skipped.
  - **The CLI runner is deprecated.** It's kept as `CedarEvaluator::new_with_path`, and `with_timeout` applies only to it.
- **A handle can't name the control refs at all** (t-005). `_control…` holds every namespace's taints, reminders and epochs, so reading it is refused with `ReservedRef` too, wherever a ref is named. `ScopedRepo::history_report` drops its `namespace` argument: it reports the handle's namespace, as `Action::Read`, or `Action::Admin` with `store`.
- **The MCP and HTTP servers act through a `ScopedRepo` per call** (DESIGN.md Plan F t-007), instead of a fork of the repository per namespace.
  - **MCP.** Each tool call builds a `CallContext` from the `namespace` it names, the server's active session and epoch, and its agent: `mcp-agent`, or the `agent_id` the taint, quarantine, watch and taint-check tools are given. A speculation is found again in the namespace it was made in. What changes for a client:
    - a call naming a namespace other than the active session's is refused (`invalid_context`), where a fork acted in the session's namespace whatever the call named;
    - `agentstategraph_set` and the other write tools can't change `/policies` (`reserved_path`), and the policy tools still write there;
    - the `_control…` refs can't be named.

    Sync, `cross_namespace_merge`, the session tools, the history report, and the plan, policy and reminder stores stay on the repository.
  - **HTTP.** Each request builds a context from its key, through `auth::Caller` (in the request's extensions, from `TenantManager::caller`):
    - the principal its commits record is the key's id, or the agent with auth off;
    - the agent is the key's `commit_agent_id`, else the request's `agent`;
    - the namespace is the key's `namespace_id`.

    A key bound to a namespace now names its own namespace's commits by id or prefix, and another namespace's read as not found (`404 commit_not_found`), where every commit id got `403 commit_ref_not_allowed`. The handlers keep the key rules: GC, the history report and sync are refused to such keys, and `Migrate` needs `can_migrate`. `denied` answers `403`, and `invalid_context` `400`.
  - The FFI and the language bindings are unchanged.
- **`SpeculationManager`'s public methods act only on speculations without an owner,** which are the only kind a plain `Repository` makes. `list` leaves out the ones scoped handles own, and `count` still counts all of them. Code that drives a `SpeculationManager` directly sees no change.
- **Postgres schema version 9 drops `idx_commits_data_id`, and builds up to 1.7.0 refuse a database it has upgraded.** Nothing reads the index now that history walks find parents by primary key. Every build up to 1.7.0 walks through it, though: without it, each step of a walk would read all of the tenant's commits. So version 9 is a contract migration. It raises `compatible_from` to 9, and an older build that connects stops with `SchemaTooNew` (`schema_too_new`) rather than crawling. One already running when the upgrade happens keeps running, slowly, until it restarts.
  - To go back to an older build, put the index back and lower the stamp by hand: `CREATE INDEX idx_commits_data_id ON commits USING hash ((data -> 'id')); UPDATE asg_schema SET version = 8, compatible_from = 7 WHERE component = 'postgres';`

Not in this release: sync through a guarded repository, and a scoped handle in the FFI and the language bindings, which still offer `fork_namespace` (t-007 moved only the MCP and HTTP servers). Taints and reminders don't record a namespace, so a handle still lists every namespace's. `TaskStore` and `PolicyStore` take a `Repository`, so they still write in its namespace.

### Fixed
- **Postgres history walks stay linear, whatever the table's statistics say.** `list_commits_dag` and `list_commits` looked each parent up through the `data -> 'id'` index, and the plan for that lookup depended on the statistics. Every step read all of the tenant's commits when there were no statistics for that index (a table not analyzed since schema version 2 added it, or one just loaded), and when the statistics were older than the tenant. A walk of 100,000 commits took about 150 s that way, and 246 s for a second tenant. Sync's missing-set computation walks whole histories. Each step now looks its parent up by primary key, in a form no statistics talk the planner out of: 1.6 s for 100,000 commits and 3.4 s for 200,000. The schema is unchanged.
- **Postgres lookups by key stay one seek, whatever the table's statistics say.** For a tenant newer than the statistics (a new tenant on a shared table, until autoanalyze catches up), a lookup by key read all of the tenant's rows. It went through another index on `tenant_id`, or through the primary key with the key as a filter. `get_commit` took up to 45 ms and `has_commit` up to 35 ms on a tenant of 100,000 commits, `batch_get_objects` of 20 ids took 227 ms, and seeding a GC mark with 1,000 ids took 31 ms. In a table never analyzed, lookups by a list of keys did the same: `batch_get_objects` of 1,000 ids took 219 ms. Anything that makes one such call per commit, such as a sync import, went quadratic. The commit, object, namespace index, leaf index, GC, epoch, session, taint and reminder lookups now name their tenant in a form the planner can't specialize on, and look a list of keys up one key at a time. Each is a primary-key seek in every state, under a millisecond. The two deletes by a list of keys (leaf index, GC sweep) can still filter in a table never analyzed, as before. Each walk's starting commit is found the same way. The schema is unchanged.

## [v1.7.0] — 2026-11-27

Taints, epochs and reminders can commit as a caller, so their commits carry its device too, as plan and policy commits have since 1.6.0 (DESIGN.md Plan F). Nothing existing changes.

### Added
- **Taints, epochs and reminders can commit as a caller** (DESIGN.md Plan F, the rest of its provenance slice). In 1.6.0 they couldn't carry a device: they took only an agent id, or committed as `system`. Now each has a way to take a `CallContext`, and its commits carry the caller's agent, authority and device.
  - **Taints:** `taint_with_context`, `untaint_with_context`, `quarantine_with_context`, `unquarantine_with_context`, `watch_path_with_context` and `unwatch_with_context`. The intent commit on the ref and the control-ref commit both carry the caller. The caller's agent stands in for the params' `agent_id`, on the taint record (`agent_id`, `resolved_by`) as well.
  - **Epochs:** `create_epoch_with_context`, `create_epoch_scoped_with_context`, `seal_epoch_with_context` and `archive_epoch_with_context`. Their control-ref commits carry the caller.
  - **Reminders:** `ContextReminderStore::new(repo, context)` is a `ReminderStore` whose writes commit to the control ref as the caller. Give one to a `ReminderManager`.

  The methods without a context are unchanged. A taint commits as its params' `agent_id`; an epoch or reminder write, and an epoch's membership commit, commit as `system`. None of them carries a device. No binding, MCP or HTTP surface changes: taking a context there is Plan F t-007.

## [v1.6.0] — 2026-11-20

Commits can record the device a change came from, and a host can hand ASG who is calling once, as a `CallContext`, instead of building each commit's provenance itself (DESIGN.md Plan F t-001, its provenance slice).

### Added
- **`Commit::device`: the install or machine a change came from.** It's optional: `CommitOptions::with_device` and `CommitBuilder::device` set it, and nothing sets it by default. On build, control characters are dropped and it's capped at `MAX_DEVICE_LEN` (128) chars; `enforce_caps` does the same for stored commits.
  - A commit without a device hashes exactly as before, so existing commit ids don't change. A device is part of the id when present.
  - It's left out of the stored JSON when unset. 1.5.x readers load commits that have one and ignore it. No storage migration.
  - Log, query, commit-graph, intent-tree and stats output show it next to the agent, on MCP, the HTTP server, the FFI, WASM and the Python and TypeScript bindings. `BlameEntry` has it, so blame shows it everywhere. Swift's `LogEntry` and `CommitQueryResult` and .NET's `Commit` record have it.
  - The FFI's JSON operations (`set_cas`, `merge.checked`, `spec.commit`) take a `device` field.
- **`CallContext`: provenance from the host, in one place.** `CallContext::new(agent_id)` with `with_principal`, `with_delegation` and `with_device`; `commit_options(category, description)` builds `CommitOptions` with the agent, an authority carrying the principal (the agent when unset) and the delegation chain, and the device. It is `#[non_exhaustive]`: the rest of Plan F t-001 adds namespace, session and epoch to it.
- **`TaskStore::with_context` and `PolicyStore::with_context`.** Their commits carry the context's agent, principal, delegation and device. `new(repo, prefix, agent_id)` is unchanged and means `with_context(repo, prefix, CallContext::new(agent_id))`. `created_by`, `started_by`, `completed_by`, `closed_by` and `proposed_by` still record the agent id.

### Changed
- **`Commit`, `CommitOptions` and `BlameEntry` have a new public field, `device`.** Code that builds one with a struct literal needs `device: None` (or `..`). Builders and `CommitOptions::new` are unaffected.

## [v1.5.4] — 2026-11-07

Writes are much faster on a store with sealed epochs. Only a move of `main` that doesn't build on its head, such as a rewind, still pays for the seal check. The API is unchanged.

### Fixed
- **A write no longer pays for the epoch-seal check unless it could break a seal.** The check lists every epoch with its sealed commits, then walks the commit DAG from the new head. It ran on every ref move, though only a move of `main` that doesn't build on its head can orphan a sealed commit. On a 2.5 GB store with 364 epochs, every write paid 0.5 s just to list them, and up to 1.6 s where seals bound. On a copy of that store:
  - CTXone 1.3.0's one-time move of raw turns, a commit on each of 220 branches, took 48.5 s instead of 299 s;
  - an ordinary write to its busiest workspace took 4 to 9 ms instead of 0.65 to 1.6 s.

  Now the check is skipped for:
  - any ref but `main`, where a violation was never acted on;
  - a move of `main` onto its head or onto a commit built on it. That keeps every commit reachable, as a fast-forward push does.

  A rewind of `main`, or a jump to a commit that doesn't build on its head, is checked as before.

## [v1.5.3] — 2026-11-07

Stores that already have history can sync (DESIGN.md Plan G t-014). Until now only a store holding nothing but `init`'s first commit could take a hub's history, and a seal over history a store never received stopped every write to its `main`.

### Added
- **`Repository::join` and `join_fetched`: a pull that joins unrelated histories,** as git's `--allow-unrelated-histories` does. Two stores that each began on their own share no commit, so `pull` refuses to merge them.
  - A join merges them against an empty base with the new `Repository::merge_unrelated`. The merge commit always has both heads as parents, so neither history, nor a seal over it, is orphaned. A path both sides hold differently is a conflict, reported as any merge's are.
  - Related histories join as they pull.
  - It's on every sync surface: `agentstategraph_sync_http::named::join`, and `allow_unrelated` on the MCP pull tool, `POST /api/sync/pull`, the C ABI's `sync.pull`, and Python's, TypeScript's and Swift's `pull`.
- **`Repository::keep_epochs_local`: epochs that never leave this store.** Each one moves, with its membership, off the control ref to `_control-local`, a reserved ref that never syncs, so no push carries it. The epochs table keeps it, its seal still binds here, and later writes to it stay local. Call it before the first push: an epoch a push already carried stays on the stores that took it. `Repository::local_epochs` lists them.

### Fixed
- **A seal over history a store never received no longer stops its writes.** A seal covers every commit reachable from `main` when it's made. A store that pulled after a shallow push, or that took the seal through the control ref without the commits, got `EpochSealViolated` on every write to `main`. Now the check counts only sealed commits the store holds. Commits are never deleted, so one that's absent was never held, and a ref move here can't orphan it. A store that holds sealed commits is guarded as before.

## [v1.5.2] — 2026-11-05

Fixes for the .NET binding's policies, whose tests now run in CI. The Rust crates are unchanged from 1.5.1. This release also publishes a Python wheel, which 1.5.1 didn't.

### Fixed
- **In .NET, a tenant with no policy of its own now falls back to the global policies,** as in the other bindings. With a tenant filter, `Evaluate` and `EvaluateChange` evaluated every policy and then, if the match was another tenant's, answered `NoPolicyMatch`, so a global policy behind it was never reached. They now use the C ABI's scoped evaluators, which leave other tenants' policies out before matching.
- **.NET `PolicyStore.Sign` returns the C ABI's envelope as it is,** as Go does, instead of throwing. A signer can't be registered through the C ABI yet, so the envelope is always `{"error": "no signer registered"}` for now.
- **CI runs the .NET binding's tests,** on .NET 8 and 10, in merge requests that change it or the crates beneath it. It uses the C library the Rust tests already build.

## [v1.5.1] — 2026-11-04

Stores can sync: push, fetch and pull between stores through a `Remote`, over HTTP through a hub (the new `agentstategraph-sync-http` crate), from the MCP server, the HTTP API and the bindings, with filters that refuse secrets and local-only refs. Taints, reminders and epochs move onto a control ref so sync can carry them. Tasks gain notes, and every binding can close a plan.

### Added
- **A build refuses a database that a newer build has changed in a way it can't use,** instead of running on it. Several builds can share one database during a rolling deploy, so schema changes now expand, then contract: a change that only adds leaves older builds working, and one that removes what an older build uses ships only once no such build is still running. Each database records its schema version and the oldest version a build must understand to use it, in `asg_schema`. A build below that fails to open the database with `StorageError::SchemaTooNew` (code `schema_too_new`) and changes nothing; otherwise a newer build's database is used as it is, so a replica that restarts mid-deploy, or a rolled-back one, still starts. Builds from before this one don't check.
  - Postgres adds the `compatible_from` column. Connecting to an older database runs the setup once, as every schema bump does.
  - SQLite files get a schema stamp for the first time (version 1).
- **Bundles: commits, objects and refs in one compressed blob, verified as they're read** (`agentstategraph::sync::bundle`, DESIGN.md Plan G t-002), the format sync and store export will use. A reader trusts none of a bundle's ids: it recomputes every commit's and object's id from its content, and the first mismatch fails the read. `BundleReader` returns records one at a time, so a large bundle needn't fit in memory; `Bundle::to_bytes` and `Bundle::from_bytes` handle a whole one. `BundleLimits` caps the bytes received, the bytes decompressed (so a bundle that decompresses to far more stops early), the bytes in one record, and the number of refs, commits and objects. Behind the new `sync` feature, on by default, which adds a zstd dependency.
- **`sync::missing_set`: the commits and objects a remote lacks** to take some heads, given the commits it has and any shallow boundary (DESIGN.md Plan G t-003). The commits are exactly those reachable from the heads and not from the remote's, parents first; a commit dated before its parent can make it list one the remote already has, never leave one out. The objects come from a thin diff of each new tree against its parents', so a push of one change sends that change, not the tree. A commit whose parent the store has pruned goes as shallow, and one whose tree a retention sweep took goes without it, listed as `pruned`.
- **`agentstategraph::control`: the model of the control ref, `_control`,** which will hold taints, reminders and epochs as tree state so sync can carry them (DESIGN.md Plan G t-001). It reads a control tree, edits it a record at a time (the rest of the tree is shared with the one before), and merges two versions with no common ancestor and no conflicts: a resolved taint stays resolved, a terminal or deleted reminder stays so and otherwise the newest edit wins, a sealed epoch never changes (two different seals keep the earlier and are reported), and epoch membership is the union. Sets of commit ids are stored as sorted, content-defined chunks, so seals that mostly repeat each other share storage: a real store's 364 sealed sets, 118 MB as its epochs table holds them, take 7.2 MB.
- **Taints, reminders and epochs now live on the control ref too,** so a sync can carry them (DESIGN.md Plan G t-001). Every change still goes to its table first, which enforces the table's rules and keeps the taint check on each write as fast as before, and is then committed to `_control`, with the same provenance as a taint's intent commit. A write cut short between the two is taken from the table when the store next opens. `Repository::reconcile_control` brings the ref and the tables together: the ref takes the rows it lacks, and the tables take every record they don't match, as after a fetch. It runs when a repository opens; on a store whose tables already match, that's three ref reads.
- **`Repository::export_store` and `import_store`: a whole store as one bundle,** for backups, restores and moving a store between hosts (DESIGN.md Plan F t-008). An export carries every ref in every namespace and what they reach, taints, reminders and epochs included. An import moves no ref until the whole bundle has been read and checked, refuses a ref that already points elsewhere, and rebuilds the taint, reminder and epoch tables. A store that a retention sweep has thinned exports its old commits without the trees the sweep took. Checked on memory, SQLite and Postgres in both directions.
- **Push, fetch and pull between stores, through a `Remote`** (`agentstategraph::sync::remote`, DESIGN.md Plan G t-004). `Repository::fetch` asks a remote for refs by name and records where each pointed as a remote-tracking ref, `remotes/<remote>/<ref>`. The bundle is verified, stored and checked whole (every commit's parents and every tree) before any tracking ref moves, and only what this store's heads don't reach is sent. `Repository::push` is a compare-and-swap on the remote, from where the ref was at the last fetch to the local head, and only a fast-forward; a remote that has moved rejects it with `SyncError::Rejected` (code `push_rejected`), and fetch, merge and push again resolves it. `Repository::pull` is a fetch and then a merge, with the caller's `CommitOptions`. A ref holding only the empty first commit `init` makes counts as empty on either side: a store that ran `init` takes the remote's history on its first pull, and a remote whose ref holds only that (a new hub's `main`) has nothing to merge and takes the next push in its place. The control ref goes with every fetch and push: a fetched one is merged into the local one by its own rules and the taint, reminder and epoch tables are rebuilt, so a taint made on one store holds on another once it pulls. The receiving side is `Repository::sync_refs`, `sync_fetch` and `sync_receive`, which a transport carries; `InProcessRemote` calls them directly. Checked on memory, SQLite and Postgres, as a hub and as a client.
- **A push checks what it sends, and refuses secrets and local-only refs** (`agentstategraph::sync::filter`, DESIGN.md Plan G t-011 and t-005). Every value a push's new commits add goes through its `PushFilter`s, at each path a commit adds it; a finding blocks the push with `SyncError::Blocked` (code `push_blocked`), which names each finding's rule, path and id but never its value. The built-in `CredentialFilter` looks for AWS, GitHub, GitLab, Slack, Stripe, Anthropic, OpenAI and Google key shapes, private keys, password assignments, and long values under keys such as `password` or `client_secret`; `with_rule` adds patterns, and an embedder adds whole filters through `PushOptions` and `Repository::push_with`. A finding goes through only when overridden by its id with a reason, which goes to the remote with the push. A value the remote already has isn't checked again. Two rules always apply and can't be overridden: nothing under `/_meta/_secret` is pushed (and a receiving store refuses it too), and a ref marked local-only with `Repository::set_local_only` (`true` at `/_meta/local_only` in its tree) is never pushed (`SyncError::LocalOnly`, code `local_only_ref`) or offered by a remote. Adds a `regex` dependency to the `sync` feature.
- **Task ids stay distinct when two stores add tasks to one plan apart** (`agentstategraph_tasks::renumber`, DESIGN.md Plan G t-010). A plan mints `t-NNN` one past its highest id, so stores working apart mint the same ones. `TaskStore::renumber_before_merge` moves this side's colliding tasks past every id either side uses before the other side is merged in, and rewrites the `blocked_by` and `parent_id` references to them, in one commit per plan. Like a rebase, it never moves a task already in the two sides' merge base, and a task both sides hold with the same creation is one task, not a collision. A plan both sides created apart under one name is reported in `Renumbering::plan_conflicts` and left alone. `Renumbering::renamed` lists every move, for an embedder that refers to tasks from elsewhere. To pull with it: `fetch`, then `renumber_before_merge` against the tracking ref, then the new `Repository::merge_fetched`, which is the merge half of `pull`.
- **`Repository::get_json_at_merge_base`** reads a value where two refs last met, for a domain merge policy, including in a repository limited to branch names, since the base comes from the refs and not the caller.
- **Sync over HTTP, and a hub to sync through** (DESIGN.md Plan G t-006). The new `agentstategraph-sync-http` crate carries push, fetch and pull over `/sync/v1/{store}/refs`, `/fetch` and `/push`. Its `server` feature is an axum router a host mounts with its own `StoreResolver`, which authenticates each request and picks its store, so a host serving many accounts mounts it behind its own tokens. Its `client` feature is `HttpRemote`, a blocking `Remote` on ureq and rustls. `agentstategraph-mcp --hub` mounts the router for the server's own store, at `/sync/v1/<tenant>/`, behind the API's keys (it needs `--http` and `--auth`, and refuses keys bound to a namespace). Pushes may be up to 256 MiB whatever `--max-body-bytes` says.
- **A push log** (`Repository::push_log`): every store records each push it takes, with the pusher as it authenticated them (`key/<id>` on the hub), the ref's old and new commits, and the push filter findings the pusher overrode. It's kept on the reserved ref `_control-pushlog`, which sync and store export leave out.
- **Shallow sync: a store can start syncing from a chosen commit** (`agentstategraph::sync::shallow`, DESIGN.md Plan G t-007). `PushOptions::shallow_from` sends a commit without its parents, so a large store's first push needn't carry its whole past, and `FetchOptions::depth` takes only that many commits along each line from the fetched heads. A store records each commit it holds without its parents as a boundary (`Repository::shallow_commits`), and a store that fetches from a shallow one gets the same boundary. `log`, `log_dag`, GC sweeps and `merge_base` stop at a boundary, and `blame` names the boundary for a value from before it. A plain fetch never deepens a shallow history; `FetchOptions::unshallow` takes the remote's whole history again, and a boundary goes once its parents arrive. A shallow push checks the whole tree it sends with the push filters, since the remote gets all of it.
- **Sync from the MCP server, the HTTP API and the bindings, by a remote's name** (DESIGN.md Plan G t-008). A store keeps its named remotes (`Repository::set_remote`, `remotes`, `remove_remote`): each one's URL and store, and the name of the environment variable holding its API key, so no key is ever stored. The MCP server gains six tools, `agentstategraph_remote_add`, `_remote_list`, `_remote_remove`, `_fetch`, `_push` and `_pull` (83 in all); its pull renumbers colliding task ids in `/plans` before it merges. The HTTP API gains `GET /api/remotes`, `POST /api/sync/fetch`, `/api/sync/push` and `/api/sync/pull` (refused for namespace-bound keys), and `POST /api/admin/remotes` and `/api/admin/remotes/remove`, which take an admin key since a remote points the server at a URL. Reaching a remote takes the MCP server's new `sync-client` feature, which the release binaries and the Docker image turn on; without it those calls answer `sync_unavailable`. The C ABI gains `remote.list`, `remote.add`, `remote.remove`, `sync.fetch`, `sync.push` and `sync.pull`, which Swift wraps, and Python and TypeScript gain `remote_add`/`remoteAdd`, `remotes`, `remote_remove`/`remoteRemove`, `fetch`, `push` and `pull`. Go, .NET and WASM don't have them yet. `agentstategraph_sync_http::named` and `report` are the calls and JSON all of these share.
- **An end-to-end sync suite** (DESIGN.md Plan G t-009) runs stores against an HTTP hub on memory, SQLite and Postgres: concurrent pushes that retry through fetch and merge lose nothing, a taint made on one store holds on another after a pull, reminders and epochs go both ways, secrets and local-only branches never leave, and a tampered bundle is refused whole.
- **Tasks have notes** (`Task::notes`): free text such as a brief, decisions or links, which may span lines. `TaskStore::set_notes(ref, plan, id, Option<&str>)` replaces them at any status, done and abandoned included, and leaves everything else as it is. Each edit is a commit by the store's agent ("Set notes on p/t-002", or "Clear notes on …"). `None` or blank text clears them, and `AddTaskOptions::notes` sets them when a task is added. Notes hold at most `MAX_NOTES_BYTES`, 16 KiB of UTF-8, counted in bytes; longer notes are refused with the new `TaskStoreError::NotesTooLong { len, max }` and the task is left as it was. That's several times a long brief and about 4,000 tokens, and it bounds what a task costs, since every read of a plan's tasks reads each one whole and every edit stores a new copy that history keeps. Tasks stored before the field read with `notes: None`, and a task without notes is stored exactly as before, with no `notes` key. Every binding has it:
  - C ABI: `agentstategraph_taskstore_set_notes(store, ref_name, plan, task_id, notes)`, where NULL or blank clears, and `agentstategraph_taskstore_add_task_with_notes`, which is `add_task_ex` plus `notes`. Both are declared in the Go and Swift headers; `add_task_ex` is unchanged.
  - Python `set_notes(ref, plan, id, notes)` and `add_task(..., notes=)`; TypeScript `setNotes(ref, plan, id, notes)` and a trailing `notes` on `addTask`; WASM `tasksSetNotes` and a trailing `notes` on `tasksAddTaskWithExtensions`.
  - Swift `setNotes(plan:id:notes:ref:)` and `AddTaskOptions(notes:)`, Go `SetNotes(ref, plan, id, notes)` and `AddTaskOptions.Notes`, and .NET `SetNotes(refName, plan, taskId, notes)` and `AddTaskOptions(Notes:)`. Swift, Go and .NET tasks gain `notes`, and their add-task calls go through `add_task_with_notes`.
  - Code that builds a `Task` or an `AddTaskOptions` with a struct literal needs the new field (`..Default::default()` covers `AddTaskOptions`), and a `match` on `TaskStoreError` without a wildcard arm needs one for `NotesTooLong`.
- **`Commit::compute_id`** recomputes a commit's id from its fields, as `CommitBuilder::build` does. Every commit in four real SQLite stores, 1.2 million in all, recomputes to its stored id, and the conformance suite checks that commits read back from memory, SQLite and Postgres do too.

### Changed
- **Opening a repository moves existing taints, reminders and epochs onto the control ref,** once, in one commit. On a large store this takes a moment the first time. The tables stay as they are, and the ref adds little: for CTXone's 364 sealed epochs, whose table holds 118 MB of commit lists, it adds 7.2 MB.
- **Refs starting with `_control` or `remotes/` are reserved.** Writing to one, or creating or deleting one as a branch, fails with `RepoError::ReservedRef` (code `reserved_ref`), and `list_branches` leaves them out. Reading through one still works: a branch can start from `remotes/<remote>/main`, and a merge can take it as its source.

### Fixed
- **A Postgres store can hold U+0000.** Postgres keeps objects and commits as JSONB, which has no U+0000, so storing any value with one in a string or a map key failed with a database error, though SQLite and memory took it. A store holding one, such as a transcript with a NUL in it, couldn't be imported into or synced to a Postgres store. Such a row now keeps its exact JSON beside the JSONB, which holds U+FFFD in its place for the queries that read its structure; everything that reads a value back reads the exact copy, so it hashes to its id. Rows without U+0000, nearly all of them, are unchanged. The search index keeps U+FFFD for U+0000 too.
  - Postgres moves to schema version 7 and is stamped as needing it: a build before 7 would read such a row with U+FFFD in place of U+0000, and hand back content that doesn't match its id.
- **Every binding can close a plan.** Since finishing a plan's last task stopped completing the plan, a plan is completed only by `close_plan` with a summary, which no binding had, so a plan made from any of them could never be completed. Each now has it, and a plan read from any binding includes `summary`, `closed_at` and `closed_by`:
  - C ABI: `agentstategraph_taskstore_close_plan(store, ref_name, name, summary)`, declared in the Swift and Go headers.
  - Python `TaskStore.close_plan(ref, plan, summary)`, TypeScript `closePlan(ref, plan, summary)` and WASM `tasksClosePlan(prefix, agentId, ref, plan, summary)`.
  - Swift `closePlan(_:summary:ref:)`, Go `ClosePlan(ref, name, summary)` and .NET `ClosePlan(refName, name, summary)`.
  - The Python and TypeScript tests had still expected the old completion and are fixed.

## [v1.5.0] — 2026-10-28

A host serving many tenants on one Postgres database can switch on row-level security, so a query that forgot its tenant filter sees nothing of other tenants'. It's off until switched on, per database, so nothing changes for existing users until then. `PostgresStorage::pool` is deprecated in favour of `tenant_pool`.

### Added
- **Postgres row-level security, as a backstop behind every query's tenant filter.** Every table that holds tenants' rows gets a policy that lets a statement see and write only the rows of its connection's tenant, kept in the session setting `asg.tenant`. Every connection the storage checks out sets it first. The policies do nothing until `PostgresStorage::set_row_security(true)` switches them on, per database. `row_security()` reports where it stands, table by table, and whether the connection's role skips it: a superuser or a role with `BYPASSRLS` always does, so a host should connect as a role with neither.
  - Switched on, it's forced, so it binds the tables' owner too. A `pg_dump` run as the owner then fails rather than dump only some rows: dump as a superuser or a role with `BYPASSRLS`.
  - Connecting to an older database adds the policies once (schema version 5). They change nothing until switched on.
  - A host's own tables join with `postgres::add_tenant_policy`, and the switch covers them.
  - The conformance suite runs every case on Postgres a second time with it on, as a role it binds. With it on, a query without a tenant filter counts only its tenant's rows in every table, and a connection with no tenant set sees none.
- **`PostgresStorage::tenant_pool`** gives a host the storage's pool for its tenant: every connection from the `TenantPool` has the tenant set. `TenantPool::for_tenant` gives the same pool for another tenant.

### Changed
- **Each connection the Postgres storage checks out takes one more round trip,** to set its tenant.

### Deprecated
- **`PostgresStorage::pool`.** Its connections don't set a tenant, so one carries whichever tenant used it last, and row-level security can't back up its queries. Use `tenant_pool`.

## [v1.4.2] — 2026-10-24

A host can serve many tenants from one process on one Postgres connection pool, with `PostgresStorage::for_tenant`. Nothing else changes for existing users.

### Added
- **`PostgresStorage::for_tenant` opens another tenant on the same connection pool,** for a host that serves many tenants from one process, such as a multi-tenant CTXone Hub. Every tenant opened this way shares the one pool, so the pool's size caps the connections the process holds however many tenants it opens: 24 busy tenants on a pool of 3 held 3 server connections. Opening a tenant is cheap enough for its first request. It skips schema setup and its lock, since the storage it's called on already did that, and only stores the tenant's `default` namespace if it has none. Each tenant gets its own sweep lock and inherits the host storage's GC grace period. Tenants stay apart as they do across processes: tests open two tenants with the same namespace, ref and indexed-ref names and check that neither sees the other's objects, refs, commits, history, namespaces or search rows, and that a sweep in one leaves the other alone. Row-level security as a backstop comes later.

## [v1.4.1] — 2026-10-20

Ships the Swift package that 1.4.0 should have. Nothing else changes: the Rust crates, Python wheel and npm package are 1.4.0 rebuilt under the new version.

### Fixed
- **The Swift package builds again.** 1.4.0's XCFramework built on GitHub, but its download back to GitLab failed (HTTP 503), so the v1.4.0 tag kept 1.3.2's XCFramework. Its header predates `agentstategraph_taskstore_set_title`, so `TaskStore.swift` doesn't compile from the v1.4.0 package. Swift users should take 1.4.1, which pins an XCFramework built from this release's source.

## [v1.4.0] — 2026-10-20

A task can be revised after it's added: `TaskStore::set_title` changes its title, in Rust and every binding, and `set_blockers` refuses blockers that would form a cycle. `TaskStoreError` gains `TitleRequired` and `BlockerCycle`.

### Added
- **`TaskStore::set_title`** replaces a task's title and leaves its status, proof, blockers and timestamps as they are. The commit records who changed it. A blank title is refused with the new `TaskStoreError::TitleRequired`. Every binding has it: `agentstategraph_taskstore_set_title` in C, `SetTitle` in Go and .NET, `setTitle` in Swift, `set_title` in Python and Node, and `tasksSetTitle` in WASM. With `set_priority` and `set_blockers`, a task can now be revised after it's added.

### Changed
- **`set_blockers` refuses blockers that would form a cycle,** including a task blocking itself, with the new `TaskStoreError::BlockerCycle { cycle }` naming the path (`[t-001, t-002, t-001]`). A cycle left every task in it blocked for good. It also reads the plan once instead of once per blocker. A `match` on `TaskStoreError` without a wildcard arm needs one for the two new variants.

## [v1.3.2] — 2026-10-19

Reads and writes of whole subtrees take a storage call per level instead of one per object, which on Postgres turns thousands of queries into a handful. New `Repository::get_json_many` and `TaskStore::list_plans_with_tasks` let a host read a list without a query per item.

### Changed
- **Reading or writing a subtree takes a storage call per level, not per object.** `get_json`, the capped read, path listing, value search, leaf collection and the diff behind search-index upkeep fetched one object at a time, and `set_json` stored one at a time. That's a round trip per node on Postgres. Reads now load a subtree a level at a time with `batch_get_objects`, and writes store a new tree with one `batch_put_objects`. On a large real store (a CTXone Hub's) on Postgres:
  - reading the memory tree went from 3,382 queries (1.5 s) to 12 (79 ms), faster than SQLite;
  - a CTXone Hub's session list went from 5,435 queries to 247;
  - loading the store took 282 s instead of 40 minutes.

  SQLite gets somewhat faster too, and results are unchanged.
- **`TaskStore::list_plans` reads the plans tree once.** It read the whole tree, then each plan's metadata again, one read per plan; it now takes each plan's metadata from the one read. `list_tasks` reads a plan once instead of checking it exists first. Listing a large workspace's plans went from 17,357 queries (7.6 s) to 343 (0.4 s) on Postgres.

### Added
- **`Repository::get_json_many(ref, paths)`**: several paths of one ref as JSON at once. The ref is resolved once, each level of every path is fetched in one batch, and the subtrees below them are read together, so a remote store answers many paths in about as many round trips as one. A path that doesn't exist reads as `None`. For a host that decorates a list (a title and metadata per session, say) without a read per item.
- **`TaskStore::list_plans_with_tasks`**: every plan with its tasks from one read of the plans tree, for a listing that shows task counts without a read per plan.

## [v1.3.1] — 2026-10-15

A host can keep its own tables beside a Postgres store, on the storage's connection pool. Nothing else changes for existing users.

### Added
- **`PostgresStorage` shares its connection pool with a host.** `pool()` returns the storage's pool (TLS and pool size as configured, every query recorded as a database span), `tenant_id()` its tenant, and `PostgresStorage::run(future)` runs async code on the storage's runtime from any kind of thread, as the storage's own methods do. A host can keep tables of its own in the same database without a second pool or a TLS setup of its own; CTXone keeps its project registry and session statistics this way. The client crates are re-exported as `agentstategraph_storage::{oxtel_sql, tokio_postgres}`.

## [v1.3.0] — 2026-10-13

PostgreSQL storage, a hardened HTTP server, and OpenTelemetry traces, metrics and logs.

- **PostgreSQL** reaches parity with SQLite: history walks and rollups, value search, garbage collection, and TLS behind `postgres-tls`. A backend conformance suite runs the same checks on every backend.
- **The HTTP server is hardened.** Browsers from other origins and other Host names are refused by default. API keys are stored hashed, with their tenant and namespace enforced. Requests have a body limit, a timeout and a concurrency cap. Health is split into liveness and readiness.
- **Observability.** The server records OpenTelemetry traces, metrics and logs through oxtel, and exports them over OTLP when an endpoint is set:
  - errors carry stable codes;
  - each commit links to the trace that made it;
  - `deploy/observability` and the compose `observability` profile give operators a collector, Prometheus alerts and a Grafana dashboard.

**Upgrading from 1.2:**

- **HTTP:**
  - errors now return 4xx statuses with a `code`, and rejections answer `{"error", "code", "trace_id"}`;
  - a page from another origin needs `--cors-origin`;
  - behind a reverse proxy, allow its host name with `--allowed-host`;
  - `/api/health` no longer reads the store, so use `/api/ready` for that.
- **MCP:** tool failures and `commit_spec`'s policy refusals are `isError` results. Their text is unchanged.
- **Postgres:** the schema moves to version 4 on the first connect.
- **Keys file:** it's rewritten with hashes instead of keys (version 2) the first time the server loads it.
- **Rust API.** These can stop code compiling, though this is a minor release:
  - `RepoError` has a new variant, `CommitRefNotAllowed`, so an exhaustive `match` needs an arm for it;
  - in `agentstategraph-mcp`, `TenantManager::multi_tenant` and the multi-tenant routers return a `Result`, `build_router_with` no longer takes a repository, and `AuthContext::key_prefix` is now `key_id`.

  See Changed for the rest.

### Added
- **Stable error codes** (Plan H t-004). `RepoError`, `StorageError`, `TreeError` and `SpecError` each have `code()`, a short snake_case name such as `write_conflict`, `branch_not_found` or `taint_blocked`, for clients to branch on instead of the message.
  - HTTP error responses carry it beside the message: `{"error": ..., "code": ...}`.
  - MCP tool errors start with it: `Error [write_conflict]: ...`. They still start with `Error`.
  - The codes and their statuses are listed in the MCP server guide, under Errors. Spans and metrics take them as `error.type` in later Plan H work.
- **An operator kit for observability** (Plan H t-012). `deploy/observability` holds an OpenTelemetry Collector config, Prometheus alert rules and a Grafana dashboard. The new `observability` profile in `docker-compose.yml` runs them with Jaeger: `ASG_OTLP_ENDPOINT=http://otel-collector:4318 docker compose --profile observability up -d`. The site has an Observability page listing every metric, and a test checks that list against what the server records.
  - The alerts cover: the store not answering, the server not reporting, a high 5xx ratio, slow requests, shed or rejected requests, a saturated Postgres pool, long waits for SQLite's connection, growing history lag, refused garbage collection, and write conflicts.
  - New metrics behind two of them: `asg.store.available`, 1 if the store answered the last sample, and `asg.gc.sweeps`, by `asg.gc.outcome` (`swept` or `refused`).
  - An end-to-end test checks that one HTTP write makes one trace, from the request to each SQL statement, that its log line carries that trace, and that the commit links back to it.
- **Commit events for log backends and SIEMs** (Plan H t-010), off by default. With `ASG_COMMIT_EVENTS=on`, each commit that lands on a ref is logged as an `asg.commit` event, with its id, ref, namespace, agent, intent category and confidence, in the write's trace. It never carries values or the commit's free text. With OTLP it's a log record named `asg.commit`. A program embedding the library turns it on with `agentstategraph::emit_commit_events(true)`.
- **Commits link to the trace that made them** (Plan H t-009). Each commit records its trace and the span that made it, beside the commit and never in it, so commit ids and sync bundles don't depend on telemetry. `log` and `blame`, over HTTP and as MCP tools, show `trace_id` and `span_id`; `Repository::commit_trace` and `Repository::blame_with_trace` read them. The server records them unless `ASG_TRACE_LINKS=off`; a program embedding the library turns them on with `agentstategraph::link_commits_to_traces`. Storage backends gain `set_commit_trace`, `get_commit_trace` and `put_commit_traced`, which stores a commit and its trace in one write (one transaction on SQLite, one statement on Postgres); by default the first two do nothing and the third stores one after the other. If the combined write fails, the commit is stored on its own. SQLite and Postgres keep them in a new `commit_traces` table; the Postgres schema moves to version 4 on the first connect.
- **MCP tool failures are error results** (Plan H t-006). A tool that fails now answers with `isError` set, as MCP asks, so clients and telemetry see the failure: the tool's span and `mcp.server.operation.duration` get `error.type` `tool_error`. Before, every tool answered as a success, with the error only in its text. The text is unchanged.
- **Request ids, trace ids in error bodies, and rejections counted by reason** (Plan H t-005).
  - Every HTTP response carries `x-request-id`: the one the request sent, if it's 1 to 128 visible ASCII characters, or a new UUID. The request's span records it as `http.request.header.x-request-id`.
  - Error bodies carry the request's `trace_id` beside `error` and `code`, and the request's span records the code as `asg.error.code`, so its log line shows it.
  - Requests turned away before a handler ran are counted in `asg.http.rejections` by `asg.rejection.reason`: `rate_limited`, `over_capacity`, `timed_out`, `body_too_large`, `unauthenticated`, `forbidden` or `host_refused`. The reason is recorded on the request's span too.
- **The library records its own work as spans, events and metrics** (Plan H t-007), through the `tracing` and `metrics` facades, so an embedding binary decides where they go. docs/OBSERVABILITY.md lists every name.
  - Spans at `info` for writes (`asg.repo.set`, `asg.repo.delete`, `asg.repo.merge`), the speculation lifecycle, history extraction, garbage collection, the taint check and policy evaluation. A write's span carries the commit it made, which ties a trace to its commit. Reads get spans at `debug` only.
  - A failed operation's span has an error status and `error.type`, the error's stable code. Messages aren't recorded, since they can name state paths.
  - Events when a write rebuilds on a moved ref (`debug`) or gives up (`warn`), when a taint refuses a write, when the server's fail-safe decides because no policy matched, and when an external evaluator fails.
  - Metrics: `asg.commit.duration`, `asg.ref.cas_retries`, `asg.policy.decisions` and `asg.policy.evaluator.errors`.
- **External policy evaluators have a time limit.** Rego and Cedar processes are killed after 10 seconds, or the limit set with `RegoEvaluator::with_timeout` or `CedarEvaluator::with_timeout`, and the evaluation fails with `TimedOut`. Before, a hung evaluator held the write waiting on it indefinitely. `agentstategraph_policy::external::wait_with_timeout` does this for any runner that starts a process.
- **`ExternalError::code()`, `PolicyError::code()` and `Decision::kind()`** give stable names for telemetry and clients.
- **The storage backends record every statement as telemetry, through oxtel-sql 0.3** (Plan H t-008, first part). Each statement adds to `db.client.operation.duration`. With `ASG_SQL_SPANS=on`, each is also a client span named by its query summary (`SELECT objects`, `INSERT refs`), with `db.system.name` and the statement's text with every literal replaced by `?`. The spans are off by default: a span per statement cost a small read more than anything else telemetry does (Plan H t-011).
  - On Postgres, spans also carry the database and server, a failed statement's SQLSTATE as `error.type`, and the rows a query returned; `BEGIN`, `COMMIT` and `ROLLBACK` are spans too.
  - The Postgres pool records `db.client.connection.*`: connections in use and idle, callers waiting, wait and use times, and timeouts. These are still in development in the conventions.
  - See `docs/OBSERVABILITY.md`. The telemetry crates move to oxtel 0.3.1, which also records no span data when nothing exports spans.
- **SQLite's connection and the store's size, as metrics** (Plan H t-008, second part).
  - SQLite's single connection is recorded as a pool of one named `sqlite`: time waiting for it (`db.client.connection.wait_time`), time holding it (`use_time`) and callers waiting (`pending_requests`).
  - Store gauges, sampled every 60 seconds while a metrics pipeline exists (`ASG_STORE_GAUGES_INTERVAL`, `0` turns them off): `asg.store.objects`, `asg.store.commits`, `asg.store.size` (SQLite), and `asg.history.undistilled_commits`, the history extractor's lag. A sample took 13 to 220 ms on a 3.2 GB store.
  - The last garbage collection the server ran: `asg.gc.last_sweep.time`, `asg.gc.last_sweep.objects_deleted` and `asg.gc.last_vacuum.bytes_reclaimed`.
  - Storage backends gain `store_totals`, a cheap count of objects and commits and the store's size, and `Repository` gains `store_totals` and `undistilled_commits`.
- **A backend conformance suite now runs the same checks on the in-memory, SQLite and Postgres backends.**
  - What it covers:
    - `agentstategraph-storage/tests/conformance.rs` holds the storage contract: objects, commits and DAG walks, refs and namespaces, compare-and-swap races, epochs, sessions, taints and reminders.
    - `agentstategraph/tests/backend_conformance.rs` runs repository scenarios. These include the v1.2.5 lost-update case, with separate repositories writing concurrently.
  - Where it runs: CI now provides a Postgres service on GitHub Actions and GitLab. Locally, `scripts/test-postgres.sh` starts a throwaway Postgres, in Docker or from a local `initdb`.
  - Known failures: each case a backend fails today is listed with the DESIGN.md Plan D task that will fix it, and the suite fails once a listed case starts passing. None are listed now.
- **`PostgresStorage::connect_tenant_blocking`** connects from synchronous code, with or without an async runtime.
- **TLS for Postgres connections, behind the opt-in `postgres-tls` feature.** Release binaries and the Docker image are built with it. Set it in the connection string, as with libpq: `?sslmode=verify-full&sslrootcert=/path/ca.pem`.
  - **TLS is always verified.** The server certificate must chain to Mozilla's roots or to a certificate in `sslrootcert` (or `PGSSLROOTCERT`), and must match the host name. `require`, `verify-ca` and `verify-full` all mean verified TLS; there is no unverified mode.
  - **`sslrootcert` is for providers with their own CA,** such as RDS or Cloud SQL.
  - **`prefer` uses TLS when the server offers it,** and still verifies it.
  - **No `sslmode` stays plaintext, as before.** Use `require` or `verify-full` for any host that isn't local.
  - **A build without the feature refuses a TLS request** with an error that names the feature, rather than connecting in plaintext.
  - **`scripts/test-postgres.sh --tls`** tests against a local server that refuses plaintext, with a certificate from a throwaway CA. GitHub CI runs it.
- **Postgres connection errors now include their cause.** A failed connection used to report only "error performing TLS handshake" (or a similar top-level message). It now carries the reason, such as an untrusted issuer, a host name mismatch, or a refused login.
- **History walks, history rollups and value search on Postgres, as on SQLite.**
  - `list_commits` and `list_commits_dag` (`log` and `log_dag`) are each one recursive query. Before, a walk made one round trip per commit. Walking 200,000 commits takes about a second.
  - The project-history tables and their extractor, so `extract_history`, the history report, and the GC check that history has been extracted all work on Postgres. With several writers, a commit can become visible after a later one. The extractor reads commits in transaction order, and only from transactions older than any still running, so a commit that commits late is never skipped.
  - The leaf-value search index. Substring search uses a `pg_trgm` trigram index when the extension can be installed; it is a trusted extension, so a role with `CREATE` on the database can install it. Without it, search scans the ref's rows.
  - Requires PostgreSQL 13 or later. The schema moves to version 2 on the first connect. That builds an index on `commits`, which holds up commit writes on a large store while it runs.
- **`ObjectStore::leaf_index_tracks_roots`, `leaf_index_root`, `leaf_index_build_at` and `leaf_index_advance`** let a backend record which tree each search-index set reflects (see Fixed). Each has a default, so other backends are unaffected.
- **Garbage collection on Postgres.** The sweep, the dry run, the reachability report, speculation pins and the store shape all work there now.
  - A sweep marks everything reachable from its keep-set, the current ref tips and open speculations. It then deletes the tenant's other objects, in batches. It touches only that tenant's objects, and a tenant runs one sweep at a time.
  - Writers never wait for a sweep. Instead, a sweep spares objects written within a grace period (10 minutes by default; `PostgresStorage::with_gc_grace`) and anything written since it started. Storing an object again refreshes its write time. Together these keep a write that is in flight safe: every write stores its tree before it commits it.
  - Every statement in a sweep is short, so a sweep doesn't hold up history extraction for other tenants.
  - The store shape reports the bytes the tenant's rows take in each table. `gc_vacuum` does nothing on Postgres; autovacuum reclaims the space.
  - Schema version 3 adds a write time to `objects` and a table for speculation pins. Existing objects count as written long ago, so a sweep can take them as soon as nothing reaches them.
- **`agentstategraph-mcp healthcheck`** exits 0 if the HTTP server on this machine answers `/api/health`, and 1 otherwise. It reads the same `--port`/`ASG_PORT` and `--bind`/`ASG_BIND` settings as the server, so a container health check needs neither curl nor the server's arguments.
- **Request limits.**
  - Bodies over `--max-body-bytes` (default 4 MiB) get `413`.
  - A request still running after `--request-timeout-secs` (default 30, `0` for none) gets `503`, though a write may still complete after that.
  - Past `--max-concurrent-requests` (default 256), requests get `503` with `Retry-After: 1` at once rather than queueing. `/api/health` is never turned away.
  - Each has an environment variable: `ASG_MAX_BODY_BYTES`, `ASG_REQUEST_TIMEOUT_SECS` and `ASG_MAX_CONCURRENT_REQUESTS`.
- **Logs, traces and metrics, named by OpenTelemetry**, through [oxtel](https://github.com/agentstatelabs/oxtel); [docs/OBSERVABILITY.md](docs/OBSERVABILITY.md) is the contract. Before, no log subscriber was installed and every warning was dropped.
  - Logs go to stderr. Set the level with `ASG_LOG` (or `RUST_LOG`); the default is `info` for HTTP and `warn` for MCP stdio. `ASG_LOG_FORMAT` is `auto` (text on a terminal, one flat JSON object per line otherwise), `text`, `json` or `ecs`.
  - Each HTTP request gets a span named `{method} {route}`, continuing the caller's W3C trace, and a `request` log line with `http.request.method`, `url.path` (no query), `http.route` (the route template), `http.response.status_code`, `http.server.request.duration` (seconds), `trace_id`, and `asg.api_key.id`, the API key's id, never the key. Requests the Host check refuses are logged too.
  - Each MCP request over stdio gets a span named like `tools/call commit_spec`, continuing the client's trace from `params._meta`, and `mcp.server.operation.duration`. Tool arguments and results are never recorded.
  - The opt-in `otlp` feature sends traces, metrics and logs over OTLP once `OTEL_EXPORTER_OTLP_ENDPOINT` is set. A default build has no network client.
  - On SIGINT or SIGTERM, the HTTP server finishes the requests in flight and exits, so pending telemetry is sent.
- **`/api/ready`** checks that the store answers, within 3 seconds, and returns `503` if it doesn't. The reason goes to the log, not the response.
- **`--metrics`** (or `ASG_METRICS=1`) serves `/metrics` as OpenMetrics or Prometheus text, named as OpenTelemetry's metrics are for Prometheus. `http_server_request_duration_seconds` is a histogram by `http_request_method`, `url_scheme`, `network_protocol_version`, `http_route`, `http_response_status_code` and, for 5xx, `error_type`; its `_count` is the request count. `http_server_active_requests` counts requests in progress, and `target_info` carries the version. Requests the Host check refuses are counted. With `--auth`, it needs an admin key.
- **`agentstategraph-mcp healthcheck`** exits 0 if the HTTP server on this machine answers `/api/ready` (it is serving and its store answers), and 1 otherwise. It reads the same `--port`/`ASG_PORT` and `--bind`/`ASG_BIND` settings as the server, so a container health check needs neither curl nor the server's arguments.
- **`ASG_PORT`** sets the HTTP port when `--port` isn't given.

### Changed
- **Release binaries and the Docker image include OTLP export** (the `otlp` feature). As before, they send nothing until `OTEL_EXPORTER_OTLP_ENDPOINT` is set. A build from source still leaves it out unless asked.
- **`agentstategraph_commit_spec` answers a policy refusal as an error result.** When policy or the fail-safe refuses a promotion, the Decision JSON comes back with `isError` set. Clients that read the JSON still can; clients that only check `isError` now see that nothing was promoted.
- **Rejections answer like other errors.** The rate limit, request limits, authentication and Host check used to answer with their own bodies: plain text from the rate limit, the body limit and the Host check, and `{"error": ...}` without a code from the others. They now answer `{"error", "code", "trace_id"}`, with the reason as the code. Statuses and `Retry-After` are unchanged.
- **HTTP errors get the status their code calls for**, where before everything but a reserved path and a namespace-bound key's commit reference was a `500`. A missing branch, ref, commit or path is now `404`; a write conflict, merge conflict or existing branch `409`; an invalid request `400`; a taint or policy refusal `403`; too many speculations `429`. Server failures stay `500`. Clients that treated any failure as a `500` should check the status or the new `code`.
- **The HTTP server now lets only pages served from localhost call it from a browser.** Before, it allowed any origin, so any website the user visited could read and write a local store through it. Pages from `localhost`, `*.localhost`, `127.0.0.0/8` or `[::1]` (any port) are allowed by default. Allow other origins with `--cors-origin <ORIGIN>` (repeatable) or `ASG_CORS_ORIGINS` (comma-separated); `*` allows any origin, and the server warns if that is set without `--auth`.
- **Bound to loopback (the default), the HTTP server only answers requests addressed to a loopback name.** A website that points a domain it controls at 127.0.0.1 (DNS rebinding) now gets `403`. Behind a reverse proxy on the same machine that forwards its own host name, allow that name with `--allowed-host <HOST>` (repeatable) or `ASG_ALLOWED_HOSTS`; `*` turns the check off. Bound to another address, the server answers any host name unless some are listed.
- **The router constructors in `agentstategraph_mcp::http` no longer add CORS headers.** Apply the policy with `http::with_origin_policy(router, &OriginPolicy::for_bind(..))`, as the binary now does. That covers the ASD proxy routes too.
- **API keys are stored as SHA-256 hashes, never as keys.** The keys file (`--keys-file`) used to hold every raw key. Now it holds each key's hash, an id and a short preview (file version 2). The raw key is shown once, when the key is created or rotated. A version 1 file is rewritten with hashes the first time the server loads it; if it can't be rewritten (a read-only mount), the server starts and warns.
- **Admin revoke and rotate take a key id or the full key, not a prefix.** Pass `key_id` (from `GET /api/admin/keys`) or `key`. A request with `key_prefix` gets `400`, because a prefix could match several keys and the first match was taken. Created and rotated keys' responses include `id`. The listing shows `id`, `is_admin` and `namespace_id`.
- **Rust API:** `TenantManager::multi_tenant` and `http::router_multi_tenant*` return a `Result`, since loading the keys file can fail. Registering, creating, revoking and rotating keys return a `Result`, since saving can fail. `revoke_key` and `rotate_key` take an id, and `ApiKey` has an `id` field.
- **Rust API:** `http::build_router_with(repo, tenant_mgr, rpm, extra)` serves extra routes behind the API's auth and rate limit. Pass it `asd_proxy_router(..)` instead of merging the proxy onto a finished router.
- **The README's `docker run` and the compose file publish the port on `127.0.0.1`,** so only the host machine can reach the server. Anything that can reach the port can read and write the store. The README shows how to serve other machines with `--auth`.
- **An API key's tenant is enforced.** A non-admin key for a tenant other than the one this server serves (`--tenant`, default `default`) gets `403`, and the message says which tenant it is for. Before, a key's tenant was stored and ignored, so a key for any tenant could read and write this server's store. Admin keys serve the whole process. On SQLite, where the tenant is only a label, start the server with `--tenant <name>` to keep using keys made under that name. Keys created through the admin API now default `tenant_id` to the server's tenant.
- **A key bound to a namespace works only in that namespace.** Before, `namespace_id` was stored and never read. Requests with such a key now read and write that namespace only. Refs must be branch names: commit ids and prefixes resolve across all namespaces, so they get `403`. Store-wide endpoints (`/api/gc/*`, `/api/history`) also refuse the key. Admins can create one with `namespace_id` in `POST /api/admin/keys`.
- **With `--auth`, the rate limit applies per API key.** It used to apply per client IP only, so behind a load balancer every client shared one limit. Requests without a valid key still count against their IP, so made-up keys don't get extra allowance. Idle entries are pruned every minute, so the limiter's table doesn't grow with every new client IP.
- **HTTP handlers run their storage calls on tokio's blocking pool.** Before, a few slow storage calls (a locked SQLite file, a slow database) took every async worker, and the server stopped answering anything, health checks included. The request timeout couldn't fire on them either.
- **MCP `commit_spec` refuses a flagged change no policy covers, by default.** A change carrying tokens (`destructive`, `large`, `schema-change`, `ref-rewrite`, `reindex`, `migration`) that no policy's triggers match now follows the server's fail-safe. Under `deny`, the default, it isn't promoted, and the response names the tokens. Before, `commit_spec` promoted it, though the `policy_evaluate` tools reported the same result as a deny. To let such changes through, ratify a policy that triggers on the token and allows `promote_speculation`, or start the server with `--policy-fail-safe allow` (env `ASG_POLICY_FAIL_SAFE`), a new flag. A change with no tokens is promoted as before: policies match changes by token, so none could match it. An unknown `--policy-fail-safe` value stops the server.
- **`/api/health` is now a liveness check.** It no longer reads the store, and no longer reports `branches`. With auth on, it used to build a throwaway in-memory store on every call. `agentstategraph-mcp healthcheck` (and so the compose health check) now uses `/api/ready`.
- **`AuthContext::key_prefix` is now `key_id`.** Warnings used to log the first 8 characters of the raw key; they log the key's id instead.
- **Rust API:** `http::with_request_bounds(app, &RequestBounds)`, `http::build_rate_limit_layer(rpm, tenant_mgr)` (keyed by `KeyOrPeerIp`) and `TenantManager::live_key_id`. The router builders now limit by key. `build_governor_layer` (per IP) remains.
- **Rust API:** `http::with_server_layers(app, tenant_mgr, &bounds, &policy, meters)` puts the server's layers around a router in the order that matters, serving `/metrics` from `meters`, an `oxtel` meter provider, when given. The pieces are `http::with_metrics_endpoint(app, tenant_mgr, meters)`, which goes inside the origin policy so the policy covers `/metrics`, and `http::with_observability(app)`, which goes outside it so refused requests are logged and counted. `cmd_serve_with(args, meters)` runs the server with the process's telemetry. `TenantManager::default_repo` is new.
- **Rust API:**
  - `Repository::with_branch_refs_only` and `RepoError::CommitRefNotAllowed`.
  - `TenantManager::multi_tenant_for(repo, keys_file, tenant)` and `CreateKeyOptions::namespace_id`.
  - `http::build_router_with(tenant_mgr, rpm, extra)` no longer takes a repository. HTTP handlers use the repository the auth middleware gives each request's key.

### Fixed
- **MCP speculations made in another namespace couldn't be used.** `agentstategraph_speculate` with a `namespace` created the speculation on a temporary copy of the repository. The copy was dropped when the call ended, so `spec_modify`, `compare`, `commit_spec` and `discard` all reported the speculation not found. The server now keeps that copy until the speculation is committed or discarded, and each tool finds the speculation where it lives. A committed speculation lands in its own namespace, and one `compare` call can cover speculations from different namespaces.
- **MCP reminders didn't survive a restart.** The MCP server kept them in memory. They're now saved in the store (SQLite or Postgres), like everything else.
- **The Docker quick start couldn't be reached, and its health check always failed.** The image's server listened on 127.0.0.1 inside the container, so a published port reached nothing. The compose health check called curl, which the image doesn't include. The image now sets `ASG_BIND=0.0.0.0` and `ASG_PORT=3001` as environment variables, so they survive a CMD override such as the README's `--http`. The compose file checks health with `agentstategraph-mcp healthcheck`.
- **The ASD proxy (`--asd-url`, `providers` feature) skipped auth and rate limiting.** It was added to the server after both, so even with `--auth`, anyone who could reach the server could read ASD through it. It now needs a key like the rest of the API, and counts against the rate limit. It also refuses paths with `.` or `..` segments (plain or percent-encoded) or backslashes, which reached ASD endpoints outside `/api/v1`. It never forwarded the caller's key, and still doesn't.
- **A keys file that couldn't be parsed was ignored, and could then be overwritten.** With `--initial-admin-key`, the server rewrote it holding only the bootstrap key, and every other key was lost. A keys file that can't be read now stops the server with an error, and the file is left as it was.
- **The keys file was written in place, readable by other users, and its write errors were ignored.** It is now written to a temp file created owner-only (`0600`), flushed and renamed over the old one. A change that can't be saved fails the admin request (`500`) and doesn't happen. Before, it took effect in memory only, so a revoked key came back after a restart.
- **A GC sweep on SQLite could delete a write that was in flight.** Every write stores its new tree, then its commit, then moves the branch. A sweep that took its lock after the first step deleted the tree; the write then committed, and the branch pointed at a tree with objects missing.
  - A sweep now spares objects written within a grace period: 10 minutes by default, set with `SqliteStorage::with_gc_grace`. Storing an object again refreshes its write time once it is over a minute old, so a write whose tree reuses an old unreachable object is covered too. Postgres works the same way (`DEFAULT_GC_GRACE` and `GC_FRESHEN_AFTER` are shared).
  - Objects already in a store count as written long ago, so a sweep reclaims them as before. Garbage written after upgrading waits out the grace period before a sweep takes it. The reachability report and dry run still count every unreachable object.
- **Search could go on returning a value that had been overwritten.** When writers raced on one branch, their search-index updates could apply out of order, and the index kept the older value until that path was written again. A 4-writer test showed it about once in 200 runs on SQLite. Each index now records the tree it reflects, and an update applies only to the tree it was computed from. A search first brings the index up to the branch's current tree; if it can't, it walks the tree instead. A SQLite index built by an earlier version is rebuilt on its next search.
- **SQLite search for a one- or two-character query treated `%` and `_` as wildcards.** They now match themselves, as they already did in longer queries.
- **Racing writers can no longer both "win" on sessions, reminders or commit links.**
  - Ending a session is one conditional update on Postgres and SQLite. Before, several processes could end the same session at once.
  - Reminder `update_if_unchanged` now does its compare and write as one step on Postgres (one transaction with the row locked) and in the in-memory backend. In a 6-way race from one snapshot, Postgres let all 6 win and memory 3; now exactly 1 wins.
  - Linking a commit to an epoch or session runs in one transaction on Postgres and SQLite, and under the store's lock in memory. A commit can no longer join an epoch or session while it's being sealed or ended.
- **Multi-step Postgres writes are atomic.**
  - `delete_namespace` deletes the refs and the namespace together.
  - `batch_put_objects` writes the whole batch in one transaction, using one multi-row insert per 1,000 objects instead of a round trip per object. Merges rely on this.
  - `batch_get_objects` reads a batch in one query.
- **Postgres schema setup no longer takes table locks on every connect.**
  - The database records its schema version, and the setup only runs when that version is behind this build's.
  - Before, every connect re-ran `ALTER TABLE … IF NOT EXISTS`, which takes an exclusive table lock even when it changes nothing. A process starting up could deadlock with writers holding locks on several tables.
  - An existing database is upgraded once on its first connect. A deadlock victim during an upgrade retries.
- **The in-memory backend listed a commit twice in an epoch** (and in a session) when it was linked twice. One epoch and one session per commit now, as in the SQL backends.
- **Epoch and session commit counts are a running count.** They used to be recounted with `COUNT(*)` on every commit, a cost that grew with the epoch; sealing still writes the exact count.
- **The server binary crashed at startup with `--storage postgres`, in both HTTP and MCP modes** ("there is no reactor running"). It connected on a throwaway runtime, dropped that runtime, and then ran `init()` with no runtime at all. The binary has never worked with Postgres; it does now, and a new test starts the real binary each way and writes and reads through it.
- **`PostgresStorage` works from any calling thread.**
  - Before, it worked only inside a multi-threaded tokio runtime. With no runtime, `Handle::current()` panicked. On a single-threaded runtime, which is what MCP stdio servers use, `block_in_place` panicked.
  - A connection opened during setup belonged to the caller's runtime. If that runtime ended, the connection stayed in the pool with nothing driving it.
  - Every connection is now driven by one runtime the storage owns, and the sync API waits the right way for each kind of caller.
- **Processes starting at once against one Postgres no longer deadlock.** Every connect runs the schema setup. Two at once could deadlock, and one process then failed to start. Setup is now one transaction behind a database-wide advisory lock, so concurrent startups take turns. This matters for running several servers or hub instances against a shared database.
- **Epochs work on Postgres.** Before this, every `create_epoch` on Postgres failed with "error serializing parameter 10", because the commit count was bound as a 64-bit integer into an `INTEGER` column. Postgres epochs had never worked.
  - **Seal enforcement now applies on Postgres.** Postgres also dropped each epoch's namespace, scope and seal digest. Those are now stored and read back. A sealed epoch's namespace binding was inert there; now, as on SQLite, it refuses changes that would discard sealed history in its own namespace and leaves other namespaces alone.
  - **`get_epoch` returns the epoch's commits.** It ordered them by a `created_at` column that `commits` doesn't have; it now uses the commit timestamp.
  - **Concurrent seals can't overwrite each other, on Postgres or SQLite.** Sealing is now a single conditional update. On SQLite, separate processes racing to seal one epoch all "succeeded": in a 6-way race, all 6 won, each overwriting the previous seal's commits and digest. Exactly one seal now wins, and the rest get `EpochAlreadySealed`.
  - **The in-memory backend keeps an epoch's seal digest.** It used to drop it when sealing.
  - **Existing Postgres databases need nothing.** The three columns are added in place on connect, and no epoch rows could exist there before this fix.

## [v1.2.8] — 2026-10-09

### Changed
- **The library crates are packaged for crates.io.** Each of the 15 crates under `crates/` now ships the MIT and Apache-2.0 license texts and a README, links its own docs.rs page, and carries keywords and a category. docs.rs builds `agentstategraph-storage`, `agentstategraph-mcp` and `agentstategraph-ffi` with all features, so the Postgres backend and the external evaluators are documented. `agentstategraph-napi` and `agentstategraph-python` are `publish = false`; they ship to npm and PyPI. RELEASE.md describes publishing from the tag.
- The `agentstategraph-policy-wasm` and `agentstategraph-policy-cedar` descriptions no longer call them stubs.

### Fixed
- **The `agentstategraph-policy` and `agentstategraph-taint` READMEs gave the license as BSL-1.1.** Both crates are MIT OR Apache-2.0, like the rest of the workspace.
- `Cargo.lock` pinned `chacha20` 0.10.0, which has been yanked; it now pins 0.10.2.

### Documentation
- **The docs no longer call namespaces an isolation boundary.** A namespace is a separate set of branches. Namespaces share the store's commits, a commit id reaches across them, and MCP tools work in any namespace. The Namespaces guide now says what a namespace doesn't separate, and how to confine a client to one: an API key bound to the namespace. It also covers tenants. The `namespaces` example shows a commit id reaching across, and a branch-refs-only repository refusing it.
- **Cross-namespace merge is documented as always refused**, which it is. The docs described it as allowed by policy, and the MCP tool's description said so too; the policy check isn't built yet.
- **Policy is documented as advisory.** The docs said policy was enforced at commit time. Evaluating it returns a decision for the caller to act on. The built-in gate is MCP `commit_spec`.
- **The license is stated correctly everywhere.** The site's badge, footer and "Why BSL 1.1?" section, and the launch blog post, still described AgentStateGraph as BSL 1.1 (v1.2.8 fixed the policy and taint crate READMEs). It is MIT OR Apache-2.0, and that grant covers the earlier BSL releases too.
- **The four GC and history MCP tools are documented**, and tool counts are corrected to 77. Binding counts include Swift, and `TAINT_GUIDE.md` no longer says Postgres stores no taints.

## [v1.2.7] — 2026-10-02

### Fixed
- **Two processes initializing one store could each create `main`, and the later one discarded everything written on the earlier.** `init()` checked for `main` and then set it unconditionally, so an initializer that lost the race replaced `main` — and every commit another process had already made on it, all of which had returned `Ok`. `main` is now created only if absent (`RefStore::create_ref`), so every initializer ends up on the same `main`. Reproduced with eight connections initializing one SQLite store at once: writes were lost on every run before, none after.
- **Concurrent `branch()` calls creating one name all succeeded, and all but the last were silently repointed.** Branch creation checked and then set; it now creates only if absent, so exactly one creator gets `Ok` and the rest get `BranchAlreadyExists`.
- **`delete_branch("main")` stranded the namespace.** With `main` gone, the next `init()` created an empty `main`, after which a GC sweep deleted everything the old one reached. Deleting `main` is now refused (`InvalidOperation`), as CTXone's HTTP API already did. New `delete_branch_if(name, expected_head)` deletes a branch only if it still points where the caller looked, so a commit landing in between is not orphaned for GC to sweep.
- **Writing a path below an existing value replaced that value.** With `/config/timeout = 30`, a write to `/config/timeout/unit` turned `timeout` into `{"unit": …}` and returned `Ok`; the `30` was gone. A key containing `/` used in a path did the same. Only a `null` may now be replaced by a subtree this way; any other value fails with a type mismatch.
- **Integers above `i64::MAX` were stored as floats.** A u64 id or hash came back as a different number. They are now stored exactly, as the new `Atom::UInt`; every integer that fits `i64` is still `Int`, so existing objects keep their ids. An older AgentStateGraph reading a `UInt` fails loudly rather than misreading it. The MCP server, the WASM binding and the Python and TypeScript bindings converted numbers by hand with the same fallback, and now use `Object::from_json_number`.
- **The WASM binding persisted nothing.** The repository and the load/drain bridge each had their own `IndexedDbStorage`, so data loaded at startup never reached the repository and its writes never reached `drainPending*`. They now share one. Two more losses this exposed are fixed with it: the empty `main` that `init()` queues before the page loads no longer overwrites the persisted `main` on the first flush (a loaded ref supersedes a queued write for the same ref), and refs are persisted with their namespace, so another namespace's `main` cannot replace the default one on reload. Default-namespace refs keep their bare names, so existing IndexedDB data loads as before.
- **Speculation writes stored objects and arrays as strings of their JSON.** MCP `spec_modify` and the WASM, Python and TypeScript `spec_set` converted values by hand; they now store JSON as JSON.

### Added
- **`RefStore::create_ref` and `RefStore::cas_delete_ref`** — create a ref only if absent, delete one only if it still points to an expected commit. Atomic in the SQLite, Postgres, in-memory and IndexedDB backends; the default implementations check and then act, so other implementations keep compiling.
- **`Repository::delete_branch_if(name, expected_head)`** and **`Repository::from_shared(Arc<dyn Storage>)`**, for a caller that keeps its own handle to the storage.
- **`Object::uint` and `Object::from_json_number`**, and `UInt` variants of `Atom`, `DiffValue` and `ConflictValue`.
- **WASM `drainDeletedRefs()`**, so a deleted branch does not come back on the next load.

## [v1.2.6] — 2026-10-01

### Fixed
- **Concurrent updates to the same task, policy, or reminder silently reverted one another.** Every task transition (`start`, `complete`, `abandon`, `assign`, `unassign`, `set_priority`, `set_blockers`), every policy write (`propose`, `ratify`, `set_signature`), and every reminder lifecycle method read the whole record, changed a field or two, and wrote the whole record back. v1.2.5 made the *ref move* a compare-and-swap, but the *value* written was still the earlier read — so a `complete_task` racing an `assign_task` kept only one of them while both returned `Ok`. Measured before this fix: 40 of 40 tasks lost an update; 29–30 of 30 policies lost either the ratification or the signature; two concurrent `supersede`s both claimed the same version. Each write now snapshots the head (or, for reminders, the stored row), reads, applies its change, and lands only if nothing moved in between, re-reading and re-applying otherwise — which also re-validates the transition against fresh state. A write that keeps losing gives up with a write-conflict error rather than overwriting. `remind_me` no longer writes back a promotion over a reminder that was cancelled or snoozed after it was listed. Tests: `concurrent_complete_and_assign_both_survive`, `concurrent_ratify_and_sign_both_survive`, `concurrent_supersedes_each_get_their_own_version`, and `a_write_between_read_and_write_is_not_reverted` (deterministic interleaving) all fail against v1.2.5.
- **A GC sweep rolled back writes that other threads had already been told succeeded.** The sweep's write lock was a transaction on the store's one shared connection; once taken, every other thread's statements ran *inside* it, and the sweep's refusal path (any undistilled commit — including the concurrent write itself) or any error rolled them back. That reached the HTTP server and multi-threaded FFI callers sharing a `Repository`. The lock now lives on a dedicated connection, so a concurrent write waits for it like a write from another process and, if the sweep outlasts the busy timeout, fails loudly instead of vanishing. Dropping that connection also rolls back cleanly when a `COMMIT` fails, where the shared connection used to be left inside an open transaction.
- **A GC sweep deleted state that live work still needed, and the next commit or merge then lost data with `Ok`.** The keep-set was ref tips, recent commits, checkpoints, milestones, and the *active namespace's* sealed epochs. Missing from it:
  - **An open speculation's objects.** `spec_set` writes them straight into the store, unreferenced until commit. After a sweep, `commit_speculation` either published a broken tree or — merging onto a moved head — read the swept root as absent, fast-forwarded to the head, and silently dropped the speculation's writes. Open speculations now pin their base and working roots in a `gc_pending_roots` table, so a sweep in **any** process sharing the store keeps them; pins are refreshed on every change, removed on commit or discard, and expire after 24 hours if their process died.
  - **Branch fork points.** Once a branch's fork point aged out, `merge` could not read the merge base and moved the target ref to the source — orphaning everything the target did since the fork. The fork point of every branch with its namespace's `main` is now kept.
  - **Other namespaces' sealed epochs.** The sweep covers the whole store but kept only the sweeping repository's namespace's seals, so a sweep from one workspace deleted another's sealed history. Every namespace's sealed and archived epochs are now kept.
- **A merge that could not read its base or a side guessed instead of failing.** `three_way_merge_collect` treats an unresolvable root as a fast-forward to the other side and an unresolvable child as "keep ours", and `StorageResolver` turned read errors into "absent" too — so a swept object or a transient read error became a silent rollback. `merge` and `commit_speculation` now use the new `try_three_way_merge_collect`, which fails with `IntegrityViolation` naming the missing object.
- **Committing a speculation could publish a ref whose tree was missing objects.** With nothing moved since the fork, `commit_speculation` landed the speculation's root unchecked; if a GC sweep had removed objects it wrote, the ref pointed at a broken tree. It now verifies every object the speculation added (cost proportional to the change, not the store) and fails with `IntegrityViolation` instead.

### Added
- **`Repository::commit_speculation_cas(handle, expected_head, options)`** — commit a speculation as-is only if the ref is still at `expected_head` and the speculation forked from it; otherwise `WriteConflict`. The multi-path counterpart of `set_json_cas`, for read-modify-writes whose result spans several paths (policy `supersede` uses it). `commit_speculation` merges onto a moved head with the speculation winning conflicting leaves, which reverts a concurrent change to anything the caller read and wrote back.
- **`merge::try_three_way_merge_collect`**, which returns the id of any object the merge needed and could not resolve instead of guessing. `three_way_merge_collect` keeps its lenient behaviour for existing callers.
- **`CommitStore::gc_pin_root` / `gc_unpin_root` / `gc_pinned_roots`**, the durable GC roots behind speculation pinning (no-ops on backends without GC).
- **`ReminderStore::update_if_unchanged(expected, new)`** and `same_reminder`. The SQLite and in-memory stores implement it atomically; the default falls back to a non-atomic get-compare-update for other implementors.

## [v1.2.5] — 2026-09-29

### Fixed
- **A three-way merge dropped one side's subtree when both sides created the same new map.** `merge_maps` treated a key absent from the base but added on both sides with different values as a conflict and kept `ours`, even when both values were maps — so two branches that each wrote the first entry under a new `/asd/v1/...` (or `/plans/...`) could not merge without losing everything the other side put there. Both maps are now merged against an empty base, so only a genuinely clashing leaf conflicts. `merge` surfaced this as a conflict error; a caller that accepts the partial merge (as `commit_speculation` now does, below) would have lost the data silently.

- **Concurrent writers lost each other's commits, silently.** Every read-modify-write of a ref — `set`, `set_json`, `delete`, `merge`, `commit_speculation` and the taint intent commits — read the head, built a commit on it, and then moved the ref unconditionally. A commit another writer landed in between was discarded, and that writer had already been told `Ok`. `SqliteStorage` is shared by several processes in practice (AgentStateDeveloper's MCP server, CLI, and git-hook re-indexes all write one file), and one AgentStateDeveloper store lost 1,684 of 12,085 ledger entries this way; four `Repository` instances each writing 20 values now reproduce it (55 of 80 lost before this fix, 0 after — `tests/ref_cas_lost_updates.rs`).

  Every one of those paths now lands its commit by compare-and-swap (`cas_ref`) on the head it built on, and rebuilds on the new head when another writer got there first — a loop bounded at 256 attempts, after which it returns `RepoError::WriteConflict`. Each failed swap means another writer's commit landed, so the store as a whole always progresses. A ref-spec that is not a stored branch (a bare commit hash) has nothing to swap against and keeps the old unconditional move. `set_json_cas` keeps its contract and now also maintains the leaf index, which it previously skipped.

- **`commit_speculation` reverted everything written to the base ref while the speculation was open.** It committed the speculation's root as-is on top of the current head, so any write that landed after `speculate()` — for AgentStateDeveloper, every ledger entry written during an `asd index` pass — was undone. It now three-way merges the speculation onto the current head, using the root it forked from as the base: the speculation still wins any leaf both sides changed, as before, and everything else the head gained is kept. The `/_meta` reserved-path gate now judges what the speculation itself changed rather than its difference from a head other writers may have moved, so a concurrent `Migrate` commit no longer gets a speculation rejected.

- **Every ref move walked the whole commit DAG, even on a store with no epochs.** `check_epoch_seal_violations` computed the set of commits reachable from the new target before looking at whether any sealed epoch existed to check against. On an AgentStateDeveloper store with ~1.07M commits and no epochs at all, that made every single write take about three seconds — which is also what made the lost-update race above so easy to hit. The sealed epochs that bind the namespace are now listed first and the walk is skipped when there are none. Stores with sealed epochs are checked exactly as before.

### Added
- **`SpeculationManager::commit_with_base`**, which also returns the root a speculation forked from. `CommitOptions` is now `Clone`, so a write can rebuild its commit on a new head with the same provenance.

## [v1.2.4] — 2026-09-24

### Fixed
- **The merge base was O(n³) in the length of the shared history, which made `merge`, `preview_merge` and `merge_base` unusable on a long-lived store.** `find_common_ancestor` recomputed generation depth from scratch for every common ancestor, and each recomputation re-read every commit from storage on every pass of a fixed-point loop. On a CTX store a plan branch with 1,304 common ancestors never finished: a dry-run and a real merge were each abandoned after five minutes and were still consuming CPU hours later. Because every commit read holds the SQLite storage connection lock, the stalled merge starved every other request to the store — reads and health checks included.

  Each commit is now read once and every generation is computed in a single iterative post-order pass, so the merge base is linear in the two histories. Measured: 1,500 shared commits went from still running after 120 seconds to 59 ms; the CTX branch pair that hung resolves in 65 ms, merge preview included. The choice itself is unchanged — the common ancestor with the greatest generation, ties to the larger commit id — and a new test checks that against a naive reference over random DAGs with merge commits, criss-cross histories, extra roots and dangling parents. `tests/merge_base_field_db.rs` reruns the measurement against a copy of a real store.

## [v1.2.3] — 2026-09-23

### Fixed
- **A mutating GC sweep could delete objects another connection had just written.** `gc_sweep` computed its keep-set, then `history_gc_sweep` marked the live closure and deleted in separately committed batches — with nothing excluding other writers anywhere in between. `lock_conn()` serializes one process, not a store shared by several. Two interleavings lost data: a commit landing after the keep-set was computed had objects reachable only from a ref tip the mark never saw, so they were swept; and a commit landing during the delete loop could re-reference, by content address, an object already queued as dead, whose `INSERT OR IGNORE` then found it still present just before the next batch removed it. Either way a live ref was left with dangling references.

  That is not hypothetical for the stores this runs on: AgentStateDeveloper re-indexes from git hooks, and `asd-serve` and MCP servers write the same file, while a mark on a 5.7M-object store takes about three minutes. The first interleaving is now reproduced deterministically by `test_gc_sweep_keeps_state_committed_after_the_keep_set_was_computed`, which failed against v1.2.2 with a missing object under the live `main` tip. It affects every surface that can sweep: `Repository::gc_sweep`, the MCP `/gc/sweep` route, and the FFI `gc.sweep` operation.

  `Repository::gc_sweep` now takes the store's write lock (`BEGIN IMMEDIATE` on SQLite) *before* computing its keep-set and holds it through the last delete, so the keep-set and the delete see the same store and no writer can interleave. Readers are unaffected under WAL. Other writers wait out the busy timeout and then fail rather than corrupt the sweep — a sweep is a maintenance operation, and a failed write is recoverable where a lost object is not. The lock is held by an RAII guard that rolls back on drop, so an early return or a panic cannot leave the store locked. As defence in depth, `history_gc_sweep` also adds every current ref tip to whatever roots it is given, read under the lock.

  Note the trade: the sweep is now one write transaction. Deletes are still issued in bounded chunks, but it is no longer resumable batch by batch — a crash rolls the whole sweep back — and the WAL grows with the sweep until it commits. Run `gc_vacuum` afterwards, which reclaims it along with the freed pages.

### Added
- **`CommitStore::history_gc_lock_writers` / `history_gc_unlock_writers`**, the lock above. Default no-ops, so backends with a single writer or no object storage are unaffected.
- **`Repository::history_unpin_legacy_milestones`** (and `CommitStore::history_unpin_legacy_milestones`). v1.2.2 made checkpoint pinning opt-in, but only for rows distilled from then on — the extractor cursor does not revisit older ones, which still pin every checkpoint. On a store that predates v1.2.2 that leaves a sweep able to reclaim almost nothing: measured, 3.4% of a 7.9 GB store. This clears `state_root` on each milestone row whose commit lacks `TAG_PIN_STATE`, leaves deliberately pinned rows alone, and keeps every row on the timeline. It is explicit and one-time by design rather than an automatic migration, so retention never changes merely because a store was opened under a new version. It deletes nothing; a subsequent sweep does.

## [v1.2.2] — 2026-09-23

### Changed
- **A `Checkpoint` no longer pins its `state_root` unless it asks to.** Distillation was doing two opposing things at once: `asg_history_commit_rollup` *replaced* raw state so a sweep could reclaim it, while `asg_history_milestone` recorded that state's root — and `history_retained_state_roots()` feeds those straight into the GC keep-set. For a checkpoint, distilling was therefore what created the retention, and the dry-run could report "safe, signal captured" while the keep-set it fed covered nearly the whole store.

  That is harmless when checkpoints are rare and deliberate — `agentstatedeveloper-mcp` sizes the milestone table at "~95" rows — but a consumer that checkpoints on every routine run pins one full state tree per run. Measured on a field store: 1,072,131 commits and 5,709,266 objects, where 1,503 milestones held ~5.3M objects reachable. A GC dry-run could reclaim 3.4%; walking from the live ref tips alone showed the working set was 196,611 objects, so 96.6% was otherwise dead and unreclaimable.

  Pinning is now opt-in via `TAG_PIN_STATE`. An untagged checkpoint still earns a full milestone row — timeline, description, facets, `history_report` — it simply names no snapshot, so a sweep may reclaim the objects behind it. Tag a checkpoint only when the snapshot itself must stay materializable: a release, a ratified baseline, a human-named marker.

  **This changes the default for every consumer**, including checkpoints a consumer does not emit itself, such as the engine's own "Initialize empty state". Ref tips and sealed-epoch commits are untouched, so current state and the epoch-seal invariant are unaffected. Existing milestone rows keep whatever they were distilled with; the extractor cursor will not revisit them.

### Added
- **`TAG_GIT_REVISION` and a `git_sha` column on `asg_history_milestone`.** This is what keeps an unpinned milestone actionable: the snapshot is reclaimable, but the revision it was derived from is recorded, so derived state can be rebuilt from source rather than restored. A commit tagged `git:<sha>` has the value lifted onto its milestone row and surfaced in `history_report`. Prefer the full hash — an abbreviation can stop resolving uniquely, and this value has to outlive the snapshot it replaces.

  Added migration-safely, mirroring the Plan A t-005 `state_root` pattern; rows distilled before it keep `NULL`.

  Both constants are exported from `agentstategraph-core` so producers and the extractor share one vocabulary instead of a string literal in each repository.


## [v1.2.1] — 2026-09-03

### Fixed
- **`detect_timestamp_anomalies` could not see clock-rewind evidence inside a merged-in branch.** It is a threat-model V4 surface and it walked `log`, i.e. first parents. A merge commit is itself on that line, so merge-vs-merged-tip was checked — but commits *interior* to a merged branch never appeared as the outer commit, so an agent backdating several commits before merging left no flag. It now walks the full DAG, and the `100_000` cap is **removed rather than raised**: this returns a plain `Vec`, so a truncated scan is indistinguishable from a clean one, and on a tamper check "I stopped looking" reported as "nothing found" is the failure mode worth paying to avoid.
- **`blame` attributed a change made on a merged-in branch to the merge commit.** Two faults, and the second is the one that mattered. Walking the DAG alone would have introduced a different bug — the loop returns the first match in walk order, and a DAG walk is ordered by distance from the head rather than by time — so the walk is re-sorted by timestamp. Even then it still named the merge, because the comparison looked only at `parents.first()`: at a merge the value exists while the first parent lacks it, which read as "added here". A commit is now blamed only when **no** parent already held that value, which makes a merge transparent.
- **`commit_graph` emitted edges pointing at nodes absent from its own node set** — measured, 4 nodes describing a 7-node graph — because it walked first parents while each node carries its full `parents` array.
- **`stats` undercounted** by whatever the merged-in branches held.

### Changed
- **The history rollup no longer files unattributable commits under `"default"`.** The extractor derives a namespace from the commit's session, and a commit made outside a scoped session has none. The old fallback named `"default"`, which is itself a real namespace — so a fallback could not be told apart from a genuine attribution. On a store where nothing writes sessions that filed **every** commit under `"default"`; measured on the AgentStateDeveloper store, all 39,446 of them, though ~35,000 belong elsewhere. They now read `unattributed` (`HISTORY_NAMESPACE_UNKNOWN`, exported from `agentstategraph-storage`).

  This makes attribution honest, not correct: a commit carries no namespace — namespace lives on refs — so deriving it properly still needs a reachability walk or a new column. Note the visible consequence, and that rows distilled before this release keep their old `"default"` value: clear `asg_history_meta.commit_cursor` and re-extract to normalise.


## [v1.2.0] — 2026-09-02

### Added
- **`CommitStore::list_commits_dag` and `Repository::log_dag` — a walk over every parent edge.** `list_commits` follows `parents[0]`, a first-parent line, so on any store with merges it silently under-reports; on the AgentStateDeveloper store it reached 4,268 of 5,896 commits. The new walk is breadth-first over all parents, deduplicated by id, and returns `CommitWalk { commits, truncated }` — `truncated` being the difference between "that is all of them" and "there are more", which the commit list alone cannot express. A parent absent from the store ends that edge and the walk continues, since a pruned commit is expected in a swept store rather than an error.

  Implemented as a **default trait method** over `get_commit`, so all four backends gain it unchanged; a backend able to do it in one query may override. `list_commits` is deliberately untouched — a first-parent line is a defensible thing to want, and widening it in place would change output for every existing caller.

  Note the limit, which is documented rather than glossed: this closes the merge-second-parent gap, not unreachability. A commit no ref points at is still not returned, because nothing links it to the head.

### Fixed
- **`query_commits_paged` was wrong twice over.** It called `log`, so a paged query never saw a merged-in side; and it scanned a hard-coded `10000` before filtering, so a caller asking for offset 12000 received an empty page indistinguishable from "no more commits". It now walks the DAG, and the bound follows the page (`COMMIT_QUERY_SCAN_FLOOR.max(offset + limit)`, exposed as `commit_query_scan`). Filtering remains in-memory, so N raw commits still do not guarantee N filtered ones — that limit is now stated at the constant instead of implied by a literal in the body.

### Changed
- **`cargo test --workspace` works on a developer machine again.** The Python bindings crate built a Rust test harness that could never run — `pyo3/extension-module` does not link libpython, so it aborted at load — and the crate has no `#[test]` at all. Marked `test = false`. Separately, `.cargo/config.toml.example` and a CONTRIBUTING section now document the `PYO3_PYTHON` pin needed to build the bindings against a Python newer than PyO3 supports; that file is gitignored and was previously referenced only in a CI comment.

### Documentation
- **DESIGN.md records which surfaces are first-parent by design and which by accident**, measured rather than assumed. `extract_history` reads the commits table directly and is unaffected. `detect_timestamp_anomalies` (a threat-model V4 surface), `blame`, `commit_graph` and `stats` inherited the first-parent line without choosing it; fixing them is filed separately, because two of them change security- and attribution-relevant output.


## [v1.1.2] — 2026-08-28

### Fixed
- **An epoch with no recorded owner no longer binds any workspace.** v1.1.0 scoped seal enforcement to an epoch's workspace and treated an epoch with no namespace as binding the *default* workspace, on the reasoning that before namespacing there was effectively one workspace. On a real multi-workspace store that is wrong and it bricks the hub: epochs sealed before the namespace column existed hold commits from many different workspaces' graphs, none of which are reachable from the default workspace's `main`, so each becomes a permanent unsatisfiable veto on every default-workspace write.

  Found by running a downstream migration against a copy of a live 2.1 GB store, where 171 pre-namespace epochs rejected the write recording the schema version and the hub aborted startup outright. Every unit fixture passed with the bug present — they hold one or two well-formed epochs.

  The guard exists to stop a rewind orphaning commits *in the workspace that sealed them*; an epoch with no recorded workspace cannot establish that relationship, so it has nothing to enforce. Epochs created from v1.1.0 onward are stamped at creation, and `assign_epoch_namespace` settles older ones deliberately, so the only epochs affected are ones that were never attributable. On a single-workspace store predating namespaces, pre-upgrade epochs stop enforcing until assigned — a bounded, one-time gap.

## [v1.1.1] — 2026-08-28

> **Superseded by v1.1.2 — do not use with a store containing pre-namespace
> epochs.** Scoping introduced in v1.1.0 treated an epoch with no recorded
> namespace as binding the default workspace. On a multi-workspace store those
> epochs hold commits from other workspaces' graphs, so each becomes an
> unsatisfiable veto on every default-workspace write and the hub refuses to
> start. Fixed in v1.1.2.

### Added
- **`Repository::assign_epoch_namespace`** — settle ownership on an epoch that has none. v1.1.0 gave epochs a namespace and scoped enforcement and listing to it, but only stamps epochs created from v1.1.0 onward. Epochs sealed before then have no owner recorded, read as belonging to the default workspace, and nothing could amend one — so a store with existing epochs had no migration path.

  **Assign-only by design.** It sets an owner where there is none and reports `false` untouched when one already exists. This is not "move epoch to workspace": an epoch binds writes in its own workspace, so a reassign would let a caller relabel a *sealed* epoch into a different workspace and change whose writes it guards. Once set, an owner is final. The sqlite and postgres backends enforce this in the SQL predicate rather than in application code.

  It works on sealed and archived epochs — precisely the ones that predate the column — and touches only the namespace, leaving the sealed commit set and the seal hash alone, so backfilling ownership cannot invalidate an audit trail. An unknown id is an error rather than a silent `false`, so a typo during a backfill is heard.

  No new capability group or ABI operation: this is a store-maintenance primitive for an embedder that owns the database, not part of the portable native contract. See `docs/BINDING_RELEASE_POLICY.md`.

## [v1.1.0] — 2026-08-27

### Changed
- **`Repository::list_epochs` is now scoped to the active workspace.** It previously returned every epoch in the store. `list_all_epochs` is the explicit cross-workspace view for hub-level callers. Bindings that cannot select a workspace (python, typescript, wasm) gained `list_all_epochs` so they keep full access.
- **`EpochStore::seal_epoch` takes the seal hash.** A storage-trait change: any external implementor of that trait must add the parameter. `Repository` signatures are unchanged.

### Added
- **`EpochScope`** — `All`, `Branch`, `Plan` or `Workspace` — records what an epoch's seal actually covers, instead of leaving it inferred from which commit list happens to be populated. Without it, an epoch of 400 commits is ambiguous between "this plan did 400 things" and "the workspace contained 400 commits", and no reader can tell after the fact. Sealing honours it: a `Plan`-scoped epoch seals its tagged commits; a `Branch`-scoped one walks that ref. Created via `create_epoch_scoped`.
- **Epochs carry a `namespace`**, and `EpochEntry` exposes `scope` and `namespace`.
- **`list_all_epochs`** on `Repository` and on the python, typescript and wasm bindings.

### Fixed
- **A sealed epoch in one workspace rejected ref updates in every workspace.** The epochs table is global and the seal check read it unfiltered, so completing a plan in one project could block writes across all of them. An epoch now binds only its own workspace; a pre-namespace epoch binds the default workspace.
- **`seal_hash` was never persisted.** The field existed on `Epoch` and was set on seal, but the table had no column for it, so every read returned `None` — the tamper-evident digest the API advertised did not exist. It is now a blake3 digest over the sorted sealed set, domain separated by epoch id, computed at seal and stored.
- **A sealed epoch reported 0 commits.** `commit_count` was written once at create time from a then-empty list and never updated on seal.
- **`export_epoch` produced bundles with no commit records** while advertising itself as self-contained: it iterated a list that is empty for a checkpoint-style epoch (created and sealed in one step, never made active). It now falls back to the sealed set, so the bundle carries the records its metadata references.

### Migration
- One migration adds `seal_hash`, `namespace` and `scope` to the `epochs` table. All are nullable or defaulted, so an existing store opens unchanged and reads back as the historical behaviour: global, scope `All`, no hash.

## [v1.0.0] — 2026-08-24

## [v0.9.24] — 2026-08-18

Version-alignment release. No functional changes — `main` is identical to
v0.9.23 apart from the version bump. Cut so ASG moves in step with the rest
of the suite (asd 0.9.40, ctxone 0.9.38, agentstatecrucible 0.2.6) ahead of
a coordinated 1.0.0.

## [v0.9.23] — 2026-08-15

## [v0.9.22] — 2026-08-15

### Changed

- **Epoch-seal enforcement is now strict by default.** A ref update to
  `main` that would orphan a sealed-epoch commit is rejected with
  `RepoError::EpochSealViolated` instead of logging a warning and
  proceeding. This is the guard the garbage collector relies on so
  sealed history can't be silently dropped. Opt back into the legacy
  warn-and-proceed behavior with `Repository::with_epoch_seal_strict(false)`
  or a falsey `ASG_EPOCH_SEAL_STRICT` (`0`/`false`/`warn`/`off`). Only a
  workflow that intentionally rewinds `main` behind sealed history is
  affected. (Plan C t-005)
- `CommitOptions::new` now records the acting `agent_id` as the
  authorizing principal instead of a constant `"default"`, so every
  commit's `authority` carries real provenance. Use
  `CommitOptions::with_principal` when the authorizer differs from the
  actor. (Plan C t-002)

### Added

- `CommitOptions::tool_calls` / `with_tool_calls`, threaded through the
  commit builder and the MCP/HTTP/FFI `set` surfaces, so a commit can
  carry the tool calls that produced it. Empty by default. (Plan C t-001)

### Fixed

- `Repository::intent_tree` now builds the sub-intent hierarchy from
  `Intent::parent_intent` as documented, rather than walking the commit
  DAG (which duplicated `commit_graph`). Until producers set
  `parent_intent`, the result is a flat, honest list. (Plan C t-003)

## [v0.9.21] — 2026-08-06

### Added

- Swift and C binding support for namespaces, expected-head CAS writes,
  commit queries, merge base and preview, safe merges, repository exploration,
  atomic speculation, durable sessions, and epochs.
- A versioned advanced repository ABI with runtime capability discovery.
- A cross-language capability manifest and GitLab/GitHub release gates that
  require every binding to be reviewed for each Core release.

### Fixed

- Swift intent categories `Correction`, `Refinement`, and `Exploration` now
  map to their native Core variants instead of custom categories.

## [v0.9.20] — 2026-08-06

## [v0.9.19] — 2026-08-05

## [v0.9.18] — 2026-08-05

## [v0.9.17] — 2026-08-05

### Changed
- **SwiftPM releases are now checksum-correct and consumable from the repository root.** GitLab dispatches a pre-tag GitHub macOS build for the exact mirrored source SHA, stages the immutable XCFramework in GitLab, generates the root binary-target manifest, publishes those exact bytes to GitHub Releases, and verifies a clean remote consumer. Apple builds now pin macOS 11 and iOS 14 deployment targets instead of inheriting runner defaults.

## [v0.9.16] — 2026-08-04

### Added
- **Swift binding for macOS and iOS.** A complete Swift Package
  (`bindings/swift`) over the `agentstategraph-ffi` C ABI, at parity with the
  Go/Python/TypeScript bindings: repository (`get`/`set`/`delete`, branches,
  `diff`/`merge`, `log`, `blame`), `TaskStore`, `PolicyStore`, taint /
  quarantine / watch, and migrate — with `Codable` models and a throwing API.
  It builds two ways (selected by `AGENTSTATEGRAPH_SWIFT_LOCAL`): the default
  XCFramework mode links a device-capable fat framework built by
  `scripts/build-swift-xcframework.sh` (macOS arm64+x86_64, iOS device arm64,
  iOS simulator arm64+x86_64), and a local-dylib mode links `target/release`
  for fast macOS/simulator development. A `swift-xcframework` release job
  publishes the XCFramework as a GitHub release asset, and a `swift` CI job
  runs the XCTest suite on macOS.

## [v0.9.15] — 2026-08-03

## [v0.9.14] — 2026-07-29

### Fixed
- **`publish-npm` now installs Node 20.** `@napi-rs/cli@3` requires Node >= 20,
  but the CI image's apt ships Node 18, so the addon build crashed on a missing
  `node:util` export. The job now installs Node from the official tarball.

## [v0.9.13] — 2026-07-29

### Added
- **npm publishing for the TypeScript (napi-rs) binding.** A `publish-npm` CI
  job builds the native addon and publishes the Node package to the GitLab npm
  registry on release tags (Linux x64, matching the wheel's single-platform
  scope). A cross-platform matrix remains a follow-up.

## [v0.9.12] — 2026-07-29

### Fixed
- **Release artifacts no longer drift from the tag.** The Python wheel was
  hardcoded to `0.9.8` in `pyproject.toml`, so every release rebuilt a `0.9.8`
  wheel and the upload failed on the GitLab PyPI registry with a duplicate
  `400 Bad Request`. The wheel version is now derived from the Cargo workspace
  version (`dynamic`), the TypeScript `package.json` is kept in sync, internal
  crate deps inherit from `[workspace.dependencies]` (no more stale `0.9.6`
  pins), and a `version-guard` CI job fails any tag whose versions disagree
  before it can publish. `scripts/release.sh` bumps everything in one command.

## [v0.9.11] — 2026-07-29

### Fixed
- **`TaskStore::archive_plan` no longer loses concurrent archivals.** Archive
  used a plain `set_json` (an unconditional ref advance), so two archives racing
  on the same branch both branched off the pre-archive head and the second
  silently overwrote the first — the "archived" plan reappeared as active. It
  now uses the same CAS retry loop as `add_task` (`set_json_cas` on a snapshotted
  head, retrying on `WriteConflict`, surfacing `TaskStoreError::WriteConflict`
  once `MAX_CAS_RETRIES` is exhausted). Archive remains valid for any status
  (active, completed, empty) and never touches tasks, proofs, or abandonment
  reasons. New `archive_plan` test suite covers active/empty archival and the
  concurrent no-lost-update guarantee.

### Changed
- **Relicensed to `MIT OR Apache-2.0`** (from BUSL-1.1), returning the project
  to a fully permissive dual-license in preparation for publishing to
  crates.io. The grant applies to all prior released versions as well, so
  every published version is available under MIT OR Apache-2.0. See
  [`LICENSING.md`](LICENSING.md).

## [v0.9.10] — 2026-07-28

### Fixed
- **Merge could write a tree whose objects were missing, and reads hid it.** Adds an integrity gate on merge, and stops masking `ObjectNotFound` as an empty result — a dangling object used to read back as "no data", so corruption was indistinguishable from an empty subtree.
- napi `--platform` (fixes the `.node` upload) and macos-14 for the Intel build.

### Changed
- npm publishing is manual-only; there are no npm consumers today.

## [v0.9.8] — 2026-07-28

### Fixed
- Release builds cross-compile `x86_64-apple-darwin` on macos-14.
- `ci-guard` skips the Debian `before_script` (it runs on alpine); the wheel tracks the workspace version and publishes with skip-existing.

## [v0.9.7] — 2026-07-28

### Changed
- **Relicensed to MIT OR Apache-2.0** (from BUSL-1.1), and the workspace crates are now publishable to crates.io.
- The public GitHub mirror is wired as an automatic `publish-github` job for `main` and release tags, gated on the leak scanner.

## [v0.9.6] — 2026-07-23

### Added
- `Repository::merge_base(source, target)` exposes the lowest-common-ancestor commit of two refs, so callers can reason about what each side changed relative to the branch point — required for correct domain-level merge policies (e.g. distinguishing a genuine `done→pending` regression from a source branch that simply predates the target's completion).

## [v0.9.5] — 2026-07-23

Theme: **merge data-loss fix and ref-spec resolution.**

### Fixed
- **Merge no longer erases nested maps.** When a merge combined a nested map that both branches had touched (e.g. `/plans`), the engine fabricated a new intermediate node but never persisted it — only its id was embedded in the parent — so the committed tree dangled with `ObjectNotFound` on readback, presenting as an erased subtree. `three_way_merge` now has a collecting variant (`three_way_merge_collect`) that returns every fabricated composite, and `Repository::merge` persists them all before advancing the ref. The dead `store_object_tree` helper is removed.
- **Correct merge base.** `find_common_ancestor` walked only the first parent and fell back to the root commit, so once merge commits existed it could pick too old a base and treat the target's own keys as deletions. It now computes a true DAG-aware lowest common ancestor and errors on genuinely disjoint histories instead of guessing.

### Added
- **Ref-spec resolution.** `Repository::resolve_ref` (and therefore `branch --from`, `merge`, `diff`, `read`, …) now accepts a branch name, a full commit hash (with or without the `sg_` prefix), or a unique `sg_`/hex commit-id prefix, including orphaned commits from deleted branches. New `RepoError::CommitNotFound` and `RepoError::AmbiguousCommitPrefix` distinguish the failure modes; `ObjectId::from_hex` / `to_hex` / `normalize_hex_prefix` and `CommitStore::all_commit_ids` support it.
- **Merge deletion guard and dry-run.** `Repository::merge_checked(source, target, opts, allow_deletions)` refuses to advance the target ref when the merge would remove a top-level entry unless `allow_deletions` is set (`RepoError::MergeWouldDelete`). `Repository::preview_merge` returns a `MergePreview` (added / changed / removed top-level keys and conflicts) without mutating anything.

## [v0.9.4] — 2026-07-21

### Changed
- **SQLite opens in WAL mode with `synchronous=NORMAL`**, so readers no longer block on a writer.

### Fixed
- Added `ci-guard`, so an empty or misconfigured pipeline fails loudly instead of passing silently.

## [v0.9.3] — 2026-07-14

### Fixed
- `remind_me` routes non-autonomous reminders to `AwaitingPermission` rather than firing them.

### Changed
- Public-release preparation: a leak-scan publish gate, and the clippy gate narrowed to correctness.

## [v0.9.2] — 2026-05-29

Theme: **first public release.** Repository, license, and documentation prepared for open publication. No functional API changes from 0.9.1.

### Changed
- Canonical repository is now `github.com/agentstatelabs/agentstategraph`; all package metadata, install scripts, and docs point there.
- License finalized as **BUSL-1.1** (valid SPDX identifier) with a concrete Change Date of **2030-07-13**, converting to Apache 2.0.
- Rust toolchain pinned to 1.96 across the Dockerfile and CI.

### Fixed
- Documentation counts reconciled to the shipped implementation across README, website, and RFC: 73 MCP tools, 15 crates, 7 language bindings.

### Removed
- Internal planning/roadmap documents and the draft security threat model removed from the public tree.

## [v0.9.1] — 2026-05-12

Theme: **per-call namespace override** on all ref-touching operations.

### Added

- **`Repository::fork_namespace(&self, ns: Namespace) -> Repository`** —
  creates a lightweight sibling repository sharing the same `Arc` storage
  but operating in a different namespace. Inherits epoch/session context
  and `epoch_seal_strict`; starts with fresh in-memory speculation and
  watch state. Enables per-request namespace isolation without holding a
  separate storage connection per namespace.
- **`Repository` storage changed to `Arc<dyn Storage + Send + Sync>`** —
  enables shared-storage forks without data duplication.
- **`namespace: Option<String>` on 17 MCP tools** — `get`, `set`,
  `delete`, `branch`, `list_branches`, `merge`, `log`, `diff`,
  `speculate`, `query`, `blame`, `list_paths`, `get_tree`, `search`,
  `stats`, `commit_graph`, `intent_tree` all accept an optional
  `namespace` field. When provided, the tool operates against that
  namespace; when omitted, the server's configured namespace is used.
- **`namespace: Option<String>` on 9 WASM methods** — `get`, `set`,
  `delete`, `branch`, `merge`, `diff`, `log`, `blame`, `speculate`.
  Same semantics as the MCP param: pass `null` / `undefined` to use the
  repository's configured namespace.

## [v0.9.0] — 2026-05-12

Theme: **namespace primitive** — ref-layer isolation boundary for
multi-project and multi-tenant deployments.

### Added

- **`Namespace` newtype** (`agentstategraph-core`) — validated
  alphanumeric + `-_` identifier (max 64 chars) with a `"default"`
  constant. Enforced at the ref-store layer via a composite
  `(namespace, name)` primary key on the refs table across all
  four backends (SQLite, Postgres, in-memory, IndexedDB).
- **`Repository::with_namespace(ns) -> Self`** — configures a
  repository-level default namespace at construction time. The
  `--namespace` / `ASG_NAMESPACE` flag on `agentstategraph-mcp`
  threads this through to the server.
- **`Repository::create_namespace` / `list_namespaces` /
  `delete_namespace`** — full CRUD for namespace lifecycle.
  `delete_namespace` cascades to all refs in that namespace and
  protects `"default"` from deletion.
- **`Repository::cross_namespace_merge`** — merges a branch from
  a source namespace into a target branch in the current namespace.
  Same-namespace merges are plain merges; cross-namespace merges
  are denied by default (no `PolicyStore` attached) with a new
  `RepoError::CrossNamespaceAccessDenied` variant.
- **`Session::scope_namespace: Option<Namespace>`** — upgraded
  from `Option<String>` to the typed `Namespace` newtype. Wire
  format is unchanged; SQLite and Postgres `row_to_session` do the
  conversion at read time. `CreateSessionParams::scope_namespace`
  allows callers to set it at session-creation time.
- **`active_session_namespace` cache on `Repository`** — the
  session's namespace is eagerly cached in a `RwLock` when
  `set_active_session()` is called, eliminating a `get_session()`
  storage round-trip on every ref operation.
- **MCP tools** — `agentstategraph_create_namespace`,
  `agentstategraph_list_namespaces`, `agentstategraph_delete_namespace`,
  `agentstategraph_cross_namespace_merge`; `create_session` gains
  an optional `namespace_id` field.
- **`StorageError::InvalidOperation(String)`** — new error variant
  for operations rejected by the storage layer (e.g. deleting the
  default namespace).
- **13 integration tests** in `crates/agentstategraph/tests/namespace.rs`
  covering namespace isolation, ref/branch visibility, CRUD, session
  scope override, cross-namespace merge, and startup auto-creation.

### Changed

- **`Repository::init()` auto-creates its configured namespace** —
  fixes startup failures when `--namespace` points to a namespace
  that doesn't yet exist in the database.
- **Auth `ApiKey` gains `namespace_id: Option<String>`** — keys
  can be scoped to a specific namespace; the auth middleware
  propagates this into `AuthContext`.

### Verified locally

- `cargo test --workspace` — all tests pass (13 new namespace
  integration tests included).
- Full build clean; the pre-existing PyO3 dyld failure on the
  Python bindings is unchanged (unrelated to this release).

## [v0.8.5] — 2026-05-07

### Changed
- Structural cleanup: parameter bundles, `ServeArgs` extracted, shared fixture helpers.

### Fixed
- The `migrate` crate enables its sqlite feature for dev-tests, so `cargo test` works without extra flags.

## [v0.8.4] — 2026-05-05

Re-tag of `v0.8.3`; it carries no commits of its own.

## [v0.8.3] — 2026-05-05

### Fixed
- Restored `set_json_cas`, `head` and `WriteConflict`, which were lost in a merge.

## [v0.8.1] — 2026-05-02

### Changed
- RFC updated to 0.8.0 stable.

## [v0.8.0] — 2026-05-02

### Added
- **Pull-based reminders** — a new crate with MCP tools and storage integration, plus durable reminder stores for both SQLite and Postgres.
- Native `PolicyPropose` / `Ratify` / `Supersede` / `Sign` intent categories.

### Changed
- Substantial test-coverage work across core, storage, policy, taint, migrate and the MCP server layer.

## [v0.7.75-beta.3] — 2026-04-24

Theme: **remaining stub closures** flagged in the 0.7.75-beta.2
audit — FFI Postgres constructor + WASM sign/verify parity.

### Added

- **FFI `agentstategraph_new_postgres(url, tenant_id)`** —
  feature-gated constructor behind `--features postgres` on the
  FFI crate. Opens a multi-tenant Postgres-backed repository
  through the C ABI; required for commercial Postgres-first FFI
  consumers. Runtime is leaked for the process
  lifetime (matches `tokio::main` semantics); shutdown is by
  process exit. Symbol absent from the default `sqlite`-only
  build — consumers targeting both modes should `dlsym`-probe.
- **WASM `WasmPolicyStore::sign` / `verify`** — full Ed25519
  round-trip mirroring the TypeScript wiring from 0.7.5-beta.2.
  Caller supplies a 32-byte hex seed for `sign` and a 32-byte hex
  public key for `verify`. Returns `{algorithm, signer_key_id,
  signature_hex}` on sign; `{valid, algorithm, signer_key_id}` on
  verify success; `{valid: false, reason}` on mismatch or
  `"unsigned"` when the policy carries no signature.
- **WASM taint tests extended** — 3 new wasm_bindgen_test
  cases: sign/verify round-trip with deterministic seed,
  unsigned-policy verify returns `reason: "unsigned"`,
  `set_external_evaluator` still returns the documented stub
  envelope (by plan §4c).

### Changed

- **`set_external_evaluator` on every binding is now documented
  as "by design, not a gap"** — the five bindings' stubs match
  plan §4c: the FFI dispatcher is intentionally thin; register
  runners via the MCP server builders instead.

### Verified locally

- `cargo build --release -p agentstategraph-ffi --features postgres`
  produces a `.a`/`.dylib` with the new extern exported.
- `wasm-pack test --node crates/agentstategraph-wasm` — 22 policy
  tests (was 20 in -beta.2), all pass.
- All other 0.7.75-beta.2 suites unchanged and green.

## [v0.7.75-beta.2] — 2026-04-24

Theme: **real Postgres `TaintStore`** — unblocks any Postgres-first
consumer from the 0.7.75-beta.1 taint substrate.

### Added

- **`PostgresStorage` taint schema** — multi-tenant `taints`
  table mirroring the SQLite shape, composite PK
  `(tenant_id, id)`, partial unique index
  `(tenant_id, path, name, kind) WHERE resolved_at IS NULL`.
  Per-tenant indexes on `(tenant_id, path)` and
  `(tenant_id, kind)`.
- **6 real `TaintStore` impls on `PostgresStorage`** replacing
  the 0.7.75-beta.1 stubs. SQL translations of the SQLite
  versions, every WHERE scoped by `tenant_id = $1`. Ancestor
  propagation uses `$N LIKE path || '/%'` — same semantics as
  SQLite, same path-boundary safety.
- **New integration test** `tests/postgres_taint.rs` — 2 tests
  exercised against a live Postgres:
  1. Full 12-assertion conformance (CRUD, duplicate rejection,
     ancestor propagation, path-boundary safety, list filters,
     resolve + double-resolve rejection, include_resolved
     history, expired-taint filtering).
  2. Cross-tenant isolation — tenant A's taints are invisible to
     tenant B on `get_taint`, `list_taints`, `check_taint`; each
     tenant can independently create the same
     `(path, name, kind)` triple (partial unique index is
     tenant-scoped).
  Skipped unless `TEST_DATABASE_URL` is set (matches existing
  `postgres_tenant_isolation.rs` convention).

### Fixed

- **Pre-existing `rt-multi-thread` build bug on `PostgresStorage`.**
  The crate's `tokio` feature set was `["rt"]` only, but
  `block_in_place` requires `rt-multi-thread`. Fixed Cargo.toml
  to `["rt", "rt-multi-thread"]`. The taint-stub impls didn't
  call `block_on`, so the bug was latent; real SQL surfaced it.

### Verified locally

- Homebrew `postgresql@16` + `asg_test` database.
- Both new Postgres tests pass with `--test-threads=1` (the
  pre-existing DDL race on parallel init_tables is documented in
  `spec/POST-PRODUCTION-NOTES.md`).
- All 0.7.75-beta.1 test suites continue to pass unchanged.

## [v0.7.75-beta.1] — 2026-04-23

Theme: **taint / quarantine / watch** — dynamic runtime markers
that bridge passive observation into enforcement. Every taint is
a first-class commit (auditable, blameable, with full intent
metadata) and the pre-commit hook consults the aggregated
decision on every `set` / `set_json` / `delete` / `merge`.

### Added

- **New sibling crate `agentstategraph-taint`** — core types
  (`Taint`, `TaintKind`, `TaintEffect`, `TaintSeverity`,
  `TaintMetadata`, `TaintCheck`), parameter bundles
  (`TaintParams`, `QuarantineParams`, `WatchParams`,
  `UntaintParams`, `UnwatchParams`), `TaintError` enum, and the
  pure `evaluate_access(path, agent_id, confidence, candidates,
  now)` precedence algorithm (Quarantine > Block > Review >
  Isolate > Warn > Advisory).
- **Six new `IntentCategory` variants**: `Taint`, `Untaint`,
  `Quarantine`, `Unquarantine`, `Watch`, `Unwatch` — additive,
  preserving round-trip distinctness from `Custom("Taint")` etc.
- **`TaintStore` trait** on `agentstategraph-storage` with 6
  methods; `SqliteStorage` + `MemoryStorage` implement in full;
  `PostgresStorage` returns `Backend` errors (post-production
  wiring); `IndexedDbStorage` delegates to an inner
  `MemoryStorage` for in-session taints. SQLite gains a `taints`
  table with a partial unique index
  (`WHERE resolved_at IS NULL`) so historical rows coexist with
  fresh active ones on the same `(path, name, kind)` triple.
- **`Repository` taint surface** — `taint`, `untaint`,
  `quarantine`, `unquarantine`, `watch_path`, `unwatch`,
  `list_taints`, `check_taint`. Each persists the row AND writes
  an intent commit with the matching `IntentCategory`; the
  commit id is patched back onto the storage row.
- **Pre-commit taint hook** wired into `set` / `set_json` /
  `delete`. `CommitOptions.confidence` drives the review-effect
  gate (threshold 0.9, inclusive; default 1.0 keeps pre-0.7.75
  call sites silent). Taint-lifecycle commits bypass the hook to
  avoid self-deadlock.
- **Watch auto-escalation** — a watch with a numeric
  `threshold` + `direction` (above/below) auto-creates a
  Warn-effect taint when `set_json` crosses the threshold. The
  auto-taint's metadata cites `source_watch_id`, `metric`,
  `threshold`, `observed` for blame. Idempotent: repeated
  crossings do not re-fire.
- **8 new MCP tools** (count 52 → 60): `agentstategraph_taint`,
  `_untaint`, `_quarantine`, `_unquarantine`, `_watch`,
  `_unwatch`, `_list_taints`, `_check_taint`.
- **Policy × taint composition tool**
  `agentstategraph_policy_evaluate_change_with_taints` (60 → 61)
  returns `{decision, taint_status, can_proceed}` — `can_proceed`
  is the conjunction of `decision.kind != deny` and every
  affected path's `check_taint.can_write`.
- **8 new FFI externs** (count 56 → 64):
  `agentstategraph_taint_apply` / `_remove`,
  `_quarantine_apply` / `_release`, `_watch_apply` / `_remove`,
  `_list_taints`, `_check_taint`. All accept JSON params
  envelopes so the C ABI stays narrow as the substrate evolves.
- **All 5 bindings** (Py / TS / Go / WASM / C#) expose the full
  8-method taint surface mirroring the Rust Repository signature.
  Python binding renames pre-existing stub `ag.watch` →
  `ag.subscribe_watch` (breaking for any consumer of the stub,
  which unconditionally returned 0).
- **`docs/TAINT_GUIDE.md`** — end-user guide covering effects,
  propagation semantics, auto-escalation, policy composition,
  storage schema.
- **`crates/agentstategraph-taint/README.md`** — crate primer.
- **`spec/0.7.75-PLAN.md`** — implementation plan.
- **Parity fixture extension** — new `taint_cases` +
  `quarantine_case` blocks exercised by a Rust reference runner
  in `agentstategraph/tests/taint_parity.rs`.

### Verified locally

| Surface | Count | Status |
|---|---|---|
| Rust workspace | all | pass (clippy -D warnings) |
| `agentstategraph-taint` unit tests | 18 | pass |
| Storage conformance (Memory + SQLite) | 26 | pass |
| Repository integration | 12 | pass |
| Watch auto-escalation | 5 | pass |
| MCP taint tools | 5 | pass |
| MCP policy×taint | 3 | pass |
| FFI smoke | 6 | pass |
| Parity reference | 2 | pass |
| Python pytest | 44 | 43 pass, 1 skipped (pre-existing) |
| TypeScript node:test | 38 | pass |
| Go go test | 39 | pass |
| WASM wasm-pack --node | 28 | pass |
| .NET | — | experimental; committed on trust |

Counts: MCP tools 52 → 61. FFI externs 56 → 64. IntentCategory
variants +6.

## [v0.7.5-beta.2] — 2026-04-21

Theme: **follow-up polish on 0.7.5-beta.1.** Small patch release
that closes the post-ship caveats — no new primitives, but the
advanced-policy surface is now fully exercisable across every
toolchain we have locally.

### Added

- **Cedar runner promoted from stub to real.** `agentstategraph-policy-cedar`
  now shells out to `cedar authorize` with tempfile-backed policies
  / entities / request JSON. Decision mapping `Allow` → Allow,
  `Deny` → Deny, else NoPolicyMatch. Skip-when-missing-binary test
  pattern mirrors the Rego runner.
- **Scoped FFI externs.** `agentstategraph_policy_evaluate_scoped`
  and `_evaluate_change_scoped` added so non-Rust consumers can
  filter candidates *before* evaluation (FFI count 54 → 56). Fixes
  a client-side post-hoc filter bug where Go couldn't redirect to
  a global fallback when a tenant-scoped policy was first-match.
- **Python `PolicyStore.sign()`** now calls real `set_signature`
  (was a stub envelope in -beta.1). Accepts a pre-computed
  Ed25519 signature hex and commits it under
  `IntentCategory::Custom("policy-sign")`.
- **TypeScript `PolicyStore.sign()` / `verify()`** now do full
  end-to-end Ed25519 via the `agentstategraph-policy-sign` crate
  (added as a napi dep). No stubs remain on the TS signing surface.
- **`crates/agentstategraph-policy/README.md`** — long-promised
  crate reference covering core types, workflow, 0.7.5 advanced
  features, API quick-reference, storage layout, cross-crate map.
- **`spec/POST-PRODUCTION-NOTES.md`** — explicit register of items
  deferred past 0.7.5: key rotation + CRL, commit/speculation
  signing, FFI dispatcher first-class wiring, Cedar entity-graph
  enrichment, runner error telemetry, and the .NET test-execution
  gap.

### Fixed

- **TypeScript `index.js`** pre-existing bug (since the binding
  was added) — only re-exported `AgentStateGraph`, so
  `PolicyStore` / `TaskStore` / `exitCodes` tests couldn't even
  import. Now re-exports all `#[napi]`-annotated symbols.
- **Python `test_propose_creates_unratified_policy`** asserted
  `fetched["ratified_by"] is None` against a dict that omits the
  key via `skip_serializing_if`. Fixed to `fetched.get(...)`.
- **Go `EvaluateScoped` global-fallback bug** — the 0.7.5-beta.1
  client-side post-hoc filter couldn't redirect when the
  first-match policy failed the filter. Fixed by routing through
  the new scoped FFI externs.
- **WASM §5d tests** used hallucinated PolicySignature /
  ExternalEvaluatorRef shapes. Corrected to real tagged-union
  shapes and dropped `run_in_browser` so `wasm-pack test --node`
  runs the suite.
- **Parity fixture §6** — extended with `tenant_evaluate` +
  `external_evaluate` + `extra_policies` + `ratify_extra` blocks,
  wired into all 7 runners (Rust reference + FFI + WASM + Py + TS
  + Go + .NET).

### Verified locally

| Surface | Count | Status |
|---|---|---|
| Rust workspace | all | pass |
| Python pytest | 38 | 37 pass, 1 documented skip |
| TypeScript node:test | 31 | pass |
| Go go test | 33 | pass |
| WASM (wasm-pack --node) | 21 | pass |
| Cedar real subprocess | 8 | pass |
| .NET | — | untested; experimental per 0.7.25 decision |

FFI extern count 54 → 56. No MCP tool count change.

## [v0.7.5-beta.1] — 2026-04-21

Theme: **advanced policy — signing + multi-tenant + external
evaluators.** Biggest single milestone so far: ~14 section commits
covering three features that each stand alone but compose into the
"AI agent that knows when to act, when to ask, and what to do while
it waits" substrate (POLICY_V1.md §22.1). Per ROADMAP D2 / D3 / D4:
Ed25519 signing, tenant-id namespace discrimination, external-
evaluator dispatch to Rego / Cedar / WASM.

### Added

- **Policy.expires_at enforcement** (§1) — deferred cleanup from
  0.7.0-beta.1. `Policy::is_currently_active(now)` now enforces the
  full activation window (ratified + active_from + expires_at).
- **Policy signing** (§2) — new sibling crate
  `agentstategraph-policy-sign` with canonical-JSON + Ed25519 signer
  / verifier / pluggable `KeyRegistry`. `Policy.signature:
  Option<PolicySignature>` round-trips on every policy without forcing
  the crypto dep. `PolicyStore::with_verifier(...)`,
  `with_require_signed(true)`. MCP tools `policy_sign` / `policy_verify`
  (50 → 52). FFI externs `agentstategraph_policy_sign` /
  `_verify` (51 → 53).
- **Multi-tenant** (§3) — `Policy.tenant_id: Option<String>` +
  `Session.scope_tenant: Option<String>`. New `_scoped` evaluator
  methods (`active_scoped`, `evaluate_scoped`, `evaluate_change_scoped`,
  `list_scoped`, `policies_for_situation_scoped`) taking
  `tenant_filter: Option<&str>` with global-fallback semantics
  (`None` tenant_id = applies to all tenants). Zero-arg variants
  remain as back-compat wrappers.
- **External evaluators** (§4) — `Policy.external_evaluator:
  Option<ExternalEvaluatorRef>` (`Rego` / `Cedar` / `Wasm` variants,
  each carrying an `EvaluatorSource` — `Inline` / `FilePath` /
  `CommitRef`). `ExternalEvaluator` trait + `ExternalEvaluatorRegistry`.
  Three new opt-in runner crates: `agentstategraph-policy-wasm`
  (wasmtime host, documented ABI), `-rego` (subprocess `opa eval`),
  `-cedar` (stub). Server builders `with_external_evaluator(...)`,
  `with_wasm_evaluator()`, `with_rego_evaluator()`,
  `with_cedar_evaluator()` (feature-gated). FFI extern
  `agentstategraph_policy_set_external_evaluator` (stub, 53 → 54).
- **Bindings** (§5a–§5e) — Python, TypeScript, Go, WASM, and C#
  all gain the three new Policy fields, `Session.scope_tenant`,
  `tenantFilter` / `tenant_filter` params on scoped evaluator
  methods (client-side filter in Go / C#; Rust-side `_scoped`
  routing in Py / TS / WASM), and `sign` / `verify` /
  `setExternalEvaluator` stub methods returning documented error
  envelopes until the MCP/FFI surface is threaded through.
- **Parity fixture** (§6) — `spec/policy_parity_fixture.json`
  extended with `extra_policies`, `ratify_extra`, `tenant_evaluate`,
  and `external_evaluate` sections. Rust reference runner
  exercises all three new blocks via `evaluate_scoped`. Older
  binding runners ignore the new keys (back-compat).
- **Docs** (§7) — new `docs/POLICY-EVALUATOR-ABI.md` documents the
  WASM evaluator ABI (asg_alloc / asg_free / asg_evaluate exports,
  request / response JSON shapes, memory model, error convention).
  `docs/POLICY_GUIDE.md` gains a "0.7.5 — Advanced policy" section.

### Changed

- Workspace version `0.7.25-beta.2` → `0.7.5-beta.1`. Bindings
  (Py / TS / Go / WASM / C#) track the workspace version.
- MCP tool count 50 → 52 (+ `policy_sign`, `policy_verify`).
- FFI extern count 51 → 54 (+ 3 signing / external-evaluator
  externs).

### Rationale

Per ROADMAP defaults accepted by the principal:
- **D2** — Ed25519 as the only signature algorithm shipped.
- **D3** — `tenant_id` as a cheap string-keyed namespace
  discriminator rather than a full multi-tenant storage split.
- **D4** — External evaluators as an escape-hatch dispatcher
  rather than re-implementing Rego / Cedar inside ASG.

Key rotation + CRL semantics, authoring UX for Rego / Cedar, and
first-class FFI dispatcher wiring are scheduled for pre-GA.

## [v0.7.25-beta.2] — 2026-04-21

Theme: **close the three FFI gaps + fix Decision polymorphism.**
Small patch release on top of 0.7.25-beta.1 that promotes the
C# binding from experimental to first-class.

### Added

- **3 new extern C functions** in `agentstategraph-ffi`
  (DllImport count 48 → 51):
  - `agentstategraph_list_branches(repo, prefix)` — JSON array
    of `{name, target}`; prefix `NULL` for no filter
  - `agentstategraph_delete_branch(repo, name)` —
    `{"deleted": true|false}` or `{"error": "..."}`
  - `agentstategraph_taskstore_add_task_ex(...)` — extended
    `add_task` threading the 0.6.0 Task extension fields
    (`payload`, `parent_change`, `on_complete`). Routes to the
    Rust `TaskStore::add_task_with_extensions` method that's
    existed since 0.6.0 but was unreachable over the FFI.
- **Go binding**: `AgentStateGraph.ListBranches(prefix) ->
  []BranchEntry`, `AgentStateGraph.DeleteBranch(name) -> bool`,
  `TaskStore.AddTaskWithExtensions(ref, plan, title, priority,
  opts *AddTaskExtOptions) -> (*Task, error)`. `Task` struct
  gains `Payload` / `ParentChange` / `OnComplete`. 3 new tests.
- **C# binding**: `Repository.ListBranches(prefix?)`,
  `Repository.DeleteBranch(name)`,
  `TaskStore.AddTaskWithExtensions(...)` — all real, no more
  stubs. New `BranchEntry` record. 6 new / 4 flipped tests.

### Fixed

- **C# `Decision` polymorphism collision**: the derived records
  had a `Kind` property that collided with
  `[JsonPolymorphic(TypeDiscriminatorPropertyName = "kind")]`.
  Every serialization threw `InvalidOperationException`.
  Fix: removed the redundant `Kind` property from variant
  records on `Decision` and `FallbackAction` (the discriminator
  carries the tag). Added a computed `KindTag` read-only
  property on each abstract polymorphic base (Decision,
  FallbackAction, Selector, OnCompleteHook) for consumers that
  want the string tag without type-matching. Dead
  `DecisionKind` enum removed. The ~8 xUnit tests + parity
  runner that were failing in 0.7.25-beta.1 now pass.

### Changed

- **C# binding promoted from experimental.** `bindings/dotnet/
  README.md` drops the experimental banner and "Known issues"
  section. `.github/workflows/ci.yml` dotnet job drops
  `continue-on-error: true` and the `(experimental)` label.
  NuGet auto-publish is still manual-only — flip after one full
  green CI pass.
- Workspace bumped `0.7.25-beta.1` → `0.7.25-beta.2`. Python,
  TypeScript, and C# binding versions aligned.

### Security / design notes

- Every FFI extension is purely additive — existing extern
  declarations are unchanged, so every consumer compiling against
  0.7.25-beta.1 continues to compile.

## [v0.7.25-beta.1] — 2026-04-21

Theme: **C# / .NET binding (experimental).** Brand-new language
binding joining Python / TypeScript / Go / WASM / C FFI.
Everything lives under `bindings/dotnet/`; zero changes to the
Rust workspace or any other binding. Six engineering sections
plus a release commit.

**Shipped as experimental / community-maintained.** The full
surface compiles cleanly on Ubuntu / macOS / Windows, but a
known System.Text.Json polymorphism collision on the `Decision`
discriminator causes ~8 xUnit tests + the parity runner to
fail at runtime. Fix is specific, documented in
`bindings/dotnet/README.md` "Known issues"; PR welcome. The
.NET CI job is set to `continue-on-error: true` so the rest of
the workspace isn't gated on .NET fixes. NuGet publish is held
until the test suite goes green.

### Added

- **`bindings/dotnet/`** — new NuGet-ready C# binding targeting
  **.NET 10 LTS** (current) with a **.NET 8 LTS** floor. Package
  id `agentstatelabs.AgentStateGraph`. Windows / macOS / Linux via
  P/Invoke over the stable `agentstategraph_ffi` C ABI.

- **Project skeleton**: `AgentStateGraph.sln`,
  `AgentStateGraph.csproj` (multi-target net10.0 + net8.0),
  xUnit test project, `.gitignore`, `README.md`. A
  `NativeLibrary.cs` `ModuleInitializer` registers a
  `DllImportResolver` that searches `AGENTSTATEGRAPH_FFI_PATH`
  (env override), the NuGet `runtimes/<rid>/native/`
  convention, and the cargo target dir (dev walk). Resolver
  short-circuits for any library other than
  `agentstategraph_ffi`.

- **P/Invoke interop layer**: `Interop/{Interop.cs, Handles.cs,
  Strings.cs}` — all **48** `[DllImport]` declarations matching
  the public `agentstategraph.h` surface (12 Repository + 22
  TaskStore + 12 PolicyStore + 2 Migrate). `SafeRepoHandle` /
  `SafeTaskStoreHandle` / `SafePolicyStoreHandle` wrap opaque
  pointers for GC-safe cleanup. UTF-8 marshalling + the
  `agentstategraph_free_string` free convention are hidden
  behind `Strings.ConsumeUtf8`.

- **Idiomatic C# surface**: `Repository` / `TaskStore` /
  `PolicyStore` as `IDisposable` classes, `Commit` / `Decision`
  / `FallbackAction` / `ChangeProposal` / `Policy` / `Task` /
  `Plan` / `OnCompleteHook` / `Epoch` / `Session` /
  `AuthorizedAction` / `ApprovalRule` / `ProcedureStep` /
  `Selector` as records. Decision / FallbackAction / Selector /
  OnCompleteHook use `System.Text.Json`'s polymorphic
  discriminator (`[JsonPolymorphic(TypeDiscriminatorPropertyName
  = "kind")]`) to match the Rust serde-tagged enums.
  `Situation` is `IReadOnlyDictionary<string, string>` — mirrors
  the Rust `#[serde(transparent)]` shape. PolicyStore exposes
  the 10 methods: `Propose`, `Ratify`, `Supersede`, `List`,
  `Active`, `Get`, `History`, `Evaluate`, `EvaluateChange`,
  `CheckTokens`. `CheckTokens` is binding-level (filters
  `Active()` by trigger intersection) — same pattern as every
  other binding. Errors from the native layer surface as
  `AgentStateGraphException`.

- **56 xUnit tests** across seven files (PolicyStore, TaskStore,
  Repository, Decision polymorphism, lifetime / SafeHandle,
  NativeLibrary loader, parity). Mirrors the 14 Python scenarios
  one-to-one plus C#-native IDisposable and SafeHandle checks.

- **Seventh parity runner** on
  `spec/policy_parity_fixture.json`. Joins the existing six
  (Rust reference + Python + TS + Go + WASM + C FFI); all seven
  produce identical `Decision.Kind` + `matched_policy` for the
  same inputs.

- **CI `dotnet` job** on `ubuntu-latest`, `macos-latest`,
  `windows-latest` with `fail-fast: false`. Builds the FFI in
  release mode, then `dotnet restore / build / test`.
  `AGENTSTATEGRAPH_FFI_PATH` points at the cargo target dir.
  Both net10.0 and net8.0 exercised per target framework.

### Changed

- Workspace bumped `0.7.0-beta.1` → `0.7.25-beta.1` per the
  0.0.25 cadence. Python + TypeScript binding `Cargo.toml` /
  `package.json` + `AgentStateGraph.csproj` `<Version>` aligned.

### Known limitations (pre-existing FFI gaps; affect Go binding too)

- **`Repository.ListBranches` / `DeleteBranch`** are not
  declared in the 48 FFI extern functions. The C# binding has
  create-only branch support; list + delete are stubbed in the
  plan but not surfaced. Closing these gaps is a pre-0.7.5 FFI
  extension.
- **`TaskStore.AddTaskWithExtensions`** is a stable-named stub
  that forwards to `AddTask` — the FFI's `add_task` doesn't
  accept the 0.6.0 Task extension fields (`payload`,
  `parent_change`, `on_complete`). Python / TS / WASM bypass
  the FFI and surface these directly; closing the Go + C# gap
  is tracked for the same FFI extension.

### Deferred to follow-ups (all scheduled per ROADMAP.md)

- NuGet auto-publish (currently manual approval only) — when
  the FFI gaps above close.
- Advanced policy features (signing, multi-tenant, external
  evaluator) — 0.7.5-beta.1. Will be automatically available
  through C# via the same FFI since C# rides on the C ABI.
- Watch API exposure in C# — 0.7.75-beta.1.

## [v0.7.0-beta.1] — 2026-04-21

Theme: **bring all existing bindings current.** The policy primitive
(0.6.0) and the Task extensions (0.6.0) and the Session relocation
(0.6.5) are now surfaced through every language binding except C#
(its own milestone at 0.7.25). Nine engineering sections plus a
release commit, each on its own commit per the ROADMAP.md
section-granular rule.

### Added

- **`Policy.active_from` enforced in the evaluator.** A ratified
  policy with `active_from > now` is treated as not-yet-active —
  `evaluate()` and `evaluate_change()` skip it the same way they
  skip an unratified proposal. Enables scheduled go-live per
  POLICY_V1.md §17. New helper `Policy::is_currently_active(now)`.
  `expires_at` remains advisory metadata; expiry enforcement is
  scheduled for 0.7.5.

- **Python binding**: PolicyStore class with 10 methods (propose /
  ratify / supersede / list / active / get / history / evaluate /
  evaluate_change / check_tokens). Complex types (Policy, Decision,
  FallbackAction, Severity, ChangeProposal, Situation, Selector,
  AuthorizedAction, ApprovalRule, ProcedureStep, OnCompleteHook)
  pass as serde-JSON dicts. Session + SessionStatus round-trip via
  new `AgentStateGraph.{create,get,list,end}_session` methods.
  `Task.payload` / `parent_change` / `on_complete` round-trip via
  `TaskStore.add_task` kwargs. 14 new Python tests.

- **TypeScript binding**: napi-rs wrappers mirroring Python's
  surface. PolicyStore class, same 10 methods, JS-object idiom via
  serde round-trip. `createSession` / `getSession` / `listSessions`
  / `endSession` methods. `TaskStore.add_task` extended with three
  trailing-optional args. 11 new node:test cases.

- **C FFI binding**: 12 new extern C functions
  (`agentstategraph_policy_store_{new,free}` plus the 10 operations)
  and the `SgPolicyStore` opaque handle. JSON round-trip on every
  non-primitive field. Declarations added to the shared header at
  `bindings/go/agentstategraph.h`. 10 new native Rust FFI tests.

- **Go binding**: cgo wrappers over the C FFI. `*PolicyStore` with
  10 methods returning typed Go structs (Policy, Decision,
  ChangeProposal, etc.). Variant-tagged sub-documents exposed as
  `json.RawMessage` so Go callers unmarshal into the variant they
  need. 13 new Go tests.

- **WASM binding**: wasm-bindgen wrappers. PolicyStore with 10
  methods, JSON-string boundary idiom (matches existing TaskStore
  surface in this crate). `createSession` / `getSession` /
  `listSessions` / `endSession` wrappers on `WasmAgentStateGraph`.
  `tasksAddTaskWithExtensions` for the Task extension fields. 13
  new wasm-bindgen-test cases, gated behind `#[cfg(target_arch =
  "wasm32")]`.

- **Cross-binding parity tests**: shared scenario fixture at
  `spec/policy_parity_fixture.json` exercised from six runners —
  Rust reference (`agentstategraph-policy`) plus Python, TS, Go,
  WASM, and C FFI. All six produce identical `Decision.kind` and
  `matched_policy` for the same inputs. Scenario is the POLICY_V1.md
  §22.7 OpenSearch flow with an extra policy ratified-but-future-
  active to guard §1 regressions.

### Changed

- **Session imports unified**. Every binding now imports `Session`
  and `SessionStatus` from `agentstategraph_core` (the canonical
  location since 0.6.5) rather than the `agentstategraph::session`
  facade re-export. No functional change; readability audit.

- Workspace bumped `0.6.75-beta.1` → `0.7.0-beta.1` per the 0.0.25
  cadence. Python + TypeScript binding `Cargo.toml` / `package.json`
  aligned.

- **Clippy `-D warnings` baseline holds** (the 0.6.75 §5 guardrail).
  The `unnecessary_sort_by` pattern from clippy 1.95, caught on CI,
  was fixed in 0.6.75-beta.1 post-release; this milestone adds a
  `collapsible_if` fix in the TypeScript binding's situation helper.

### Deferred to follow-ups (all scheduled per ROADMAP.md)

- **C# / .NET binding** — 0.7.25-beta.1
- **`expires_at` scheduled deactivation** — 0.7.5-beta.1
- **Advanced policy**: cryptographic signing, multi-tenant
  namespace, external Rego/Cedar/WASM evaluator escape hatch —
  0.7.5-beta.1
- **Watch API** — 0.7.75-beta.1
- **AgentStateConsole Phase 1 support** — 0.8.0-beta.1

### Security / design notes

- `check_tokens` is binding-level logic in all five bindings plus
  the MCP server (filters `active()` policies by trigger
  intersection). Candidate for hoisting into `PolicyStore` proper
  in a follow-up so the behaviour lives in one place.

## [v0.6.75-beta.1] — 2026-04-21

Theme: **complete the 0.6 line.** Every deferral flagged in 0.6.0 +
0.6.5 is now closed. Six engineering sections plus a release commit,
each on its own commit per the ROADMAP.md section-granular rule.

### Added

- **Postgres `EpochStore` + `SessionStore`** implementations replace
  the 0.6.5-beta.1 stubs. Schema mirrors SQLite exactly (JSON-as-TEXT);
  tenant isolation via the existing `tenant_id` column pattern; four
  new indexes (`idx_epochs_tenant_status`,
  `idx_sessions_tenant_agent`, `idx_commits_tenant_epoch`,
  `idx_commits_tenant_session`); `ADD COLUMN IF NOT EXISTS` for
  migration safety on `commits.epoch_id` / `session_id`. Seal
  enforcement + session-ended guards identical to SQLite.

- **IndexedDB `EpochStore` + `SessionStore`** implementations
  replace the 0.6.5-beta.1 stubs with the write-through-queue
  pattern. Four new pending queues (`pending_epochs`,
  `pending_sessions`, `pending_commit_epochs`,
  `pending_commit_sessions`) plus four new JS-side load methods
  (`load_epochs`, `load_sessions`, `load_commit_epochs`,
  `load_commit_sessions`). Migration: onupgradeneeded bump from
  IDB v1 → v2 for the four new object stores. 6 new wasm-native
  unit tests.

- **Four new MCP tools**: `enter_epoch`, `exit_epoch`,
  `enter_session`, `exit_session`. Tool count 44 → 48. Thin
  wrappers over the `Repository::{set_,}active_epoch` plumbing
  shipped in 0.6.5 (`05b82af`). `enter_epoch` refuses sealed /
  archived epochs; `enter_session` refuses non-Active sessions.
  Each returns the previous active id for restore-on-scope-exit
  patterns. Typical flow documented in
  `crates/agentstategraph-mcp/README.md` §"Epoch + session
  scoping".

- **`docs/SESSION-API.md`**: audit outcome + migration guide for
  the 0.6.5 `SessionManager::{create, list, get, end}` →
  `Result` break. Contract for downstream bindings when the
  0.7.0 "bring all bindings current" milestone exposes Session
  through Python / TS / Go / WASM / C FFI.

- **`examples/policy_demo.rs`** in `agentstategraph-policy` — a
  runnable walkthrough of the POLICY_V1.md §22.7 OpenSearch
  scenario. Seeds the `/change-control/high-cost-change` policy,
  evaluates three candidate proposals (scores 3/7/9), prints
  the full fallback + approval-task playbook, closes with the
  thesis line and a first-class commit log. Run with
  `cargo run --example policy_demo -p agentstategraph-policy`.

- **`compare` MCP tool now emits `tokens` per handle.** Uses the
  same `infer_tokens_from_diff` helper that `commit_spec` uses
  internally. Agents pre-flighting a promotion can see which
  handles will trip which policies *before* calling `commit_spec`.
  New test `test_compare_tokens_match_commit_spec_inference`
  guards the parity contract.

### Changed

- **Clippy baseline restored: `-D warnings` across the workspace.**
  Pre-existing debt in `agentstategraph-core` (merge / diff /
  object), `agentstategraph-storage` (indexeddb `is_multiple_of`),
  `agentstategraph` (speculation unused bindings, repo test
  binding), and every example fixed. Binding glue crates
  (`bindings/typescript`, `agentstategraph-wasm`) carry a
  crate-level `#![allow(clippy::too_many_arguments)]` with an
  inline comment — exported napi/wasm-bindgen functions mirror the
  JS call shape and can't collapse args. CI `clippy` job loses its
  `continue-on-error` and stops excluding `agentstategraph-wasm` /
  `agentstategraph-napi`. From this release on, `cargo clippy
  --workspace --exclude agentstategraph-python --all-targets --
  -D warnings` is mandatory in CI.

- Workspace bumped `0.6.5-beta.1` → `0.6.75-beta.1` per the
  **0.0.25 cadence** (amended from 0.0.5 on 2026-04-21; see
  `spec/ROADMAP.md`). Python + TypeScript binding `Cargo.toml` /
  `package.json` aligned.

### Fixed

- None of the listed clippy fixes altered behaviour; test counts
  unchanged from 0.6.5-beta.1 modulo the new tests added in this
  release.

### Deferred to follow-ups (all scheduled)

- Policy surface on Py / TS / Go / WASM / C FFI — 0.7.0-beta.1
- C# / .NET binding — 0.7.25-beta.1
- Advanced policy (signing, multi-tenant, external evaluator) —
  0.7.5-beta.1
- Watch API — 0.7.75-beta.1
- AgentStateConsole Phase 1 support — 0.8.0-beta.1

## [v0.6.5-beta.1] — 2026-04-21

### Added

- **Persistent epochs and sessions.** Epochs previously lived in a
  `RwLock<Vec<Epoch>>` on `Repository` and sessions in a
  `RwLock<HashMap>` on `SessionManager`; both vanished on MCP process
  restart. A sealed epoch that doesn't survive a restart defeats the
  compliance story — that's fixed in this release.
- **New storage traits** `EpochStore` and `SessionStore` in
  `agentstategraph-storage` with methods for
  `create` / `seal` / `list` / `get` / `set_commit_epoch` /
  `set_commit_session` / `end_session`. `SqliteStorage` and
  `MemoryStorage` implement both.
- **`commits.epoch_id` and `commits.session_id`** — new nullable
  columns on the commits table so an auditor can roll commits up to
  the epoch or session they landed in. Added via migration-safe
  `ALTER TABLE ADD COLUMN` using a `PRAGMA table_info` check-and-add
  pattern; existing databases open unchanged.
- **Persisted seal enforcement.** `epochs.sealed_commits` is now
  stored (JSON blob). The V8 "no ref mutation to sealed commits"
  guard keeps working across restart.
- **`Repository::active_epoch` / `active_session`** — new
  `RwLock<Option<String>>` knobs with getter + setter. On commit
  finalisation, if an active id is set, the new `set_commit_epoch`
  / `set_commit_session` calls wire the association. MCP tool-level
  `enter_epoch` / `exit_epoch` helpers are a follow-up.
- **`Session` and `SessionStatus` moved into `agentstategraph-core`**
  so the storage crate can reference the types without depending on
  the repo crate. `Epoch` was already there.
- **14 new tests** across four files covering round-trip, restart
  survival, seal enforcement, and migration safety on both SQLite
  and in-memory backends. Workspace now at 357 passing tests.

### Changed

- Workspace bumped from `0.6.0-beta.1` to `0.6.5-beta.1` per the
  0.0.5-increment cadence.
- Python + TypeScript binding `Cargo.toml` / `package.json` aligned
  to `0.6.5-beta.1`.
- **`SessionManager::{create, list, get, end}` now return `Result`**
  so callers can surface `StorageError`. Internal callers (MCP
  server, TypeScript binding, `multi_agent` example) were updated.
  External consumers will need to add `?` / `.unwrap()` on session
  calls — call sites outside the repo haven't been audited.

### Deferred

- **Postgres** and **IndexedDB** backends have stub `EpochStore` +
  `SessionStore` implementations that return
  `StorageError::Backend("not yet implemented")`. Both compile
  cleanly; actual persistence slated for a later milestone (browser
  WASM and Postgres deployments rarely need epoch/session audit
  today).
- MCP tools `enter_epoch` / `exit_epoch` / `enter_session` /
  `exit_session` for setting the active ids from a client. The
  plumbing exists; the tool wrappers are follow-up.
- Auto-rolled dashboards (Stack Viewer, Lens) consuming the new
  columns — server-side readiness is here; front-end work lives in
  AgentStateConsole.

### Security / design notes

- `PERSISTENCE_SPEC.md` and `PERSISTENCE-IMPLEMENTATION-PLAN.md` both
  live in `spec/`. The first is the canonical design; the second
  records what we actually built.
- Speculations stay in-memory by design — they're ephemeral handles
  that become real commits on `commit_spec` promotion.
- Plans and policies were already persisted via the state tree at
  `/plans/*` and `/policies/*`. No change.

## [v0.6.0-beta.1] — 2026-04-21

### Added

- **New crate `agentstategraph-policy`** — the fourth primitive in the family
  (alongside memory, tasks, and migrate). Implements the authorization model
  specified in `strategy/POLICY_V1.md` v1.1: `Policy` with `allow` /
  `deny` / `require_approval` rules over (situation, action, agent_id)
  triples; situation selectors (`Selector::{All, Any, Not, Eq, Ne, Matches,
  Exists, Gt, Gte, Lt, Lte}`); `Decision::{Allow, Deny, RequireApproval,
  NoPolicyMatch}` with `deny > require_approval > allow` precedence;
  proposal → ratify → supersede lifecycle with chained versions; policies
  stored at `/policies/<domain>/<subdomain>/<slug>` as peer to `/plans/`.
  **Proposals are never consulted by the evaluator** — only ratified
  policies are active. 54 tests (17 unit + 36 integration + 1 doctest).

- **Cost-of-change dimension on `Policy`** — new fields
  `triggers: Vec<String>`, `required_fields: Vec<String>`, `severity: Severity`
  per `POLICY_V1.md` §22.2. A `ChangeProposal` carries tokens (e.g.
  `destructive`, `schema-change`, `reindex`, `migration`, `ref-rewrite`,
  `large`) that match against a policy's `triggers`. Missing required
  fields short-circuit to `RequireApproval`.

- **`FallbackAction` enum** (`Block`, `PickAlternative`,
  `LowestRiskAlternative`, `KeepCurrentState`, `DelegateTo`) on every
  `ApprovalRule` per §22.3. This is the "what to do while it waits"
  primitive — policies that require approval can now prescribe a safe
  fallback the agent applies immediately, so operations keep running
  while the approval gate is open.

- **`Task` extensions** (`agentstategraph-tasks`): `payload`,
  `parent_change`, `on_complete: Option<OnCompleteHook>` (variants
  `PromoteChange` / `Named`). Enables the fallback workflow to create
  approval tasks that carry the deferred `ChangeProposal` payload and a
  parent-change back-reference. All fields are `#[serde(default,
  skip_serializing_if = "Option::is_none")]` so legacy tasks deserialize
  unchanged and tasks that don't use them serialize byte-identically to
  the prior shape. 7 new tests including a hardcoded legacy-JSON fixture.

- **9 new MCP tools** in `agentstategraph-mcp`: `policy_propose`,
  `policy_ratify`, `policy_supersede`, `policy_list`, `policy_show`,
  `policy_history`, `policy_evaluate`, `policy_evaluate_change`,
  `policy_check_tokens`. Brings the tool count from 35 to **44**.

- **`commit_spec` gate on policy evaluation** — the speculation promotion
  tool now builds a `ChangeProposal` from the spec handle (with inferred
  tokens from the diff), calls `PolicyStore::evaluate_change`, and only
  promotes on `Allow` or `NoPolicyMatch`. `Deny` and `RequireApproval`
  short-circuit the promotion and return the `Decision` JSON so callers
  can apply the fallback branch. Token inference helpers
  (`infer_change_tokens`, `infer_tokens_from_diff`) are exposed for
  testing and are application logic that lives in the MCP crate, not the
  policy engine.

- **Fail-safe translation at the MCP layer** — new `with_fail_safe(..)`
  server config (default `"deny"`). The engine returns `NoPolicyMatch`
  verbatim; the MCP layer translates per config before returning, while
  still surfacing the original `no_policy_match` kind so callers can
  distinguish "authorized by an explicit allow" from "default policy
  applied."

- **Docs**: `spec/POLICY-IMPLEMENTATION-PLAN.md` (execution plan);
  `docs/POLICY_GUIDE.md` user-facing guide covering authoring,
  ratification, the fallback pattern, composition with speculation, and
  the soft-enforcement model.

### Changed

- Workspace bumped from `0.5.0-beta.1` to `0.6.0-beta.1`. New primitive
  warrants a minor bump.
- Python + TypeScript binding `Cargo.toml` and `package.json` aligned
  to `0.6.0-beta.1`.
- Root `README.md` lists Policy alongside Memory / Tasks / Migrate as
  an engine-level primitive.

### Security / design notes

- **Soft enforcement only** (`POLICY_V1.md` §11). ASG cannot physically
  stop a misbehaving agent — the evaluator tells the agent what's
  allowed; the agent still has to respect the decision. The value is
  clarity of boundary, blame trail, and composition with hard
  enforcement (OPA / Cedar / IAM) at the infrastructure layer. Do not
  market this as "stops rogue agents."
- The thesis line (`POLICY_V1.md` §22.1): _an AI agent that knows when
  to act, when to ask, and what to do while it waits — and all of it
  recorded, auditable, transparent, and sealed for export._

### Deferred to follow-ups

- Bindings for policy types across Py / TS / Go / WASM / C FFI (same
  pattern as the `-tasks` roll-out).
- Console / review UI surfaces for proposal review and the approval
  task queue.
- `ctx policy` CLI subcommand.
- External Rego / Cedar file references as an escape hatch for complex
  rules.
- Time-based activation (`active_from` scheduled go-live).
- Multi-tenant namespace isolation for policies.
- Cryptographic signing of policies.

## [v0.5.0-beta.1] — 2026-04-17

### Changed
- Minor version bump from `0.4.0-beta.3` to `0.5.0-beta.1`. The migration framework, `/_meta/*` guard, and upgrade CLI landed in the 0.4 series but are significant enough to reflect as a minor bump in the release line. No API changes from `0.4.0-beta.3` — same code, larger version number.
- All bindings (Python, TypeScript) aligned to `0.5.0-beta.1`.

## [v0.4.0-beta.3] — 2026-04-17

### Changed
- Aligned Python and TypeScript bindings (both Cargo and package files) to the workspace version `0.4.0-beta.3`. Bindings had been stranded at `0.3.5-beta.2` through the `0.4.0-beta.1` and `0.4.0-beta.2` workspace bumps.

## [v0.4.0-beta.2] — 2026-04-17

### Added
- **New crate `agentstategraph-migrate`** — schema-evolution framework for ASG databases. Provides `Migration` trait, `Registry`, `check()` for startup introspection (returns `UpToDate` / `UpgradeAvailable` / `Downgrade` / `Unversioned` / `Corrupt`), and a `Runner` with `DryRun` and `Apply` modes. First shipped migration (`plan_assignments_sidecar_to_native`) walks legacy `/plan_assignments` entries onto native `Task.assigned_to` and bumps `/_meta/schema_version` atomically. Exit-code constants follow `sysexits.h` spirit (64 / 65 / 70 / 75) for ops tooling.
- **`/_meta/*` reserved path guard** on `Repository::{set, set_json, spec_set, spec_set_json, delete}` and `commit_speculation`. Writes under `/_meta/*` now require `IntentCategory::Migrate` — a new `RepoError::ReservedPath` is returned otherwise. Protects schema metadata from accidental overwrites.
- **`Repository::init()` stamps `/_meta/schema_version`** in its initial commit using a decoupled `SCHEMA_VERSION` constant. The schema version advances only when a migration runs, independent of the crate's release version.
- **`agentstategraph-mcp migrate` subcommand** — one-shot maintenance CLI. Flags: `--db`, `--storage`, `--ref`, `--to`, `--dry-run`, `--yes`, `-h`. Refuses to start the MCP/HTTP surface. Prints per-step status, commit IDs, and final version.
- **Upgrade-path design doc** at `spec/UPGRADE-PATH.md` covering versioning model, migration registry, consumer-side upgrade flow, the sidecar migration as worked example, CLI, and downgrade/rollback semantics.

### Changed
- Workspace version bumped from `0.4.0-beta.1` to `0.4.0-beta.2`.
- `SCHEMA_VERSION` constant in `agentstategraph` is now a literal `"0.4.0"`, decoupled from `env!("CARGO_PKG_VERSION")`. Bump only when a migration advances the on-disk shape.

## [v0.4.0-beta.1] — 2026-04-15

### Added
- **New crate `agentstategraph-tasks`** — shared task-store primitives for plan-rot prevention. Provides `Plan`, `Task`, `TaskStore`, `Proof`, `Verifier` trait, and a full state machine (`pending → in_progress → done`, with proof and blocker enforcement). Multiple ASG consumers share a single implementation instead of reimplementing task types independently. Establishes the pattern for opinionated-but-shared sibling crates in the workspace.
- **`IntentCategory::Plan`** variant added to `agentstategraph-core` — plan/task operations are natively filterable in log and blame queries. Recognized in MCP, HTTP, FFI, and WASM parsers. **Consumer caveat**: the new native variant serializes as `"Plan"`; pre-existing data written as `{"Custom":"Plan"}` still deserializes as the `Custom` variant, so a filter on `IntentCategory::Plan` will NOT match legacy `Custom("Plan")` commits. Normalise at read time if you need unified filtering across the upgrade boundary.
- **`Repository::spec_set_json`** convenience method on the high-level API — mirrors `set_json` for the speculation path, used by `agentstategraph-tasks` for atomic multi-path commits.
- **`Task::assigned_to`** — optional agent-assignment field on `Task`, eliminating the need for consumer-side sidecar storage. New `TaskStore::assign_task`, `unassign_task`, and `next_task_for` methods support assignment-aware task selection. `list_plans_by_status` adds native status filtering.

### Changed
- Workspace version bumped from `0.3.5-beta.2` to `0.4.0-beta.1` (new public crate).

## [v0.3.5-beta.2] — 2026-04-09

### Changed
- **Naming hygiene pass.** Every standalone "StateGraph" reference replaced with the full "AgentStateGraph" across prose, identifiers, symbols, and packages. Eliminates collision surface with LangGraph's `StateGraph` class (the primary primitive LangChain developers use) and Terrateam's Stategraph Terraform backend.
  - Rust: `StateGraphServer` → `AgentStateGraphServer`; MCP tool method names `stategraph_*` → `agentstategraph_*` (all 20 tools); `WasmStateGraph` → `WasmAgentStateGraph`
  - C FFI: all 12 extern symbols renamed (`agentstategraph_new_memory`, `agentstategraph_get`, etc.)
  - Python: class `StateGraph` → `AgentStateGraph`
  - TypeScript: class `StateGraph` → `AgentStateGraph`; npm package `stategraph` → `agentstategraph`
  - Go: package `stategraph` → `agentstategraph`; struct and files renamed; module path `github.com/agentstatelabs/agentstategraph/bindings/go`
  - JSON Schema extensions: `x-stategraph-*` → `x-agentstategraph-*`
  - URI scheme: `stategraph://` → `agentstategraph://` (spec)
  - MCP server key in config examples: `"stategraph"` → `"agentstategraph"`
  - Default SQLite path: `./stategraph.db` → `./agentstategraph.db`
  - Default WASM IndexedDB name: `"stategraph"` → `"agentstategraph"`
  - Spec file: `spec/STATEGRAPH-RFC.md` → `spec/AGENTSTATEGRAPH-RFC.md`
  - Repository URL in `Cargo.toml` points to `github.com/agentstatelabs/agentstategraph`

### Added
- **Sharpened positioning.** README and landing page now lead with the one-sentence Git-analogy framing: *"AgentStateGraph is to agent state what Git was to source code — a content-addressed, branchable, blameable state primitive, designed from the ground up for AI agents as the primary actor."* Followed by an explicit "what it is not" paragraph: not a Terraform replacement (wrong actor model), not a LangGraph helper (different layer of the stack), but a state primitive on which next-generation IaC, GitOps, and agent-native ops tooling can all be built.
- **Disambiguation page** at `site/src/content/docs/compare.md` — "AgentStateGraph vs. Stategraph vs. LangGraph's StateGraph." Three-column comparison table covering actor model, data model, branching, intent/reasoning, blame, audit surface, language bindings, primary interface, storage backends, and closest analogy. Linked from site nav (Getting Started) and the README.
- **Landing page rework:** hero tagline carries the verbatim Git-analogy framing; new "The vision" and "What it is not" sections above the cards; compare link in the hero actions.
- **CONTRIBUTING.md Naming section** stating the hygiene rule for future contributors, including the no-ASG convention (collides with AWS Auto Scaling Groups).

### Fixed
- **Previously leaked short forms** in: MCP server key shown in README config example (visible on-screen as `mcp__stategraph__…` during recorded demos), Rust struct names, crate descriptions, doc comments across all six crates, spec file, Python/TypeScript/Go/Rust/WASM examples, browser demo, blog post, and all site guides.

## [v0.3.0-beta.1] — 2026-04-09

### Status
**Beta** — Specification complete, all features implemented and tested. Not yet published to crates.io / PyPI / npm. Awaiting community feedback.

### Specification
- Complete RFC at `spec/STATEGRAPH-RFC.md` (~2200 lines, 12 sections)
- Sections: Core Data Model, Intent Lifecycle, Authority/Delegation, Resolution Reporting, Sub-Agent Orchestration, Schema System, Epochs/Registry, MCP Interface, Architecture, Reference Implementation, Open Questions

### Implementation (137 tests passing)

#### Core (`agentstategraph-core`)
- Content-addressed objects (Atom, Node) with BLAKE3 hashing
- Commit type with full provenance: agent_id, authority, intent, reasoning, confidence, tool_calls
- Intent system: category (Explore/Refine/Fix/Rollback/Checkpoint/Merge/Migrate), description, tags, lifecycle
- Authority and delegation chains
- Resolution reporting with deviations and outcomes
- Notification policy
- Path addressing (JSON-path style)
- Structured diff engine (typed DiffOps, not text)
- Three-way merge engine with conflict detection
- Schema system with x-agentstategraph-merge hints (CRDT-inspired)
- Intent lifecycle state machine
- Composable query interface
- Blame operation (who changed what and why)
- Epochs (sealable, tamper-evident audit bundles)

#### Storage (`agentstategraph-storage`)
- ObjectStore, CommitStore, RefStore traits
- In-memory backend
- SQLite backend (durable, single file)
- IndexedDB backend (browser, via WASM)
- Pluggable design — add custom backends

#### High-Level API (`agentstategraph`)
- Repository handle ties core + storage
- Get/set/delete by JSON path
- Branch create/delete/list with namespacing
- Three-way merge (CAS-based concurrency)
- Speculative execution (O(1) branching, instant discard)
- Sub-agent sessions with parent-child hierarchy and path scoping
- Watch/subscribe system for reactive agents
- 9 reference implementation examples

#### MCP Server (`agentstategraph-mcp`)
- 20 MCP tools exposing the full API over stdio
- Tools: get, set, delete, branch, merge, diff, log, blame, query, speculate, compare, commit_speculation, discard_speculation, create_epoch, seal_epoch, list_epochs, sessions, etc.
- Connect from any MCP-compatible agent (Claude, GPT, etc.)
- CLI: `agentstategraph-mcp` binary

#### Language Bindings
- **Rust**: native crate (137 tests)
- **Python** (`agentstategraph_py`): PyO3 bindings via maturin
- **TypeScript/Node** (`agentstategraph`): napi-rs bindings
- **Go**: CGo bindings via agentstategraph-ffi
- **C ABI** (`agentstategraph-ffi`): cdylib + staticlib
- **WASM** (`agentstategraph-wasm`): wasm-bindgen for browser/Deno/Node

### Documentation
- Live site at agentstategraph.dev (Astro Starlight)
- 13 documentation pages: Introduction, Quick Start, Core Concepts, MCP Server guide, Python guide, TypeScript guide, Go guide, WASM/Browser guide, MCP Tools reference, RFC, blog
- Blog post: "The Missing Primitive for AI Agent Infrastructure"
- README, CONTRIBUTING.md, PUBLISHING.md
- Reference implementations in `examples/`

### CI/CD
- GitHub Actions: tests, clippy, fmt, WASM build, Go tests
- Site auto-deploys to GitHub Pages on push
- All checks green

### Known Limitations
- Not yet published to crates.io / PyPI / npm
- No conformance test suite for third-party implementations yet
- Schema merge engine doesn't yet apply CRDT hints automatically (annotations parsed but not enforced)
- No remote sync protocol (single-instance only)
- No commit signing yet
- Time-travel queries deferred

## [v0.1.0] — 2026-04-04

### Added
- Initial RFC specification
- Core implementation in Rust
- Basic MCP server
- Initial bindings for Python and TypeScript

## Upcoming (0.4.0)

- Publish to crates.io, PyPI, npm
- Schema merge hint enforcement
- Conformance test suite
- Bisect operation completion
- intent_tree() traversal
- Watch/subscribe MCP integration
