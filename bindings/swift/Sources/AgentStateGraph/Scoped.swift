import Foundation
import CAgentStateGraph

/// Who a scoped handle's calls are from (DESIGN.md Plan F t-012). The host
/// vouches for every field: AgentStateGraph doesn't authenticate. Only
/// `agentId` is required.
public struct CallContext: Encodable, Sendable, Equatable {
    public var agentId: String
    public var principal: String?
    public var namespace: String?
    public var session: String?
    public var epoch: String?
    public var device: String?
    public var requestId: String?
    public var groups: [String]?
    public var attributes: [String: JSONValue]?
    /// Delegation links, as the core's JSON for them.
    public var delegation: [JSONValue]?

    public init(agentId: String, principal: String? = nil, namespace: String? = nil,
                session: String? = nil, epoch: String? = nil, device: String? = nil,
                requestId: String? = nil, groups: [String]? = nil,
                attributes: [String: JSONValue]? = nil, delegation: [JSONValue]? = nil) {
        self.agentId = agentId; self.principal = principal; self.namespace = namespace
        self.session = session; self.epoch = epoch; self.device = device
        self.requestId = requestId; self.groups = groups; self.attributes = attributes
        self.delegation = delegation
    }

    enum CodingKeys: String, CodingKey {
        case agentId = "agent_id"
        case requestId = "request_id"
        case principal, namespace, session, epoch, device, groups, attributes, delegation
    }
}

/// A scoped call's failure, with its stable code (such as `taint_blocked`
/// or `invalid_operation`).
public struct ScopedCallError: Error, CustomStringConvertible, Equatable {
    public let code: String
    public let message: String
    public var description: String { "AgentStateGraph: \(code): \(message)" }
}

/// One caller's handle on a repository (DESIGN.md Plan F t-012). It works in
/// the context's namespace and stamps the context's agent, principal,
/// delegation and device on every commit. It allows every operation, as a
/// plain repository's handles do.
///
/// `call` runs any operation of the shared set (`ScopedRepository.operations()`);
/// `get`, `set` and `delete` are typed shortcuts. Call `close()` when done,
/// or rely on `deinit`.
public final class ScopedRepository {
    private var handle: UnsafeMutableRawPointer?

    init(handle: UnsafeMutableRawPointer) {
        self.handle = handle
    }

    deinit { close() }

    /// Free the handle. Idempotent.
    public func close() {
        if let h = handle {
            agentstategraph_scoped_free(h)
            handle = nil
        }
    }

    /// The operations `call` takes.
    public static func operations() throws -> [String] {
        try decodeJSON(try consume(agentstategraph_scoped_operations(), "scoped_operations"))
    }

    /// Run `operation` with `request` (a JSON object) and return its result.
    /// Throws `ScopedCallError` when it fails.
    public func call(_ operation: String, _ request: JSONValue = .object([:])) throws -> JSONValue {
        try call(operation, encodable: request)
    }

    /// `call` with any `Encodable` request that encodes to a JSON object.
    public func call<Request: Encodable>(_ operation: String, encodable request: Request) throws -> JSONValue {
        guard let h = handle else { throw AgentStateGraphError.closed("scoped handle") }
        let cOperation = sgDup(operation); defer { free(cOperation) }
        let cRequest = sgDup(try encodeJSON(request)); defer { free(cRequest) }
        guard let out = agentstategraph_scoped_call(h, cOperation, cRequest) else {
            throw AgentStateGraphError.operationFailed(operation)
        }
        defer { agentstategraph_free_string(out) }
        let reply: JSONValue = try decodeJSON(String(cString: out))
        guard case .object(let fields) = reply else {
            throw AgentStateGraphError.decode("reply isn't an object")
        }
        if let ok = fields["ok"] { return ok }
        var code = "", message = ""
        if case .string(let c)? = fields["code"] { code = c }
        if case .string(let m)? = fields["error"] { message = m }
        throw ScopedCallError(code: code, message: message)
    }

    /// The JSON value at `path` on `ref`.
    public func get(_ path: String, ref: String = "main") throws -> JSONValue {
        try call("get", .object(["path": .string(path), "ref": .string(ref)]))
    }

    /// Write `value` at `path` on `ref`. Returns the commit id.
    @discardableResult
    public func set<Value: Encodable>(_ path: String, value: Value, description: String,
                                      category: String = "checkpoint",
                                      ref: String = "main") throws -> String {
        try commit(of: call("set", encodable: ScopedSetRequest(
            path: path, value: value, description: description, category: category, ref: ref)))
    }

    /// Remove the value at `path` on `ref`. Returns the commit id.
    @discardableResult
    public func delete(_ path: String, description: String, category: String = "checkpoint",
                       ref: String = "main") throws -> String {
        try commit(of: call("delete", .object([
            "path": .string(path), "description": .string(description),
            "category": .string(category), "ref": .string(ref),
        ])))
    }

    private func commit(of result: JSONValue) throws -> String {
        guard case .object(let fields) = result, case .string(let id)? = fields["commit"] else {
            throw AgentStateGraphError.decode("no commit id in \(result)")
        }
        return id
    }
}

private struct ScopedSetRequest<Value: Encodable>: Encodable {
    let path: String
    let value: Value
    let description: String
    let category: String
    let ref: String
}

extension AgentStateGraph {
    /// A handle for the caller `context` describes (DESIGN.md Plan F t-012).
    /// Throws when the context doesn't hold: a broken or expired delegation
    /// chain, or a namespace other than its session's.
    public func scoped(context: CallContext) throws -> ScopedRepository {
        let cContext = sgDup(try encodeJSON(context)); defer { free(cContext) }
        var error: UnsafeMutablePointer<CChar>?
        guard let h = agentstategraph_scoped(try rawHandle(), cContext, &error) else {
            var message = "scoped handle refused"
            if let error = error {
                message = String(cString: error)
                agentstategraph_free_string(error)
            }
            throw AgentStateGraphError.native(message)
        }
        return ScopedRepository(handle: h)
    }
}
