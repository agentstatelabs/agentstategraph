# agentstategraph-wasm

WASM bindings for AgentStateGraph, for browsers, Deno and Node, built with
`wasm-bindgen`. Persistence in the browser goes through IndexedDB.

```js
import init, { WasmAgentStateGraph } from './agentstategraph_wasm.js'
await init()
const asg = new WasmAgentStateGraph()
asg.set("/name", "my-cluster", "Checkpoint", "init")
asg.get("/name")  // → '"my-cluster"'
```

Part of [AgentStateGraph](https://github.com/agentstatelabs/agentstategraph). Most applications depend on the
[`agentstategraph`](https://crates.io/crates/agentstategraph) crate, which
re-exports the core types and storage backends.

## Scoped handles

One caller's handle on a repository (DESIGN.md Plan F t-012). It works in the context's namespace and stamps the context's agent, principal, delegation and device on every commit. `call` runs any operation of the shared set (`WasmScopedRepository.operations()`); `get`, `set` and `delete` are typed shortcuts. A plain repository's handles allow every operation, so one can read another namespace's commit by id; a guarded repository's are checked (below).

The methods that take a `namespace` act through a handle for it, so a speculation made in a namespace is found again by its id.

```js
const team = asg.scoped(JSON.stringify({ agent_id: 'agent/planner', namespace: 'team-a' }))
team.call('init')
team.set('/plan', JSON.stringify({ steps: 3 }), 'draft the plan')
```

### Checked handles

`asg.guarded(optionsJson)` opens a guarded repository whose handles are checked (DESIGN.md Plan F, "checked handles in the bindings"). Under the `own_namespace` authorizer a handle reads another namespace's commits as not found. Under `policy` every call is judged by the store's ratified policies, Cedar included, and a call no policy decides is refused with code `denied` (unless `allow_unmatched`). With `audit`, every decision and outcome is held until the host drains it; an unknown option is refused.

```js
const guarded = asg.guarded(JSON.stringify({ authorizer: 'policy', audit: true }))
const alice = guarded.scoped(JSON.stringify({ agent_id: 'agent/alice', namespace: 'team-a', groups: ['team-a'] }))
alice.set('/plan', JSON.stringify({ steps: 3 }), 'draft the plan') // if refused: throws "denied: ..."
JSON.parse(guarded.audit_drain()) // { events: [...], dropped: 0 }
```

## License

Licensed under either of
[Apache License, Version 2.0](https://github.com/agentstatelabs/agentstategraph/blob/main/LICENSE-APACHE)
or [MIT license](https://github.com/agentstatelabs/agentstategraph/blob/main/LICENSE-MIT),
at your option.
