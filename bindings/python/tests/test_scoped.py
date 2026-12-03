"""Scoped handles (DESIGN.md Plan F t-012)."""

import pytest

from agentstategraph_py import AgentStateGraph, PolicyStore, ScopedCallError, ScopedRepository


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


# Guarded repositories: checked handles.

TEAM_A_CEDAR = (
    'permit(principal in Group::"team-a", action in [Action::"read", Action::"write"], resource) '
    'when { context.situation.namespace == "team-a" };'
)


def cedar_policy():
    return {
        "path": "scoped/team-a", "version": 1, "situation": "scoped calls",
        "situation_selector": {"kind": "always"},
        "allow": [], "deny": [], "require_approval": [], "triggers": [], "required_fields": [],
        "severity": "low", "proposed_by": "pytest",
        "proposed_at": "2026-01-01T00:00:00Z", "active_from": "2026-01-01T00:00:00Z",
        "external_evaluator": {"kind": "cedar", "source": {"kind": "inline", "body": TEAM_A_CEDAR}},
    }


def test_an_own_namespace_handle_cant_read_across():
    asg = AgentStateGraph()
    a = team(asg, "team-a")
    commit = a.set("/x", 1, "write")
    # A plain handle may read another namespace's commit by id.
    assert team(asg, "team-b").get("/x", ref=commit) == 1

    guarded = asg.guarded({"authorizer": "own_namespace"})
    assert guarded.authorizer == "own_namespace"
    b = guarded.scoped({"agent_id": "agent/team-b", "namespace": "team-b"})
    b.set("/y", 2, "write")
    with pytest.raises(ScopedCallError) as caught:
        b.get("/x", ref=commit)
    assert caught.value.args[0] == "commit_not_found"
    assert b.call("commit.get", {"id": commit}) is None
    with pytest.raises(ScopedCallError):
        guarded.audit_drain()


def test_a_policy_handle_follows_stored_cedar_policies_and_is_audited():
    asg = AgentStateGraph()
    team(asg, "team-a")
    store = PolicyStore(asg, "/policies", "host")
    store.propose("main", cedar_policy())
    store.ratify("main", "scoped/team-a", "human/root", "for the test")

    guarded = asg.guarded({"authorizer": "policy", "audit": True})
    member = guarded.scoped({"agent_id": "agent/alice", "namespace": "team-a", "groups": ["team-a"]})
    outsider = guarded.scoped({"agent_id": "agent/mallory", "namespace": "team-a", "groups": ["team-b"]})
    assert member.set("/x", 1, "write")
    with pytest.raises(ScopedCallError) as caught:
        outsider.set("/x", 2, "write")
    assert caught.value.args[0] == "denied"

    drained = guarded.audit_drain()
    seen = [
        (e["context"]["agent_id"], e["operation"], e["outcome"]["kind"])
        for e in drained["events"]
    ]
    assert seen == [
        ("agent/alice", "set_json", "allowed"),
        ("agent/alice", "set_json", "succeeded"),
        ("agent/mallory", "set_json", "denied"),
    ]
    assert drained["dropped"] == 0
    assert guarded.audit_drain()["events"] == []


def test_guard_options_are_checked():
    asg = AgentStateGraph()
    with pytest.raises(RuntimeError, match="authorizer"):
        asg.guarded({})
    with pytest.raises(RuntimeError, match="unknown guard option"):
        asg.guarded({"authorizer": "own_namespace", "audti": True})
