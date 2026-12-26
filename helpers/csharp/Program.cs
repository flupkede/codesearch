using System.Diagnostics;
using System.Diagnostics.CodeAnalysis;
using Microsoft.Build.Locator;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.MSBuild;

namespace ScipCsharp;

/// <summary>
/// CLI entrypoint for scip-csharp.
///
/// Subcommands:
///   index           — compile solution, collect definitions, write SCIP JSON (fast, no FindReferencesAsync)
///   find-refs       — resolve references for a single symbol on demand (for lazy find_impact caching)
///   batch-find-refs — resolve multiple symbols in one workspace session
///   serve           — resident mode: load the workspace once, answer find-refs/reload
///                     requests as JSON lines on stdin/stdout (todo #115; the Rust host
///                     kills the process for teardown)
/// </summary>
public static class Program
{
    /// <summary>
    /// File extensions that Roslyn/MSBuild cannot load and would crash the BuildHost.
    /// These are skipped when loading a solution.
    /// </summary>
    private static readonly HashSet<string> UnsupportedProjectExtensions = new(StringComparer.OrdinalIgnoreCase)
    {
        ".deployproj",
        ".shproj",
        ".vbproj",
        ".fsproj",
        ".esproj",
        ".sqlproj",
        ".dbproj",
        ".modelproj",
        ".vcxproj",
        ".pyproj",
    };

    public static async Task<int> Main(string[] args)
    {
        if (args.Length == 0 || args[0] is "help" or "--help" or "-h")
        {
            PrintUsage();
            return 0;
        }

        if (args[0] is "--version" or "version")
        {
            // The deployed helper's identity: the host logs it at startup so
            // a stale helper (deployed before its host) is visible.
            Console.WriteLine($"scip-csharp {GetHelperVersion()}");
            return 0;
        }

        return args[0] switch
        {
            "index" => await RunIndexAsync(args[1..]).ConfigureAwait(false),
            "find-refs" => await RunFindRefsAsync(args[1..]).ConfigureAwait(false),
            "batch-find-refs" => await RunBatchFindRefsAsync(args[1..]).ConfigureAwait(false),
            "serve" => await RunServeAsync(args[1..]).ConfigureAwait(false),
            _ => await UnknownCommand(args[0]).ConfigureAwait(false),
        };
    }

    /// <summary>Major.Minor.Build from the assembly — the csproj Version,
    /// kept in sync with the crate by scripts/bump-version.sh.</summary>
    internal static string GetHelperVersion()
    {
        var version = System.Reflection.Assembly.GetEntryAssembly()?.GetName().Version;
        return version is null ? "unknown" : $"{version.Major}.{version.Minor}.{version.Build}";
    }

    /// <summary>
    /// Solution path the serve loop was started with. Remembered so a
    /// "reload" request without an explicit path re-opens the same solution.
    /// Only meaningful in serve mode (resident); other subcommands are
    /// single-shot processes.
    /// </summary>
    internal static string? CurrentServeSolution { get; private set; }

    // ── serve subcommand (resident mode) ─────────────────────────────

    private static async Task<int> RunServeAsync(string[] args)
    {
        var parsed = ParseServeArgs(args);
        if (parsed is null) return 1;

        if (!TryRegisterMsBuild(parsed, out var regErr)) { await Console.Error.WriteLineAsync(regErr).ConfigureAwait(false); return 1; }

        // A resident workspace must not come up mid-restore: the host CACHES
        // its find-refs answers, so degraded answers from a workspace loaded
        // while restore is in flight would be persisted (issue #225
        // acceptance). Startup refuses so the pool falls back to the one-shot
        // path, which handles restore-pending explicitly. Reloads of an
        // ALREADY-RUNNING resident keep answering (gateRestorePending: false).
        if (RestoreGate.ServeStartupPendingExit(parsed) is { } startupPendingExit)
        {
            return startupPendingExit;
        }

        using var workspace = CreateTolerantWorkspace();

        try
        {
            Console.Error.WriteLine($"serve: loading solution: {parsed}");
            await OpenSolutionFilteredAsync(workspace, parsed, gateRestorePending: true).ConfigureAwait(false);
        }
        catch (RestorePendingException)
        {
            // Serve's own startup restore overran its bounded wait: refuse the
            // same way an active marker does — the pool falls back and retries.
            return ExitCodes.RestorePending;
        }
        catch (Exception ex)
        {
            await Console.Error.WriteLineAsync(
                $"serve: [WARN] Solution load partially failed ({ex.GetType().Name}: {ex.Message}); " +
                $"continuing with {workspace.CurrentSolution.Projects.Count()} loaded project(s).")
                .ConfigureAwait(false);

            if (!workspace.CurrentSolution.Projects.Any())
            {
                await Console.Error.WriteLineAsync(
                    $"serve: no projects loaded — cannot serve. Full error:{Environment.NewLine}{ex.StackTrace}")
                    .ConfigureAwait(false);
                return 1;
            }
        }

        CurrentServeSolution = parsed;

        // The loop owns the process lifetime from here: stdin EOF or a
        // "shutdown" request exits 0. The Rust host kills the process for
        // teardown — disposing the Roslyn workspace reliably is not possible,
        // process death is (todo #115).
        return await ServeHost.LoopAsync(
            workspace,
            solution => OpenSolutionFilteredAsync(workspace, solution, gateRestorePending: false),
            CurrentServeSolution).ConfigureAwait(false);
    }

    private static string? ParseServeArgs(string[] args)
    {
        string? solutionPath = null;
        for (int i = 0; i < args.Length; i++)
        {
            switch (args[i])
            {
                case "--solution":
                    solutionPath = RequireValidPath(args, ref i, "--solution", mustExist: true);
                    if (solutionPath is null) return null;
                    break;
                default:
                    Console.Error.WriteLine($"Unknown argument: {args[i]}");
                    return null;
            }
        }

        if (string.IsNullOrEmpty(solutionPath)) { Console.Error.WriteLine("serve: --solution is required"); return null; }
        return solutionPath;
    }

    // ── index subcommand ─────────────────────────────────────────────

    private static async Task<int> RunIndexAsync(string[] args)
    {
        var totalSw = Stopwatch.StartNew();
        var parsed = ParseIndexArgs(args);
        if (parsed is null) return 1;

        var stageSw = Stopwatch.StartNew();
        if (!TryRegisterMsBuild(parsed.Value.SolutionPath, out var regErr)) { await Console.Error.WriteLineAsync(regErr).ConfigureAwait(false); return 1; }
        StageTiming.Log("msbuild_register", stageSw.Elapsed);

        using var workspace = CreateTolerantWorkspace();

        stageSw.Restart();
        try
        {
            if (!string.IsNullOrEmpty(parsed.Value.SolutionPath))
            {
                Console.Error.WriteLine($"Loading solution: {parsed.Value.SolutionPath}");
                await OpenSolutionFilteredAsync(workspace, parsed.Value.SolutionPath).ConfigureAwait(false);
            }
            else if (!string.IsNullOrEmpty(parsed.Value.ProjectPath))
            {
                // No restore gate on this path: restore (and its marker) is
                // solution-keyed and a bare --project load has no solution.
                // The host never passes --project — out of scope for #225.
                Console.Error.WriteLine($"Loading project: {parsed.Value.ProjectPath}");
                await workspace.OpenProjectAsync(parsed.Value.ProjectPath).ConfigureAwait(false);
            }
            else
            {
                await Console.Error.WriteLineAsync("Either --solution or --project must be specified.").ConfigureAwait(false);
                return 1;
            }
        }
        catch (RestorePendingException)
        {
            // No output file written: restore is still in flight and the
            // Rust host must treat this as restore-pending, not as failure.
            return ExitCodes.RestorePending;
        }
        catch (Exception ex)
        {
            // Some solutions contain unsupported project types (e.g. .deployproj, .shproj) that
            // crash the Roslyn BuildHost.  Log a warning and continue with whatever projects did
            // load — if at least one C# project is available we can still produce a useful index.
            await Console.Error.WriteLineAsync(
                $"[WARN] Solution load partially failed ({ex.GetType().Name}: {ex.Message}); " +
                $"continuing with {workspace.CurrentSolution.Projects.Count()} loaded project(s).")
                .ConfigureAwait(false);

            if (!workspace.CurrentSolution.Projects.Any())
            {
                await Console.Error.WriteLineAsync(
                    "No projects loaded — cannot produce index. Full error:")
                    .ConfigureAwait(false);
                await Console.Error.WriteLineAsync(ex.StackTrace).ConfigureAwait(false);
                return 1;
            }
        }
        finally
        {
            StageTiming.Log("workspace_open", stageSw.Elapsed);
        }

        var indexer = new SymbolIndexer();
        var index = await indexer.IndexAsync(workspace, parsed.Value.ProjectFilter).ConfigureAwait(false);

        stageSw.Restart();
        await OutputWriter.WriteAsync(index, parsed.Value.OutputPath).ConfigureAwait(false);
        StageTiming.Log("write_output", stageSw.Elapsed);

        Console.Error.WriteLine($"Index written to: {parsed.Value.OutputPath}");
        Console.Error.WriteLine($"  Documents: {index.Documents.Count}");
        Console.Error.WriteLine($"  Occurrences: {index.Documents.Sum(d => d.Occurrences.Count)}");
        Console.Error.WriteLine($"  Symbols: {index.ExternalSymbols.Count}");
        Console.Error.WriteLine(index.References is null
            ? "  References: skipped (--filter-project)"
            : $"  References: {index.References.Count}");

        StageTiming.Log("total", totalSw.Elapsed);
        return 0;
    }

    // ── find-refs subcommand ─────────────────────────────────────────

