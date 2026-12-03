using System;
using System.Collections.Generic;
using System.Text.Json;
using AgentStateGraph.Interop;

namespace AgentStateGraph;

/// <summary>The authorizers a <see cref="GuardedRepository"/> can use.</summary>
public static class GuardAuthorizer
{
    /// <summary>
    /// Everything a handle does, except reading another namespace's commits
    /// by id or prefix, which read as not found.
    /// </summary>
    public const string OwnNamespace = "own_namespace";

    /// <summary>
    /// Every call judged by the store's ratified policies, Cedar included;
    /// one no policy decides is refused.
    /// </summary>
    public const string Policy = "policy";
}

/// <summary>
/// How a guarded repository checks its handles (DESIGN.md Plan F, "checked
/// handles in the bindings"). Only <see cref="Authorizer"/> is required: a
/// <see cref="GuardAuthorizer"/> value.
/// </summary>
public sealed record GuardOptions(string Authorizer)
{
    /// <summary>Policy only: the ref the policies are read from (default <c>main</c>).</summary>
    public string? PolicyRef { get; init; }

    /// <summary>Policy only: <c>/policies</c> (the default) or a path inside it.</summary>
    public string? PolicyPrefix { get; init; }

    /// <summary>Policy only: judge by that tenant's policies and the global ones.</summary>
    public string? Tenant { get; init; }

    /// <summary>Policy only: allow a call no policy decides.</summary>
    public bool? AllowUnmatched { get; init; }

    /// <summary>Record every decision and outcome, for <see cref="GuardedRepository.AuditDrain"/>.</summary>
    public bool? Audit { get; init; }

    /// <summary>
    /// With <see cref="Audit"/> only: how many events are held before
    /// allowed operations wait for a drain (default 10000).
    /// </summary>
    public int? AuditCapacity { get; init; }

    /// <summary>
    /// With <see cref="Audit"/> only: <c>required</c> (the default: an
    /// allowed operation whose event has no room fails with
    /// <c>audit_failed</c>) or <c>best_effort</c>.
    /// </summary>
    public string? AuditMode { get; init; }
}

/// <summary>What an audited operation acted on.</summary>
public sealed record AuditTarget(string Namespace, string? Ref, string? Path, string? Id);

/// <summary>
/// The authorizer's answer: <c>Kind</c> is <c>allow</c>, <c>deny</c> (with
/// <c>Reason</c>) or <c>allow_except</c> (with <c>Except</c>, the path
/// prefixes left out).
/// </summary>
public sealed record AuditDecision(string Kind, string? Reason, IReadOnlyList<string>? Except);

/// <summary>
/// What became of an operation: <c>Kind</c> is <c>allowed</c>,
/// <c>denied</c> (with <c>Reason</c>), <c>succeeded</c> (with <c>Commit</c>,
/// if it made one) or <c>failed</c> (with <c>Code</c>).
/// </summary>
public sealed record AuditOutcome(string Kind, string? Reason, string? Commit, string? Code);

/// <summary>
/// One record of a checked handle's operation. <c>Context</c> is the
/// caller, in the context's JSON field names.
/// </summary>
public sealed record AuditEvent(
    string At,
    string Operation,
    string Action,
    AuditTarget Target,
    JsonElement Context,
    AuditDecision Decision,
    AuditOutcome Outcome);

/// <summary>
/// What <see cref="GuardedRepository.AuditDrain"/> takes: the events since
/// the last drain, oldest first, and how many had no room.
/// </summary>
public sealed record AuditDrain(IReadOnlyList<AuditEvent> Events, ulong Dropped);

/// <summary>
/// A guarded repository: the handles it makes are checked by its
/// authorizer and, with <see cref="GuardOptions.Audit"/>, recorded. Its
/// handles keep working after it's disposed, but their events can no longer
/// be drained.
/// </summary>
public sealed class GuardedRepository : IDisposable
{
    private readonly SafeGuardedHandle _handle;
    private bool _disposed;

    private GuardedRepository(SafeGuardedHandle handle, string authorizer)
    {
        _handle = handle;
        Authorizer = authorizer;
    }

    /// <summary>The authorizer its options named.</summary>
    public string Authorizer { get; }

    internal static GuardedRepository Open(SafeRepoHandle repo, GuardOptions options)
    {
        ArgumentNullException.ThrowIfNull(options);
        var json = JsonSerializer.Serialize(options, ScopedRepository.WireOptions);
        var raw = NativeMethods.agentstategraph_guarded(repo.DangerousGetHandle(), json, out var error);
        if (raw == IntPtr.Zero)
        {
            var message = Strings.ConsumeUtf8(error) ?? "guarded repository refused";
            throw new AgentStateGraphException("guarded", message);
        }
        return new GuardedRepository(new SafeGuardedHandle(raw), options.Authorizer);
    }

    /// <summary>
    /// A checked handle for the caller <paramref name="context"/> describes.
    /// A refused call throws <see cref="ScopedCallException"/> with code
    /// <c>denied</c>.
    /// </summary>
    public ScopedRepository Scoped(CallContext context)
    {
        ObjectDisposedException.ThrowIf(_disposed, this);
        return ScopedRepository.OpenGuarded(_handle, context);
    }

    /// <summary>
    /// Takes the audit events recorded since the last drain. Throws
    /// <see cref="ScopedCallException"/> when opened without
    /// <see cref="GuardOptions.Audit"/>.
    /// </summary>
    public AuditDrain AuditDrain()
    {
        ObjectDisposedException.ThrowIf(_disposed, this);
        var raw = Strings.ConsumeUtf8(
            NativeMethods.agentstategraph_guarded_audit_drain(_handle.DangerousGetHandle()))
            ?? throw new AgentStateGraphException("guarded_audit_drain", "native FFI returned null");
        var result = ScopedRepository.Result(raw);
        return result.Deserialize<AuditDrain>(ScopedRepository.WireOptions)
            ?? throw new AgentStateGraphException("guarded_audit_drain", "empty drain");
    }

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
    /// A guarded repository over this repository's storage, whose handles
    /// are checked. Throws <see cref="AgentStateGraphException"/> on an
    /// unknown or ill-matched option.
    /// </summary>
    public GuardedRepository Guarded(GuardOptions options)
    {
        ThrowIfDisposed();
        return GuardedRepository.Open(_handle, options);
    }
}
