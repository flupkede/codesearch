using System.Diagnostics;
using System.Text.RegularExpressions;

namespace ScipCsharp;

/// <summary>
/// Restore policy for the design-time workspace load: MSBuildWorkspace does
/// not restore, but running <c>dotnet restore</c> on every reindex is far too
/// heavy for multi-repo hubs. Restore only when the evidence says assets are
/// missing or stale. Compiled into both scip-csharp and the test project via
/// a linked Compile item (same pattern as WorkspaceLoad.cs).
/// </summary>
/// <summary>
/// File names whose change invalidates NuGet restore state even though no
/// .csproj changed: under central package management versions live in
/// Directory.Packages.props, and MSBuild/NuGet import the rest from parent
/// directories. Compared case-insensitively.
/// </summary>
public static class RestoreInputs
{
    public const string PackagesProps = "Directory.Packages.props";
    public const string BuildProps = "Directory.Build.props";
    public const string BuildTargets = "Directory.Build.targets";
    public const string NuGetConfig = "NuGet.config";
    public const string GlobalJson = "global.json";

    public static readonly string[] FileNames =
    {
        PackagesProps, BuildProps, BuildTargets, NuGetConfig, GlobalJson,
    };
}

/// <summary>
/// End-of-life <c>netcoreapp</c> frameworks: a modern SDK can still build
/// them, but the design-time workspace load cannot resolve their reference
/// assemblies, and every type use cascades into CS0518 ("System.Object is
/// not defined") — a tool-side gap, not a code-health signal. Projects
/// targeting one of these prefixes are skipped with an [INFO] note instead
/// of being compiled into warning noise. Compared case-insensitively;
/// <c>netstandard2.0</c> libraries are deliberately NOT skipped (legitimately
/// modern) and neither is anything on the supported <c>net</c> line.
/// </summary>
public static class SkippedFrameworks
{
    public static readonly string[] EndOfLifePrefixes =
    {
        "netcoreapp1", "netcoreapp2", "netcoreapp3",
    };

    public static bool IsEndOfLife(string targetFramework)
    {
        var tfm = targetFramework.Trim();
        foreach (var prefix in EndOfLifePrefixes)
        {
            if (tfm.StartsWith(prefix, StringComparison.OrdinalIgnoreCase))
            {
                return true;
            }
        }
        return false;
    }

    /// <summary>
    /// The first target framework from raw .csproj text — best effort:
    /// conditional property groups are not evaluated, which is fine for a
    /// skip-guard (a project whose FIRST target is EOL is exactly the one
    /// whose load would cascade).
    /// </summary>
    public static string? ExtractFromProjectText(string projectText)
    {
        var match = System.Text.RegularExpressions.Regex.Match(
            projectText, @"<TargetFrameworks?>([^<]+)</");
        if (!match.Success)
        {
            return null;
        }
        return match.Groups[1].Value.Split(';')[0].Trim();
    }
}

/// <summary>
/// A project whose own restore failed (or was never reached) during the
/// restore chain. With usable existing assets it is still indexed — its
/// compilation diagnostics are restore-caused ([INFO], never driving the
/// warning icon); without assets it is excluded from the load entirely and
/// surfaces through <see cref="RestorePolicy.NotIndexedWarning"/>.
/// <see cref="Attempted"/> is false only when the chain never reached the
/// project (another restore still running, budget exhausted before its turn).
/// <see cref="ErrorCode"/> is the first MSB/NuGet/SDK code in the project's
/// own restore output, when there is one.
/// </summary>
internal sealed record ProjectRestoreFailure(
    string ProjectName,
    string RelativePath,
    string FirstError,
    bool Attempted,
    string? ErrorCode);

internal static class RestorePolicy
{
    /// <summary>Env override for the restore kill timeout, in seconds.</summary>
    public const string TimeoutEnvName = "CODESEARCH_RESTORE_TIMEOUT_SECS";
    private const string RestoreTimeoutEnv = TimeoutEnvName;
    private const int DefaultRestoreTimeoutSeconds = 300;

