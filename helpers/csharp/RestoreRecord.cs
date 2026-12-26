using System.Security.Cryptography;
using System.Text;
using System.Text.Json;

namespace ScipCsharp;

/// <summary>
/// A per-solution record of restore attempts that cannot succeed yet, so a
/// helper run does not repeat a chain whose outcome is already known: while
/// the fingerprint (SDK list + input CONTENTS) is unchanged and each entry's
/// assets state still matches reality, its projects are settled and the
/// chain is skipped until the expiry passes. Written after the chain, before
/// the workspace load; deleted when nothing is left to remember. The clock
/// is always an argument, never read directly, so tests are deterministic.
/// </summary>
internal static class RestoreRecord
{
    internal const int FormatVersion = 1;
    internal const string FileSuffix = ".record.json";

    /// <summary>Record lifetime when the chain output names an unreachable feed (NU1801/NU1301) — the state can heal on its own.</summary>
    internal static readonly TimeSpan FeedUnreachableExpiry = TimeSpan.FromHours(1);

    /// <summary>Record lifetime for every other recorded failure (SDK gaps and the like) — the chain also re-runs when the record expires.</summary>
    internal static readonly TimeSpan DefaultExpiry = TimeSpan.FromHours(24);

    /// <summary>NuGet codes that mean "feed not reachable": measured on this machine, they print on stdout.</summary>
    internal static readonly string[] FeedUnreachableCodes = ["NU1801", "NU1301"];

    internal sealed record Entry(
        string RelativePath,
        bool HadAssets,
        bool Failed,
        string? ErrorCode,
        string FirstError);

    internal sealed record Data(DateTime ExpiryUtc, IReadOnlyList<Entry> Projects);

    private sealed record Payload(int Format, DateTime ExpiryUtc, string Fingerprint, List<Entry> Projects);

    internal static bool IsFeedUnreachableOutput(string output) =>
        FeedUnreachableCodes.Any(code => (output ?? string.Empty).Contains(code, StringComparison.Ordinal));

    internal static DateTime ExpiryFor(bool feedUnreachable, DateTime nowUtc) =>
        nowUtc + (feedUnreachable ? FeedUnreachableExpiry : DefaultExpiry);

    /// <summary>
    /// The record for this solution when it is still valid: present, the
    /// current format, unexpired and matching the expected fingerprint.
    /// Missing, corrupt or locked reads as "no record" — the next run then
    /// takes the full chain, which is always safe.
    /// </summary>
    internal static Data? Load(string solutionPath, string expectedFingerprint, DateTime nowUtc)
    {
        try
        {
            var path = RestorePendingMarker.PathFor(solutionPath, FileSuffix);
            if (!File.Exists(path))
            {
                return null;
            }
            var payload = JsonSerializer.Deserialize<Payload>(File.ReadAllText(path));
            if (payload is null
                || payload.Format != FormatVersion
                || payload.ExpiryUtc <= nowUtc
                || !string.Equals(payload.Fingerprint, expectedFingerprint, StringComparison.Ordinal))
            {
                return null;
            }
            return new Data(payload.ExpiryUtc, payload.Projects);
        }
        catch (Exception ex) when (ex is IOException or JsonException or UnauthorizedAccessException)
        {
            return null;
        }
    }

    /// <summary>
    /// Temp-file + move write, like the marker: a reader never sees a
    /// half-written record. The temp name is unique per call (two helpers on
    /// one solution would otherwise share it) and the move gets a bounded
    /// retry for the Windows AV/search-indexer rename race. The record is
    /// an optional cache: a write that still fails is logged and skipped,
    /// never thrown — this load's report must not depend on the cache
    /// write succeeding, and a lock that outlives the retries must never
    /// spin the helper until the hub's 900 s kill.
    /// </summary>
    internal static void Save(string solutionPath, string fingerprint, Data data)
    {
        string? temp = null;
        try
        {
            var path = RestorePendingMarker.PathFor(solutionPath, FileSuffix);
            Directory.CreateDirectory(Path.GetDirectoryName(path)!);
            temp = path + "." + Guid.NewGuid().ToString("N") + ".tmp";
            File.WriteAllText(temp, JsonSerializer.Serialize(
                new Payload(FormatVersion, data.ExpiryUtc, fingerprint, data.Projects.ToList())));
            for (var attempt = 1; ; attempt++)
            {
                try
                {
                    File.Move(temp, path, overwrite: true);
                    return;
                }
                catch (Exception ex) when (ex is IOException or UnauthorizedAccessException && attempt < 3)
                {
                    Thread.Sleep(250);
                }
            }
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            Console.Error.WriteLine($"[INFO] restore record not written ({ex.GetType().Name}: {ex.Message}) — continuing.");
            if (temp is not null)
            {
                try
                {
                    File.Delete(temp);
                }
                catch (Exception del) when (del is IOException or UnauthorizedAccessException)
                {
                }
            }
        }
    }

