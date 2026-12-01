"""Scoped handles (DESIGN.md Plan F t-012)."""

import pytest

from agentstategraph_py import AgentStateGraph, ScopedCallError, ScopedRepository


def team(asg, name):
    handle = asg.scoped({"agent_id": f"agent/{name}", "principal": f"human/{name}", "namespace": name})
    handle.call("init")
    return handle


def test_a_handle_writes_in_its_namespace_as_its_caller():
    asg = AgentStateGraph()
    a = team(asg, "team-a")
    commit = a.set("/x", {"error": "a value, not a failure"}, "write")
    assert commit
    assert a.get("/x") == {"error": "a value, not a failure"}
    latest = a.call("log", {"limit": 1})[0]
    assert latest["agent_id"] == "agent/team-a"
    assert latest["principal"] == "human/team-a"

    b = team(asg, "team-b")
    with pytest.raises(ScopedCallError):
        b.get("/x")
    a.delete("/x", "remove")


def test_failures_carry_their_code():
    asg = AgentStateGraph()
    handle = asg.scoped({"agent_id": "agent/x"})
    with pytest.raises(ScopedCallError) as caught:
        handle.call("no.such")
    assert caught.value.args[0] == "invalid_operation"
    with pytest.raises(RuntimeError):
        asg.scoped({"agent_id": "a", "namespace": "not valid!"})
    assert "spec.create" in ScopedRepository.operations()


def test_the_context_comes_back():
    asg = AgentStateGraph()
    handle = asg.scoped({"agent_id": "agent/x", "groups": ["team-a"], "attributes": {"clearanceLevel": 3}})
    context = handle.call("context")
    assert context["groups"] == ["team-a"]
    assert context["attributes"] == {"clearanceLevel": 3}
    assert context["namespace"] == "default"
