# Binding release policy

ASG bindings are versioned with Core, but they are not generated from the Rust
API and therefore do not update automatically. Before 0.9.20 this allowed a
binding to build successfully while silently missing newer Core capabilities.

`bindings/capabilities.json` is now the release contract. It records every
supported language, the capability groups each one fully or partially exposes,
known unavailable groups, and the Core version for which the audit was done.
The classification is deliberately honest: a shared version number means
compatibility with that release, not automatic feature parity.

## Release gate

Run:

```sh
scripts/check-binding-capabilities.py
```

The check fails when:

- the workspace version changes without a fresh binding review;
- a binding or capability is omitted from the matrix;
- an advanced C ABI operation is declared without a Swift wrapper;
- the C declarations used by Go and Swift drift apart.

Both GitLab and GitHub CI run this check. A release version bump must therefore
include an updated matrix, even when the decision is that a capability remains
unavailable in a tracked binding. This prevents silent drift while allowing
language-specific support tiers to remain explicit.

## Stable native contract

Advanced native operations use three stable C symbols:

- `agentstategraph_repository_capabilities`
- `agentstategraph_fork_namespace`
- `agentstategraph_repository_call`

The call takes an operation name and JSON request and returns JSON. Swift adds
strongly typed models and methods over this ABI.

Scoped handles (DESIGN.md Plan F t-012) use four more:

- `agentstategraph_scoped`, which makes one caller's handle from a JSON
  context and reports a refused context through `error_out`;
- `agentstategraph_scoped_call`, which runs an operation of the shared set and
  answers `{"ok": ...}` or `{"error": ..., "code": ...}`;
- `agentstategraph_scoped_operations` and `agentstategraph_scoped_free`.

Checked handles (DESIGN.md Plan F, "checked handles in the bindings") use four
more:

- `agentstategraph_guarded`, which opens a guarded repository from JSON
  options and reports refused options through `error_out`;
- `agentstategraph_guarded_scoped`, which makes a checked handle, an ordinary
  `SgScoped` that `agentstategraph_scoped_call` and `agentstategraph_scoped_free`
  take;
- `agentstategraph_guarded_audit_drain`, which answers `{"ok": {"events": [...],
  "dropped": n}}`, or an error when the repository records no audit;
- `agentstategraph_guarded_free`.

The operation set is `agentstategraph::ops` in the core crate, so the C ABI and
the direct Rust bindings run the same code. Every binding exposes it as
`scoped(context)` with a generic `call` plus typed `get`, `set` and `delete`. Go and .NET can adopt the same
contract without adding dozens of one-off exported symbols. Direct Rust
bindings (Python, TypeScript, and WASM) still implement idiomatic wrappers, but
must classify the same capability groups.

## Checklist for every release

1. Run the capability check before changing the version.
2. Review the Core changelog and public `Repository` surface for additions or
   signature changes.
3. Add any new capability or advanced operation to the manifest and ABI.
4. Update each binding's status and tests. An explicit `unavailable` entry is
   acceptable for a tracked binding; an unreviewed omission is not.
5. Run the Rust workspace tests and each language binding suite.
6. Bump `reviewed_core_version` only after the review is complete, and in the
   `release-prep` commit itself — a follow-up commit tags nothing (see
   [RELEASE.md](../RELEASE.md)).
7. Build and smoke-test published artifacts, including the Swift XCFramework,
   before creating the final tag.
8. **After the release lands, check the site's version strings.** CI updates
   the live version; the no-JS fallback and the SwiftPM pin are edited by hand
   — see [RELEASE.md](../RELEASE.md).

## After the release

The marketing site's version strings are partly automatic (CI publishes the
current version) and partly hand-edited (the no-JS fallback and the SwiftPM
pin). That checklist lives in [RELEASE.md](../RELEASE.md) — it is release
mechanics, not binding policy.

## Current audit — 1.3.0

