package agentstategraph

import (
	"encoding/json"
	"errors"
	"testing"
)

func teamHandle(t *testing.T, asg *AgentStateGraph, team string) *Scoped {
	t.Helper()
	s, err := asg.Scoped(CallContext{
		AgentID:   "agent/" + team,
		Principal: "human/" + team,
		Namespace: team,
	})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := s.Call("init", nil); err != nil {
		t.Fatal(err)
	}
	return s
}

func TestScopedHandleWritesInItsNamespace(t *testing.T) {
	asg, _ := NewMemory()
	defer asg.Close()
	a := teamHandle(t, asg, "team-a")
	defer a.Close()

	commit, err := a.Set("/x", map[string]any{"n": 1}, "write")
	if err != nil || commit == "" {
		t.Fatalf("set: %q %v", commit, err)
	}
	got, err := a.Get("/x")
	if err != nil || string(got) != `{"n":1}` {
		t.Fatalf("get: %s %v", got, err)
	}
	logOut, err := a.Call("log", map[string]any{"limit": 1})
	if err != nil {
		t.Fatal(err)
	}
	var log []map[string]any
	if err := json.Unmarshal(logOut, &log); err != nil {
		t.Fatal(err)
	}
	if log[0]["agent_id"] != "agent/team-a" || log[0]["principal"] != "human/team-a" {
		t.Fatalf("commit provenance: %v", log[0])
	}

	b := teamHandle(t, asg, "team-b")
	defer b.Close()
	if _, err := b.Get("/x"); err == nil {
		t.Fatal("team-b read team-a's state")
	}
	if _, err := a.Delete("/x", "remove"); err != nil {
		t.Fatal(err)
	}
}

func TestScopedErrorsCarryTheirCode(t *testing.T) {
	asg, _ := NewMemory()
	defer asg.Close()
	s, err := asg.Scoped(CallContext{AgentID: "agent/x"})
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	_, err = s.Call("no.such", nil)
	var scopedErr *ScopedError
	if !errors.As(err, &scopedErr) || scopedErr.Code != "invalid_operation" {
		t.Fatalf("expected invalid_operation, got %v", err)
	}
	if _, err := asg.Scoped(CallContext{AgentID: "a", Namespace: "not valid!"}); err == nil {
		t.Fatal("a bad namespace was accepted")
	}
	ops, err := ScopedOperations()
	if err != nil || len(ops) == 0 || ops[0] != "context" {
		t.Fatalf("operations: %v %v", ops, err)
	}
}

// Guarded repositories: checked handles.

const teamACedar = `permit(principal in Group::"team-a", action in [Action::"read", Action::"write"], resource) when { context.situation.namespace == "team-a" };`

func cedarPolicy() Policy {
	body := teamACedar
	return Policy{
		Path:              "scoped/team-a",
		Version:           1,
		Situation:         "scoped calls",
		SituationSelector: json.RawMessage(`{"kind":"always"}`),
		Severity:          "low",
		ProposedBy:        "gotest",
		ProposedAt:        "2026-01-01T00:00:00Z",
		ActiveFrom:        "2026-01-01T00:00:00Z",
		ExternalEvaluator: &ExternalEvaluatorRef{
			Kind:   "cedar",
			Source: EvaluatorSource{Kind: "inline", Body: &body},
		},
	}
}