    /// <summary>
    /// True when at least one project needs a restore — see
    /// <see cref="ProjectsNeedingRestore"/> for what "needs" means.
    /// </summary>
    public static bool NeedsRestore(IEnumerable<string> projectRelativePaths, string solutionDir) =>
        ProjectsNeedingRestore(projectRelativePaths, solutionDir).Count > 0;

    /// <summary>
    /// The projects that need a restore, in the order given (solution
    /// order): a project needs one when it lacks
    /// <c>obj/project.assets.json</c>, has one older than its .csproj, has
    /// one older than ANY restore input (<see cref="RestoreInputs"/>) found
    /// walking up from the project dir to the solution dir and the repo
    /// root, or has an <c>obj/project.nuget.cache</c> recording its last
    /// restore as failed. An empty result means every project has fresh
    /// assets and restore can be skipped entirely — the steady state of an
    /// actively developed repo.
    /// </summary>
    public static List<string> ProjectsNeedingRestore(IEnumerable<string> projectRelativePaths, string solutionDir)
    {
        var walkRoot = FindWalkRoot(solutionDir);
        var needing = new List<string>();
        foreach (var relative in projectRelativePaths)
        {
            var projectPath = ResolveProjectPath(solutionDir, relative);
            var projectDir = Path.GetDirectoryName(projectPath) ?? solutionDir;
            var assetsPath = Path.Combine(projectDir, "obj", "project.assets.json");
            if (!File.Exists(assetsPath))
            {
                needing.Add(relative);
                continue;
            }
            var assetsTime = File.GetLastWriteTimeUtc(assetsPath);
            if (File.GetLastWriteTimeUtc(projectPath) > assetsTime
                || AnyRestoreInputNewerThan(projectDir, walkRoot, assetsTime)
                || LastRestoreFailed(projectDir))
            {
                needing.Add(relative);
            }
        }
        return needing;
    }

    /// <summary>
    /// True when the project's own <c>obj/project.nuget.cache</c> records the
    /// last restore as failed: a failed restore still writes a fresh
    /// <c>project.assets.json</c> (measured: exit 1, assets newer than the
    /// csproj), so freshness alone would never re-attempt and a dead feed
    /// would look healthy on every later reindex. Missing, locked or
    /// unparsable cache reads as healthy — the flag only ever adds a
    /// restore attempt, never blocks one.
    /// </summary>
    private static bool LastRestoreFailed(string projectDir)
    {
        var cachePath = Path.Combine(projectDir, "obj", "project.nuget.cache");
        try
        {
            using var doc = System.Text.Json.JsonDocument.Parse(File.ReadAllText(cachePath));
            return doc.RootElement.TryGetProperty("success", out var success)
                && success.ValueKind == System.Text.Json.JsonValueKind.False;
        }
        catch (Exception)
        {
            return false;
        }
    }

    /// <summary>
    /// The highest directory restore inputs are collected from: the repo root
    /// when one sits at or above the solution dir (inputs above the solution
    /// dir still apply to it), otherwise the solution dir itself.
    /// </summary>
    private static string FindWalkRoot(string solutionDir)
    {
        var dir = Path.GetFullPath(solutionDir);
        while (true)
        {
            if (Directory.Exists(Path.Combine(dir, ".git")) || File.Exists(Path.Combine(dir, ".git")))
            {
                return dir;
            }
            var parent = Directory.GetParent(dir)?.FullName;
            if (string.IsNullOrEmpty(parent) || PathsEqual(parent, dir))
            {
                return Path.GetFullPath(solutionDir);
            }
            dir = parent;
        }
    }

    private static bool AnyRestoreInputNewerThan(string startDir, string walkRoot, DateTime assetsTime) =>
        RestoreInputFilesUpTo(startDir, walkRoot)
            .Any(file => File.GetLastWriteTimeUtc(file) > assetsTime);

