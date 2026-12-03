using System;
using System.Collections.Generic;
using System.Text.Json;
using System.Text.Json.Serialization;
using AgentStateGraph.Interop;

namespace AgentStateGraph;

/// <summary>
/// Who a scoped handle's calls are from (DESIGN.md Plan F t-012). The host
/// vouches for every field: AgentStateGraph doesn't authenticate. Only
/// <see cref="AgentId"/> is required.
/// </summary>
public sealed record CallContext(string AgentId)
{
    public string? Principal { get; init; }
    public string? Namespace { get; init; }
    public string? Session { get; init; }
    public string? Epoch { get; init; }
    public string? Device { get; init; }
    public string? RequestId { get; init; }
    public IReadOnlyList<string>? Groups { get; init; }

    /// <summary>The caller's attributes, sent with their keys as given.</summary>
    public IReadOnlyDictionary<string, JsonElement>? Attributes { get; init; }

    /// <summary>Delegation links, as the core's JSON for them.</summary>
    public IReadOnlyList<JsonElement>? Delegation { get; init; }
}

/// <summary>
/// A scoped call's failure, with its stable <see cref="Code"/> (such as
/// <c>taint_blocked</c> or <c>invalid_operation</c>).
/// </summary>
public sealed class ScopedCallException : Exception
{
    public string Code { get; }

    public ScopedCallException(string code, string message)
        : base($"{code}: {message}")
    {
        Code = code;
    }
}

/// <summary>
/// One caller's handle on a repository (DESIGN.md Plan F t-012). It works in
/// the context's namespace and stamps the context's agent, principal,
/// delegation and device on every commit. One from
/// <see cref="Repository.Scoped"/> allows every operation, as a plain
/// repository's handles do; one from <see cref="GuardedRepository.Scoped"/>
/// is checked. <see cref="Call"/> runs any operation of
/// the shared set (<see cref="Operations"/>); <see cref="Get"/>,
/// <see cref="Set"/> and <see cref="Delete"/> are typed shortcuts.
/// </summary>
public sealed class ScopedRepository : IDisposable
{
    /// <summary>
    /// Requests and contexts go out with snake_case property names, and
    /// dictionaries (attributes, request maps) with their keys as given.
    /// </summary>
    internal static readonly JsonSerializerOptions WireOptions = new()
    {
        PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
    };

    private readonly SafeScopedHandle _handle;
    private bool _disposed;

    private ScopedRepository(SafeScopedHandle handle)
    {
        _handle = handle;
    }

    internal static ScopedRepository Open(SafeRepoHandle repo, CallContext context)
    {
        ArgumentNullException.ThrowIfNull(context);
        var json = JsonSerializer.Serialize(context, WireOptions);
        var raw = NativeMethods.agentstategraph_scoped(repo.DangerousGetHandle(), json, out var error);
        if (raw == IntPtr.Zero)
        {
            var message = Strings.ConsumeUtf8(error) ?? "scoped handle refused";
            throw new AgentStateGraphException("scoped", message);
        }
        return new ScopedRepository(new SafeScopedHandle(raw));
    }

    internal static ScopedRepository OpenGuarded(SafeGuardedHandle guarded, CallContext context)
    {
        ArgumentNullException.ThrowIfNull(context);
        var json = JsonSerializer.Serialize(context, WireOptions);
        var raw = NativeMethods.agentstategraph_guarded_scoped(
            guarded.DangerousGetHandle(), json, out var error);
        if (raw == IntPtr.Zero)
        {
            var message = Strings.ConsumeUtf8(error) ?? "scoped handle refused";
            throw new AgentStateGraphException("guarded_scoped", message);
        }
        return new ScopedRepository(new SafeScopedHandle(raw));
    }

    /// <summary>
    /// The result of a <c>{"ok": ...}</c> reply, or its
    /// <c>{"error", "code"}</c> thrown as a <see cref="ScopedCallException"/>.
    /// </summary>
    internal static JsonElement Result(string raw)
    {
        using var reply = JsonDocument.Parse(raw);
        var root = reply.RootElement;
        if (root.TryGetProperty("ok", out var ok))
        {
            return ok.Clone();
        }
        var code = root.TryGetProperty("code", out var c) ? c.GetString() ?? "" : "";
        var message = root.TryGetProperty("error", out var e) ? e.GetString() ?? "" : raw;
        throw new ScopedCallException(code, message);
    }

    /// <summary>The operations <see cref="Call"/> takes.</summary>
    public static IReadOnlyList<string> Operations()
    {
        var raw = Strings.ConsumeUtf8(NativeMethods.agentstategraph_scoped_operations())
            ?? throw new AgentStateGraphException("scoped_operations", "native FFI returned null");
        return JsonSerializer.Deserialize<List<string>>(raw) ?? new List<string>();
    }

    /// <summary>
    /// Runs <paramref name="operation"/> with <paramref name="request"/> (any
    /// value that serializes to a JSON object; <c>null</c> for none) and
    /// returns its result. Throws <see cref="ScopedCallException"/> when it
    /// fails.
    /// </summary>
    public JsonElement Call(string operation, object? request = null)
    {
        ObjectDisposedException.ThrowIf(_disposed, this);
        ArgumentNullException.ThrowIfNull(operation);
        var body = request is null ? "{}" : JsonSerializer.Serialize(request, WireOptions);
        var raw = Strings.ConsumeUtf8(
            NativeMethods.agentstategraph_scoped_call(_handle.DangerousGetHandle(), operation, body))
            ?? throw new AgentStateGraphException(operation, "native FFI returned null");
        return Result(raw);
    }

    /// <summary>The JSON value at <paramref name="path"/> on <paramref name="refName"/>.</summary>
    public JsonElement Get(string path, string refName = Repository.DefaultRef) =>
        Call("get", new Dictionary<string, object?> { ["path"] = path, ["ref"] = refName });

    /// <summary>Writes <paramref name="value"/> at <paramref name="path"/>. Returns the commit id.</summary>
    public string Set(
        string path,
        object? value,
        string description,
        string category = "checkpoint",
        string refName = Repository.DefaultRef) =>
        CommitOf(Call("set", new Dictionary<string, object?>
        {
            ["path"] = path,
            ["value"] = value,
            ["description"] = description,
            ["category"] = category,
            ["ref"] = refName,
        }));

    /// <summary>Removes the value at <paramref name="path"/>. Returns the commit id.</summary>
    public string Delete(
        string path,
        string description,
        string category = "checkpoint",
        string refName = Repository.DefaultRef) =>
        CommitOf(Call("delete", new Dictionary<string, object?>
        {
            ["path"] = path,
            ["description"] = description,
            ["category"] = category,
            ["ref"] = refName,
        }));

    private static string CommitOf(JsonElement result) =>
        result.TryGetProperty("commit", out var id) ? id.GetString() ?? "" : "";

    public void Dispose()
    {
        if (_disposed)
        {
            return;
        }
        _disposed = true;
        _handle.Dispose();
    }
}

public sealed partial class Repository
{
    /// <summary>
    /// A handle for the caller <paramref name="context"/> describes (DESIGN.md
    /// Plan F t-012). Throws <see cref="AgentStateGraphException"/> when the
    /// context doesn't hold: a broken or expired delegation chain, or a
    /// namespace other than its session's.
    /// </summary>
    public ScopedRepository Scoped(CallContext context)
    {
        ThrowIfDisposed();
        return ScopedRepository.Open(_handle, context);
    }
}