Done on 2026-10-13 for `v1.2.8..v1.3.0`, before the release, and recorded in its `release-prep` commit. 1.3.0 brings Postgres parity (Plan D), the HTTP server's hardening (Plan E) and telemetry (Plan H). **No capability changes status in any binding.**

**The binding surfaces didn't change.** Nothing under `crates/agentstategraph-ffi`, `crates/agentstategraph-wasm` or `bindings/` changed, apart from the version strings `release.sh` sets. No advanced ABI operation is added, removed or re-signatured: `advanced_abi_contract_version` stays 1, at **39 operations**.

**What's new in Core is Rust-only:**

- `code()` on `RepoError`, `StorageError`, `TreeError` and `SpecError`;
- `Repository::with_branch_refs_only`, `commit_trace`, `blame_with_trace`, `store_totals` and `undistilled_commits`;
- `link_commits_to_traces` and `emit_commit_events`;
- storage trait methods, each with a default: `leaf_index_*`, `store_totals`, `put_commit_traced`, `set_commit_trace` and `get_commit_trace`.

No binding calls them. Bindings surface repository errors as message strings, and the messages haven't changed, so the codes are additional.

**What a binding consumer observes through `Repository`:**

- **`RepoError::CommitRefNotAllowed`** is new, but it's raised only for a repository built `with_branch_refs_only`. That is the HTTP server's handling of namespace-bound keys, and no binding builds one.
- **The library now records spans and metrics** through the `tracing` and `metrics` facades. With no subscriber or recorder installed, as in every binding, they do nothing.
- **Commit trace links are recorded only once a program sets a source,** and no binding sets one. SQLite stores gain an empty `commit_traces` table, which older versions ignore.
- **Postgres is a storage backend, not a capability in the matrix.** The bindings open SQLite or in-memory stores, as before.
- **WASM:** `agentstategraph` now depends on `tracing` and `metrics`. `cargo check -p agentstategraph-wasm --target wasm32-unknown-unknown` passes. Durations aren't measured there, because `Instant::now` would panic.

1.2.6 to 1.2.8 were reviewed in their `release-prep` commits. None changed a capability's status or the ABI.

1.3.1 was reviewed in its `release-prep` commit (`v1.3.0..v1.3.1`). Nothing under `crates/agentstategraph-ffi`, `crates/agentstategraph-wasm` or `bindings/` changed apart from the version strings. The one Core change is Rust-only and behind the `postgres` feature: `PostgresStorage::pool`, `tenant_id` and `run`, and the re-exported `oxtel_sql` and `tokio_postgres` crates. No binding opens a Postgres store, so no capability changes status and the ABI stays at 39 operations.

1.3.2 was reviewed in its `release-prep` commit (`v1.3.1..v1.3.2`). Nothing under `crates/agentstategraph-ffi`, `crates/agentstategraph-wasm` or `bindings/` changed apart from the version strings. Core now reads and writes subtrees through `batch_get_objects` and `batch_put_objects`: the results and object ids are the same, with fewer storage calls, and backends without batch overrides (memory, IndexedDB) make the same single calls through the trait defaults. `Repository::get_json_many` and `TaskStore::list_plans_with_tasks` are Rust-only additions that no binding calls. No capability changes status and the ABI stays at 39 operations.

1.4.0 was reviewed in its `release-prep` commit (`v1.3.2..v1.4.0`). `TaskStore::set_title` is new in Core, and every binding wraps it: the C ABI's `agentstategraph_taskstore_set_title`, declared in the Go and Swift headers, `SetTitle` in Go and .NET, `setTitle` in Swift, `set_title` in Python and Node, and `tasksSetTitle` in WASM, each shaped like that binding's `set_priority`. It is a plain C function, not an advanced ABI operation, so the ABI stays at 39 operations. `set_blockers` now refuses a cycle with the new `TaskStoreError::BlockerCycle`, and `set_title` a blank title with `TitleRequired`; bindings surface both as error strings, as they do every task error. `tasks` stays `full` in every binding.

