using ScipCsharp;
using Xunit;

namespace ScipCsharp.Tests;

/// <summary>
/// The filtered solution must not carry NestedProjects entries that point at
/// a removed project: MSBuild rejects the whole file ("listed as being nested
/// under project ... but does not exist") and the load falls back to
/// per-project loading — the degraded mode behind the CS0246 floods. The
/// fixture mirrors what BuildFilteredSolution hands over: Project blocks of
/// removed projects are already gone, their NestedProjects entries are not.
/// </summary>
public class FilteredSolutionNestedProjectsTests
{
    private const string FolderGuid = "{1EC259B0-76CF-45A3-8F4F-1795B701812E}";
    private const string RemovedChildGuid = "{5F53964A-6214-4539-B3EA-B90972AED2D3}";
    private const string KeptChildGuid = "{5769CB55-FD5A-4033-814D-F222AFEC4F06}";

    private static string Sln() => string.Join("\r\n",
        "Microsoft Visual Studio Solution File, Format Version 12.00",
        $"Project(\"{{9A19103F-16F7-4668-BE54-9A1E7A4F7556}}\") = \"Api.Tests\", \"tests\\Api.Tests.csproj\", \"{KeptChildGuid}\"",
        "EndProject",
        $"Project(\"{{2150E333-8FDC-42A3-9474-1A3956D46DE8}}\") = \"Tests\", \"Tests\", \"{FolderGuid}\"",
        "EndProject",
        "Global",
        "\tGlobalSection(NestedProjects) = preSolution",
        $"\t\t{RemovedChildGuid} = {FolderGuid}",
        $"\t\t{KeptChildGuid} = {FolderGuid}",
        "\tEndGlobalSection",
        "\tGlobalSection(SolutionProperties) = preSolution",
        "\t\tHideSolutionNode = FALSE",
        "\tEndGlobalSection",
        "EndGlobal");

    private static string[] Lines(string content) => content.Split("\r\n");

    [Fact]
    public void EntryForRemovedChildIsDropped()
    {
        var cleaned = WorkspaceLoad.DropNestedEntriesForRemovedProjects(
            Sln(), new HashSet<string>(StringComparer.OrdinalIgnoreCase) { RemovedChildGuid });
        var lines = Lines(cleaned);

        Assert.DoesNotContain(lines, l => l.Contains(RemovedChildGuid, StringComparison.Ordinal));
        Assert.Contains(
            lines, l => l.Contains(KeptChildGuid, StringComparison.Ordinal));
        Assert.Contains(
            lines, l => l.Contains("NestedProjects", StringComparison.Ordinal));
    }

    [Fact]
    public void EntryForRemovedParentFolderIsDropped()
    {
        var cleaned = WorkspaceLoad.DropNestedEntriesForRemovedProjects(
            Sln(), new HashSet<string>(StringComparer.OrdinalIgnoreCase) { FolderGuid });
        var lines = Lines(cleaned);

        // Both entries referenced the removed folder — both are gone; the
        // section header and terminator survive, now empty.
        var nestedStart = Array.FindIndex(lines, l => l.Contains("NestedProjects", StringComparison.Ordinal));
        var nestedEnd = Array.FindIndex(lines, nestedStart + 1, l => l.Trim() == "EndGlobalSection");
        Assert.Equal(0, nestedEnd - nestedStart - 1);
        // The folder's own Project block and the surviving child stay.
        Assert.Contains(
            lines, l => l.Contains("Project(", StringComparison.Ordinal) &&
                l.Contains(FolderGuid, StringComparison.Ordinal));
        Assert.Contains(
            lines, l => l.Contains(KeptChildGuid, StringComparison.Ordinal));
    }

    [Fact]
    public void GuidMatchIsCaseInsensitive()
    {
        var cleaned = WorkspaceLoad.DropNestedEntriesForRemovedProjects(
            Sln(),
            new HashSet<string>(StringComparer.OrdinalIgnoreCase) { RemovedChildGuid.ToLowerInvariant() });

        Assert.DoesNotContain(
            Lines(cleaned), l => l.Contains(RemovedChildGuid, StringComparison.Ordinal));
    }

    [Fact]
    public void SectionsOutsideNestedProjectsStayUntouched()
    {
        var cleaned = WorkspaceLoad.DropNestedEntriesForRemovedProjects(
            Sln(), new HashSet<string>(StringComparer.OrdinalIgnoreCase) { RemovedChildGuid });
        var lines = Lines(cleaned);

        Assert.Contains(lines, l => l.Contains("HideSolutionNode = FALSE", StringComparison.Ordinal));
        Assert.Contains(lines, l => l.StartsWith("Project(", StringComparison.Ordinal));
    }

    [Fact]
    public void EmptyRemovedSetKeepsEverything()
    {
        var cleaned = WorkspaceLoad.DropNestedEntriesForRemovedProjects(
            Sln(), new HashSet<string>(StringComparer.OrdinalIgnoreCase));

        Assert.Equal(Sln(), cleaned);
    }

    [Fact]
    public void CollectsGuidsFromSkippedProjectLines()
    {
        var lines = new[]
        {
            "Microsoft Visual Studio Solution File, Format Version 12.00",
            $"Project(\"{{9A19103F-16F7-4668-BE54-9A1E7A4F7556}}\") = \"Core.Tests\", \"tests\\Core.Tests.csproj\", \"{RemovedChildGuid}\"",
            "EndProject",
            $"Project(\"{{2150E333-8FDC-42A3-9474-1A3956D46DE8}}\") = \"Tests\", \"Tests\", \"{FolderGuid}\"",
            "EndProject",
        };
        var skipIndices = new HashSet<int> { 1 };

        var removed = WorkspaceLoad.RemovedProjectGuids(lines, skipIndices);

        Assert.Equal(
            new HashSet<string>(StringComparer.OrdinalIgnoreCase) { RemovedChildGuid },
            removed);
    }

    [Fact]
    public void MalformedProjectLineContributesNothing()
    {
        var lines = new[]
        {
            "Project(\"{9A19103F-16F7-4668-BE54-9A1E7A4F7556}\") = \"Broken\", \"path\", \"not-a-guid\"",
            "EndProject",
        };

        var removed = WorkspaceLoad.RemovedProjectGuids(lines, new HashSet<int> { 0 });

        Assert.Empty(removed);
    }

    [Fact]
    public void SplitProjectLineReturnsNamePathGuid()
    {
        var parts = WorkspaceLoad.SplitProjectLine(
            $"Project(\"{{9A19103F-16F7-4668-BE54-9A1E7A4F7556}}\") = \"Core.Tests\", \"tests\\Core.Tests.csproj\", \"{RemovedChildGuid}\"");

        Assert.NotNull(parts);
        Assert.Equal(
            new[] { "Core.Tests", "tests\\Core.Tests.csproj", RemovedChildGuid }, parts);
    }

    [Fact]
    public void SplitProjectLineWithoutEqualsIsNull()
    {
        Assert.Null(WorkspaceLoad.SplitProjectLine(
            "Project(\"{9A19103F-16F7-4668-BE54-9A1E7A4F7556}\") no equals sign"));
    }
}