    private static async Task<int> RunFindRefsAsync(string[] args)
    {
        var parsed = ParseFindRefsArgs(args);
        if (parsed is null) return 1;

        if (!TryRegisterMsBuild(parsed.Value.SolutionPath, out var regErr)) { await Console.Error.WriteLineAsync(regErr).ConfigureAwait(false); return 1; }

        using var workspace = CreateTolerantWorkspace();

        try
        {
            Console.Error.WriteLine($"find-refs: loading solution: {parsed.Value.SolutionPath}");
            await OpenSolutionFilteredAsync(workspace, parsed.Value.SolutionPath).ConfigureAwait(false);
        }
        catch (RestorePendingException)
        {
            // No output file written: the Rust host maps exit 75 to a
            // restore-pending outcome, never a generic resolver failure.
            return ExitCodes.RestorePending;
        }
        catch (Exception ex)
        {
            await Console.Error.WriteLineAsync(
                $"find-refs: [WARN] Solution load partially failed ({ex.GetType().Name}: {ex.Message}); " +
                $"continuing with {workspace.CurrentSolution.Projects.Count()} loaded project(s).")
                .ConfigureAwait(false);

            if (!workspace.CurrentSolution.Projects.Any())
            {
                await Console.Error.WriteLineAsync(
                    $"find-refs: no projects loaded — cannot resolve refs. Full error:{Environment.NewLine}{ex.StackTrace}")
                    .ConfigureAwait(false);
                return 1;
            }
        }

        var resolver = new ReferenceResolver();
        FindRefsOutput result;
        try
        {
            result = await resolver.FindRefsAsync(
                workspace.CurrentSolution,
                parsed.Value.Symbol).ConfigureAwait(false);
        }
        catch (Exception ex)
        {
            await Console.Error.WriteLineAsync(
                $"find-refs: resolver failed: {ex.GetType().Name}: {ex.Message}{Environment.NewLine}{ex.StackTrace}")
                .ConfigureAwait(false);
            return 1;
        }

        await OutputWriter.WriteRefsAsync(result, parsed.Value.OutputPath).ConfigureAwait(false);

        Console.Error.WriteLine($"find-refs: output written to {parsed.Value.OutputPath}");
        Console.Error.WriteLine($"find-refs: {result.References.Count} reference(s)");
        return 0;
    }

    // ── batch-find-refs subcommand ──────────────────────────────────

    private static async Task<int> RunBatchFindRefsAsync(string[] args)
    {
        var parsed = ParseBatchFindRefsArgs(args);
        if (parsed is null) return 1;

        if (!TryRegisterMsBuild(parsed.Value.SolutionPath, out var regErr)) { await Console.Error.WriteLineAsync(regErr).ConfigureAwait(false); return 1; }

        using var workspace = CreateTolerantWorkspace();

        try
        {
            Console.Error.WriteLine($"batch-find-refs: loading solution: {parsed.Value.SolutionPath}");
            await OpenSolutionFilteredAsync(workspace, parsed.Value.SolutionPath).ConfigureAwait(false);
        }
        catch (RestorePendingException)
        {
            // No output file written: the Rust host maps exit 75 to a
            // restore-pending outcome, never a generic resolver failure.
            return ExitCodes.RestorePending;
        }
        catch (Exception ex)
        {
            await Console.Error.WriteLineAsync(
                $"batch-find-refs: [WARN] Solution load partially failed ({ex.GetType().Name}: {ex.Message}); " +
                $"continuing with {workspace.CurrentSolution.Projects.Count()} loaded project(s).")
                .ConfigureAwait(false);

            if (!workspace.CurrentSolution.Projects.Any())
            {
                await Console.Error.WriteLineAsync(
                    $"batch-find-refs: no projects loaded — cannot resolve refs. Full error:{Environment.NewLine}{ex.StackTrace}")
                    .ConfigureAwait(false);
                return 1;
            }
        }

        Console.Error.WriteLine($"batch-find-refs: loaded {parsed.Value.Symbols.Count} symbol(s) from input");

        var resolver = new ReferenceResolver();
        BatchFindRefsOutput result;
        try
        {
            result = await resolver.BatchFindRefsAsync(
                workspace.CurrentSolution,
                parsed.Value.Symbols).ConfigureAwait(false);
        }
        catch (Exception ex)
        {
            await Console.Error.WriteLineAsync(
                $"batch-find-refs: resolver failed: {ex.GetType().Name}: {ex.Message}{Environment.NewLine}{ex.StackTrace}")
                .ConfigureAwait(false);
            return 1;
        }

        await OutputWriter.WriteBatchRefsAsync(result, parsed.Value.OutputPath).ConfigureAwait(false);

        var totalRefs = result.Results.Sum(r => r.References.Count);
        Console.Error.WriteLine($"batch-find-refs: output written to {parsed.Value.OutputPath}");
        Console.Error.WriteLine($"batch-find-refs: {result.Results.Count} symbols, {totalRefs} total reference(s)");
        return 0;
    }

    // ── Workspace creation ───────────────────────────────────────────

    /// <summary>
    /// Creates an <see cref="MSBuildWorkspace"/> that logs workspace diagnostics as warnings
    /// instead of throwing, so unsupported project types (.deployproj, .shproj, etc.) are
    /// skipped gracefully instead of crashing the entire solution load.
    /// </summary>
    private static MSBuildWorkspace CreateTolerantWorkspace()
    {
        var properties = WorkspaceLoad.GlobalProperties();

        // If MSBUILD_EXE_PATH is set, pass it to the workspace so the BuildHost
        // uses the same MSBuild we registered via MSBuildLocator (typically the .NET SDK).
        // This prevents the BuildHost from falling back to a VS-installed MSBuild
        // that may be incompatible (e.g. .NET Framework 4.8 vs .NET 10).
        var msbuildExePath = Environment.GetEnvironmentVariable("MSBUILD_EXE_PATH");
        if (!string.IsNullOrEmpty(msbuildExePath) && File.Exists(msbuildExePath))
        {
            properties["MSBUILD_EXE_PATH"] = msbuildExePath;
        }

        var workspace = MSBuildWorkspace.Create(properties);
        workspace.WorkspaceFailed += (_, e) =>
        {
            // Warning-severity diagnostics are benign resolution notes (e.g.
            // "Found project reference without a matching metadata reference"
            // for excluded or external projects): they do not block indexing
            // and would pin the repo's index warning forever. Only true
            // failures belong in the warning channel.
            if (e.Diagnostic.Kind == WorkspaceDiagnosticKind.Warning)
            {
                Console.Error.WriteLine($"[INFO] Workspace note: {e.Diagnostic}");
                return;
            }
            // NuGet's vulnerability audit surfaces as an Msbuild "failure" but
            // is a security advisory, not a load failure — the index is
            // unaffected and emitting it would pin the repo's index warning
            // until the package is bumped.
            if (WorkspaceNoise.IsNuGetAuditNoise(e.Diagnostic?.Message))
            {
                return;
            }
            // A NuGet package-version mismatch ("Dependency specified was X
            // (>= A) but ended up with X B") also surfaces as an Msbuild
            // "failure", but the affected project still loads and its symbol
            // tree is complete — build engineering settles the pin; the
            // index must not carry the noise as a warning.
            if (WorkspaceNoise.IsPackageVersionConflict(e.Diagnostic?.Message)
                || WorkspaceNoise.IsNuGetSourceFailure(e.Diagnostic?.Message))
            {
                Console.Error.WriteLine(WorkspaceNoise.DemotedNote(e.Diagnostic!));
                return;
            }
            // MSBuild check advisories (package compatibility, e.g. the
            // Grpc.Net.ClientFactory version check) also escalate to
            // "failures": product guidance, not load failures — demote.
            if (WorkspaceNoise.IsMsbuildCheckAdvisory(e.Diagnostic?.Message))
            {
                Console.Error.WriteLine(WorkspaceNoise.DemotedNote(e.Diagnostic!));
                return;
            }
            // BuildHost shutdown chatter ("[BuildHost PID N] ... not
            // responding") trails a crash the load failure already reports;
            // keeping it would double-count one failure.
            if (WorkspaceNoise.IsBuildHostShutdownChatter(e.Diagnostic?.Message))
            {
                Console.Error.WriteLine(WorkspaceNoise.DemotedNote(e.Diagnostic!));
                return;
            }
            Console.Error.WriteLine($"[WARN] Workspace error: {e.Diagnostic}");
        };
        return workspace;
    }

    /// <summary>The restore chain outcome the per-solution record is built
    /// from. <see cref="AttemptedRelativePaths"/> holds only projects a
    /// restore ran to completion for: a spawn failure or a restore that is
    /// still running never counts as attempted, so it is retried on the
    /// next run. <see cref="RanPerProjectFallback"/> gates the degraded
    /// emission: the VS/strip still-running arms return without one.
    /// <see cref="PendingRelativePath"/> names a per-project restore that
    /// is still running on a gated run: the caller writes the record from
    /// the completed attempts FIRST and throws the exit-75 gate after — a
    /// throw before the write would discard them, so every gated retry
    /// would restart the whole chain and stall at the hub's three
    /// attempts.</summary>
    private sealed record RestoreChainResult(
        List<ProjectRestoreFailure> Failures,
        List<string> AttemptedRelativePaths,
        bool FeedUnreachable,
        bool RanPerProjectFallback,
        string? PendingRelativePath = null);