    /// <summary>
    /// Every restore-input file found walking up from the project dir to
    /// the walk root — ONE walk for both readers: the staleness check and
    /// the restore record's fingerprint must see the same file set, or a
    /// stale record can skip a needed restore until its expiry. Names
    /// match case-insensitively (NuGet honours e.g. lowercase nuget.config
    /// on case-sensitive filesystems where an exact-case probe misses it).
    /// A stale .sln entry can name a project folder that no longer exists:
    /// read "no inputs found there" and keep walking up — a missing
    /// folder must never fail the fingerprint or the staleness check.
    /// </summary>
    internal static List<string> RestoreInputFiles(string projectRelativePath, string solutionDir)
    {
        var projectPath = ResolveProjectPath(solutionDir, projectRelativePath);
        var projectDir = Path.GetDirectoryName(projectPath) ?? solutionDir;
        return RestoreInputFilesUpTo(projectDir, FindWalkRoot(solutionDir));
    }

    private static List<string> RestoreInputFilesUpTo(string startDir, string walkRoot)
    {
        var found = new List<string>();
        var dir = PathGuard.Inside(walkRoot, startDir);
        while (true)
        {
            if (Directory.Exists(dir))
            {
                foreach (var file in Directory.GetFiles(dir))
                {
                    if (RestoreInputs.FileNames.Contains(Path.GetFileName(file), StringComparer.OrdinalIgnoreCase))
                    {
                        found.Add(file);
                    }
                }
            }
            if (PathsEqual(dir, walkRoot))
            {
                return found;
            }
            var parent = Directory.GetParent(dir)?.FullName;
            if (string.IsNullOrEmpty(parent) || PathsEqual(parent, dir))
            {
                return found;
            }
            dir = parent;
        }
    }

    /// <summary>
    /// True when the project has an <c>obj/project.assets.json</c> at all:
    /// after a FAILED restore this distinguishes "restore-failed but usable
    /// existing assets" (index it; its compile errors are restore-caused)
    /// from "nothing to compile against" (exclude the project entirely).
    /// </summary>
    public static bool HasUsableAssets(string projectRelativePath, string solutionDir)
    {
        var projectPath = ResolveProjectPath(solutionDir, projectRelativePath);
        var projectDir = Path.GetDirectoryName(projectPath) ?? solutionDir;
        return File.Exists(Path.Combine(projectDir, "obj", "project.assets.json"));
    }

    // MSBuild/Windows paths use backslashes; on non-Windows '\' is an ordinary filename char.
    internal static string ResolveProjectPath(string solutionDir, string relative) =>
        Path.GetFullPath(Path.Combine(solutionDir, relative.Replace('\\', Path.DirectorySeparatorChar)));

    /// <summary>
    /// The project's name for wire lines: without path or extension,
    /// resolved through the platform separator — a .sln relative path uses
    /// backslashes, which are not separators on Linux.
    /// </summary>
    internal static string ProjectDisplayName(string solutionDir, string relative) =>
        Path.GetFileNameWithoutExtension(ResolveProjectPath(solutionDir, relative));

    private static bool PathsEqual(string left, string right) =>
        string.Equals(
            Path.GetFullPath(left).TrimEnd(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar),
            Path.GetFullPath(right).TrimEnd(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar),
            StringComparison.OrdinalIgnoreCase);

    /// <summary>MSBuild/NuGet/SDK error codes as they print: "error NU1101:".</summary>
    private static readonly Regex ErrorCodePattern = new("error ([A-Z][A-Z0-9]+):");

    /// <summary>
    /// The first MSB/NuGet/SDK error code in the output, when there is one —
    /// the not-indexed line carries it so the operator can grep the cause.
    /// </summary>
    public static string? FirstErrorCode(string restoreOutput)
    {
        var match = ErrorCodePattern.Match(restoreOutput ?? string.Empty);
        return match.Success ? match.Groups[1].Value : null;
    }

