import Foundation
import CAgentStateGraph

/// How a guarded repository checks its handles (DESIGN.md Plan F, "checked
/// handles in the bindings"). Only `authorizer` is required.
public struct GuardOptions: Encodable, Sendable, Equatable {
    public enum Authorizer: String, Encodable, Sendable {
        /// Everything a handle does, except reading another namespace's
        /// commits by id or prefix, which read as not found.
        case ownNamespace = "own_namespace"
        /// Every call judged by the store's ratified policies, Cedar
        /// included; one no policy decides is refused.
        case policy
    }

    public enum AuditMode: String, Encodable, Sendable {
        /// An allowed operation whose event has no room doesn't run, and
        /// fails with `audit_failed`. The default.
        case required
        /// It runs, and the event is counted as dropped.
        case bestEffort = "best_effort"
    }

    public var authorizer: Authorizer
    /// `.policy` only: the ref the policies are read from (default `main`).
    public var policyRef: String?
    /// `.policy` only: `/policies` (the default) or a path inside it.
    public var policyPrefix: String?
    /// `.policy` only: judge by that tenant's policies and the global ones.
    public var tenant: String?
    /// `.policy` only: allow a call no policy decides.
    public var allowUnmatched: Bool?
    /// Record every decision and outcome, for `auditDrain()`.
    public var audit: Bool?
    /// How many events are held before allowed operations wait for a drain
    /// (default 10000). With `audit` only.
    public var auditCapacity: Int?
    /// With `audit` only.
    public var auditMode: AuditMode?

    public init(authorizer: Authorizer, policyRef: String? = nil, policyPrefix: String? = nil,
                tenant: String? = nil, allowUnmatched: Bool? = nil, audit: Bool? = nil,
                auditCapacity: Int? = nil, auditMode: AuditMode? = nil) {
        self.authorizer = authorizer; self.policyRef = policyRef
        self.policyPrefix = policyPrefix; self.tenant = tenant
        self.allowUnmatched = allowUnmatched; self.audit = audit
        self.auditCapacity = auditCapacity; self.auditMode = auditMode
    }

    enum CodingKeys: String, CodingKey {
        case authorizer, tenant, audit
        case policyRef = "policy_ref"
        case policyPrefix = "policy_prefix"
        case allowUnmatched = "allow_unmatched"
        case auditCapacity = "audit_capacity"
        case auditMode = "audit_mode"
    }
}

/// What an audited operation acted on.
public struct AuditTarget: Decodable, Sendable, Equatable {
    public let namespace: String
    public let ref: String?
    public let path: String?
    public let id: String?
}

/// The authorizer's answer: `kind` is `allow`, `deny` (with `reason`) or
/// `allow_except` (with `except`, the path prefixes left out).
public struct AuditDecision: Decodable, Sendable, Equatable {
    public let kind: String
    public let reason: String?
    public let except: [String]?
}

/// What became of an operation: `kind` is `allowed`, `denied` (with
/// `reason`), `succeeded` (with `commit`, if it made one) or `failed` (with
/// `code`).
public struct AuditOutcome: Decodable, Sendable, Equatable {
    public let kind: String
    public let reason: String?
    public let commit: String?
    public let code: String?
}

/// One record of a checked handle's operation.
public struct AuditEvent: Decodable, Sendable, Equatable {
    public let at: String
    /// The core method, such as `set_json`.
    public let operation: String
    public let action: String
    public let target: AuditTarget
    /// The caller, in the context's JSON field names.
    public let context: JSONValue
    public let decision: AuditDecision
    public let outcome: AuditOutcome
}

/// What `auditDrain()` takes: the events since the last drain, oldest
/// first, and how many had no room.
public struct AuditDrain: Decodable, Sendable, Equatable {
    public let events: [AuditEvent]
    public let dropped: UInt64
}

/// A guarded repository: the handles it makes are checked by its authorizer
/// and, with `audit`, recorded. Call `close()` when done, or rely on
/// `deinit`; its handles keep working, but their events can no longer be
/// drained.
public final class GuardedRepository {
    private var handle: UnsafeMutableRawPointer?

    init(handle: UnsafeMutableRawPointer) {
        self.handle = handle
    }

    deinit { close() }

    /// Free the guarded repository. Idempotent.
    public func close() {
        if let h = handle {
            agentstategraph_guarded_free(h)
            handle = nil
        }
    }

    /// A checked handle for the caller `context` describes. A refused call
    /// throws `ScopedCallError` with code `denied`.
    public func scoped(context: CallContext) throws -> ScopedRepository {
        guard let g = handle else { throw AgentStateGraphError.closed("guarded repository") }
        let cContext = sgDup(try encodeJSON(context)); defer { free(cContext) }
        var error: UnsafeMutablePointer<CChar>?
        guard let h = agentstategraph_guarded_scoped(g, cContext, &error) else {
            throw AgentStateGraphError.native(takeError(error, "scoped handle refused"))
        }
        return ScopedRepository(handle: h)
    }

    /// Take the audit events recorded since the last drain. Throws
    /// `ScopedCallError` when opened without `audit`.
    public func auditDrain() throws -> AuditDrain {
        guard let g = handle else { throw AgentStateGraphError.closed("guarded repository") }
        guard let out = agentstategraph_guarded_audit_drain(g) else {
            throw AgentStateGraphError.operationFailed("guarded_audit_drain")
        }
        defer { agentstategraph_free_string(out) }
        let ok = try scopedResult(String(cString: out))
        return try decodeJSON(try encodeJSON(ok))
    }
}

extension AgentStateGraph {
    /// A guarded repository over this repository's storage, whose handles
    /// are checked. Throws on an unknown or ill-matched option.
    public func guarded(_ options: GuardOptions) throws -> GuardedRepository {
        let cOptions = sgDup(try encodeJSON(options)); defer { free(cOptions) }
        var error: UnsafeMutablePointer<CChar>?
        guard let g = agentstategraph_guarded(try rawHandle(), cOptions, &error) else {
            throw AgentStateGraphError.native(takeError(error, "guarded repository refused"))
        }
        return GuardedRepository(handle: g)
    }
}

/// Read and free an `error_out` string, or give `fallback`.
func takeError(_ error: UnsafeMutablePointer<CChar>?, _ fallback: String) -> String {
    guard let error = error else { return fallback }
    defer { agentstategraph_free_string(error) }
    return String(cString: error)
}

/// The result of a `{"ok": ...}` reply, or its `{"error", "code"}` thrown
/// as a `ScopedCallError`.
func scopedResult(_ text: String) throws -> JSONValue {
    let reply: JSONValue = try decodeJSON(text)
    guard case .object(let fields) = reply else {
        throw AgentStateGraphError.decode("reply isn't an object")
    }
    if let ok = fields["ok"] { return ok }
    var code = "", message = ""
    if case .string(let c)? = fields["code"] { code = c }
    if case .string(let m)? = fields["error"] { message = m }
    throw ScopedCallError(code: code, message: message)
}
