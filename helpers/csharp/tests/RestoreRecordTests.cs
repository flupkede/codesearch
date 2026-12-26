using ScipCsharp;
using Xunit;

namespace ScipCsharp.Tests;

/// <summary>
/// The per-solution restore record (todo #377 stage 5): a valid record
/// settles every needing project it covers, so the restore chain is not
/// repeated while its inputs are unchanged; any input change, a lost-assets
/// state change or the expiry un-settles it again. The clock is an argument
/// everywhere, so every case is deterministic.
/// </summary>
public sealed class RestoreRecordTests : IDisposable
{
    private readonly string _solutionDir;
    private readonly string _solutionPath;

    public RestoreRecordTests()
    {
        _solutionDir = Path.Combine(Path.GetTempPath(), "scip-record-tests-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(_solutionDir);
        _solutionPath = Path.Combine(_solutionDir, "Acme.sln");
        File.WriteAllText(_solutionPath, "Microsoft Visual Studio Solution File");
    }

    public void Dispose()
    {
        RestoreRecord.Delete(_solutionPath);
        try
        {
            Directory.Delete(_solutionDir, recursive: true);
        }
        catch (IOException)
        {
        }
    }

    /// <summary>Adds a csproj; assets (when asked) are fresh by default, or
    /// older than the csproj when <paramref name="assetsOlder"/> — the
    /// staleness that a successful no-op restore leaves behind.</summary>
    private string AddProject(string relativePath, bool withAssets, bool assetsOlder = false)
    {
        var path = Path.Combine(_solutionDir, relativePath.Replace('\\', Path.DirectorySeparatorChar));
        Directory.CreateDirectory(Path.GetDirectoryName(path)!);
        File.WriteAllText(path, "<Project />");
        if (withAssets)
        {
            var assetsDir = Path.Combine(Path.GetDirectoryName(path)!, "obj");
            Directory.CreateDirectory(assetsDir);
            var assets = Path.Combine(assetsDir, "project.assets.json");
            File.WriteAllText(assets, "{}");
            File.SetLastWriteTimeUtc(assets, DateTime.UtcNow.AddMinutes(assetsOlder ? -30 : 5));
        }
        File.SetLastWriteTimeUtc(path, DateTime.UtcNow.AddMinutes(-5));
        return path;
    }

    private static void WriteNugetCache(string projectPath, bool success)
    {
        var cacheDir = Path.Combine(Path.GetDirectoryName(projectPath)!, "obj");
        Directory.CreateDirectory(cacheDir);
        File.WriteAllText(
            Path.Combine(cacheDir, "project.nuget.cache"),
            success ? "{ \"success\": true }" : "{ \"success\": false }");
    }

    /// <summary>
    /// Skip: every project that needs a restore is settled by a valid
    /// record (assets state unchanged) — nothing is unsettled and the
    /// recorded failures still report for the [WARN]/degraded lines.
    /// </summary>
    [Fact]
    public void ValidRecordSettlesEveryNeedingProject()
    {
        var alpha = AddProject(@"src\Alpha\Alpha.csproj", withAssets: true);
        WriteNugetCache(alpha, success: false);   // needs restore, has assets
        AddProject(@"src\Beta\Beta.csproj", withAssets: false);   // needs restore, no assets
        var needing = RestorePolicy.ProjectsNeedingRestore(
            new[] { @"src\Alpha\Alpha.csproj", @"src\Beta\Beta.csproj" }, _solutionDir);
        Assert.Equal(2, needing.Count);

        var record = new RestoreRecord.Data(
            DateTime.UtcNow.AddHours(1),
            new List<RestoreRecord.Entry>
            {
                new(@"src\Alpha\Alpha.csproj", HadAssets: true, Failed: true, ErrorCode: "NU1301", FirstError: "error NU1301: feed gone"),
                new(@"src\Beta\Beta.csproj", HadAssets: false, Failed: true, ErrorCode: "NU1301", FirstError: "error NU1301: feed gone"),
            });

        Assert.Empty(RestoreRecord.UnsettledProjects(record, needing, _solutionDir));
        var failures = RestoreRecord.RecordedFailures(record, needing, _solutionDir);
        Assert.Equal(2, failures.Count);
        Assert.Contains(failures, f => f.ProjectName == "Alpha" && f.ErrorCode == "NU1301" && f.Attempted);
    }

    /// <summary>
    /// Changed input: a csproj content change alters the fingerprint, so a
    /// stored record no longer validates — the chain runs again.
    /// </summary>
    [Fact]
    public void ChangedCsprojContentInvalidatesTheFingerprint()
    {
        var alpha = AddProject(@"src\Alpha\Alpha.csproj", withAssets: false);
        var before = RestoreRecord.ComputeFingerprint(_solutionDir, new[] { @"src\Alpha\Alpha.csproj" }, "sdk 10.0.405");
        File.WriteAllText(alpha, "<Project Sdk=\"Microsoft.NET.Sdk\" />");
        var after = RestoreRecord.ComputeFingerprint(_solutionDir, new[] { @"src\Alpha\Alpha.csproj" }, "sdk 10.0.405");
        Assert.NotEqual(before, after);

        RestoreRecord.Save(_solutionPath, before, new RestoreRecord.Data(
            DateTime.UtcNow.AddHours(1),
            [new(@"src\Alpha\Alpha.csproj", HadAssets: false, Failed: true, ErrorCode: "NU1301", FirstError: "err")]));
        Assert.Null(RestoreRecord.Load(_solutionPath, after, DateTime.UtcNow));
        Assert.NotNull(RestoreRecord.Load(_solutionPath, before, DateTime.UtcNow));
    }

    /// <summary>
    /// Both expiries: a chain output naming NU1801/NU1301 (feed not
    /// reachable) expires after 1 hour, anything else after 24.
    /// </summary>
    [Fact]
    public void ExpiryIsOneHourForAnUnreachableFeedAndOneDayOtherwise()
    {
        var now = new DateTime(2026, 12, 26, 12, 0, 0, DateTimeKind.Utc);
        Assert.True(RestoreRecord.IsFeedUnreachableOutput("... error NU1301: Unable to load the service index ..."));
        Assert.True(RestoreRecord.IsFeedUnreachableOutput("warning NU1801: Ignoring unavailable source"));
        Assert.False(RestoreRecord.IsFeedUnreachableOutput("error NU1101: Unable to find package"));
        Assert.False(RestoreRecord.IsFeedUnreachableOutput(""));
        Assert.Equal(now.AddHours(1), RestoreRecord.ExpiryFor(feedUnreachable: true, nowUtc: now));
        Assert.Equal(now.AddHours(24), RestoreRecord.ExpiryFor(feedUnreachable: false, nowUtc: now));
    }

    /// <summary>
    /// Lost assets: a project recorded with assets that has none now (a git
    /// clean) is unsettled — the restore runs again.
    /// </summary>
    [Fact]
    public void LostAssetsUnsettleARecordedProject()
    {
        AddProject(@"src\Alpha\Alpha.csproj", withAssets: false);   // assets gone since the record
        var record = new RestoreRecord.Data(
            DateTime.UtcNow.AddHours(1),
            [new(@"src\Alpha\Alpha.csproj", HadAssets: true, Failed: true, ErrorCode: null, FirstError: "err")]);

        var unsettled = RestoreRecord.UnsettledProjects(record, new[] { @"src\Alpha\Alpha.csproj" }, _solutionDir);

        Assert.Equal(new[] { @"src\Alpha\Alpha.csproj" }, unsettled);
    }

    /// <summary>
    /// A successful restore that leaves the assets time old (NuGet has
    /// nothing to do) still reads as needing — the record settles it so it
    /// is not re-attempted on every load.
    /// </summary>
    [Fact]
    public void SuccessfulRestoreWithOldAssetsTimeIsSettled()
    {
        AddProject(@"src\Alpha\Alpha.csproj", withAssets: true, assetsOlder: true);
        var needing = RestorePolicy.ProjectsNeedingRestore(new[] { @"src\Alpha\Alpha.csproj" }, _solutionDir);
        Assert.Equal(new[] { @"src\Alpha\Alpha.csproj" }, needing);   // stale assets → needs restore

        var record = new RestoreRecord.Data(
            DateTime.UtcNow.AddHours(1),
            [new(@"src\Alpha\Alpha.csproj", HadAssets: true, Failed: false, ErrorCode: null, FirstError: "")]);

        Assert.Empty(RestoreRecord.UnsettledProjects(record, needing, _solutionDir));
    }

    /// <summary>
    /// A packages.config project restores successfully but never gets an
    /// assets file — recorded with HadAssets=false so the permanent
    /// "missing assets" need is settled, not re-run on every load.
    /// </summary>
    [Fact]
    public void PackagesConfigProjectWithoutAssetsIsSettled()
    {
        AddProject(@"src\Alpha\Alpha.csproj", withAssets: false);
        File.WriteAllText(
            Path.Combine(_solutionDir, "src", "Alpha", "packages.config"),
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><packages></packages>");
        var needing = RestorePolicy.ProjectsNeedingRestore(new[] { @"src\Alpha\Alpha.csproj" }, _solutionDir);
        Assert.Single(needing);

        var record = new RestoreRecord.Data(
            DateTime.UtcNow.AddHours(1),
            [new(@"src\Alpha\Alpha.csproj", HadAssets: false, Failed: false, ErrorCode: null, FirstError: "")]);

        Assert.Empty(RestoreRecord.UnsettledProjects(record, needing, _solutionDir));
    }

    /// <summary>
    /// A corrupt record file reads as "no record" — the full chain runs.
    /// </summary>
    [Fact]
    public void CorruptRecordFileReadsAsNoRecord()
    {
        var path = RestorePendingMarker.PathFor(_solutionPath, RestoreRecord.FileSuffix);
        Directory.CreateDirectory(Path.GetDirectoryName(path)!);
        File.WriteAllText(path, "{ not json ");

        Assert.Null(RestoreRecord.Load(_solutionPath, "any-fingerprint", DateTime.UtcNow));
    }

    /// <summary>
    /// An expired record no longer settles anything — the chain runs again
    /// at the retry time the skip line names.
    /// </summary>
    [Fact]
    public void ExpiredRecordReadsAsNoRecord()
    {
        RestoreRecord.Save(_solutionPath, "fp", new RestoreRecord.Data(
            DateTime.UtcNow.AddMinutes(-1),
            [new(@"src\Alpha\Alpha.csproj", HadAssets: false, Failed: true, ErrorCode: null, FirstError: "err")]));

        Assert.Null(RestoreRecord.Load(_solutionPath, "fp", DateTime.UtcNow));
    }

    /// <summary>
    /// A project that was not attempted is never recorded: BuildNext keeps
    /// the settled entry for the project it skipped, records the attempted
    /// one, and leaves the never-attempted one out — the next run tries it
    /// without the solution restore. The old expiry is kept.
    /// </summary>
    [Fact]
    public void NotAttemptedProjectIsNeverRecordedAndRetriedNextRun()
    {
        var previous = new RestoreRecord.Data(
            DateTime.UtcNow.AddHours(1),
            [new(@"src\Beta\Beta.csproj", HadAssets: true, Failed: true, ErrorCode: "NU1301", FirstError: "error NU1301: feed gone")]);
        var attempted = new[] { @"src\Alpha\Alpha.csproj" };
        var newFailures = new List<ProjectRestoreFailure>
        {
            new("Alpha", @"src\Alpha\Alpha.csproj", "error NU1301: feed gone", Attempted: true, ErrorCode: "NU1301"),
        };
        var needingAfter = new[] { @"src\Alpha\Alpha.csproj", @"src\Beta\Beta.csproj", @"src\Gamma\Gamma.csproj" };

        var next = RestoreRecord.BuildNext(
            previous, attempted, newFailures, needingAfter,
            _ => true, feedUnreachable: true, DateTime.UtcNow);

        Assert.NotNull(next);
        Assert.Equal(previous.ExpiryUtc, next.ExpiryUtc);
        var recorded = next.Projects.Select(p => p.RelativePath).ToList();
        Assert.Equal(new[] { @"src\Alpha\Alpha.csproj", @"src\Beta\Beta.csproj" }, recorded);
        Assert.Contains(next.Projects, p => p.RelativePath == @"src\Alpha\Alpha.csproj" && p.Failed && p.ErrorCode == "NU1301");
        Assert.Contains(next.Projects, p => p.RelativePath == @"src\Beta\Beta.csproj" && p.ErrorCode == "NU1301");
    }

    /// <summary>
    /// A project with no record entry is unsettled — the caller runs the
    /// per-project fallback for it alone, without the solution restore.
    /// </summary>
    [Fact]
    public void ProjectWithoutEntryIsUnsettledAndRunsFallbackOnly()
    {
        var beta = AddProject(@"src\Beta\Beta.csproj", withAssets: true);
        WriteNugetCache(beta, success: false);
        AddProject(@"src\Gamma\Gamma.csproj", withAssets: false);
        var needing = RestorePolicy.ProjectsNeedingRestore(
            new[] { @"src\Beta\Beta.csproj", @"src\Gamma\Gamma.csproj" }, _solutionDir);
        Assert.Equal(2, needing.Count);

        var record = new RestoreRecord.Data(
            DateTime.UtcNow.AddHours(1),
            [new(@"src\Beta\Beta.csproj", HadAssets: true, Failed: true, ErrorCode: "NU1301", FirstError: "err")]);

        Assert.Equal(new[] { @"src\Gamma\Gamma.csproj" }, RestoreRecord.UnsettledProjects(record, needing, _solutionDir));
    }

    /// <summary>
    /// A chain that recovers everything deletes the record — the solution
    /// healed, nothing is left to remember.
    /// </summary>
    [Fact]
    public void RecoveredChainDeletesTheRecord()
    {
        var previous = new RestoreRecord.Data(
            DateTime.UtcNow.AddHours(1),
            [new(@"src\Alpha\Alpha.csproj", HadAssets: false, Failed: true, ErrorCode: null, FirstError: "err")]);

        var next = RestoreRecord.BuildNext(
            previous,
            new[] { @"src\Alpha\Alpha.csproj" },
            new List<ProjectRestoreFailure>(),
            needingAfterChain: Array.Empty<string>(),
            _ => true,
            feedUnreachable: false,
            DateTime.UtcNow);

        Assert.Null(next);
    }

    /// <summary>
    /// A stale .sln entry naming a project folder that no longer exists
    /// reads as "no inputs found there": the fingerprint is computed over
    /// the remaining inputs and never throws — a missing folder must not
    /// fail the load.
    /// </summary>
    [Fact]
    public void StaleSlnEntryWithMissingFolderYieldsAFingerprintNotAnError()
    {
        var good = AddProject(@"src\Good\Good.csproj", withAssets: true);
        Assert.False(File.Exists(Path.Combine(_solutionDir, @"src\Gone\Gone.csproj")));

        var fingerprint = RestoreRecord.ComputeFingerprint(
            _solutionDir,
            new[] { @"src\Good\Good.csproj", @"src\Gone\Gone.csproj" },
            "sdk 10.0.405");

        Assert.NotEmpty(fingerprint);
        // The good project's inputs are still in the hash: changing them
        // changes the fingerprint.
        File.WriteAllText(good, "<Project Sdk=\"Microsoft.NET.Sdk\" Changed=\"true\" />");
        Assert.NotEqual(fingerprint, RestoreRecord.ComputeFingerprint(
            _solutionDir,
            new[] { @"src\Good\Good.csproj", @"src\Gone\Gone.csproj" },
            "sdk 10.0.405"));
    }

    /// <summary>
    /// MergeFailures reports a project once when it is on both sides — a
    /// kept entry the budget-exhausted arm also reported not-attempted —
    /// with the current run's reason: the chain's observation leads, so
    /// a duplicate is never counted twice in the degraded and
    /// not-indexed counts.
    /// </summary>
    [Fact]
    public void MergeFailuresReportsEachProjectOnceWithTheCurrentRunReason()
    {
        var recorded = new List<ProjectRestoreFailure>
        {
            new("Alpha", @"src\Alpha\Alpha.csproj", "error NU1301: feed gone", Attempted: true, ErrorCode: "NU1301"),
        };
        var fresh = new List<ProjectRestoreFailure>
        {
            new("Alpha", @"src\Alpha\Alpha.csproj", "not attempted — per-project restore budget exhausted", Attempted: false, ErrorCode: null),
            new("Beta", @"src\Beta\Beta.csproj", "error NU1301: feed gone", Attempted: true, ErrorCode: "NU1301"),
        };

        var merged = RestoreRecord.MergeFailures(recorded, fresh);

        var alpha = merged.Where(f => f.RelativePath == @"src\Alpha\Alpha.csproj").ToList();
        Assert.Single(alpha);
        Assert.Equal("not attempted — per-project restore budget exhausted", alpha[0].FirstError);
        Assert.Contains(merged, f => f.RelativePath == @"src\Beta\Beta.csproj");
        Assert.Equal(2, merged.Count);
    }

    /// <summary>
    /// A record destination that stays locked (AV/search-indexer race)
    /// must not spin Save: after its bounded retries it returns, and the
    /// temp file is cleaned up best effort — a lock that outlives the
    /// retries must never loop the helper until the hub's 900 s kill.
    /// </summary>
    [Fact]
    public async Task SaveReturnsWhenTheRecordStaysLocked()
    {
        var data = new RestoreRecord.Data(
            DateTime.UtcNow.AddHours(1),
            [new(@"src\Alpha\Alpha.csproj", HadAssets: false, Failed: true, ErrorCode: null, FirstError: "err")]);
        RestoreRecord.Save(_solutionPath, "fp", data);
        var recordPath = RestorePendingMarker.PathFor(_solutionPath, RestoreRecord.FileSuffix);
        Assert.True(File.Exists(recordPath));

        using (new FileStream(recordPath, FileMode.Open, FileAccess.Read, FileShare.None))
        {
            var task = Task.Run(() => RestoreRecord.Save(_solutionPath, "fp", data));
            var finished = await Task.WhenAny(task, Task.Delay(TimeSpan.FromSeconds(10)));
            Assert.Same(task, finished);
            // Await the task as well: a Save that THREW after cleaning up
            // would pass the WhenAny race above and surface here instead.
            await task;
        }

        var markerDir = Path.GetDirectoryName(recordPath)!;
        var hashPrefix = Path.GetFileName(recordPath).Replace(RestoreRecord.FileSuffix, "");
        Assert.Empty(Directory.GetFiles(markerDir, hashPrefix + "*.tmp"));
    }
}