    /// <summary>
    /// Restores the solution before the design-time load. MSBuildWorkspace
    /// does not restore: with stale or missing obj/project.assets.json,
    /// package-typed references fail to resolve and the load drowns in CS0246
    /// cascades even though `dotnet build` (which restores first) succeeds.
    /// Gated by <see cref="RestorePolicy.NeedsRestore"/>.
    ///
    /// Restore is the ONLY all-or-nothing step in NuGet: one unresolvable
    /// package anywhere fails the solution restore for EVERY project. That
    /// is why a failing solution restore falls back to per-project restores:
    /// each project that succeeds gets fresh assets and is indexed fully;
    /// each project that fails keeps its existing (usable) assets and is
    /// reported as a restore-caused caveat instead of drowning the index in
    /// unrelated CS noise. Best effort throughout: a failed or missing
    /// `dotnet` is logged and the load proceeds. The wait is bounded, but a
    /// running restore is never killed: on timeout it continues in the
    /// background and the next reindex picks up the fresh assets.
    /// </summary>
    /// <returns>The chain outcome: failures, the projects a restore ran to
    /// completion for (the record's attempted set), whether any output
    /// named an unreachable feed, whether the per-project fallback ran, and
    /// the project whose restore is still running on a gated timeout
    /// (null when none).</returns>
    private static RestoreChainResult RestoreSolution(
        string solutionPath,
        bool gateRestorePending,
        List<(int LineIndex, string RelativePath)> loadable,
        List<(int LineIndex, string RelativePath)>? fallbackOnlyProjects = null)
    {
        var timeoutSeconds = RestorePolicy.RestoreTimeoutSeconds();
        // The whole chain is bounded to twice the step timeout and each step
        // gets at most the time that is left: four steps of 300 s each would
        // outlive the hub's wall-clock budget, and a chain that runs long
        // must leave the helper alive to record what happened.
        var chainDeadline = DateTime.UtcNow.AddSeconds(2 * timeoutSeconds);
        int StepBudget() =>
            Math.Min(timeoutSeconds, Math.Max(0, (int)(chainDeadline - DateTime.UtcNow).TotalSeconds));
        var allRelative = loadable.Select(e => e.RelativePath).ToList();
        // Never start a second restore while one is already running for this
        // solution: an ACTIVE marker means another process (or an earlier
        // timed-out run of this one) still has dotnet restore going. A stale
        // marker is deleted by the check and the run proceeds normally.
        if (RestorePendingMarker.IsActive(solutionPath))
        {
            if (gateRestorePending)
            {
                Console.Error.WriteLine(
                    "[RESTORE-PENDING] a dotnet restore for this solution is already running — " +
                    $"exiting {ExitCodes.RestorePending} without building an index; retry when it finishes.");
                throw new RestorePendingException();
            }
            Console.Error.WriteLine(
                "[INFO] a dotnet restore for this solution is already running — serve reload " +
                "keeps answering from the existing workspace until it finishes.");
            return new(new List<ProjectRestoreFailure>(), new List<string>(), FeedUnreachable: false, RanPerProjectFallback: false);
        }
        try
        {
            if (fallbackOnlyProjects is not null)
            {
                return RunFallbackOnly(solutionPath, gateRestorePending, fallbackOnlyProjects);
            }
            var psi = new ProcessStartInfo
            {
                FileName = "dotnet",
                // --ignore-failed-sources: an unreachable private feed must not
                // block indexing when the packages are already in the cache.
                // -m:1 -nr:false: restore in-proc — every MSBuild worker node
                // is a dotnet.exe + conhost.exe pair that outlives this host
                // by minutes (the 2026-12 node leak).
                Arguments = $"restore \"{solutionPath}\" --nologo -v q --ignore-failed-sources -m:1 -nr:false",
                RedirectStandardError = true,
                RedirectStandardOutput = true,
                UseShellExecute = false,
            };
            using var process = Process.Start(psi);
            if (process is null)
            {
                return new(new List<ProjectRestoreFailure>(), new List<string>(), FeedUnreachable: false, RanPerProjectFallback: false);
            }
            // Drain both pipes in the background: the child inherits these
            // handles, so without readers a chatty restore could block on a
            // full pipe, and the serve process reads stderr until EOF. The
            // captured stderr feeds the failure diagnostic below — a failed
            // restore without its NU11xx reason (unreachable private feed)
            // just reads as unexplained CS0518/CS0246 noise downstream.
            var stdoutDrain = process.StandardOutput.ReadToEndAsync();
            var stderrDrain = process.StandardError.ReadToEndAsync();
            // Bounded WAIT, never a kill: a killed restore wastes all of its
            // work and leaves assets missing, so every reindex would pay the
            // same wait and stay degraded. On timeout the restore keeps
            // running in the background (the child outlives this process) and
            // is recorded in a marker so later runs can detect it. Gated
            // commands refuse to build an index (exit RestorePending) — a
            // degraded index stored now would poison LMDB until the next
            // rebuild — while serve keeps answering from the existing
            // workspace. Timeout is env-tunable for large solutions.
            var stepTimeout = StepBudget();
            if (!process.WaitForExit(stepTimeout * 1000))
            {
                RestorePendingMarker.Write(
                    solutionPath, process.Id, process.StartTime.ToUniversalTime());
                if (gateRestorePending)
                {
                    Console.Error.WriteLine(
                        $"[RESTORE-PENDING] dotnet restore still running after {stepTimeout}s for " +
                        $"'{solutionPath}' — not building an index while restore is in flight; the " +
                        "previous index stays live. Retry when restore finishes, or raise " +
                        $"{RestorePolicy.TimeoutEnvName}.");
                    throw new RestorePendingException();
                }
                Console.Error.WriteLine(RestorePolicy.StillRunningWarning(stepTimeout));
                return new(new List<ProjectRestoreFailure>(), new List<string>(), FeedUnreachable: false, RanPerProjectFallback: false);
            }
            if (process.ExitCode == 0)
            {
                return new([], allRelative, FeedUnreachable: false, RanPerProjectFallback: false);
            }
            // NETSDK1045 and friends print to STDOUT on current dotnet hosts
            // (NU11xx detail may land on either stream) — classify over both.
            var restoreOutput = stderrDrain.GetAwaiter().GetResult()
                + Environment.NewLine + stdoutDrain.GetAwaiter().GetResult();
            var nuDetail = RestorePolicy.ExtractRestoreErrors(restoreOutput);
            var feedUnreachable = RestoreRecord.IsFeedUnreachableOutput(restoreOutput);
            if (MsbuildRestore.IsSdkResolutionFailure(restoreOutput))
            {
                // The CLI SDK set cannot even target this solution — packages
                // were never the problem, so the per-project fallback (same
                // dotnet, same SDK wall) can only re-fail per project. A
                // Visual Studio install ships its own MSBuild + SDK targets
                // and can restore the full solution in one go.
                var vsMsbuild = MsbuildRestore.LocateVsMsbuild();
                if (vsMsbuild is null)
                {
                    Console.Error.WriteLine(
                        "[INFO] no VS MSBuild found via vswhere — the CLI SDK gap cannot be worked around.");
                }
                else if (StepBudget() <= 0)
                {
                    // A step started with no budget can only time out and
                    // throw (gated) or start-and-abandon a restore — skip it
                    // and let the per-project fallback degrade honestly.
                    Console.Error.WriteLine(
                        "[INFO] no chain budget left for the VS MSBuild retry — continuing to the per-project fallback.");
                }
                else
                {
                    Console.Error.WriteLine(
                        "[INFO] the CLI .NET SDK set cannot target this solution — retrying the restore " +
                        $"with VS MSBuild at '{vsMsbuild}'.");
                    switch (TryRestoreSolutionWithVsMsbuild(
                        vsMsbuild, solutionPath, StepBudget(), gateRestorePending))
                    {
                        case VsRestoreOutcome.Restored:
                            Console.Error.WriteLine(
                                "[INFO] VS MSBuild restore succeeded — full solution assets restored.");
                            return new(new List<ProjectRestoreFailure>(), allRelative, feedUnreachable, RanPerProjectFallback: false);
                        case VsRestoreOutcome.StillRunningUngated:
                            // The VS restore keeps writing obj/ in the
                            // background; per-project dotnet restores would
                            // race those writes, so degrade with an honest
                            // per-project reason instead.
                            return new(
                                loadable.Select(e => new ProjectRestoreFailure(
                                    Path.GetFileNameWithoutExtension(e.RelativePath),
                                    e.RelativePath,
                                    "not attempted — a VS MSBuild restore is still running",
                                    Attempted: false,
                                    ErrorCode: null)).ToList(),
                                new List<string>(),
                                feedUnreachable,
                                RanPerProjectFallback: false);
                    }
                    // Failed → the per-project fallback below still runs: in a
                    // mixed-TFM solution it recovers the projects the CLI CAN
                    // target.
                }
            }
            // Analyzer-only PackageReferences the configured feeds cannot
            // resolve (NU1101/NU1102) fail the restore for EVERY project even
            // though analyzers never enter the semantic model — VS2026 loads
            // the same solution fine. Retry ONCE with those references
            // stripped via a generated MSBuild import staged under
            // .codesearch.db/tmp; the csprojs are never touched. Anything not
            // provably analyzer-only stays (stripping a compile-time package
            // would trade a degraded index for CS0246 noise), and a still
            // failing retry falls through to the per-project fallback below.
            var strippable = AnalyzerStrip.SelectStrippable(
                AnalyzerStrip.ExtractUnresolvedPackages(restoreOutput),
                Path.GetDirectoryName(solutionPath) ?? ".");
            if (strippable.Count > 0)
            {
                if (StepBudget() <= 0)
                {
                    // Same budget rule as the VS retry: a step that can only
                    // time out is not started.
                    Console.Error.WriteLine(
                        "[INFO] no chain budget left for the analyzer-strip retry — continuing to the per-project fallback.");
                }
                else
                {
                    switch (TryRestoreWithAnalyzerStrip(
                        solutionPath, strippable, StepBudget(), gateRestorePending))
                    {
                        case StripRestoreOutcome.Restored:
                            return new(new List<ProjectRestoreFailure>(), allRelative, feedUnreachable, RanPerProjectFallback: false);
                        case StripRestoreOutcome.StillRunningUngated:
                            // The strip restore keeps writing obj/ in the
                            // background; per-project dotnet restores would race
                            // those writes (same obj/assets files), so degrade
                            // with an honest per-project reason instead — the
                            // same contract as the VS-MSBuild timeout arm above.
                            return new(
                                loadable.Select(e => new ProjectRestoreFailure(
                                    Path.GetFileNameWithoutExtension(e.RelativePath),
                                    e.RelativePath,
                                    "not attempted — an analyzer-strip restore is still running",
                                    Attempted: false,
                                    ErrorCode: null)).ToList(),
                                new List<string>(),
                                feedUnreachable,
                                RanPerProjectFallback: false);
                    }
                    // Failed → the per-project fallback below still runs: in a
                    // mixed-TFM solution it recovers the projects the CLI CAN
                    // target.
                }
            }
            var (fallbackFailures, fallbackAttempted, fallbackFeedUnreachable, fallbackPending) = RestorePerProjectFallback(
                solutionPath, solutionDir: Path.GetDirectoryName(solutionPath) ?? ".",
                loadable, StepBudget(), gateRestorePending);
            // "Recovered" counts only projects the fallback ran to completion
            // with no failure of their own — never the pending or unreached
            // ones (a gated timeout logged "recovered 21/30"
            // while nothing had recovered).
            var failedPaths = new HashSet<string>(
                fallbackFailures.Select(f => f.RelativePath), StringComparer.OrdinalIgnoreCase);
            var restoredCount = fallbackAttempted.Count(p => !failedPaths.Contains(p));
            var header =
                $"dotnet restore failed (exit {process.ExitCode}) for '{solutionPath}' — " +
                $"per-project restore recovered {restoredCount}/{loadable.Count} project(s)." +
                nuDetail;
            if (fallbackFailures.Count == 0)
            {
                Console.Error.WriteLine($"[INFO] {header}");
            }
            else
            {
                // INFO, never WARN — even when nothing recovered: a restore
                // failure (a dead private feed, for one) is environment
                // state, not a symbol-index defect, and must not drive the
                // caller-facing warning icon. The one exception is the
                // not-indexed [WARN] line printed after the load: projects
                // missing from the index are coverage, not environment
                // state.
                Console.Error.WriteLine(
                    "[INFO] " + header +
                    $" {fallbackFailures.Count} project(s) failed their own restore; continuing with a degraded index.");
            }
            // The typed [RESTORE-DEGRADED] lines are printed by the caller
            // from the merged failure set (recorded + new), so a skipped or
            // partial chain keeps the hub's degraded record complete. A
            // pending per-project restore is reported through the result,
            // never thrown here: the caller writes the record from the
            // completed attempts first and gates after (review round 1: the
            // throw discarded them, so every gated retry restarted the
            // whole chain).
            return new RestoreChainResult(
                fallbackFailures,
                fallbackAttempted,
                feedUnreachable || fallbackFeedUnreachable,
                RanPerProjectFallback: true,
                fallbackPending);
        }
        catch (RestorePendingException)
        {
            throw;
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine(
                $"[INFO] dotnet restore could not start ({ex.GetType().Name}: {ex.Message}) — continuing without it.");
            return new(new List<ProjectRestoreFailure>(), new List<string>(), FeedUnreachable: false, RanPerProjectFallback: false);
        }
    }

