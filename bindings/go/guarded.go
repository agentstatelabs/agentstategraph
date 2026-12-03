package agentstategraph

/*
#include <stdlib.h>
#include "agentstategraph.h"
*/
import "C"
import (
	"encoding/json"
	"errors"
	"unsafe"
)

// The authorizers a guarded repository can use.
const (
	// AuthorizeOwnNamespace allows everything a handle does except reading
	// another namespace's commits by id or prefix, which read as not found.
	AuthorizeOwnNamespace = "own_namespace"
	// AuthorizePolicy judges every call by the store's ratified policies,
	// Cedar included, and refuses one no policy decides.
	AuthorizePolicy = "policy"
)

// GuardOptions say how a guarded repository checks its handles (DESIGN.md
// Plan F, "checked handles in the bindings"). Only Authorizer is required.
type GuardOptions struct {
	// Authorizer is AuthorizeOwnNamespace or AuthorizePolicy.
	Authorizer string `json:"authorizer"`
	// PolicyRef is the ref the policies are read from (default "main").
	// AuthorizePolicy only, as are the next three.
	PolicyRef string `json:"policy_ref,omitempty"`
	// PolicyPrefix is "/policies" (the default) or a path inside it.
	PolicyPrefix string `json:"policy_prefix,omitempty"`
	// Tenant limits the policies to that tenant's and the global ones.
	Tenant string `json:"tenant,omitempty"`
	// AllowUnmatched allows a call no policy decides.
	AllowUnmatched bool `json:"allow_unmatched,omitempty"`
	// Audit records every decision and outcome, for AuditDrain.
	Audit bool `json:"audit,omitempty"`
	// AuditCapacity is how many events are held before allowed operations
	// wait for a drain (default 10000). With Audit only.
	AuditCapacity int `json:"audit_capacity,omitempty"`
	// AuditMode is "required" (the default: an allowed operation whose
	// event has no room fails with audit_failed) or "best_effort". With
	// Audit only.
	AuditMode string `json:"audit_mode,omitempty"`
}

// AuditTarget is what an audited operation acted on.
type AuditTarget struct {
	Namespace string  `json:"namespace"`
	Ref       *string `json:"ref"`
	Path      *string `json:"path"`
	ID        *string `json:"id"`
}

// AuditDecision is the authorizer's answer: Kind "allow", "deny" (with
// Reason) or "allow_except" (with Except, the path prefixes left out).
type AuditDecision struct {
	Kind   string   `json:"kind"`
	Reason string   `json:"reason,omitempty"`
	Except []string `json:"except,omitempty"`
}

// AuditOutcome is what became of an operation: Kind "allowed", "denied"
// (with Reason), "succeeded" (with Commit, if it made one) or "failed"
// (with Code).
type AuditOutcome struct {
	Kind   string `json:"kind"`
	Reason string `json:"reason,omitempty"`
	Commit string `json:"commit,omitempty"`
	Code   string `json:"code,omitempty"`
}

// AuditEvent is one record of a checked handle's operation.
type AuditEvent struct {
	At        string        `json:"at"`
	Operation string        `json:"operation"`
	Action    string        `json:"action"`
	Target    AuditTarget   `json:"target"`
	Context   CallContext   `json:"context"`
	Decision  AuditDecision `json:"decision"`
	Outcome   AuditOutcome  `json:"outcome"`
}

// AuditDrain is what AuditDrain takes: the events recorded since the last
// drain, oldest first, and how many had no room.
type AuditDrain struct {
	Events  []AuditEvent `json:"events"`
	Dropped uint64       `json:"dropped"`
}

// Guarded is a guarded repository: the handles it makes are checked by its
// authorizer and, with Audit, recorded. Release it with Close; its handles
// keep working, but their events can no longer be drained.
type Guarded struct {
	handle C.SgGuarded
}

// Guarded opens a guarded repository over this repository's storage. An
// unknown or ill-matched option is refused.
func (asg *AgentStateGraph) Guarded(opts GuardOptions) (*Guarded, error) {
	body, err := json.Marshal(opts)
	if err != nil {
		return nil, err
	}
	cOpts := C.CString(string(body))
	defer C.free(unsafe.Pointer(cOpts))
	var cErr *C.char
	handle := C.agentstategraph_guarded(asg.repo, cOpts, &cErr)
	if handle == nil {
		return nil, errors.New(takeError(cErr, "guarded repository refused"))
	}
	return &Guarded{handle: handle}, nil
}

// Scoped makes a checked handle for the caller ctx describes. A refused
// call fails with a *ScopedError whose Code is "denied".
func (g *Guarded) Scoped(ctx CallContext) (*Scoped, error) {
	if g.handle == nil {
		return nil, errors.New("guarded repository is closed")
	}
	body, err := json.Marshal(ctx)
	if err != nil {
		return nil, err
	}
	cCtx := C.CString(string(body))
	defer C.free(unsafe.Pointer(cCtx))
	var cErr *C.char
	handle := C.agentstategraph_guarded_scoped(g.handle, cCtx, &cErr)
	if handle == nil {
		return nil, errors.New(takeError(cErr, "scoped handle refused"))
	}
	return &Scoped{handle: handle}, nil
}

// AuditDrain takes the audit events recorded since the last drain. It
// fails with a *ScopedError when the repository was opened without Audit.
func (g *Guarded) AuditDrain() (AuditDrain, error) {
	var drained AuditDrain
	if g.handle == nil {
		return drained, errors.New("guarded repository is closed")
	}
	out := C.agentstategraph_guarded_audit_drain(g.handle)
	if out == nil {
		return drained, errors.New("audit drain returned nothing")
	}
	defer C.agentstategraph_free_string(out)
	ok, err := scopedReply(C.GoString(out))
	if err != nil {
		return drained, err
	}
	err = json.Unmarshal(ok, &drained)
	return drained, err
}

// Close releases the guarded repository.
func (g *Guarded) Close() {
	if g.handle != nil {
		C.agentstategraph_guarded_free(g.handle)
		g.handle = nil
	}
}

// takeError reads and frees an error_out string, or gives fallback.
func takeError(cErr *C.char, fallback string) string {
	if cErr == nil {
		return fallback
	}
	defer C.agentstategraph_free_string(cErr)
	return C.GoString(cErr)
}