1.4.1 was reviewed in its `release-prep` commit (`v1.4.0..v1.4.1`). Nothing changed apart from the version strings. It exists to ship the Swift XCFramework 1.4.0 lacked: that release's `prepare-swift-release` job failed downloading the built artifact from GitHub, so v1.4.0's `Package.swift` still pins 1.3.2's XCFramework, whose header has no `agentstategraph_taskstore_set_title`. No capability changes status and the ABI stays at 39 operations.

1.4.2 was reviewed in its `release-prep` commit (`v1.4.1..v1.4.2`). Nothing under `crates/agentstategraph-ffi`, `crates/agentstategraph-wasm` or `bindings/` changed apart from the version strings. The one Core change is Rust-only and behind the `postgres` feature: `PostgresStorage::for_tenant`, which opens another tenant on the same connection pool. No binding opens a Postgres store, so no capability changes status and the ABI stays at 39 operations.

1.5.0 was reviewed in its `release-prep` commit (`v1.4.2..v1.5.0`). Nothing under `crates/agentstategraph-ffi`, `crates/agentstategraph-wasm` or `bindings/` changed apart from the version strings. Every Core change is Rust-only and behind the `postgres` feature: row-level security (`set_row_security`, `row_security`, the tenant policies of schema version 5), `tenant_pool` and `TenantPool`, and `pool` deprecated. No binding opens a Postgres store, so no capability changes status and the ABI stays at 39 operations.

1.5.1 was reviewed in its `release-prep` commit (`v1.5.0..v1.5.1`). Three changes reach the bindings. **Sync** is a new capability. The C ABI gains six advanced ABI operations, `remote.list`, `remote.add`, `remote.remove`, `sync.fetch`, `sync.push` and `sync.pull`, dispatched through `agentstategraph_repository_call` and wrapped by Swift's `AdvancedRepository`, so the ABI goes from 39 to 45 operations and the headers gain no symbols for them. Python and TypeScript gain `remote_add`, `remotes`, `remote_remove`, `fetch`, `push` and `pull`. `sync` is `full` in Rust, C, Swift, Python and TypeScript, and `unavailable` in WASM, Go and .NET. The C ABI, Python and TypeScript now link `agentstategraph-sync-http` with its `client` feature (ureq and rustls) for the network calls. **Closing a plan** reaches every binding: `agentstategraph_taskstore_close_plan` in C, declared in the Go and Swift headers; `close_plan` in Python, `closePlan` in TypeScript and Swift, `ClosePlan` in Go and .NET, and `tasksClosePlan` in WASM. Plans read from every binding carry `summary`, `closed_at` and `closed_by`. **Task notes**: `TaskStore::set_notes` and `AddTaskOptions::notes` are wrapped by two new plain C functions, `agentstategraph_taskstore_set_notes` and `agentstategraph_taskstore_add_task_with_notes` (which is `add_task_ex` plus `notes`; `add_task_ex` keeps its signature), declared in both headers. On top of them come `set_notes` and a `notes` argument in Python, TypeScript and WASM, `setNotes` and `AddTaskOptions(notes:)` in Swift, `SetNotes` and `AddTaskOptions.Notes` in Go, and `SetNotes` and `AddTaskOptions(Notes:)` in .NET. Every binding's task gains `notes`, and Go, Swift and .NET add tasks through `add_task_with_notes`. The new `TaskStoreError::NotesTooLong` reaches the bindings as an error string, like every task error. `tasks` stays `full` everywhere. Every binding's suite passed locally against this tree. .NET passed 80 of 82; the 2 failures are already on main and fixed by agentstategraph!120.

