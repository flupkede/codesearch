#requires -Version 7.0
<#
    .SYNOPSIS
        Changed-file test selection for the light QC tier (-Changed), dot-sourced so
        scripts/test-qc-changed.ps1 can pin the mapping directly.

    .DESCRIPTION
        Dot-source from a sibling script:  . (Join-Path $PSScriptRoot 'qc-changed.ps1')

        The twin mapping lives in scripts/qc.sh (select_changed_tests) — two languages,
        one contract; src/qc_gate_tests.rs pins the scripts' shared full-tier commands,
        this file's self-test pins this mapping, qc.sh carries the same cases in its
        own comments. Do not change one mapping without the other.
#>

# A change to the gate machinery itself must run the gate's own drift test, whatever
# else changed — a gate edit that breaks its parity test may not slip through a
# selection that no longer selects anything.
$script:QcGatePaths = '^(scripts/(qc|qc-changed|test-qc-changed)\.(ps1|sh)|\.github/workflows/ci\.yml|src/qc_gate_tests\.rs|\.githooks/)'

# C# helper paths are CI's change-gated job (dotnet publish + CODESEARCH_SCIP_CSHARP);
# the light tier reports them, it does not run them locally.
$script:CsharpPaths = '^(helpers/csharp/|core/src/symbols/|tests/symbols_csharp_test\.rs)'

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
