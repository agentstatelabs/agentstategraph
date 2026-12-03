# AgentStateGraph — C# / .NET binding

AI-native versioned state store for intent-based systems. This is the
C# binding over the native Rust implementation of AgentStateGraph,
exposed via P/Invoke over the stable C ABI.

> **Policy signing note.** Ed25519 policy signing and verification are
> available through the Rust API and the MCP server. Registering a
> signer through the C ABI is not yet wired up, so `policy_sign` /
> `policy_verify` are unavailable from the C-ABI bindings (.NET and Go);
> policies can still be proposed, ratified, evaluated, and audited. Use
> the MCP server for signed-ratification workflows in the meantime.

NuGet package id: **`agentstatelabs.AgentStateGraph`** (reserved; NuGet
auto-publish is still gated as manual-only while we warm up the
release channel). See the repo
[`CHANGELOG.md`](../../CHANGELOG.md) for what's new.

The binding tracks full test parity with the Python / TypeScript /
Go / WASM / C FFI runners via the shared policy fixture and the
xUnit suite. CI builds on Ubuntu / macOS / Windows against .NET 8
and .NET 10.

## Target frameworks

- `net10.0` — current .NET LTS (recommended)
- `net8.0` — minimum supported (.NET LTS, supported through Nov 2026)

Runs on Windows, macOS, and Linux (x64 + arm64). A native
`agentstategraph_ffi` library has to be reachable at runtime — see
[Native library loading](#native-library-loading).

## Install

Once published to NuGet:

```sh
dotnet add package agentstatelabs.AgentStateGraph --version 0.7.25-beta.1
```

The NuGet package ships the native `agentstategraph_ffi` library for
the supported runtime identifiers under `runtimes/<rid>/native/`; no
extra configuration is needed for the common case.

## Build from source

```sh
# 1. Build the Rust FFI crate (produces the native library)
cargo build -p agentstategraph-ffi --release

# 2. Build the C# binding
cd bindings/dotnet
dotnet build -c Release

# 3. Run the tests. AGENTSTATEGRAPH_FFI_PATH tells the binding where the
#    native library is. One test checks that a wrong AGENTSTATEGRAPH_FFI_PATH
#    falls back to the system search, so put the directory on that too
#    (LD_LIBRARY_PATH on Linux, DYLD_LIBRARY_PATH on macOS).
AGENTSTATEGRAPH_FFI_PATH=$PWD/../../target/release \
LD_LIBRARY_PATH=$PWD/../../target/release \
  dotnet test -c Release
```

The tests target net8.0 and net10.0. With only the .NET 10 runtime
installed, set `DOTNET_ROLL_FORWARD=Major` to run both.

Without a local .NET SDK, run them in a container:
`mcr.microsoft.com/dotnet/sdk:10.0` with the repository mounted and a Linux
build of the library for the container's architecture. CI's `dotnet` job does
this with the library its `test` job builds.

## Use

> Note: the §1 release ships only the project skeleton and the
> native-library loader. The P/Invoke layer (§2) and the idiomatic C#
> surface (§3) land in subsequent commits on the 0.7.25-beta.1 branch.
> Once they land, usage will look like:

```csharp
using AgentStateGraph;

using var repo = Repository.OpenInMemory();
// … Repository / TaskStore / PolicyStore APIs …
```

## Scoped handles

One caller's handle on a repository (DESIGN.md Plan F t-012). It works in the context's namespace and stamps the context's agent, principal, delegation and device on every commit. `call` runs any operation of the shared set (`ScopedRepository.Operations()`); `get`, `set` and `delete` are typed shortcuts. A plain repository's handles allow every operation, so one can read another namespace's commit by id; a guarded repository's are checked (below).

```csharp
using var team = repo.Scoped(new CallContext("agent/planner") { Principal = "human/ana", Namespace = "team-a" });
team.Call("init");
team.Set("/plan", new Dictionary<string, object> { ["steps"] = 3 }, "draft the plan");
// A failure throws ScopedCallException with a stable Code.
```

### Checked handles

`repo.Guarded(options)` opens a guarded repository whose handles are checked (DESIGN.md Plan F, "checked handles in the bindings"). Under the `own_namespace` authorizer a handle reads another namespace's commits as not found. Under `policy` every call is judged by the store's ratified policies, Cedar included, and a call no policy decides is refused with code `denied` (unless `allow_unmatched`). With `audit`, every decision and outcome is held until the host drains it; an unknown option is refused.

```csharp
using var guarded = repo.Guarded(new GuardOptions(GuardAuthorizer.Policy) { Audit = true });
using var alice = guarded.Scoped(new CallContext("agent/alice") { Namespace = "team-a", Groups = new[] { "team-a" } });
alice.Set("/plan", new Dictionary<string, object> { ["steps"] = 3 }, "draft the plan"); // if refused: ScopedCallException, Code "denied"
var drained = guarded.AuditDrain(); // drained.Events, drained.Dropped
```

## Native library loading

At runtime the binding needs to find the native
`agentstategraph_ffi` shared library. It is searched in this order:

1. **`AGENTSTATEGRAPH_FFI_PATH`** environment variable — if set, it
   is treated as a directory to look in. This is the explicit
   override and the recommended way to point at a non-default build
   during development.
2. **Alongside the managed assembly** — specifically the NuGet
   `runtimes/<rid>/native/` convention. This is what the published
   NuGet package uses.
3. **Cargo target directory** — a development convenience. The
   loader walks up from `AppContext.BaseDirectory` looking for a
   `target/debug/` or `target/release/` directory and loads from
   there. This lets you `dotnet run` straight out of a clone without
   setting environment variables.

The platform-specific file names the loader searches for:

| OS      | File name                       |
|---------|---------------------------------|
| Linux   | `libagentstategraph_ffi.so`     |
| macOS   | `libagentstategraph_ffi.dylib`  |
| Windows | `agentstategraph_ffi.dll`       |

If none of the three strategies finds a library, the loader falls
back to the default .NET resolver, which will search the OS library
search path (`LD_LIBRARY_PATH`, `DYLD_LIBRARY_PATH`, `PATH`, etc.).

## License

Dual-licensed under MIT OR Apache-2.0, at your option. See
[`LICENSE-MIT`](../../LICENSE-MIT), [`LICENSE-APACHE`](../../LICENSE-APACHE),
and [`LICENSING.md`](../../LICENSING.md) in the repo root.