    /// <summary>
    /// A valid restore record exists: the solution-level steps already ran
    /// for these exact inputs and their outcome is known, so only the
    /// projects the record does not cover (or that lost their assets since)
    /// get a per-project restore — its settled projects are not
    /// re-attempted, whether they failed or restored without writing an
    /// assets file (packages.config). The full step timeout is available:
    /// no solution-level step ran.
    /// </summary>
    private static RestoreChainResult RunFallbackOnly(
        string solutionPath,
        bool gateRestorePending,
        List<(int LineIndex, string RelativePath)> projects)
    {
        var (failures, attempted, feedUnreachable, pending) = RestorePerProjectFallback(
            solutionPath, solutionDir: Path.GetDirectoryName(solutionPath) ?? ".",
            projects, RestorePolicy.RestoreTimeoutSeconds(), gateRestorePending);
        Console.Error.WriteLine(
            $"[INFO] a valid restore record exists — running the per-project fallback for the " +
            $"{projects.Count} project(s) it does not cover; the solution-level steps already " +
            "ran for these exact inputs.");
        return new RestoreChainResult(failures, attempted, feedUnreachable, RanPerProjectFallback: true, pending);
    }

    /// <summary>
    /// One retry of the solution restore with analyzer-only PackageReferences
    /// (NU1101/NU1102, all confirmed analyzer-shaped across the csprojs)
    /// removed through a generated <c>CustomBeforeMicrosoftCommonTargets</c>
    /// import passed to the restore only — no csproj is modified and the
    /// staged file is deleted before returning.
    ///
    /// The strip is restore-scope ON PURPOSE: the workspace (created before
    /// the restore runs) cannot pick up a late property, and it does not need
    /// one — the design-time evaluation reads references and analyzers from
    /// the restored assets file (<c>ResolvePackageAssets</c> is
    /// assets-authoritative and tolerates a PackageReference its assets
    /// lack), so the stripped package simply contributes nothing and the
    /// semantic model is unaffected. Same bounded-wait, no-kill contract as
    /// the primary restore: on timeout the marker is written and the pending
    /// gate applies; on an ungated timeout the restore keeps running, so the
    /// caller must NOT start per-project restores (they race the strip
    /// restore's obj writes) — it degrades instead. On failure the caller
    /// falls through to the per-project path.
    /// </summary>
    private static StripRestoreOutcome TryRestoreWithAnalyzerStrip(
        string solutionPath, List<string> packageIds, int timeoutSeconds, bool gateRestorePending)
    {
        var solutionDir = Path.GetDirectoryName(solutionPath) ?? ".";
        var targetsPath = Path.Combine(
            WorkspaceLoad.FilteredSolutionStagingDir(solutionDir),
            $"{Path.GetFileNameWithoutExtension(solutionPath)}-strip-analyzers.targets");
        try
        {
            File.WriteAllText(targetsPath, AnalyzerStrip.TargetsFileContent(packageIds));
            var psi = new ProcessStartInfo
            {
                FileName = "dotnet",
                Arguments = $"restore \"{solutionPath}\" --nologo -v q --ignore-failed-sources -m:1 -nr:false " +
                            $"-p:CustomBeforeMicrosoftCommonTargets=\"{targetsPath}\"",
                RedirectStandardError = true,
                RedirectStandardOutput = true,
                UseShellExecute = false,
            };
            using var process = Process.Start(psi);
            if (process is null)
            {
                return StripRestoreOutcome.Failed;
            }
            var stdoutDrain = process.StandardOutput.ReadToEndAsync();
            var stderrDrain = process.StandardError.ReadToEndAsync();
            if (!process.WaitForExit(timeoutSeconds * 1000))
            {
                RestorePendingMarker.Write(
                    solutionPath, process.Id, process.StartTime.ToUniversalTime());
                if (gateRestorePending)
                {
                    Console.Error.WriteLine(
                        $"[RESTORE-PENDING] analyzer-strip restore still running after {timeoutSeconds}s " +
                        $"for '{solutionPath}' — not building an index while restore is in flight.");
                    throw new RestorePendingException();
                }
                Console.Error.WriteLine(RestorePolicy.StillRunningWarning(
                    timeoutSeconds, "analyzer-strip dotnet restore"));
                return StripRestoreOutcome.StillRunningUngated;
            }
            if (process.ExitCode != 0)
            {
                var output = stderrDrain.GetAwaiter().GetResult()
                    + Environment.NewLine + stdoutDrain.GetAwaiter().GetResult();
                Console.Error.WriteLine(
                    "[INFO] Analyzer-strip restore still failed:" +
                    RestorePolicy.ExtractRestoreErrors(output));
                return StripRestoreOutcome.Failed;
            }
            Console.Error.WriteLine(
                "[INFO] Restore succeeded with analyzer-only package(s) stripped: " +
                $"{string.Join(", ", packageIds)} — analyzers do not affect the semantic model.");
            return StripRestoreOutcome.Restored;
        }
        catch (RestorePendingException)
        {
            throw;
        }
        catch (Exception ex)
        {
            // The strip retry is an optimization: any infra failure falls
            // back to the per-project restore path unchanged.
            Console.Error.WriteLine(
                $"[INFO] Analyzer-strip restore could not start ({ex.GetType().Name}: {ex.Message}).");
            return StripRestoreOutcome.Failed;
        }
        finally
        {
            // Restore-scope only (see the doc comment): nothing outlives this
            // call, so nothing can leak into the workspace load or the tree.
            try { File.Delete(targetsPath); } catch { /* best effort */ }
        }
    }

    /// <summary>Outcome of the analyzer-strip solution restore retry.</summary>
    private enum StripRestoreOutcome
    {
        Restored,
        Failed,
        /// <summary>Timed out ungated: the restore keeps running, serve degrades.</summary>
        StillRunningUngated,
    }

    /// <summary>Outcome of the one-shot VS-MSBuild solution restore.</summary>
    private enum VsRestoreOutcome
    {
        Restored,
        Failed,
        /// <summary>Timed out ungated: the restore keeps running, serve degrades.</summary>
        StillRunningUngated,
    }

    /// <summary>
    /// One bounded attempt to restore the solution with a VS MSBuild instead
    /// of the CLI dotnet — the fallback for SDK-resolution failures, where
    /// the machine's Visual Studio can do what its CLI SDK set cannot. Same
    /// contract as the dotnet restore above: never killed on timeout (the
    /// marker gates later runs), gated commands exit
    /// <see cref="ExitCodes.RestorePending"/> instead of building a degraded
    /// index. <c>-nr:false</c> because the helper is a short-lived subprocess
    /// on a hot serve loop and must not leave MSBuild worker nodes behind.
    /// </summary>
    private static VsRestoreOutcome TryRestoreSolutionWithVsMsbuild(
        string msbuildPath,
        string solutionPath,
        int timeoutSeconds,
        bool gateRestorePending)
    {
        try
        {
            var psi = new ProcessStartInfo
            {
                FileName = msbuildPath,
                Arguments = $"\"{solutionPath}\" -t:restore -nologo -v:q -m:1 -nr:false",
                RedirectStandardError = true,
                RedirectStandardOutput = true,
                UseShellExecute = false,
            };
            using var process = Process.Start(psi);
            if (process is null)
            {
                return VsRestoreOutcome.Failed;
            }
            var stdoutDrain = process.StandardOutput.ReadToEndAsync();
            var stderrDrain = process.StandardError.ReadToEndAsync();
            if (!process.WaitForExit(timeoutSeconds * 1000))
            {
                RestorePendingMarker.Write(
                    solutionPath, process.Id, process.StartTime.ToUniversalTime());
                if (gateRestorePending)
                {
                    Console.Error.WriteLine(
                        "[RESTORE-PENDING] the VS MSBuild restore is still running — exiting " +
                        $"{ExitCodes.RestorePending} without building an index; retry when it finishes.");
                    throw new RestorePendingException();
                }
                Console.Error.WriteLine(RestorePolicy.StillRunningWarning(timeoutSeconds, "VS MSBuild restore"));
                return VsRestoreOutcome.StillRunningUngated;
            }
            if (process.ExitCode == 0)
            {
                return VsRestoreOutcome.Restored;
            }
            // Same stream fact as the per-project fallback: restore errors
            // print to stdout on current dotnet hosts — classify over both.
            var restoreOutput = stdoutDrain.GetAwaiter().GetResult()
                + Environment.NewLine + stderrDrain.GetAwaiter().GetResult();
            Console.Error.WriteLine(
                "[INFO] VS MSBuild restore failed" +
                RestorePolicy.ExtractRestoreErrors(restoreOutput));
            return VsRestoreOutcome.Failed;
        }
        catch (RestorePendingException)
        {
            throw;
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine(
                $"[INFO] VS MSBuild restore could not start ({ex.GetType().Name}: {ex.Message}).");
            return VsRestoreOutcome.Failed;
        }
    }

