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

One caller's handle on a repository (DESIGN.md Plan F t-012). It works in the context's namespace and stamps the context's agent, principal, delegation and device on every commit. `call` runs any operation of the shared set (`WasmScopedRepository.operations()`); `get`, `set` and `delete` are typed shortcuts. Handles allow every operation, as a plain repository's do: one can read another namespace's commit by id.

The methods that take a `namespace` act through a handle for it, so a speculation made in a namespace is found again by its id.

```js
const team = asg.scoped(JSON.stringify({ agent_id: 'agent/planner', namespace: 'team-a' }))
team.call('init')
team.set('/plan', JSON.stringify({ steps: 3 }), 'draft the plan')
```

## License

Licensed under either of
[Apache License, Version 2.0](https://github.com/agentstatelabs/agentstategraph/blob/main/LICENSE-APACHE)
or [MIT license](https://github.com/agentstatelabs/agentstategraph/blob/main/LICENSE-MIT),
at your option.