1.5.2 was reviewed in its `release-prep` commit (`v1.5.1..v1.5.2`). Nothing under `crates/` changed apart from the version strings, so the C ABI, the WASM build and both headers are as in 1.5.1, with 45 operations. Only .NET changed. Its `PolicyStore.Evaluate` and `EvaluateChange` now call the C ABI's existing `agentstategraph_policy_evaluate_scoped` and `agentstategraph_policy_evaluate_change_scoped`, as Go does, so a tenant with no policy of its own falls back to the global ones. `Sign` returns the C ABI's envelope instead of throwing. `policy` was already `full` in .NET and stays so; no capability changes status. CI now runs the .NET suite, which passes 83 of 83 on .NET 8 and 10.

1.5.4 was reviewed in its `release-prep` commit (`v1.5.3..v1.5.4`). Nothing reaches the bindings' API: the one change is in the core, where the epoch-seal check runs only for a move of `main` that doesn't build on its head (`seal_check_needed`). A rewind of `main` past a seal is refused as before, and every other write skips a check whose result was ignored or couldn't fail. The C ABI keeps its 45 operations, the headers are unchanged, and no capability changes status. Locally the TypeScript suite passes 42 of 42 and the Python suite 47, with 1 skipped (policy verify). Swift's suite runs in GitHub CI.

1.5.3 was reviewed in its `release-prep` commit (`v1.5.2..v1.5.3`). One change reaches the bindings: `sync.pull` takes `allow_unrelated`, which joins a local branch whose history shares no commit with the remote's (`Repository::join`, through `agentstategraph_sync_http::named::join`). In the C ABI it's an optional field of the `sync.pull` request, so the operation count stays 45 and the headers are unchanged. Swift's `pull(from:ref:description:agentId:allowUnrelated:)`, Python's `pull(..., allow_unrelated=False)` and TypeScript's `pull(remote, reference, description, agent, allowUnrelated)` pass it through, defaulting to a plain pull. The rest of 1.5.3 is Rust-only: `Repository::merge_unrelated`, `join`, `join_fetched`, `keep_epochs_local` and `local_epochs`, and seal checks that skip commits a store never held. No capability changes status. The C ABI's sync test adds a join; locally the TypeScript suite passes 42 of 42 and the Python suite 47, with 1 skipped (policy verify). Swift's suite runs in GitHub CI.

1.6.0 was reviewed in its `release-prep` commit (`v1.5.4..v1.6.0`). Commits can carry a `device`, and four changes reach the bindings, all additive:

- **Log and query output.** The C ABI's `agentstategraph_log`, the `query.commits` operation, WASM `log`, and Python's and TypeScript's `log` and `query` emit a `device` key next to the agent. It is `null` when the commit has none. Blame entries carry `device` only when the commit has one.
- **Typed records.** Swift's `LogEntry` and `CommitQueryResult` gain `device: String?`, decoded when present. .NET's `Commit` record gains a `Device` init property, which leaves its positional constructor unchanged.
- **The FFI's JSON commit options** (`set_cas`, `merge.checked`, `spec.commit`) take an optional `device` field. It's a request field, not an operation, so the ABI stays at 45 operations and the headers are unchanged.
- **Commit ids and stored commits from earlier versions are unchanged,** since a commit without a device hashes as before.

Setting a device from Python, TypeScript, WASM, Go or .NET writes, from the MCP tools or from the HTTP server waits for Plan F t-007. The rest of 1.6.0 is Rust-only: `CallContext`, `CommitOptions::with_device`, `TaskStore::with_context` and `PolicyStore::with_context`. No capability changes status. Locally, the TypeScript suite passes 42 of 42 and the Python suite 47, with 1 skipped (policy verify). The .NET suite passed in the MR's `dotnet` job. Swift's suite runs in GitHub CI.