    /// <summary>
    /// The per-project fallback after a failed solution restore: NuGet is
    /// all-or-nothing per restore, so one dead package fails every project —
    /// but most projects restore fine on their own. The budget is the time
    /// the chain has left (the chain is bounded to twice the step timeout):
    /// a project restore that outlives the remaining budget is never killed
    /// — on a gated run it is reported through
    /// <see cref="PendingRelativePath"/> and the CALLER throws the exit-75
    /// gate after writing the record from the completed attempts (review
    /// round 1: a throw here discarded them, so every gated retry restarted
    /// the whole chain). Projects that were never reached are reported
    /// not-attempted and retried on the next run. Also returns the projects
    /// a restore ran to completion for (the record's attempted set — a spawn
    /// failure or a still-running restore never counts) and whether any
    /// output named an unreachable feed.
    /// </summary>
    private static (List<ProjectRestoreFailure> Failures, List<string> AttemptedRelativePaths, bool FeedUnreachable, string? PendingRelativePath) RestorePerProjectFallback(
        string solutionPath,
        string solutionDir,
        List<(int LineIndex, string RelativePath)> loadable,
        int budgetSeconds,
        bool gateRestorePending)
    {
        var failures = new List<ProjectRestoreFailure>();
        var attempted = new List<string>();
        var feedUnreachable = false;
        string? pending = null;
        var deadline = DateTime.UtcNow.AddSeconds(budgetSeconds);
        for (var i = 0; i < loadable.Count; i++)
        {
            var entry = loadable[i];
            var remainingMs = (int)(deadline - DateTime.UtcNow).TotalMilliseconds;
            if (remainingMs <= 0)
            {
                // Budget spent: never-attempted projects must be classified
                // as failures too — their stale-asset diagnostics are exactly
                // as restore-caused as an explicit NU1101, and counting them
                // as "recovered" would re-apply the warning icon to noise.
                // They are retried on the next reindex.
                Console.Error.WriteLine(
                    "[INFO] per-project restore budget exhausted; remaining project(s) keep their " +
                    "existing assets and are retried on the next reindex.");
                failures.AddRange(loadable.Skip(i).Select(e => new ProjectRestoreFailure(
                    Path.GetFileNameWithoutExtension(e.RelativePath),
                    e.RelativePath,
                    "not attempted — per-project restore budget exhausted",
                    Attempted: false,
                    ErrorCode: null)));
                break;
            }
            var projectPath = Path.GetFullPath(Path.Combine(solutionDir, entry.RelativePath));
            try
            {
                var psi = new ProcessStartInfo
                {
                    FileName = "dotnet",
                    Arguments = $"restore \"{projectPath}\" --nologo -v q --ignore-failed-sources -m:1 -nr:false",
                    RedirectStandardError = true,
                    RedirectStandardOutput = true,
                    UseShellExecute = false,
                };
                using var process = Process.Start(psi);
                if (process is null)
                {
                    failures.Add(new ProjectRestoreFailure(
                        Path.GetFileNameWithoutExtension(entry.RelativePath),
                        entry.RelativePath,
                        "dotnet could not be started",
                        Attempted: true,
                        ErrorCode: null));
                    continue;
                }
                var stdoutDrain = process.StandardOutput.ReadToEndAsync();
                var stderrDrain = process.StandardError.ReadToEndAsync();
                if (!process.WaitForExit(remainingMs))
                {
                    RestorePendingMarker.Write(
                        solutionPath, process.Id, process.StartTime.ToUniversalTime());
                    // Never throw from here: the caller writes the record
                    // from the completed attempts first and gates after — a
                    // throw would discard them. The pending
                    // project itself is reported through the result, never
                    // as a failure: it is in flight, not failed.
                    if (gateRestorePending)
                    {
                        Console.Error.WriteLine(
                            $"[RESTORE-PENDING] per-project restore of '{entry.RelativePath}' is still " +
                            $"running — exiting {ExitCodes.RestorePending} without building an index; " +
                            "retry when it finishes.");
                        pending = entry.RelativePath;
                        break;
                    }
                    Console.Error.WriteLine(RestorePolicy.StillRunningWarning(budgetSeconds));
                    failures.AddRange(loadable.Skip(i).Select(e => new ProjectRestoreFailure(
                        Path.GetFileNameWithoutExtension(e.RelativePath),
                        e.RelativePath,
                        "not attempted — a per-project restore is still running (budget exhausted)",
                        Attempted: false,
                        ErrorCode: null)));
                    break;
                }
                if (process.ExitCode != 0)
                {
                    // NU11xx/NU13xx detail lands on STDOUT on current dotnet
                    // hosts (measured: a dead local source prints NU1301 to
                    // stdout, stderr stays empty) — classify over both, as
                    // the solution restore does.
                    var restoreOutput = stdoutDrain.GetAwaiter().GetResult()
                        + Environment.NewLine + stderrDrain.GetAwaiter().GetResult();
                    failures.Add(new ProjectRestoreFailure(
                        Path.GetFileNameWithoutExtension(entry.RelativePath),
                        entry.RelativePath,
                        RestorePolicy.ExtractRestoreErrors(restoreOutput)
                            .Replace(" Restore output: ", "").Trim(),
                        Attempted: true,
                        ErrorCode: RestorePolicy.FirstErrorCode(restoreOutput)));
                    attempted.Add(entry.RelativePath);
                    feedUnreachable |= RestoreRecord.IsFeedUnreachableOutput(restoreOutput);
                }
                else
                {
                    // Ran to completion and succeeded: attempted for the
                    // record (dropped when it no longer needs a restore).
                    attempted.Add(entry.RelativePath);
                }
            }
            catch (RestorePendingException)
            {
                throw;
            }
            catch (Exception ex)
            {
                Console.Error.WriteLine(
                    $"[INFO] per-project restore could not start for '{entry.RelativePath}' " +
                    $"({ex.GetType().Name}: {ex.Message}).");
                failures.Add(new ProjectRestoreFailure(
                    Path.GetFileNameWithoutExtension(entry.RelativePath),
                    entry.RelativePath,
                    $"could not start ({ex.GetType().Name})",
                    Attempted: true,
                    ErrorCode: null));
            }
        }
        return (failures, attempted, feedUnreachable, pending);
    }

    // ── Solution filtering ───────────────────────────────────────────