    /// <summary>
    /// The diagnostic kernel of a failed restore — up to three "error" lines
    /// (NU11xx feed/resolution failures tell the operator WHAT to fix, e.g.
    /// an unreachable private feed), each capped at 160 chars, joined for the
    /// single [WARN] line. The restore's own output is otherwise discarded.
    /// </summary>
    public static string ExtractRestoreErrors(string restoreOutput)
    {
        if (string.IsNullOrWhiteSpace(restoreOutput))
        {
            return string.Empty;
        }
        var errors = restoreOutput
            .Split('\n')
            .Select(l => l.TrimEnd('\r'))
            .Where(l => l.Contains("error", StringComparison.OrdinalIgnoreCase))
            .Select(ExcerptFromErrorCode)
            .Take(3)
            .ToList();
        return errors.Count == 0
            ? string.Empty
            : " Restore output: " + string.Join(" | ", errors);
    }

    /// <summary>
    /// One bounded error excerpt: it starts at <c>error XX1234:</c> when the
    /// line carries a code — a long project path must not eat the 160-char
    /// budget before the reason the operator needs.
    /// </summary>
    private static string ExcerptFromErrorCode(string line)
    {
        var match = ErrorCodePattern.Match(line);
        var excerpt = match.Success ? line[match.Index..] : line;
        return excerpt.Length > 160 ? excerpt[..157] + "..." : excerpt;
    }

    /// <summary>Bounded wire cap: project lines emitted before the overflow line.</summary>
    public const int MaxDegradedRestoreProjects = 3;

    /// <summary>
    /// Bounded [RESTORE-DEGRADED] wire lines for a per-project restore
    /// fallback that left projects unrestored: one count line carrying the
    /// fix command, up to <see cref="MaxDegradedRestoreProjects"/> project
    /// lines, one overflow line. The hub captures these into a per-repo
    /// degraded-restore record (todo #377) — a typed prefix, never [WARN]:
    /// a dead private feed is environment state, not a symbol-index defect,
    /// and must not drive the caller-facing warning icon.
    /// </summary>
    public static IReadOnlyList<string> RestoreDegradedLines(
        IReadOnlyList<(string ProjectName, string FirstError)> failures)
    {
        if (failures.Count == 0)
        {
            return [];
        }
        var lines = new List<string>
        {
            $"[RESTORE-DEGRADED] {failures.Count} project(s) failed their own restore — C# index degraded; " +
            "run 'dotnet restore' on the solution to fix",
        };
        foreach (var (projectName, firstError) in failures.Take(MaxDegradedRestoreProjects))
        {
            lines.Add(
                $"[RESTORE-DEGRADED] {projectName}: " +
                (string.IsNullOrWhiteSpace(firstError) ? "no error detail captured" : firstError));
        }
        if (failures.Count > MaxDegradedRestoreProjects)
        {
            lines.Add(
                $"[RESTORE-DEGRADED] +{failures.Count - MaxDegradedRestoreProjects} more project(s) failed restore");
        }
        return lines;
    }

    /// <summary>Wire cap for the not-indexed line: the hub cuts warnings at
    /// 220, and the trailing advice must survive that cut.</summary>
    public const int NotIndexedLineBudget = 200;

    /// <summary>Project names the not-indexed line carries before "+K more".</summary>
    public const int NotIndexedNameLimit = 3;