1.7.0 was reviewed in its `release-prep` commit (`v1.6.0..v1.7.0`). Nothing under `crates/agentstategraph-ffi`, `crates/agentstategraph-wasm`, `crates/agentstategraph-mcp` or `bindings/` changed apart from the version strings, so the C ABI keeps its 45 operations and the headers are unchanged. The one change is Rust-only (agentstategraph!128): the taint family and epoch create, seal and archive gain `*_with_context` variants, and `ContextReminderStore` is a `ReminderStore` that commits as one caller, so those commits can carry a device. The methods the bindings call are unchanged and commit as before: a taint as its params' agent, an epoch or reminder write as `system`, with no device. No capability changes status. Locally, the TypeScript suite passes 42 of 42 and the Python suite 47, with 1 skipped (policy verify). Swift's suite runs in GitHub CI.

1.8.0 was reviewed in its `release-prep` commit (`v1.7.0..v1.8.0`). Nothing under `crates/agentstategraph-ffi`, `crates/agentstategraph-wasm` or `bindings/` changed apart from the version strings, so the C ABI keeps its 45 operations and the headers are unchanged. Plan F's handles (`ScopedRepo`, `GuardedRepository`, `Authorizer`, `AuditSink`, `PolicyAuthorizer`) are Rust-only for now. The bindings still offer `fork_namespace`, and exposing `scoped` to them is a later task. What a binding sees through a plain `Repository` is unchanged:

- Plain calls still use the repository's active session, epoch and namespace, and a `fork_namespace` fork still gets its own speculations.
- A plain repository's speculations have no owner, so the `spec.*` operations and every binding's speculation calls see the same speculations as before, under the same limit.
- `RepoError::Denied`, `AuditFailed` and `InvalidContext` come only from a handle, and `/policies` is closed only to handles, so the bindings' writes and policy calls work as before.
- SQLite schema version 2 adds the namespace commit index's two tables. It's an expand migration, so an older binding still opens a store this release has opened. Each ref move asks whether its namespace's set is built. No binding builds one, so that one lookup is the only extra work.
- No binding links `agentstategraph-policy-cedar`, so its move to in-process Cedar doesn't reach them, and no binding opens a Postgres store.

The MCP server, which isn't a binding in the matrix, now acts through a handle per call. The CHANGELOG lists what changes for its clients. No capability changes status. `cargo check -p agentstategraph-wasm --target wasm32-unknown-unknown` passes. Locally, the TypeScript suite passes 42 of 42 and the Python suite 47, with 1 skipped (policy verify). The .NET suite runs in CI's `dotnet` job and Swift's in GitHub CI.

## Earlier audit — 1.2.5 (retrospective)

`reviewed_core_version` moved to 1.2.5 on 2026-09-29 in the release-prep commit
`446ae43`, but that commit recorded **no audit conclusions**. What follows is a
retrospective check of `v1.2.4..v1.2.5`, done on 2026-09-30 after the release
shipped — not the review the gate exists to force. The next release needs a
real one, recorded in its release-prep commit.

1.2.5 is three **behavioural** fixes in Core: every ref write now lands by
compare-and-swap and rebuilds on a head another writer moved;
`commit_speculation` three-way merges onto the current head instead of
reverting writes made after the fork; and a merge keeps a subtree both sides
created instead of dropping one. Nothing under `crates/agentstategraph-ffi`,
`crates/agentstategraph-wasm`, `crates/agentstategraph-mcp` or `bindings/`
changed apart from version strings and the generated Swift release manifest.
No advanced ABI operation is added, removed, or re-signatured:
`advanced_abi_contract_version` stays 1, at **39 operations**.

What a binding consumer observes, through `Repository` and without per-binding
work:

- `speculation.commit`, and the direct bindings' `commit_speculation`, keep
  writes that landed on the base ref after the fork. Conflicting leaves still
  resolve to the speculation, so there is no new conflict error.
- Any write can now fail with `write conflict: ref moved before CAS could land`
  once 256 swap attempts have lost; before, only `set_json_cas` could. Every
  binding surfaces repository errors as message strings (a JSON error from C,
  `RuntimeError` in Python, an `Error` reason in TypeScript, a thrown string in
  WASM), so this is a new message, not a new error type.