    /// <summary>
    /// Opens a solution but first checks if it contains unsupported project types.
    /// If unsupported projects are found, creates a filtered temporary .sln that
    /// excludes them, then opens that instead.
    /// If the filtered solution still fails to load (e.g. BuildHost crash), falls
    /// back to loading individual .csproj files from the solution.
    /// </summary>
    private static async Task OpenSolutionFilteredAsync(
        MSBuildWorkspace workspace,
        string solutionPath,
        bool gateRestorePending = true)
    {
        var solutionDir = Path.GetDirectoryName(solutionPath) ?? ".";
        var lines = await File.ReadAllLinesAsync(solutionPath).ConfigureAwait(false);

        // Parse project entries from .sln: Project("{GUID}") = "Name", "RelativePath", "{GUID}"
        // Paths that resolve outside solutionDir are rejected (path traversal protection).
        var projectEntries = ParseSolutionProjects(lines, solutionDir);

        // Separate supported vs unsupported projects
        var supported = projectEntries
            .Where(p => !UnsupportedProjectExtensions.Contains(Path.GetExtension(p.RelativePath)))
            .ToList();
        var unsupported = projectEntries
            .Where(p => UnsupportedProjectExtensions.Contains(Path.GetExtension(p.RelativePath)))
            .ToList();

        // End-of-life frameworks (netcoreapp 1–3): a modern SDK builds them,
        // but the design-time load cannot resolve their reference assemblies
        // and every type use cascades into CS0518 — tool-side noise, not code
        // health. Skipped with an [INFO] note; never restored (we will not
        // compile them).
        var loadable = new List<(int LineIndex, string RelativePath)>();
        var eolSkipped = new List<(int LineIndex, string RelativePath, string Tfm)>();
        foreach (var entry in supported)
        {
            var projectPath = PathGuard.TryInside(
                solutionDir, Path.GetFullPath(Path.Combine(solutionDir, entry.RelativePath)), out var guardError);
            if (projectPath is null)
            {
                // Second line of defence behind the parse-time containment
                // rejection: degrade this project, never the whole run. The
                // guard compares Ordinal off-Windows, so a case-variant
                // reference the parse gate (IgnoreCase) accepted can land
                // here — skip with the same outcome.
                Console.Error.WriteLine(
                    $"[WARN] Skipping project whose path escapes the solution dir: " +
                    $"{entry.RelativePath} ({guardError})");
                continue;
            }
            string? tfm = null;
            try
            {
                if (File.Exists(projectPath))
                {
                    tfm = SkippedFrameworks.ExtractFromProjectText(File.ReadAllText(projectPath));
                }
            }
            catch (Exception)
            {
                // Unreadable csproj: let the workspace load surface the real
                // problem instead of guessing here.
            }
            if (tfm is not null && SkippedFrameworks.IsEndOfLife(tfm))
            {
                eolSkipped.Add((entry.LineIndex, entry.RelativePath, tfm));
            }
            else
            {
                loadable.Add(entry);
            }
        }
        if (eolSkipped.Count > 0)
        {
            Console.Error.WriteLine(
                $"[INFO] Skipping {eolSkipped.Count} project(s) with end-of-life frameworks " +
                $"(not indexed): {string.Join(", ", eolSkipped.Select(e => $"{e.RelativePath} ({e.Tfm})"))}");
        }

        // Restore only when the evidence says assets are missing or stale: the
        // design-time build below does not restore, and missing package assets
        // cascade into CS0246 noise that would otherwise pin the repo's index
        // warning. But restoring on every reindex is far too heavy for
        // multi-repo hubs — fresh assets mean no restore at all.
        //
        // Gate: while a restore is in flight, gated commands (index,
        // find-refs, batch-find-refs) refuse to load the workspace at all, so
        // no index or cached find-refs answer can ever be produced from a
        // solution loaded mid-restore. Serve passes gateRestorePending: false
        // — a resident process must keep answering from the existing index.
        if (gateRestorePending)
        {
            RestoreGate.ThrowIfRestorePending(solutionPath);
        }
        var restoreFailures = new List<ProjectRestoreFailure>();
        var projectPaths = loadable.Select(p => p.RelativePath).ToList();
        var needing = RestorePolicy.ProjectsNeedingRestore(projectPaths, solutionDir);
        RestoreRecord.Data? recorded = null;
        var skippedChain = false;
        List<(int LineIndex, string RelativePath)>? fallbackOnly = null;
        if (needing.Count > 0)
        {
            // A valid record says a chain already ran for these exact inputs
            // (fingerprint: SDK list + input CONTENTS) and what it observed
            // per project. Settled entries are not re-attempted — do not
            // repeat a restore that cannot succeed; the record expires and
            // the chain runs again on its own.
            recorded = TryLoadRestoreRecord(solutionPath, solutionDir, projectPaths);
            if (recorded is not null)
            {
                var unsettled = RestoreRecord.UnsettledProjects(recorded, needing, solutionDir);
                if (unsettled.Count == 0)
                {
                    Console.Error.WriteLine(RestoreRecord.SkipLine(recorded));
                    restoreFailures = RestoreRecord.RecordedFailures(recorded, needing, solutionDir);
                    skippedChain = true;
                }
                else
                {
                    fallbackOnly = loadable
                        .Where(e => unsettled.Contains(e.RelativePath, StringComparer.OrdinalIgnoreCase))
                        .ToList();
                }
            }
        }
        else
        {
            // Nothing needs a restore: any record is stale by definition.
            // Drop it, or a pre-assets entry could settle a need created by
            // a later git clean until its expiry.
            RestoreRecord.Delete(solutionPath);
        }
        var emitDegraded = skippedChain;
        if (!skippedChain && needing.Count > 0)
        {
            RestoreChainResult chain;
            try
            {
                chain = RestoreSolution(solutionPath, gateRestorePending, loadable, fallbackOnly);
            }
            catch (RestorePendingException)
            {
                // A gated solution-level step timed out (marker active, or
                // the dotnet/VS/strip restore still running): no per-project
                // attempt ran to completion on those paths, so the record
                // keeps only its settled entries — but it IS written, so the
                // expiry is not lost. The exit-75 contract is preserved.
                WriteRestoreRecord(new List<string>(), new List<ProjectRestoreFailure>(), feedUnreachable: false);
                throw;
            }
            emitDegraded = chain.RanPerProjectFallback;
            // The record is written from the post-chain state: a restore can
            // rewrite the lock file the fingerprint covers.
            var next = WriteRestoreRecord(chain.AttemptedRelativePaths, chain.Failures, chain.FeedUnreachable);
            if (chain.PendingRelativePath is not null && gateRestorePending)
            {
                // Exit 75 AFTER the record save: a gated per-project restore
                // is still running, and the completed attempts must survive —
                // the next run takes the fallback-only path and makes
                // progress instead of restarting the whole chain — a throw
                // before the save would discard them and stall indexing at
                // the hub's three retries.
                throw new RestorePendingException();
            }
            // Reporting for this load: the recorded failures that still
            // need a restore (kept entries the fallback did not touch)
            // plus the new ones — deduplicated, so a kept entry the
            // budget-exhausted arm also reported not-attempted is counted
            // once, with the current run's reason.
            List<ProjectRestoreFailure> keptFailures = next is null
                ? []
                : next.Projects
                    .Where(p => p.Failed
                        && !chain.AttemptedRelativePaths.Contains(p.RelativePath, StringComparer.OrdinalIgnoreCase))
                    .Select(p => RestoreRecord.ToFailure(p, solutionDir))
                    .ToList();
            restoreFailures = RestoreRecord.MergeFailures(keptFailures, chain.Failures);
        }
        if (emitDegraded && restoreFailures.Count > 0)
        {
            // INFO, never WARN — a restore failure (a dead private feed, for
            // one) is environment state, not a symbol-index defect, and must
            // not drive the caller-facing warning icon. The typed lines
            // persist a per-repo degraded-restore record in the hub (todo
            // #377) without touching the [WARN] channel; the not-indexed
            // [WARN] line after the load is the one exception. Emitted from
            // the merged set (recorded + new) so a skipped chain keeps the
            // hub's record alive — the hub clears it when a rebuild
            // re-observes no degraded restores.
            foreach (var line in RestorePolicy.RestoreDegradedLines(
                         restoreFailures.Select(f => (f.ProjectName, f.FirstError)).ToList()))
            {
                Console.Error.WriteLine(line);
            }
        }

        // ── Restore record helpers (closures over the load state) ──

        /// <summary>
        /// The valid record for this solution, or null. The record is an
        /// optional cache: a fingerprint or read failure reads as "no
        /// record" and the full chain runs — never a failed load (a stale
        /// .sln entry must not crash the index).
        /// </summary>
        RestoreRecord.Data? TryLoadRestoreRecord(string slnPath, string slnDir, List<string> paths)
        {
            try
            {
                return RestoreRecord.Load(
                    slnPath,
                    RestoreRecord.ComputeFingerprint(slnDir, paths, MsbuildRestore.ListInstalledSdks()),
                    DateTime.UtcNow);
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
            {
                Console.Error.WriteLine(
                    $"[INFO] restore record not usable ({ex.GetType().Name}: {ex.Message}) — running the full chain.");
                return null;
            }
        }

        /// <summary>
        /// Writes the record from the post-chain state — a restore can
        /// rewrite the lock file the fingerprint covers — and returns the
        /// data written, or null when nothing is left to remember and the
        /// record was deleted. Save handles every write failure itself, so
        /// the computed data is always returned and this load's report
        /// never drops the kept failures over a locked record destination;
        /// the catch below covers only the compute (fingerprint,
        /// staleness reads) and reads as "no record".
        /// </summary>
        RestoreRecord.Data? WriteRestoreRecord(
            List<string> attempted, List<ProjectRestoreFailure> failures, bool feedUnreachable)
        {
            try
            {
                var needingAfter = RestorePolicy.ProjectsNeedingRestore(projectPaths, solutionDir);
                var next = RestoreRecord.BuildNext(
                    recorded, attempted, failures, needingAfter,
                    relative => RestorePolicy.HasUsableAssets(relative, solutionDir),
                    feedUnreachable, DateTime.UtcNow);
                if (next is null)
                {
                    RestoreRecord.Delete(solutionPath);
                }
                else
                {
                    RestoreRecord.Save(
                        solutionPath,
                        RestoreRecord.ComputeFingerprint(solutionDir, projectPaths, MsbuildRestore.ListInstalledSdks()),
                        next);
                }
                return next;
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
            {
                Console.Error.WriteLine(
                    $"[INFO] restore record not written ({ex.GetType().Name}: {ex.Message}) — continuing.");
                return null;
            }
        }

        // Restore-failed projects fall in two classes: with usable existing
        // assets they are indexed as usual — their compile diagnostics are
        // code-health ([INFO], never the warning icon; the not-indexed
        // [WARN] line below is the one exception, naming projects the index
        // does not contain); without any assets there is nothing to compile
        // against and they are excluded outright.
        var noAssets = restoreFailures
            .Where(f => !RestorePolicy.HasUsableAssets(f.RelativePath, solutionDir))
            .ToList();
        if (noAssets.Count > 0)
        {
            Console.Error.WriteLine(
                $"[INFO] Excluding {noAssets.Count} project(s) with no usable package assets: " +
                $"{string.Join(", ", noAssets.Select(f => f.RelativePath))}");
        }

        // Log skipped projects
        foreach (var skip in unsupported)
        {
            Console.Error.WriteLine($"[INFO] Skipping unsupported project type: {skip.RelativePath}");
        }

        if (loadable.Count == noAssets.Count)
        {
            throw new InvalidOperationException(
                $"No project of the solution can be indexed " +
                $"({noAssets.Count} failed restore with no existing assets, " +
                $"{eolSkipped.Count} end-of-life frameworks, {unsupported.Count} unsupported types)");
        }

        // Try opening the filtered solution first: unsupported types,
        // end-of-life frameworks and restore-failed projects without assets
        // are all excluded — the workspace must never see them.
        var excludedPaths = noAssets.Select(f => f.RelativePath).ToHashSet(StringComparer.OrdinalIgnoreCase);
        var skipIndices = unsupported.Select(u => u.LineIndex)
            .Concat(eolSkipped.Select(e => e.LineIndex))
            .Concat(loadable.Where(l => excludedPaths.Contains(l.RelativePath)).Select(l => l.LineIndex))
            .ToHashSet();
        var filteredContent = WorkspaceLoad.AdaptFilteredSolutionForStaging(
            BuildFilteredSolution(lines, skipIndices), solutionDir);
        WorkspaceLoad.CleanupStaleFilteredSolutions(solutionDir, Path.GetFileNameWithoutExtension(solutionPath));
        var tempSlnName = $"{Path.GetFileNameWithoutExtension(solutionPath)}-filtered-{Guid.NewGuid():N}.sln";
        // Staged under .codesearch.db/tmp (hidden, hard-ignored by the
        // Rust watcher/walker/bootstrap) — never the solution root: a
        // transient .sln there is discovery bait for this very helper and
        // pure noise for every other tool, and %TEMP% draws virus scanners.
        var tempSlnPath = Path.Combine(
            WorkspaceLoad.FilteredSolutionStagingDir(solutionDir), tempSlnName);
        await File.WriteAllTextAsync(tempSlnPath, filteredContent).ConfigureAwait(false);

        try
        {
            await workspace.OpenSolutionAsync(tempSlnPath).ConfigureAwait(false);
            Console.Error.WriteLine($"Loaded {workspace.CurrentSolution.Projects.Count()} project(s) from filtered solution");
            WriteNotIndexedWarning(workspace, solutionDir, noAssets, restoreFailures);
            return; // Success!
        }
        catch (Exception ex)
        {
            var level = WorkspaceNoise.IsBuildHostTypeInitializerCrash(ex.Message) ? "INFO" : "WARN";
            Console.Error.WriteLine(
                $"[{level}] Filtered solution still failed ({ex.GetType().Name}: {ex.Message}); " +
                $"falling back to loading {loadable.Count - noAssets.Count} individual .csproj files.");
        }
        finally
        {
            try { File.Delete(tempSlnPath); } catch { /* best effort */ }
        }

        // Fallback: open each loadable .csproj individually (never the EOL or
        // no-assets exclusions — the workspace must not see them here either).
        // CloseSolution() clears any partially-loaded projects from the failed solution attempt.
        workspace.CloseSolution();
        var loaded = 0;
        foreach (var entry in loadable)
        {
            var csprojPath = Path.GetFullPath(Path.Combine(solutionDir, entry.RelativePath));

            if (excludedPaths.Contains(entry.RelativePath))
            {
                continue;
            }

            // Defense-in-depth: verify containment even though parsing already validates.
            if (!IsPathWithinRoot(csprojPath, solutionDir))
            {
                Console.Error.WriteLine(
                    $"[WARN] Skipping project outside solution root: '{csprojPath}'");
                continue;
            }

            if (!File.Exists(csprojPath))
            {
                Console.Error.WriteLine($"[WARN] Project file not found: {csprojPath}");
                continue;
            }

            // OpenProjectAsync also loads the project's ProjectReferences; re-opening
            // one of them throws "already part of the workspace".
            if (workspace.CurrentSolution.Projects.Any(p =>
                    string.Equals(p.FilePath, csprojPath, StringComparison.OrdinalIgnoreCase)))
            {
                loaded++;
                continue;
            }

            try
            {
                await workspace.OpenProjectAsync(csprojPath).ConfigureAwait(false);
                loaded++;
            }
            catch (Exception ex)
            {
                var level = WorkspaceNoise.IsBuildHostTypeInitializerCrash(ex.Message) ? "INFO" : "WARN";
                Console.Error.WriteLine(
                    $"[{level}] Failed to load project '{entry.RelativePath}': {ex.GetType().Name}: {ex.Message}");
            }
        }

        Console.Error.WriteLine($"Loaded {loaded}/{supported.Count} project(s) individually");
        WriteNotIndexedWarning(workspace, solutionDir, noAssets, restoreFailures);
    }

    /// <summary>
    /// Prints the one restore-state line that may carry [WARN]: the projects
    /// the index does NOT contain (no usable assets, excluded from the load,
    /// not pulled back in through a ProjectReference). Nothing missing → no
    /// line. Printed after the load on both paths, because only the loaded
    /// workspace can prove an excluded project was not referenced back in.
    /// </summary>
    private static void WriteNotIndexedWarning(
        MSBuildWorkspace workspace,
        string solutionDir,
        List<ProjectRestoreFailure> noAssets,
        List<ProjectRestoreFailure> restoreFailures)
    {
        var line = RestorePolicy.NotIndexedWarning(
            noAssets.Select(f => f.RelativePath).ToList(),
            restoreFailures,
            solutionDir,
            workspace.CurrentSolution.Projects.Select(p => p.FilePath).OfType<string>());
        if (line is not null)
        {
            Console.Error.WriteLine(line);
        }
    }

    /// <summary>
    /// Parses project entries from .sln file lines.
    /// Skips solution folders (GUID {2150E333-...}) which have no file path.
    /// Rejects project paths that resolve outside the solution directory (path traversal).
    /// </summary>
    private static List<(int LineIndex, string RelativePath)> ParseSolutionProjects(
        string[] lines, string solutionDir)
    {
        var result = new List<(int, string)>();
        for (int i = 0; i < lines.Length; i++)
        {
            var line = lines[i].Trim();
            if (!line.StartsWith("Project(", StringComparison.Ordinal)) continue;

            var parts = WorkspaceLoad.SplitProjectLine(line);
            if (parts is null || parts.Length < 2) continue;

            var relativePath = parts[1];
            // Solution folders have the folder name as both "Name" and "Path" (no extension).
            // Skip entries that don't look like file paths.
            if (!Path.HasExtension(relativePath)) continue;

            // Security: reject paths that escape the solution directory.
            var fullProjectPath = Path.GetFullPath(Path.Combine(solutionDir, relativePath));
            if (!IsPathWithinRoot(fullProjectPath, solutionDir))
            {
                Console.Error.WriteLine(
                    $"[WARN] Skipping project with path traversal: '{relativePath}' " +
                    $"resolves to '{fullProjectPath}' which is outside solution root '{solutionDir}'");
                continue;
            }

            result.Add((i, relativePath));
        }
        return result;
    }

    /// <summary>
    /// Checks that <paramref name="path"/> is contained within <paramref name="root"/>.
    /// Both paths are normalized via <see cref="Path.GetFullPath"/> before comparison.
    /// Returns true if <paramref name="path"/> equals root or is a descendant.
    /// </summary>
    private static bool IsPathWithinRoot(string path, string root)
    {
        // Normalize both to handle mixed separators, redundant dots, etc.
        var normalizedPath = Path.GetFullPath(path);
        var normalizedRoot = Path.GetFullPath(root);

        // Ensure root ends with separator so "/foo" doesn't match "/foobar"
        var rootPrefix = normalizedRoot;
        if (!rootPrefix.EndsWith(Path.DirectorySeparatorChar) &&
            !rootPrefix.EndsWith(Path.AltDirectorySeparatorChar))
        {
            rootPrefix += Path.DirectorySeparatorChar;
        }

        return normalizedPath.StartsWith(rootPrefix, StringComparison.OrdinalIgnoreCase) ||
               string.Equals(normalizedPath, normalizedRoot, StringComparison.OrdinalIgnoreCase);
    }

    /// <summary>
    /// Builds a new .sln content string with the specified project line indices removed.
    /// Removes both the Project() line and its corresponding EndProject line, plus the
    /// NestedProjects entries referencing a removed project — MSBuild rejects the whole
    /// filtered file otherwise ("listed as being nested ... but does not exist"), which
    /// falls the load back to per-project loading and degrades cross-project references.
    /// </summary>
    private static string BuildFilteredSolution(string[] lines, HashSet<int> skipLineIndices)
    {
        var result = new List<string>(lines.Length);
        var skipping = false;
        var removedGuids = WorkspaceLoad.RemovedProjectGuids(lines, skipLineIndices);

        for (int i = 0; i < lines.Length; i++)
        {
            if (skipLineIndices.Contains(i))
            {
                skipping = true;
                continue; // skip the Project() line
            }

            if (skipping)
            {
                // Look for the EndProject that closes this project block
                if (lines[i].Trim() == "EndProject")
                {
                    skipping = false;
                    continue; // skip the EndProject line too
                }
                // Shouldn't happen — project lines are always followed by EndProject,
                // but skip any intermediate lines just in case.
                continue;
            }

            result.Add(lines[i]);
        }

        if (removedGuids.Count == 0)
        {
            return string.Join(Environment.NewLine, result);
        }
        return WorkspaceLoad.DropNestedEntriesForRemovedProjects(
            string.Join(Environment.NewLine, result), removedGuids);
    }

    // ── MSBuild registration ─────────────────────────────────────────

    /// <summary>
    /// Register the MSBuild from the global.json-pinned SDK: pick the
    /// installed SDK the muxer would resolve for the pin, verify it actually
    /// carries an MSBuild, and register it. False (nothing registered) keeps
    /// the discovery path — the pin is an improvement, never a requirement.
    /// </summary>
    private static bool TryRegisterPinnedSdk(string pinned)
    {
        try
        {
            var sdksOutput = MsbuildRestore.ListInstalledSdks();
            if (sdksOutput is null)
            {
                return false;
            }
            var pick = MsbuildRestore.ChoosePinnedSdk(MsbuildRestore.ParseListSdks(sdksOutput), pinned);
            if (pick is null)
            {
                return false;
            }
            var msbuildBin = Path.Combine(pick.Value.Root, "MSBuild", "Current", "Bin");
            if (!File.Exists(Path.Combine(msbuildBin, "MSBuild.dll")))
            {
                return false;
            }
            Console.Error.WriteLine(
                $"MSBuild: registering global.json-pinned SDK {pick.Value.Version} at {msbuildBin} " +
                "(matches what `dotnet build` resolves).");
            MSBuildLocator.RegisterMSBuildPath(msbuildBin);
            var msbuildExe = Path.Combine(msbuildBin, "MSBuild.exe");
            if (File.Exists(msbuildExe))
            {
                Environment.SetEnvironmentVariable("MSBUILD_EXE_PATH", msbuildExe);
            }
            return true;
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine(
                $"[INFO] pinned-SDK registration failed ({ex.GetType().Name}: {ex.Message}) — " +
                "falling back to discovery.");
            return false;
        }
    }

    /// <summary>
    /// Register the MSBuild instance the workspace will evaluate through.
    /// Capability-aware since the 2026-10-15 net10 incident: when every
    /// CLI-visible .NET SDK is older than the repo's target frameworks
    /// (raw <c>TargetFramework</c> scan + global.json floor via
    /// <see cref="MsbuildRestore.RequiredSdkMajorFloor"/>), an SDK instance
    /// would fail every project with NETSDK1045 during evaluation — in that
    /// case the highest VS instance wins instead, because VS bundles its own
    /// SDK targets and can evaluate TFMs the CLI cannot. Returns true on
    /// success; sets <paramref name="errorMessage"/> on failure.
    /// </summary>
    private static bool TryRegisterMsBuild(
        string? solutionPath,
        [System.Diagnostics.CodeAnalysis.NotNullWhen(false)] out string? errorMessage)
    {
        // Guard against double-registration in case the function is ever called twice
        // in the same process lifetime (e.g. future test harnesses, daemon mode).
        if (MSBuildLocator.IsRegistered)
        {
            errorMessage = null;
            return true;
        }

        // global.json pin first. `dotnet build` resolves the pinned SDK from
        // the muxer; MSBuildLocator only reports the muxer's DEFAULT SDK —
        // on a machine whose default is newer than the pin (VS2026 RC ships
        // the .NET 11 RC), evaluating with it diverges from every plain
        // build and surfaces as evaluation failures no build shows. Register
        // the pinned SDK's own MSBuild when one matches; discovery stays the
        // fallback.
        if (solutionPath is not null && File.Exists(solutionPath))
        {
            var pinDir = Path.GetDirectoryName(Path.GetFullPath(solutionPath)) ?? ".";
            var pinned = MsbuildRestore.GlobalJsonSdkVersion(pinDir);
            if (pinned is not null)
            {
                if (TryRegisterPinnedSdk(pinned))
                {
                    errorMessage = null;
                    return true;
                }
                Console.Error.WriteLine(
                    $"[INFO] global.json pins SDK {pinned} but no matching installed SDK was found — " +
                    "falling back to MSBuild discovery.");
            }
        }

        try
        {
            var instances = MSBuildLocator
                .QueryVisualStudioInstances()
                .ToList();

            if (instances.Count == 0)
            {
                errorMessage =
                    "No MSBuild instance discovered on this machine. " +
                    "Install the .NET SDK (matching the helper's TargetFramework) " +
                    "or set MSBUILD_EXE_PATH.";
                return false;
            }

            // Prefer .NET SDK instances over Visual Studio instances.
            // The VS BuildHost (net472) crashes with TypeInitializationException
            // when loading solutions that contain certain project types — so the
            // VS instance is only chosen when no SDK instance can even target
            // the repo (certain NETSDK1045 load failure either way).
            var requiredMajor = MsbuildRestore.RequiredSdkMajorFloor(solutionPath);
            var candidates = instances
                .Select(i => new MsbuildCandidate(i.Version, i.DiscoveryType == DiscoveryType.DotNetSdk))
                .ToList();
            var (index, isSdk) = MsbuildRestore.ChooseMsBuildInstance(candidates, requiredMajor);
            var instance = instances[index];
            if (!isSdk)
            {
                Console.Error.WriteLine(
                    $"[INFO] no CLI .NET SDK instance can target net{requiredMajor} projects of " +
                    $"'{solutionPath}' — registering the VS MSBuild '{instance.Name}' v{instance.Version} " +
                    "instead (VS-bundled SDK targets).");
            }

            Console.Error.WriteLine(
                $"MSBuild: registering '{instance.Name}' v{instance.Version} at {instance.MSBuildPath}");
            MSBuildLocator.RegisterInstance(instance);

            // Set MSBUILD_EXE_PATH so the Roslyn BuildHost uses the same MSBuild
            // binary we just registered, instead of discovering a different (possibly
            // incompatible) one from Visual Studio.
            if (!string.IsNullOrEmpty(instance.MSBuildPath) && File.Exists(instance.MSBuildPath))
            {
                Environment.SetEnvironmentVariable("MSBUILD_EXE_PATH", instance.MSBuildPath);
            }

            errorMessage = null;
            return true;
        }
        catch (Exception ex)
        {
            errorMessage =
                $"Failed to register MSBuild: {ex.GetType().Name}: {ex.Message}{Environment.NewLine}{ex.StackTrace}";
            return false;
        }
    }

    // ── Argument parsers ─────────────────────────────────────────────

    /// <summary>
    /// Reads the next argument value or prints an error and returns null.
    /// Shared by all subcommand parsers to avoid the `if (i+1 >= args.Length)` boilerplate.
    /// </summary>
    private static string? RequireValue(string[] args, ref int i, string flag)
    {
        if (i + 1 >= args.Length)
        {
            Console.Error.WriteLine($"{flag} requires a value");
            return null;
        }
        return args[++i];
    }

    /// <summary>
    /// Reads the next arg value and validates it as a filesystem path.
    ///
    /// SECURITY: All CLI path arguments must go through this helper instead of
    /// <see cref="RequireValue"/>. <see cref="Path.GetFullPath"/> canonicalizes
    /// the path (collapsing "..", resolving relative segments, rejecting
    /// malformed inputs), which prevents path-traversal attacks where a
    /// crafted argument could read or write outside expected directories
    /// (Aikido group 30640677). The .NET helper is invoked by the Rust parent
    /// process; this is defense-in-depth, not the primary boundary.
    /// </summary>
    /// <param name="mustExist">If true, the path must point to an existing file.</param>
    /// <returns>The canonicalized absolute path, or null + stderr message on failure.</returns>
    private static string? RequireValidPath(string[] args, ref int i, string flag, bool mustExist)
    {
        var raw = RequireValue(args, ref i, flag);
        if (raw is null) return null;

        if (string.IsNullOrWhiteSpace(raw))
        {
            Console.Error.WriteLine($"{flag} must not be empty or whitespace");
            return null;
        }

        string full;
        try
        {
            // GetFullPath normalizes separators, resolves relative segments
            // (../..), and rejects malformed inputs. This is the central
            // path-traversal defense for CLI args.
            full = Path.GetFullPath(raw);
        }
        catch (Exception ex) when (ex is ArgumentException or PathTooLongException or NotSupportedException)
        {
            Console.Error.WriteLine($"{flag}: invalid path '{raw}': {ex.Message}");
            return null;
        }

        if (mustExist && !File.Exists(full))
        {
            Console.Error.WriteLine($"{flag}: file not found: {full}");
            return null;
        }

        return full;
    }

    private static (string? SolutionPath, string? ProjectPath, string OutputPath, string? ProjectFilter)?
        ParseIndexArgs(string[] args)
    {
        string? solutionPath = null;
        string? projectPath = null;
        string? outputPath = null;
        string? projectFilter = null;

        for (int i = 0; i < args.Length; i++)
        {
            switch (args[i])
            {
                case "--solution":
                    solutionPath = RequireValidPath(args, ref i, "--solution", mustExist: true);
                    if (solutionPath is null) return null;
                    break;
                case "--project":
                    projectPath = RequireValidPath(args, ref i, "--project", mustExist: true);
                    if (projectPath is null) return null;
                    break;
                case "--output":
                    outputPath = RequireValidPath(args, ref i, "--output", mustExist: false);
                    if (outputPath is null) return null;
                    break;
                case "--filter-project":
                    projectFilter = RequireValue(args, ref i, "--filter-project");
                    if (projectFilter is null) return null;
                    break;
                default:
                    Console.Error.WriteLine($"Unknown argument: {args[i]}");
                    return null;
            }
        }

        if (string.IsNullOrEmpty(outputPath))
        {
            Console.Error.WriteLine("--output is required");
            return null;
        }

        if (string.IsNullOrEmpty(solutionPath) && string.IsNullOrEmpty(projectPath))
        {
            Console.Error.WriteLine("Either --solution or --project must be specified");
            return null;
        }

        return (solutionPath, projectPath, outputPath!, projectFilter);
    }

    private static (string SolutionPath, string Symbol, string OutputPath, string? ProjectFilter)?
        ParseFindRefsArgs(string[] args)
    {
        string? solutionPath = null;
        string? symbol = null;
        string? outputPath = null;
        string? projectFilter = null;

        for (int i = 0; i < args.Length; i++)
        {
            switch (args[i])
            {
                case "--solution":
                    solutionPath = RequireValidPath(args, ref i, "--solution", mustExist: true);
                    if (solutionPath is null) return null;
                    break;
                case "--symbol":
                    symbol = RequireValue(args, ref i, "--symbol");
                    if (symbol is null) return null;
                    break;
                case "--output":
                    outputPath = RequireValidPath(args, ref i, "--output", mustExist: false);
                    if (outputPath is null) return null;
                    break;
                case "--filter-project":
                    projectFilter = RequireValue(args, ref i, "--filter-project");
                    if (projectFilter is null) return null;
                    break;
                default:
                    Console.Error.WriteLine($"Unknown argument: {args[i]}");
                    return null;
            }
        }

        if (string.IsNullOrEmpty(solutionPath)) { Console.Error.WriteLine("find-refs: --solution is required"); return null; }
        if (string.IsNullOrEmpty(symbol)) { Console.Error.WriteLine("find-refs: --symbol is required"); return null; }
        if (string.IsNullOrEmpty(outputPath)) { Console.Error.WriteLine("find-refs: --output is required"); return null; }

        return (solutionPath!, symbol!, outputPath!, projectFilter);
    }

    private static (string SolutionPath, IReadOnlyList<string> Symbols, string OutputPath)?
        ParseBatchFindRefsArgs(string[] args)
    {
        string? solutionPath = null;
        string? symbolsFile = null;
        string? symbolsInline = null;
        string? outputPath = null;

        for (int i = 0; i < args.Length; i++)
        {
            switch (args[i])
            {
                case "--solution":
                    solutionPath = RequireValidPath(args, ref i, "--solution", mustExist: true);
                    if (solutionPath is null) return null;
                    break;
                case "--symbols-file":
                    symbolsFile = RequireValidPath(args, ref i, "--symbols-file", mustExist: true);
                    if (symbolsFile is null) return null;
                    break;
                case "--symbols":
                    symbolsInline = RequireValue(args, ref i, "--symbols");
                    if (symbolsInline is null) return null;
                    break;
                case "--output":
                    outputPath = RequireValidPath(args, ref i, "--output", mustExist: false);
                    if (outputPath is null) return null;
                    break;
                default:
                    Console.Error.WriteLine($"Unknown argument: {args[i]}");
                    return null;
            }
        }

        if (string.IsNullOrEmpty(solutionPath)) { Console.Error.WriteLine("batch-find-refs: --solution is required"); return null; }
        if (string.IsNullOrEmpty(outputPath)) { Console.Error.WriteLine("batch-find-refs: --output is required"); return null; }

        IReadOnlyList<string> symbols;
        if (!string.IsNullOrEmpty(symbolsFile))
        {
            // Existence + canonicalization already enforced by RequireValidPath
            // above (mustExist: true). No redundant File.Exists here.
            symbols = File.ReadAllLines(symbolsFile)
                .Select(l => l.Trim())
                .Where(l => !string.IsNullOrEmpty(l) && !l.StartsWith('#'))
                .ToList();
        }
        else if (!string.IsNullOrEmpty(symbolsInline))
        {
            symbols = symbolsInline.Split(';', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries);
        }
        else
        {
            Console.Error.WriteLine("batch-find-refs: --symbols-file or --symbols is required");
            return null;
        }

        if (symbols.Count == 0)
        {
            Console.Error.WriteLine("batch-find-refs: no symbols to resolve");
            return null;
        }

        return (solutionPath!, symbols, outputPath!);
    }

    // ── Usage ────────────────────────────────────────────────────────

    [ExcludeFromCodeCoverage]
    private static void PrintUsage()
    {
        Console.WriteLine("scip-csharp — SCIP symbol indexer for C#");
        Console.WriteLine();
        Console.WriteLine("Usage:");
        Console.WriteLine("  scip-csharp index --solution <path> --output <path> [--filter-project <name>]");
        Console.WriteLine("  scip-csharp index --project <path> --output <path>");
        Console.WriteLine("  scip-csharp find-refs --solution <path> --symbol <scip-key> --output <path>");
        Console.WriteLine("  scip-csharp batch-find-refs --solution <path> --symbols-file <path> --output <path>");
        Console.WriteLine("  scip-csharp batch-find-refs --solution <path> --symbols <key1;key2;...> --output <path>");
        Console.WriteLine("  scip-csharp serve --solution <path>");
        Console.WriteLine();
        Console.WriteLine("Options (index):");
        Console.WriteLine("  --solution <path>         Path to .sln file");
        Console.WriteLine("  --project <path>          Path to .csproj file");
        Console.WriteLine("  --output <path>           Output JSON file path");
        Console.WriteLine("  --filter-project <name>   Only index this project within a solution");
        Console.WriteLine();
        Console.WriteLine("Options (find-refs):");
        Console.WriteLine("  --solution <path>         Path to .sln file");
        Console.WriteLine("  --symbol <scip-key>       SCIP symbol key to resolve references for");
        Console.WriteLine("  --output <path>           Output JSON file path");
        Console.WriteLine("  --filter-project <name>   Limit compilation scope (references still searched globally)");
        Console.WriteLine();
        Console.WriteLine("Options (batch-find-refs):");
        Console.WriteLine("  --solution <path>         Path to .sln file");
        Console.WriteLine("  --symbols-file <path>     File with one SCIP key per line");
        Console.WriteLine("  --symbols <key1;key2>     Semicolon-separated SCIP keys");
        Console.WriteLine("  --output <path>           Output JSON file path");
        Console.WriteLine();
        Console.WriteLine("Options (serve):");
        Console.WriteLine("  --solution <path>         Path to .sln file (loaded once; the process then");
        Console.WriteLine("                            serves find-refs/reload requests as JSON lines on");
        Console.WriteLine("                            stdin/stdout until EOF or a shutdown request)");
    }

    [ExcludeFromCodeCoverage]
    private static async Task<int> UnknownCommand(string cmd)
    {
        await Console.Error.WriteLineAsync($"Unknown command: '{cmd}'. Use 'index', 'find-refs', 'batch-find-refs', or 'serve'.").ConfigureAwait(false);
        return 1;
    }
}
