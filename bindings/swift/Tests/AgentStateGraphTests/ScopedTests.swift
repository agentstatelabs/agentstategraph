import XCTest
@testable import AgentStateGraph

final class ScopedTests: XCTestCase {
    private func team(_ asg: AgentStateGraph, _ name: String) throws -> ScopedRepository {
        let handle = try asg.scoped(context: CallContext(
            agentId: "agent/\(name)", principal: "human/\(name)", namespace: name))
        _ = try handle.call("init")
        return handle
    }

    func testAHandleWritesInItsNamespaceAsItsCaller() throws {
        let asg = try AgentStateGraph()
        defer { asg.close() }
        let a = try team(asg, "team-a")
        defer { a.close() }
        let commit = try a.set("/x", value: ["error": "a value, not a failure"], description: "write")
        XCTAssertFalse(commit.isEmpty)
        XCTAssertEqual(try a.get("/x"), .object(["error": .string("a value, not a failure")]))
        guard case .array(let log) = try a.call("log", .object(["limit": .number(1)])),
              case .object(let latest)? = log.first else {
            return XCTFail("expected a commit")
        }
        XCTAssertEqual(latest["agent_id"], .string("agent/team-a"))
        XCTAssertEqual(latest["principal"], .string("human/team-a"))

        let b = try team(asg, "team-b")
        defer { b.close() }
        XCTAssertThrowsError(try b.get("/x"))
        try a.delete("/x", description: "remove")
    }

    func testFailuresCarryTheirCode() throws {
        let asg = try AgentStateGraph()
        defer { asg.close() }
        let handle = try asg.scoped(context: CallContext(agentId: "agent/x"))
        XCTAssertThrowsError(try handle.call("no.such")) { error in
            XCTAssertEqual((error as? ScopedCallError)?.code, "invalid_operation")
        }
        XCTAssertThrowsError(try asg.scoped(context: CallContext(agentId: "a", namespace: "not valid!")))
        XCTAssertTrue(try ScopedRepository.operations().contains("spec.create"))
        handle.close()
        XCTAssertThrowsError(try handle.get("/x"))
    }

    // MARK: Guarded repositories: checked handles

    private static let teamACedar =
        #"permit(principal in Group::"team-a", action in [Action::"read", Action::"write"], resource) "#
        + #"when { context.situation.namespace == "team-a" };"#

    private func cedarPolicy() -> Policy {
        Policy(
            path: "scoped/team-a",
            version: 1,
            situation: "scoped calls",
            situationSelector: .object(["kind": .string("always")]),
            severity: .low,
            proposedBy: "swifttest",
            proposedAt: "2026-01-01T00:00:00Z",
            activeFrom: "2026-01-01T00:00:00Z",
            externalEvaluator: ExternalEvaluatorRef(
                kind: "cedar", source: EvaluatorSource(kind: "inline", body: Self.teamACedar))
        )
    }

    func testAnOwnNamespaceHandleCantReadAcross() throws {
        let asg = try AgentStateGraph()
        defer { asg.close() }
        let a = try team(asg, "team-a")
        defer { a.close() }
        let commit = try a.set("/x", value: 1, description: "write")
        // A plain handle may read another namespace's commit by id.
        let plainB = try team(asg, "team-b")
        defer { plainB.close() }
        XCTAssertEqual(try plainB.get("/x", ref: commit), .number(1))

        let guarded = try asg.guarded(GuardOptions(authorizer: .ownNamespace))
        defer { guarded.close() }
        let b = try guarded.scoped(context: CallContext(agentId: "agent/team-b", namespace: "team-b"))
        defer { b.close() }
        try b.set("/y", value: 2, description: "write")
        XCTAssertThrowsError(try b.get("/x", ref: commit)) { error in
            XCTAssertEqual((error as? ScopedCallError)?.code, "commit_not_found")
        }
        XCTAssertEqual(try b.call("commit.get", .object(["id": .string(commit)])), .null)
        XCTAssertThrowsError(try guarded.auditDrain()) { error in
            XCTAssertEqual((error as? ScopedCallError)?.code, "invalid_operation")
        }
    }

    func testAPolicyHandleFollowsStoredCedarPoliciesAndIsAudited() throws {
        let asg = try AgentStateGraph()
        defer { asg.close() }
        try team(asg, "team-a").close()
        let store = try PolicyStore(asg, prefix: "/policies", agentId: "host")
        defer { store.close() }
        _ = try store.propose(cedarPolicy())
        try store.ratify(path: "scoped/team-a", ratifier: "human/root", reasoning: "for the test")

        let guarded = try asg.guarded(GuardOptions(authorizer: .policy, audit: true))
        defer { guarded.close() }
        let member = try guarded.scoped(context: CallContext(
            agentId: "agent/alice", namespace: "team-a", groups: ["team-a"]))
        defer { member.close() }
        let outsider = try guarded.scoped(context: CallContext(
            agentId: "agent/mallory", namespace: "team-a", groups: ["team-b"]))
        defer { outsider.close() }
        try member.set("/x", value: 1, description: "write")
        XCTAssertThrowsError(try outsider.set("/x", value: 2, description: "write")) { error in
            XCTAssertEqual((error as? ScopedCallError)?.code, "denied")
        }

        let drained = try guarded.auditDrain()
        let seen = drained.events.map { event -> String in
            guard case .object(let context) = event.context,
                  case .string(let agent)? = context["agent_id"] else { return "?" }
            return "\(agent) \(event.operation) \(event.outcome.kind)"
        }
        XCTAssertEqual(seen, [
            "agent/alice set_json allowed",
            "agent/alice set_json succeeded",
            "agent/mallory set_json denied",
        ])
        XCTAssertEqual(drained.dropped, 0)
        XCTAssertNotNil(drained.events[1].outcome.commit)
        XCTAssertTrue(try guarded.auditDrain().events.isEmpty)
    }

    func testGuardOptionsAreChecked() throws {
        let asg = try AgentStateGraph()
        defer { asg.close() }
        XCTAssertThrowsError(try asg.guarded(GuardOptions(authorizer: .ownNamespace, policyRef: "main")))
        XCTAssertThrowsError(try asg.guarded(
            GuardOptions(authorizer: .ownNamespace, auditCapacity: 5)))
    }
}
