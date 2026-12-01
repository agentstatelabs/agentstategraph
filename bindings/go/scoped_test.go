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
