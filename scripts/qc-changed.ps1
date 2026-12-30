#requires -Version 7.0
<#
    .SYNOPSIS
        Changed-file test selection for the light QC tier (-Changed), dot-sourced so
        scripts/test-qc-changed.ps1 can pin the mapping directly.

    .DESCRIPTION
        Dot-source from a sibling script:  . (Join-Path $PSScriptRoot 'qc-changed.ps1')

        The twin mapping lives in scripts/qc-changed.sh, pinned by
        scripts/test-qc-changed.sh; this file is pinned by scripts/test-qc-changed.ps1.
        Two languages, one contract; src/qc_gate_tests.rs pins the scripts' shared
        full-tier commands. Do not change one mapping without the other.
#>

# A change to the gate machinery itself must run the gate's own drift test, whatever
# else changed — a gate edit that breaks its parity test may not slip through a
# selection that no longer selects anything.
$script:QcGatePaths = '^(scripts/(qc|qc-changed|test-qc-changed)\.(ps1|sh)|\.github/workflows/ci\.yml|src/qc_gate_tests\.rs|\.githooks/)'

# C# helper paths are CI's change-gated job (dotnet publish + CODESEARCH_SCIP_CSHARP);
# the light tier reports them, it does not run them locally. global.json pins the
# SDK band the helper builds with — CI's change gate counts it C#-relevant too.
$script:CsharpPaths = '^(helpers/csharp/|core/src/symbols/|tests/symbols_csharp_test\.rs|global\.json$)'

# Build inputs cannot map to a test: everything downstream of a toolchain/manifest
# change is re-typed by check+clippy, and the lib suite is the bounded floor.
$script:BuildInputPaths = '^(Cargo\.(toml|lock)|rust-toolchain(\.toml)?|\.cargo/|(core|server)/Cargo\.(toml|lock))'

<#
    .SYNOPSIS
        Map repo-root-relative changed paths to the light tier's test targets.

    .PARAMETER ChangedFiles
        Output of `git diff --name-only origin/develop...HEAD`, forward slashes.

    .PARAMETER RepoRoot
        Where sibling <name>_tests.rs existence is checked. Defaults to the gate's repo.
#>
function Get-ChangedTestTargets {
    param(
        [string[]]$ChangedFiles,
        [string]$RepoRoot = (Split-Path -Parent $PSScriptRoot)
    )
    $unit = [System.Collections.Generic.List[string]]::new()
    $integration = [System.Collections.Generic.List[string]]::new()
    $notes = [System.Collections.Generic.List[string]]::new()
    $result = @{
        Gate           = $false
        Floor          = $false
        UnitFilters    = $unit
        IntegrationNames = $integration
        Notes          = $notes
    }

    foreach ($file in $ChangedFiles) {
        if ($file -match $script:CsharpPaths) {
            if ($notes.Count -eq 0) {
                $notes.Add('csharp helper changes are gated by CI''s csharp-integration-tests job (dotnet publish; not run locally)')
            }
            continue
        }
        if ($file -match $script:BuildInputPaths) { $result.Floor = $true; continue }
        if ($file -match $script:QcGatePaths) { $result.Gate = $true; continue }
        if ($file -notmatch '\.rs$') { continue }

        if ($file -match '^tests/[^/]+\.rs$') {
            $stem = [IO.Path]::GetFileNameWithoutExtension($file)
            if (-not $integration.Contains($stem)) { $integration.Add($stem) }
            continue
        }
        if ($file -match '^(src|core/src|server/src)/.*\.rs$') {
            $leaf = [IO.Path]::GetFileNameWithoutExtension($file)
            $dir = Split-Path -Parent $file
            if ($leaf.EndsWith('_tests')) {
                $filter = "$leaf" + '::'
            }
            elseif (Test-Path (Join-Path (Join-Path $RepoRoot $dir) "$leaf`_tests.rs")) {
                $filter = "$leaf" + '_tests::'
            }
            else {
                # No sibling suite: check+clippy already re-type the change; there is
                # nothing here a lib test could select.
                continue
            }
            if (-not $unit.Contains($filter)) { $unit.Add($filter) }
        }
    }
    [PSCustomObject]$result
}

<#
    .SYNOPSIS
        The light tier's ordered step plan: floor, gate test, mapped lib filters,
        mapped integration binaries, notes. Get-LightTierPlan -DiffUnknown (git
        failed) yields the single lib-floor step — an unknown diff never skips.

    .DESCRIPTION
        Step rows carry the cargo arguments as an array: the caller splats them
        (cargo @row.Args), so a mapped filter is ONE argument even when the
        changed file's name contains spaces or shell metacharacters — cargo's
        substring filter can then never silently widen to a different selection.
        Pinned by scripts/test-qc-changed.ps1.
#>
function Get-LightTierPlan {
    param(
        [string[]]$ChangedFiles,
        [string]$RepoRoot = (Split-Path -Parent $PSScriptRoot),
        [switch]$DiffUnknown
    )
    $rows = [System.Collections.Generic.List[object]]::new()
    if ($DiffUnknown) {
        $rows.Add([PSCustomObject]@{
            Kind = 'step'
            Name = 'cargo test --workspace --lib (floor: diff unknown)'
            Args = @('test', '--workspace', '--lib', '--', '--nocapture')
        })
        return ,$rows
    }
    $t = Get-ChangedTestTargets -ChangedFiles $ChangedFiles -RepoRoot $RepoRoot
    if ($t.Floor) {
        $rows.Add([PSCustomObject]@{
            Kind = 'step'
            Name = 'cargo test --workspace --lib (floor: changed build input)'
            Args = @('test', '--workspace', '--lib', '--', '--nocapture')
        })
    }
    if ($t.Gate) {
        $rows.Add([PSCustomObject]@{
            Kind = 'step'
            Name = 'cargo test --workspace --lib qc_gate_tests::'
            Args = @('test', '--workspace', '--lib', 'qc_gate_tests::', '--', '--nocapture')
        })
    }
    foreach ($filter in $t.UnitFilters) {
        $rows.Add([PSCustomObject]@{
            Kind = 'step'
            Name = "cargo test --workspace --lib $filter"
            Args = @('test', '--workspace', '--lib', $filter, '--', '--nocapture')
        })
    }
    foreach ($name in $t.IntegrationNames) {
        $rows.Add([PSCustomObject]@{
            Kind = 'step'
            Name = "cargo test --workspace --test $name"
            Args = @('test', '--workspace', '--test', $name, '--', '--nocapture')
        })
    }
    foreach ($note in $t.Notes) {
        $rows.Add([PSCustomObject]@{ Kind = 'note'; Name = $note; Args = $null })
    }
    if ($rows.Count -eq 0) {
        $rows.Add([PSCustomObject]@{
            Kind = 'info'
            Name = "no changed-file tests selected; check + clippy are this push's gate"
            Args = $null
        })
    }
    $rows
}