    internal static void Delete(string solutionPath)
    {
        try
        {
            File.Delete(RestorePendingMarker.PathFor(solutionPath, FileSuffix));
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            // Best effort: an expired record is re-saved over, a locked one
            // reads as absent.
        }
    }

    /// <summary>
    /// SHA-256 over the installed-SDK list and the CONTENTS (never the
    /// times) of every restore input: each project's csproj, the
    /// packages.lock.json and packages.config beside it, and the restore
    /// inputs the staleness walk finds. Any input change invalidates the
    /// record, so the chain runs again.
    /// </summary>
    internal static string ComputeFingerprint(
        string solutionDir,
        IEnumerable<string> projectRelativePaths,
        string? sdkListOutput)
    {
        var sb = new StringBuilder();
        sb.Append("sdk: ").AppendLine(sdkListOutput ?? "absent");
        var inputs = new SortedSet<string>(StringComparer.Ordinal);
        foreach (var relative in projectRelativePaths.Distinct(StringComparer.OrdinalIgnoreCase)
                     .OrderBy(rel => rel, StringComparer.OrdinalIgnoreCase))
        {
            var projectPath = RestorePolicy.ResolveProjectPath(solutionDir, relative);
            var projectDir = Path.GetDirectoryName(projectPath) ?? solutionDir;
            AppendFile(sb, "project " + relative, projectPath);
            AppendFile(sb, "lock " + relative, Path.Combine(projectDir, "packages.lock.json"));
            AppendFile(sb, "config " + relative, Path.Combine(projectDir, "packages.config"));
            foreach (var input in RestorePolicy.RestoreInputFiles(relative, solutionDir))
            {
                inputs.Add(input);
            }
        }
        foreach (var input in inputs)
        {
            AppendFile(sb, "input " + input, input);
        }
        return Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(sb.ToString())));
    }

    private static void AppendFile(StringBuilder sb, string label, string path)
    {
        sb.Append(label).Append('\n');
        try
        {
            sb.AppendLine(File.ReadAllText(path));
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            // Absent and unreadable must differ from any content — and from
            // each other, so a locked file never validates a stale record.
            sb.AppendLine(File.Exists(path) ? "unreadable" : "absent");
        }
    }

    /// <summary>
    /// A recorded project is settled when it has assets now exactly as it
    /// had when it was recorded — after a git clean that is no longer true
    /// and the project is restored again.
    /// </summary>
    internal static bool IsSettled(Entry entry, bool hasAssetsNow) => entry.HadAssets == hasAssetsNow;

    /// <summary>
    /// The projects that need a restore but are not settled by the record:
    /// no entry at all, or an entry whose assets state no longer matches.
    /// Empty means the whole chain can be skipped.
    /// </summary>
    internal static List<string> UnsettledProjects(Data record, IReadOnlyList<string> needing, string solutionDir)
    {
        var unsettled = new List<string>();
        foreach (var relative in needing)
        {
            var entry = record.Projects.FirstOrDefault(
                p => string.Equals(p.RelativePath, relative, StringComparison.OrdinalIgnoreCase));
            if (entry is null || !IsSettled(entry, RestorePolicy.HasUsableAssets(relative, solutionDir)))
            {
                unsettled.Add(relative);
            }
        }
        return unsettled;
    }

    /// <summary>The recorded failures that still need a restore — the reporting set for a skipped chain.</summary>
    internal static List<ProjectRestoreFailure> RecordedFailures(Data record, IReadOnlyList<string> needing, string solutionDir) =>
        record.Projects
            .Where(p => p.Failed && needing.Contains(p.RelativePath, StringComparer.OrdinalIgnoreCase))
            .Select(p => ToFailure(p, solutionDir))
            .ToList();

    internal static ProjectRestoreFailure ToFailure(Entry entry, string solutionDir) =>
        new(
            RestorePolicy.ProjectDisplayName(solutionDir, entry.RelativePath),
            entry.RelativePath,
            entry.FirstError,
            Attempted: true,
            ErrorCode: entry.ErrorCode);

    /// <summary>
    /// The one [INFO] line for a skipped chain: the reason and the retry
    /// time, so the operator knows when the chain runs again and how to
    /// retry sooner. Names the attempted count, not the failed count —
    /// every covered project was attempted for these inputs, failed or
    /// not (a packages.config project records a success too).
    /// </summary>
    internal static string SkipLine(Data record) =>
        "[INFO] restore skipped: " +
        $"{record.Projects.Count} project(s) were already attempted for these exact inputs " +
        $"(the record expires at {record.ExpiryUtc.ToLocalTime():yyyy-MM-dd HH:mm}) — " +
        "run 'dotnet restore' on the solution to retry sooner.";

    /// <summary>
    /// The report set for a load: the recorded failures for projects the
    /// chain did not attempt, then the chain's own — a project on both
    /// sides (a kept entry the budget-exhausted arm also reported
    /// not-attempted) is reported once, with the chain's own reason: the
    /// current run's observation leads (review round 1: it was counted
    /// twice, inflating the degraded and not-indexed counts).
    /// </summary>
    internal static List<ProjectRestoreFailure> MergeFailures(
        IReadOnlyList<ProjectRestoreFailure> recorded,
        IReadOnlyList<ProjectRestoreFailure> fresh)
    {
        var freshPaths = new HashSet<string>(
            fresh.Select(f => f.RelativePath), StringComparer.OrdinalIgnoreCase);
        return recorded
            .Where(p => !freshPaths.Contains(p.RelativePath))
            .Concat(fresh)
            .ToList();
    }

    /// <summary>
    /// The next record after a chain run: kept settled entries (not
    /// attempted this run, still needing a restore) plus every attempted
    /// project that still needs one, failed or not — a restore that
    /// succeeds without writing an assets file (packages.config) is
    /// recorded too, or it would re-run on every load. Attempted projects
    /// that recovered are dropped; a project that was never attempted is
    /// never recorded — it is tried again on the next run without the
    /// solution restore. Null when nothing is left: the file is deleted.
    /// The old expiry is kept when a valid record existed, so the retry
    /// deadline does not slide forward on every partial re-run.
    /// </summary>
    internal static Data? BuildNext(
        Data? previous,
        IReadOnlyList<string> attemptedRelativePaths,
        IReadOnlyList<ProjectRestoreFailure> newFailures,
        IReadOnlyList<string> needingAfterChain,
        Func<string, bool> hasUsableAssets,
        bool feedUnreachable,
        DateTime nowUtc)
    {
        var attempted = new HashSet<string>(attemptedRelativePaths, StringComparer.OrdinalIgnoreCase);
        var stillNeeding = new HashSet<string>(needingAfterChain, StringComparer.OrdinalIgnoreCase);
        var entries = new List<Entry>();
        if (previous is not null)
        {
            entries.AddRange(previous.Projects.Where(p =>
                !attempted.Contains(p.RelativePath) && stillNeeding.Contains(p.RelativePath)));
        }
        foreach (var relative in attemptedRelativePaths)
        {
            if (!stillNeeding.Contains(relative))
            {
                continue;
            }
            var failure = newFailures.FirstOrDefault(
                f => string.Equals(f.RelativePath, relative, StringComparison.OrdinalIgnoreCase));
            entries.Add(new Entry(
                relative,
                hasUsableAssets(relative),
                failure is not null,
                failure?.ErrorCode,
                failure?.FirstError ?? string.Empty));
        }
        if (entries.Count == 0)
        {
            return null;
        }
        entries.Sort((a, b) => string.Compare(a.RelativePath, b.RelativePath, StringComparison.OrdinalIgnoreCase));
        var expiryUtc = previous?.ExpiryUtc ?? ExpiryFor(feedUnreachable, nowUtc);
        return new Data(expiryUtc, entries);
    }
}