The one new public method, `SpeculationManager::commit_with_base`, is Rust-only:
bindings reach speculation through `Repository`, never `SpeculationManager`, and
Rust already classifies `speculation` as `full`. **No capability changes
status in any binding.**

The asymmetry recorded for 1.1.1 still stands: there is still no
`epoch.list.all` operation, so C and Swift have no cross-workspace epoch
listing.

## Superseded audits — 1.2.0 to 1.2.4

Each was recorded in the commit that moved `reviewed_core_version`; none changed
a capability's status or the 39-operation ABI.

- **1.2.4** (2026-09-24, `4a362ac`). The merge base became linear; the change
  is internal to it. `merge.base`, `merge.preview` and `merge.checked` keep
  their request and response shapes and return the same results, and the only
  lines changed under the FFI, MCP, WASM or bindings trees since 1.2.3 were
  version strings.
- **1.2.3** (2026-09-23, `0405e0c`). The sweep fix changes how `gc.sweep`
  executes — it holds the write lock from keep-set to last delete — not its
  shape. `history_gc_lock_writers`, `history_gc_unlock_writers` and
  `history_unpin_legacy_milestones` are Rust-only; nothing in the FFI, WASM,
  MCP server or any binding calls them.
- **1.2.2** (2026-09-23, `102b91c`). The FFI does dispatch the changed surface
  (`explore.history`, `gc.dry_run`, `gc.sweep`, `gc.vacuum`), but opt-in
  checkpoint pinning alters what a sweep reclaims, not what a binding can
  reach, and `explore.history`'s new per-milestone `git_sha` is additive. This
  review landed after the prep commit instead of in it, so the release needed
  an empty `release-prep` commit to tag (see [RELEASE.md](../RELEASE.md)).
- **1.2.1** (2026-09-03, `e8d8dae`). Fixes to four accidental first-parent
  surfaces and to namespace attribution, all in existing methods. The ones
  reachable over the ABI (`explore.commit_graph`, `explore.stats`) improve for
  every binding with no binding change.
- **1.2.0** (2026-09-03, `9e2eb56`). `log_dag` is new and Rust-only, which looks
  like it should demote `commit_query` to `partial` for C, Swift, Python and
  TypeScript. It does not: their commit queries already reach
  `query_commits_paged` (over the ABI, `query.commits` dispatches to
  `repo.query_commits`), the very function this release moved to the DAG walk,
  so they gained full-DAG results without a binding change. `log_dag` is a
  convenience that gates no data. This review also landed after its prep
  commit, and v1.2.0 was tagged by the empty re-trigger `da5382a`.

## Superseded audit — 1.1.2 (full pass)

`reviewed_core_version` moved to 1.1.2 on 2026-08-28 after a **full step 1–6
pass**, not a re-affirmation.

1.1.2 is a **behavioural** fix, not a shape change: `epoch_binds_namespace` no
longer treats an epoch with no recorded owner as binding the default workspace.
No signature moves, no method is added or removed, and no binding's surface
changes. The `epochs` capability group is unchanged, so every binding keeps its
classification and the manifest stays at **39 operations**.

What a binding consumer observes: an epoch that carries no namespace stops
vetoing writes and stops appearing in any workspace's listing. That is the
correction — it previously vetoed the default workspace unsatisfiably — and it
reaches every binding equally, through `Repository`, without any per-binding
work.

The asymmetry recorded for 1.1.1 still stands: C and Swift have no
cross-workspace epoch listing, because `list_all_epochs` was never added to the
ABI. Closing it means an `epoch.list.all` operation, which is a contract change
and belongs in its own review.

## Superseded audit — 1.1.1 (full pass)

`reviewed_core_version` moved to 1.1.1 on 2026-08-28 after a **full step 1–6
pass**. 1.1.1 adds one `Repository` method, `assign_epoch_namespace`, which
settles ownership on an epoch sealed before epochs carried a namespace.