func TestOwnNamespaceHandleCantReadAcross(t *testing.T) {
	asg, _ := NewMemory()
	defer asg.Close()
	a := teamHandle(t, asg, "team-a")
	defer a.Close()
	commit, err := a.Set("/x", 1, "write")
	if err != nil {
		t.Fatal(err)
	}
	// A plain handle may read another namespace's commit by id.
	plainB := teamHandle(t, asg, "team-b")
	defer plainB.Close()
	if got, err := plainB.Get("/x", commit); err != nil || string(got) != "1" {
		t.Fatalf("plain read across: %s %v", got, err)
	}

	g, err := asg.Guarded(GuardOptions{Authorizer: AuthorizeOwnNamespace})
	if err != nil {
		t.Fatal(err)
	}
	defer g.Close()
	b, err := g.Scoped(CallContext{AgentID: "agent/team-b", Namespace: "team-b"})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	if _, err := b.Set("/y", 2, "write"); err != nil {
		t.Fatal(err)
	}
	_, err = b.Get("/x", commit)
	var scopedErr *ScopedError
	if !errors.As(err, &scopedErr) || scopedErr.Code != "commit_not_found" {
		t.Fatalf("read across: %v", err)
	}
	if got, err := b.Call("commit.get", map[string]any{"id": commit}); err != nil || string(got) != "null" {
		t.Fatalf("commit.get across: %s %v", got, err)
	}
	if _, err := g.AuditDrain(); !errors.As(err, &scopedErr) {
		t.Fatalf("audit is off unless asked for: %v", err)
	}
}

func TestPolicyHandleFollowsStoredCedarPolicies(t *testing.T) {
	asg, _ := NewMemory()
	defer asg.Close()
	teamHandle(t, asg, "team-a").Close()
	store, err := NewPolicyStore(asg, "/policies", "host")
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	if _, err := store.Propose("main", cedarPolicy()); err != nil {
		t.Fatal(err)
	}
	if err := store.Ratify("main", "scoped/team-a", "human/root", "for the test"); err != nil {
		t.Fatal(err)
	}

	g, err := asg.Guarded(GuardOptions{Authorizer: AuthorizePolicy, Audit: true})
	if err != nil {
		t.Fatal(err)
	}
	defer g.Close()
	member, err := g.Scoped(CallContext{AgentID: "agent/alice", Namespace: "team-a", Groups: []string{"team-a"}})
	if err != nil {
		t.Fatal(err)
	}
	defer member.Close()
	outsider, err := g.Scoped(CallContext{AgentID: "agent/mallory", Namespace: "team-a", Groups: []string{"team-b"}})
	if err != nil {
		t.Fatal(err)
	}
	defer outsider.Close()
	if _, err := member.Set("/x", 1, "write"); err != nil {
		t.Fatal(err)
	}
	_, err = outsider.Set("/x", 2, "write")
	var scopedErr *ScopedError
	if !errors.As(err, &scopedErr) || scopedErr.Code != "denied" {
		t.Fatalf("outsider write: %v", err)
	}

	drained, err := g.AuditDrain()
	if err != nil {
		t.Fatal(err)
	}
	var seen []string
	for _, e := range drained.Events {
		seen = append(seen, e.Context.AgentID+" "+e.Operation+" "+e.Outcome.Kind)
	}
	want := []string{
		"agent/alice set_json allowed",
		"agent/alice set_json succeeded",
		"agent/mallory set_json denied",
	}
	if len(seen) != len(want) {
		t.Fatalf("events: %v", seen)
	}
	for i := range want {
		if seen[i] != want[i] {
			t.Fatalf("events: %v", seen)
		}
	}
	if drained.Dropped != 0 || drained.Events[1].Outcome.Commit == "" {
		t.Fatalf("drained: %+v", drained)
	}
	if again, _ := g.AuditDrain(); len(again.Events) != 0 {
		t.Fatalf("a drain takes the events: %+v", again)
	}
}

func TestGuardOptionsAreChecked(t *testing.T) {
	asg, _ := NewMemory()
	defer asg.Close()
	if _, err := asg.Guarded(GuardOptions{}); err == nil {
		t.Fatal("no authorizer was accepted")
	}
	if _, err := asg.Guarded(GuardOptions{Authorizer: "everyone"}); err == nil {
		t.Fatal("an unknown authorizer was accepted")
	}
	if _, err := asg.Guarded(GuardOptions{Authorizer: AuthorizeOwnNamespace, PolicyRef: "main"}); err == nil {
		t.Fatal("a policy option went with own_namespace")
	}
}
