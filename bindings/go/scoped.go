package agentstategraph

/*
#include <stdlib.h>
#include "agentstategraph.h"
*/
import "C"
import (
	"encoding/json"
	"errors"
	"fmt"
	"unsafe"
)

// CallContext is who a scoped handle's calls are from (DESIGN.md Plan F
// t-012). The host vouches for every field: AgentStateGraph doesn't
// authenticate. Only AgentID is required.
type CallContext struct {
	AgentID    string            `json:"agent_id"`
	Principal  string            `json:"principal,omitempty"`
	Namespace  string            `json:"namespace,omitempty"`
	Session    string            `json:"session,omitempty"`
	Epoch      string            `json:"epoch,omitempty"`
	Device     string            `json:"device,omitempty"`
	RequestID  string            `json:"request_id,omitempty"`
	Groups     []string          `json:"groups,omitempty"`
	Attributes map[string]any    `json:"attributes,omitempty"`
	Delegation []json.RawMessage `json:"delegation,omitempty"`
}

// ScopedError is a scoped call's failure, with its stable code (such as
// "taint_blocked" or "invalid_operation").
type ScopedError struct {
	Code    string
	Message string
}

func (e *ScopedError) Error() string {
	return fmt.Sprintf("%s: %s", e.Code, e.Message)
}

// Scoped is one caller's handle on a repository: it works in the context's
// namespace and stamps the context's agent, principal, delegation and
// device on every commit. One from AgentStateGraph.Scoped allows every
// operation, as a plain repository's handles do; one from Guarded.Scoped is
// checked. Release it with Close.
type Scoped struct {
	handle C.SgScoped
}

// Scoped makes a handle for the caller ctx describes. It fails when the
// context doesn't hold: a broken or expired delegation chain, or a namespace
// other than its session's.
func (asg *AgentStateGraph) Scoped(ctx CallContext) (*Scoped, error) {
	body, err := json.Marshal(ctx)
	if err != nil {
		return nil, err
	}
	cCtx := C.CString(string(body))
	defer C.free(unsafe.Pointer(cCtx))
	var cErr *C.char
	handle := C.agentstategraph_scoped(asg.repo, cCtx, &cErr)
	if handle == nil {
		return nil, errors.New(takeError(cErr, "scoped handle refused"))
	}
	return &Scoped{handle: handle}, nil
}

// Close releases the handle.
func (s *Scoped) Close() {
	if s.handle != nil {
		C.agentstategraph_scoped_free(s.handle)
		s.handle = nil
	}
}

// Call runs operation with request (marshalled to a JSON object; nil for
// none) and returns its result as JSON. ScopedOperations lists the
// operations; a failure is a *ScopedError.
func (s *Scoped) Call(operation string, request any) (json.RawMessage, error) {
	if s.handle == nil {
		return nil, errors.New("scoped handle is closed")
	}
	if request == nil {
		request = map[string]any{}
	}
	body, err := json.Marshal(request)
	if err != nil {
		return nil, err
	}
	cOp := C.CString(operation)
	defer C.free(unsafe.Pointer(cOp))
	cBody := C.CString(string(body))
	defer C.free(unsafe.Pointer(cBody))
	out := C.agentstategraph_scoped_call(s.handle, cOp, cBody)
	if out == nil {
		return nil, errors.New("scoped call returned nothing")
	}
	defer C.agentstategraph_free_string(out)
	return scopedReply(C.GoString(out))
}

// scopedReply reads `{"ok": ...}` or `{"error": ..., "code": ...}`. An
// `"ok": null` (a commit or session not found) is a result, not a failure.
func scopedReply(text string) (json.RawMessage, error) {
	var reply map[string]json.RawMessage
	if err := json.Unmarshal([]byte(text), &reply); err != nil {
		return nil, err
	}
	if ok, found := reply["ok"]; found {
		return ok, nil
	}
	failure := &ScopedError{}
	_ = json.Unmarshal(reply["code"], &failure.Code)
	_ = json.Unmarshal(reply["error"], &failure.Message)
	return nil, failure
}

// Get reads the JSON value at path on ref (default "main").
func (s *Scoped) Get(path string, refs ...string) (json.RawMessage, error) {
	return s.Call("get", map[string]any{"path": path, "ref": refOrMain(refs)})
}

// Set writes value (marshalled to JSON) at path on ref (default "main") and
// returns the commit id.
func (s *Scoped) Set(path string, value any, description string, refs ...string) (string, error) {
	out, err := s.Call("set", map[string]any{
		"path": path, "value": value, "description": description, "ref": refOrMain(refs),
	})
	return commitOf(out, err)
}

// Delete removes the value at path on ref (default "main") and returns the
// commit id.
func (s *Scoped) Delete(path, description string, refs ...string) (string, error) {
	out, err := s.Call("delete", map[string]any{
		"path": path, "description": description, "ref": refOrMain(refs),
	})
	return commitOf(out, err)
}

// ScopedOperations lists the operations Call takes.
func ScopedOperations() ([]string, error) {
	out := C.agentstategraph_scoped_operations()
	if out == nil {
		return nil, errors.New("no operations")
	}
	defer C.agentstategraph_free_string(out)
	var operations []string
	err := json.Unmarshal([]byte(C.GoString(out)), &operations)
	return operations, err
}

func refOrMain(refs []string) string {
	if len(refs) > 0 && refs[0] != "" {
		return refs[0]
	}
	return "main"
}

func commitOf(out json.RawMessage, err error) (string, error) {
	if err != nil {
		return "", err
	}
	var written struct {
		Commit string `json:"commit"`
	}
	if err := json.Unmarshal(out, &written); err != nil {
		return "", err
	}
	return written.Commit, nil
}
