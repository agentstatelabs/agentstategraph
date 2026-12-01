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
}