**It is deliberately not an ABI operation, and no binding exposes it.** The
advanced ABI is a stable native contract dispatched by operation name for C,
Swift, Go and .NET — it is not a mirror of every Rust method. This one is a
one-time store-maintenance primitive for an embedder that owns the database and
knows, from its own epoch-id convention, where legacy epochs belong. A consumer
reached through the ABI is not re-attributing epochs in a store it does not own.
The `epochs` capability group is unchanged, so the manifest stays at **39
operations** and every binding's classification is unaffected.

**Known asymmetry carried over from 1.1.0, recorded here rather than left
implied.** 1.1.0 scoped `Repository::list_epochs` to the active workspace and
added `list_all_epochs` for the cross-workspace view. That method reached the
direct Rust bindings (python, typescript, wasm) but was *not* added to the ABI,
so **C and Swift have no cross-workspace epoch listing**. They classify
`namespaces` as `full`, so they can scope a listing to any workspace they name,
but cannot obtain the unscoped list in one call. This was not flagged in the
1.1.0 audit and should have been. Closing it means adding an `epoch.list.all`
operation to the ABI, which is a contract change and belongs in its own review,
not a patch release.

## Superseded audit — 1.1.0 (full pass)

The full step 1–6 review for 1.1.0 was completed on 2026-08-27 — a real
audit, not a re-affirmation, because 1.1.0 carries real surface changes.
`reviewed_core_version` is bumped in the `release-prep` commit itself: the
capability check requires it to equal the workspace version, so it cannot
move ahead of the version bump.

**What changed in Core.** Epochs gained an explicit `EpochScope`
(`All`/`Branch`/`Plan`/`Workspace`), a persisted `seal_hash`, and a `namespace`.
`EpochEntry` gained `scope` and `namespace`. `EpochStore::seal_epoch` takes the
seal hash — a storage-trait change, not a binding surface. `Repository`
signatures are unchanged; `create_epoch_scoped` and `list_all_epochs` are new.

**The one behavioural change that reaches bindings.** `Repository::list_epochs`
is now scoped to the active workspace, where it previously returned every epoch
in the store. That silently degraded the three bindings classifying `epochs` as
`full` while classifying `namespaces` as `unavailable` — python, typescript and
wasm — because they cannot select a workspace and so could no longer reach any
epoch outside the default one.

Rather than demote them to `partial`, each of the three now exposes
`list_all_epochs`, restoring the cross-workspace view. `epochs` therefore stays
`full` for them, honestly. rust, c and swift classify `namespaces` as `full` and
were unaffected; go and dotnet classify `epochs` as `unavailable` and have no
epoch surface to change.

No new capability group or ABI operation was added, so the manifest's capability
list and the advanced ABI contract are unchanged at 39 operations.

## Superseded audit — 0.9.21, re-affirmed for 1.0.0

`reviewed_core_version` was moved to 1.0.0 on 2026-08-24 by **re-affirmation,
not a fresh audit**: the diff between v0.9.24 and the 1.0.0 release commit was
two lines of `.gitignore`, with no changes under `bindings/`, no FFI or header
changes, and no public API changes — so the classification below still held.

The next release with real surface changes needs the full step 1–6 pass, not
another re-affirmation.


C and Swift now expose the ThreadWeaver-critical advanced surface: namespaces,
CAS writes, safe merge inspection, state exploration/search, commit queries,
atomic speculation, sessions, and epochs. Python and TypeScript already expose
speculation, queries, sessions, and epochs. WASM exposes speculation, sessions,
and epochs. Go and .NET remain on the older C repository surface. The matrix is
the authoritative backlog for closing those gaps.

Core's `Schema` validation type is not yet integrated into `Repository`; it is
marked partial in Rust and unavailable in the language bindings. It should not
be advertised as binding parity until Core has a repository-level schema
registration and validation lifecycle.
