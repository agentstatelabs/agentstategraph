using System.Collections.Generic;
using System.Linq;
using System.Text.Json;
using AgentStateGraph;
using Xunit;

namespace AgentStateGraph.Tests;

/// <summary>Scoped handles (DESIGN.md Plan F t-012).</summary>
public sealed class ScopedTests
{
    private static ScopedRepository Team(Repository repo, string name)
    {
        var handle = repo.Scoped(new CallContext($"agent/{name}")
        {
            Principal = $"human/{name}",
            Namespace = name,
        });
        handle.Call("init");
        return handle;
    }

    [Fact]
    public void AHandleWritesInItsNamespaceAsItsCaller()
    {
        using var repo = new Repository();
        using var a = Team(repo, "team-a");
        var commit = a.Set("/x", new Dictionary<string, object> { ["error"] = "a value, not a failure" }, "write");
        Assert.False(string.IsNullOrEmpty(commit));
        Assert.Equal("a value, not a failure", a.Get("/x").GetProperty("error").GetString());

        var latest = a.Call("log", new Dictionary<string, object> { ["limit"] = 1 })[0];
        Assert.Equal("agent/team-a", latest.GetProperty("agent_id").GetString());
        Assert.Equal("human/team-a", latest.GetProperty("principal").GetString());

        using var b = Team(repo, "team-b");
        Assert.Throws<ScopedCallException>(() => b.Get("/x"));
        a.Delete("/x", "remove");
    }

    [Fact]
    public void FailuresCarryTheirCode()
    {
        using var repo = new Repository();
        using var handle = repo.Scoped(new CallContext("agent/x"));
        var error = Assert.Throws<ScopedCallException>(() => handle.Call("no.such"));
        Assert.Equal("invalid_operation", error.Code);
        Assert.Throws<AgentStateGraphException>(
            () => repo.Scoped(new CallContext("a") { Namespace = "not valid!" }));
        Assert.Contains("spec.create", ScopedRepository.Operations());
    }

    [Fact]
    public void AttributesKeepTheirKeys()
    {
        using var repo = new Repository();
        using var handle = repo.Scoped(new CallContext("agent/x")
        {
            Attributes = new Dictionary<string, JsonElement>
            {
                ["clearanceLevel"] = JsonSerializer.SerializeToElement(3),
            },
            Groups = new[] { "team-a" },
        });
        var context = handle.Call("context");
        Assert.Equal(3, context.GetProperty("attributes").GetProperty("clearanceLevel").GetInt32());
        Assert.Equal("team-a", context.GetProperty("groups").EnumerateArray().Single().GetString());
    }

    private const string TeamACedar =
        "permit(principal in Group::\"team-a\", action in [Action::\"read\", Action::\"write\"], resource) "
        + "when { context.situation.namespace == \"team-a\" };";

    private static Policy CedarPolicy()
    {
        var at = DateTimeOffset.Parse("2026-01-01T00:00:00Z");
        return new Policy(
            Path: "scoped/team-a",
            Version: 1,
            Situation: "scoped calls",
            SituationSelector: new Selector.Always(),
            ProposedBy: "xunit",
            ProposedAt: at,
            ActiveFrom: at,
            ExternalEvaluator: new ExternalEvaluatorRef.Cedar(new EvaluatorSource.Inline(TeamACedar)));
    }

    [Fact]
    public void AnOwnNamespaceHandleCantReadAcross()
    {
        using var repo = new Repository();
        using var a = Team(repo, "team-a");
        var commit = a.Set("/x", 1, "write");
        // A plain handle may read another namespace's commit by id.
        using var plainB = Team(repo, "team-b");
        Assert.Equal(1, plainB.Get("/x", commit).GetInt32());

        using var guarded = repo.Guarded(new GuardOptions(GuardAuthorizer.OwnNamespace));
        Assert.Equal("own_namespace", guarded.Authorizer);
        using var b = guarded.Scoped(new CallContext("agent/team-b") { Namespace = "team-b" });
        b.Set("/y", 2, "write");
        var across = Assert.Throws<ScopedCallException>(() => b.Get("/x", commit));
        Assert.Equal("commit_not_found", across.Code);
        Assert.Equal(JsonValueKind.Null,
            b.Call("commit.get", new Dictionary<string, object> { ["id"] = commit }).ValueKind);
        // Audit is off unless asked for.
        Assert.Throws<ScopedCallException>(() => guarded.AuditDrain());
    }

    [Fact]
    public void APolicyHandleFollowsStoredCedarPoliciesAndIsAudited()
    {
        using var repo = new Repository();
        Team(repo, "team-a").Dispose();
        using (var store = new PolicyStore(repo, "/policies", "host"))
        {
            store.Propose(Repository.DefaultRef, CedarPolicy());
            store.Ratify(Repository.DefaultRef, "scoped/team-a", "human/root", "for the test");
        }

        using var guarded = repo.Guarded(new GuardOptions(GuardAuthorizer.Policy) { Audit = true });
        using var member = guarded.Scoped(new CallContext("agent/alice")
        {
            Namespace = "team-a",
            Groups = new[] { "team-a" },
        });
        using var outsider = guarded.Scoped(new CallContext("agent/mallory")
        {
            Namespace = "team-a",
            Groups = new[] { "team-b" },
        });
        member.Set("/x", 1, "write");
        var refused = Assert.Throws<ScopedCallException>(() => outsider.Set("/x", 2, "write"));
        Assert.Equal("denied", refused.Code);

        var drained = guarded.AuditDrain();
        Assert.Equal(0UL, drained.Dropped);
        Assert.Equal(
            new[]
            {
                "agent/alice set_json allowed",
                "agent/alice set_json succeeded",
                "agent/mallory set_json denied",
            },
            drained.Events.Select(e =>
                $"{e.Context.GetProperty("agent_id").GetString()} {e.Operation} {e.Outcome.Kind}"));
        Assert.False(string.IsNullOrEmpty(drained.Events[1].Outcome.Commit));
        Assert.Equal("team-a", drained.Events[0].Target.Namespace);
        Assert.Empty(guarded.AuditDrain().Events);
    }

    [Fact]
    public void GuardOptionsAreChecked()
    {
        using var repo = new Repository();
        Assert.Throws<AgentStateGraphException>(() => repo.Guarded(new GuardOptions("everyone")));
        Assert.Throws<AgentStateGraphException>(() =>
            repo.Guarded(new GuardOptions(GuardAuthorizer.OwnNamespace) { PolicyRef = "main" }));
        Assert.Throws<AgentStateGraphException>(() =>
            repo.Guarded(new GuardOptions(GuardAuthorizer.OwnNamespace) { AuditCapacity = 5 }));
        Assert.Throws<AgentStateGraphException>(() =>
            repo.Guarded(new GuardOptions(GuardAuthorizer.Policy) { PolicyPrefix = "/elsewhere" }));
    }
}
