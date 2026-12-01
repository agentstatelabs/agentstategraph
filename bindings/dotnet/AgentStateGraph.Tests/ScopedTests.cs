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
}
