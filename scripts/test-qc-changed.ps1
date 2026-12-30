# Pins scripts/qc-changed.ps1 (Get-ChangedTestTargets): the sibling-suite mapping,
# the orphan/no-op cases, the gate and floor flags, and the csharp note — against a
# throwaway fixture tree under .tmp/. qc.sh's select_changed_tests is the documented
# twin; its cases mirror this file's (two languages, one contract). Not wired into
# pre-commit: run manually with  pwsh -NoProfile -File scripts/test-qc-changed.ps1

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$fixture = Join-Path $repo '.tmp/qc-changed-selftest'
. (Join-Path $repo 'scripts\qc-changed.ps1')

New-Item -ItemType Directory -Force -Path @(
    (Join-Path $fixture 'src'),
    (Join-Path $fixture 'tests'),
    (Join-Path $fixture 'core/src/db'),
    (Join-Path $fixture 'helpers/csharp')
) | Out-Null
@('src/api.rs', 'src/api_tests.rs', 'src/solo.rs', 'src/solo_tests.rs', 'src/lonely.rs',
  'tests/net.rs', 'core/src/db/thing.rs', 'core/src/db/thing_tests.rs',
  'helpers/csharp/a.cs', 'Cargo.lock', 'README.md') | ForEach-Object {
    Set-Content -LiteralPath (Join-Path $fixture $_) -Value 'x'
}

function T([string]$Name, [scriptblock]$Body) {
    try { & $Body } catch { Write-Host "FAIL  $Name - $($_.Exception.Message)"; exit 1 }
}

T 'sibling suite maps to its lib filter' {
    $t = Get-ChangedTestTargets -ChangedFiles 'src/api.rs' -RepoRoot $fixture
    if ("$($t.UnitFilters)" -ne 'api_tests::') { throw "got '$($t.UnitFilters -join ',')'" }
    if ($t.Gate -or $t.Floor -or $t.IntegrationNames.Count -or $t.Notes.Count) { throw 'unexpected extras' }
}
T 'orphan source selects nothing' {
    $t = Get-ChangedTestTargets -ChangedFiles 'src/lonely.rs' -RepoRoot $fixture
    if ($t.UnitFilters.Count -or $t.Gate -or $t.Floor) { throw 'selected something' }
}
T 'a _tests file selects itself' {
    $t = Get-ChangedTestTargets -ChangedFiles 'src/solo_tests.rs' -RepoRoot $fixture
    if ("$($t.UnitFilters)" -ne 'solo_tests::') { throw "got '$($t.UnitFilters -join ',')'" }
}
T 'nested crate sources map via their own sibling' {
    $t = Get-ChangedTestTargets -ChangedFiles 'core/src/db/thing.rs' -RepoRoot $fixture
    if ("$($t.UnitFilters)" -ne 'thing_tests::') { throw "got '$($t.UnitFilters -join ',')'" }
}
T 'an integration test maps by stem' {
    $t = Get-ChangedTestTargets -ChangedFiles 'tests/net.rs' -RepoRoot $fixture
    if ("$($t.IntegrationNames)" -ne 'net') { throw "got '$($t.IntegrationNames -join ',')'" }
}
T 'source and its sibling are one filter' {
    $t = Get-ChangedTestTargets -ChangedFiles 'src/api.rs', 'src/api_tests.rs' -RepoRoot $fixture
    if ($t.UnitFilters.Count -ne 1) { throw "got $($t.UnitFilters.Count): $($t.UnitFilters -join ',')" }
}
T 'gate paths set the gate flag' {
    foreach ($p in 'scripts/qc.ps1', '.github/workflows/ci.yml', '.githooks/pre-push', 'src/qc_gate_tests.rs') {
        $t = Get-ChangedTestTargets -ChangedFiles $p -RepoRoot $fixture
        if (-not $t.Gate) { throw "$p did not set Gate" }
    }
}
T 'build inputs set the floor flag' {
    foreach ($p in 'Cargo.toml', 'Cargo.lock', '.cargo/config.toml', 'core/Cargo.lock') {
        $t = Get-ChangedTestTargets -ChangedFiles $p -RepoRoot $fixture
        if (-not $t.Floor) { throw "$p did not set Floor" }
    }
}
T 'csharp paths note instead of selecting' {
    $t = Get-ChangedTestTargets -ChangedFiles 'helpers/csharp/a.cs', 'tests/symbols_csharp_test.rs' -RepoRoot $fixture
    if ($t.Notes.Count -ne 1) { throw "got $($t.Notes.Count) notes" }
    if ($t.IntegrationNames.Count -or $t.UnitFilters.Count) { throw 'csharp paths selected a test' }
}
T 'an empty diff selects nothing' {
    $t = Get-ChangedTestTargets -ChangedFiles @() -RepoRoot $fixture
    if ($t.UnitFilters.Count -or $t.IntegrationNames.Count -or $t.Gate -or $t.Floor -or $t.Notes.Count) { throw 'selected something' }
}
T 'unrelated files select nothing' {
    $t = Get-ChangedTestTargets -ChangedFiles 'README.md', 'docs/x.md' -RepoRoot $fixture
    if ($t.UnitFilters.Count -or $t.Gate -or $t.Floor) { throw 'selected something' }
}

Write-Host 'ok    changed-file test selection pins its mapping'