    /// <summary>
    /// The one restore-state line that IS a [WARN]: it names projects the index
    /// does NOT contain, which no search result can reveal — every other
    /// restore line stays [INFO] so environment state never drives the
    /// caller-facing warning icon. Index coverage is not environment state.
    /// Lists only excluded projects truly absent from the loaded workspace (an
    /// excluded project can still be pulled in through a ProjectReference);
    /// null when nothing is missing. Names carry no path or extension, in
    /// solution order, and the whole line stays within
    /// <see cref="NotIndexedLineBudget"/> characters so the trailing advice
    /// survives the hub's cut. "restore not finished" instead of
    /// "restore failed" when no listed project was even attempted.
    /// </summary>
    public static string? NotIndexedWarning(
        IReadOnlyList<string> excludedRelativePaths,
        IReadOnlyList<ProjectRestoreFailure> restoreFailures,
        string solutionDir,
        IEnumerable<string> loadedProjectPaths)
    {
        var loaded = new HashSet<string>(loadedProjectPaths, StringComparer.OrdinalIgnoreCase);
        var missing = excludedRelativePaths
            .Where(rel => !loaded.Contains(ResolveProjectPath(solutionDir, rel)))
            .ToList();
        if (missing.Count == 0)
        {
            return null;
        }
        var byPath = restoreFailures
            .GroupBy(f => f.RelativePath, StringComparer.OrdinalIgnoreCase)
            .ToDictionary(g => g.Key, g => g.First(), StringComparer.OrdinalIgnoreCase);
        string? code = null;
        var anyAttempted = false;
        foreach (var relative in missing)
        {
            if (byPath.TryGetValue(relative, out var failure))
            {
                anyAttempted |= failure.Attempted;
                code ??= failure.ErrorCode;
            }
        }
        var wording = anyAttempted ? "restore failed" : "restore not finished";
        var prefix =
            $"[WARN] {missing.Count} project(s) not indexed, {wording}" +
            (code is null ? "" : $" ({code})") + ": ";
        const string advice = ". Run dotnet restore, then refresh_symbol_index.";
        var names = missing
            .Select(rel => Path.GetFileNameWithoutExtension(ResolveProjectPath(solutionDir, rel)))
            .ToList();
        string Line(int take)
        {
            var suffix = missing.Count > take ? $" (+{missing.Count - take} more)" : "";
            return prefix + string.Join(", ", names.Take(take)) + suffix + advice;
        }
        var best = 1;
        for (var take = 1; take <= Math.Min(names.Count, NotIndexedNameLimit); take++)
        {
            if (Line(take).Length > NotIndexedLineBudget)
            {
                break;
            }
            best = take;
        }
        var line = Line(best);
        if (line.Length > NotIndexedLineBudget)
        {
            // The first name alone does not fit: shorten it so the advice
            // still survives the hub's 220-char cut.
            var suffix = missing.Count > 1 ? $" (+{missing.Count - 1} more)" : "";
            var room = NotIndexedLineBudget - prefix.Length - suffix.Length - advice.Length;
            var first = room <= 0 ? "" : (names[0].Length > room ? names[0][..room] : names[0]);
            line = prefix + first + suffix + advice;
        }
        return line;
    }

    /// <summary>
    /// Restore wait timeout in seconds: <c>CODESEARCH_RESTORE_TIMEOUT_SECS</c>
    /// when set to a positive integer, otherwise 300. Unparseable values fall
    /// back to the default rather than failing the load.
    /// </summary>
    public static int RestoreTimeoutSeconds()
    {
        var raw = Environment.GetEnvironmentVariable(RestoreTimeoutEnv);
        if (int.TryParse(raw, out var seconds) && seconds > 0)
        {
            return seconds;
        }
        return DefaultRestoreTimeoutSeconds;
    }

    /// <summary>
    /// The line emitted when the bounded wait expires while a restore is
    /// still running — serve mode only: gated commands exit
    /// <see cref="ExitCodes.RestorePending"/> instead. The restore is NOT
    /// killed: it keeps running in the background (the child outlives this
    /// helper), serve keeps answering from the existing workspace, and any
    /// later index/find-refs run is gated by the restore marker until the
    /// fresh assets land. INFO, never WARN: restore state must not drive the
    /// caller-facing warning icon — the not-indexed line
    /// (<see cref="NotIndexedWarning"/>) is the one exception. Pinned by test
    /// so a "killed" wording cannot sneak back in. <paramref name="tool"/>
    /// names the restore flavor still running (dotnet restore, or the VS
    /// MSBuild fallback).
    /// </summary>
    public static string StillRunningWarning(int seconds, string tool = "dotnet restore") =>
        $"[INFO] {tool} still running after {seconds}s — serve keeps answering from the " +
        "existing workspace (degraded symbols) while restore continues in the background; " +
        "index and find-refs runs are gated until it finishes and the next reindex picks up " +
        $"the fresh assets. Raise with {TimeoutEnvName} if this solution legitimately needs longer.";
}
