# agentstategraph (Python)

Python bindings for [AgentStateGraph](https://github.com/agentstatelabs/agentstategraph).

## Install

```bash
pip install maturin
maturin develop --release
```

## Versioned state

```python
from agentstategraph_py import AgentStateGraph

asg = AgentStateGraph()                     # in-memory
asg = AgentStateGraph("./state.db")         # SQLite

asg.set("/name", "my-cluster", "init", category="Checkpoint")
print(asg.get("/name"))
```

## Scoped handles

One caller's handle on a repository (DESIGN.md Plan F t-012). It works in the context's namespace and stamps the context's agent, principal, delegation and device on every commit. `call` runs any operation of the shared set (`ScopedRepository.operations()`); `get`, `set` and `delete` are typed shortcuts. Handles allow every operation, as a plain repository's do: one can read another namespace's commit by id.

```python
team = asg.scoped({"agent_id": "agent/planner", "principal": "human/ana", "namespace": "team-a"})
team.call("init")
team.set("/plan", {"steps": 3}, "draft the plan")
team.call("log", {"limit": 5})   # a failure raises ScopedCallError(code, message)
```

## TaskStore

`TaskStore` is a plans-and-tasks layer on top of an `AgentStateGraph`.

```python
from agentstategraph_py import AgentStateGraph, TaskStore

asg = AgentStateGraph()
tasks = TaskStore(asg, "/plans", "claude-code")

tasks.create_plan("main", "website-v2", "Brand pivot")
t = tasks.add_task("main", "website-v2", "Rewrite hero", "high")
tasks.start_task("main", "website-v2", t["id"])
tasks.complete_task("main", "website-v2", t["id"], "commit", "abc123")

# Pick the highest-priority unblocked task:
nxt = tasks.next_task("main", "website-v2")

# Filter by assignee:
mine = tasks.next_task_for("main", "website-v2", "claude-code", include_unassigned=True)

# Verify `done` tasks. verify_by_kind maps proof kinds -> bool; true kinds
# are reported as Verified, others as Unverifiable.
report = tasks.verify_plan_with_kinds(
    "main", "website-v2", {"commit": True, "file": True}
)
print(report["summary"])

# Finishing the last task leaves the plan active. Close it with a summary
# once every task is done or abandoned:
tasks.close_plan("main", "website-v2", "Hero rewritten and shipped")
```

Priority values: `"low"`, `"medium"`, `"high"`, `"critical"`.
Task status: `"pending"`, `"in_progress"`, `"done"`, `"abandoned"`.
Plan status: `"active"`, `"completed"`, `"archived"`.
Proof kind: `"commit"`, `"file"`, `"test"`, `"text"`.

## Schema migrations

```python
asg = AgentStateGraph("./state.db")
result = asg.check_schema()
if result["status"] == "upgrade_available":
    report = asg.migrate("main", mode="apply")
    print(f"migrated {result['from']} -> {report['final_version']}")
```

## Tests

```bash
maturin develop --release
pip install -e '.[test]'
pytest tests/
```
