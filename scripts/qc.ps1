# scripts/qc.ps1 — Local QC gate, tiered like CI
#
# Two tiers, one contract with .github/workflows/ci.yml:
#   -Changed — the light tier: fmt + type check + clippy on lib/bins + tests mapped
#     from the changed files (scripts/qc-changed.ps1). This is the pre-push gate and
#     CI's test-light job — the same script in both places, so gate and CI cannot
#     drift. A diff that cannot be computed falls back to the lib suite, never to a
#     silent skip.
#   -Full — the full tier: fmt + check + clippy on all targets + the load-dynamic
#     clippy + every lib and integration test. Mirrors ci.yml's test-linux and
#     test-windows jobs; run it before opening a PR (CI's pull_request run is the
#     same suite).
#
# Every cargo invocation below is the CI workflow's own command (same flags, same
# --workspace scope); src/qc_gate_tests.rs fails when ci.yml's full-tier commands
# drift from these scripts. Do not "simplify" a command here without changing
# ci.yml too.
#
# Usage:
#   pwsh -NoProfile -File scripts\qc.ps1 -Changed  # light tier (default)
#   pwsh -NoProfile -File scripts\qc.ps1 -Full     # full CI mirror
#
# Exit code 0 = all clear, non-zero = failure (blocks push via pre-push hook)

param(
    [switch]$Changed,
    [switch]$Full
)

$ErrorActionPreference = "Stop"
$failed = @()

# NOTE: do NOT redirect TMP/TEMP here. Test tempdirs must stay outside any
# registered codesearch repo: doctor/hook-state tests walk up the tree and
# would adopt this repo's own .git/.codesearch.db (Pass-vs-Fail, Foreign-vs-
# NotInstalled breakage, proven 2026-11-25). Build artifacts are AV-safe via
# .cargo/config.toml's in-repo target-dir.

function Step([string]$Name, [scriptblock]$Block) {
    Write-Host "`n===============================" -ForegroundColor Cyan
    Write-Host "  $Name" -ForegroundColor Cyan
    Write-Host "===============================" -ForegroundColor Cyan
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    try {
        & $Block
        $sw.Stop()
        Write-Host "  PASSED ($($sw.ElapsedMilliseconds)ms)" -ForegroundColor Green
    }
    catch {
        $sw.Stop()
        Write-Host "  FAILED ($($sw.ElapsedMilliseconds)ms)" -ForegroundColor Red
        Write-Host $_.Exception.Message -ForegroundColor DarkRed
        $script:failed += $Name
    }
}

Write-Host ""
Write-Host "======================================" -ForegroundColor Yellow
if ($Full) {
    Write-Host "  codesearch QC gate (-Full: mirrors ci.yml)" -ForegroundColor Yellow
}
else {
    Write-Host "  codesearch QC gate (-Changed: light tier)" -ForegroundColor Yellow
}
Write-Host "======================================" -ForegroundColor Yellow

# ── Step 1: cargo fmt --all --check (CI: test-linux) ──
Step "cargo fmt --all --check" {
    cargo fmt --all -- --check 2>&1 | Write-Host
    if ($LASTEXITCODE -ne 0) { throw "cargo fmt found unformatted code" }
}

# ── Step 2: cargo check (fast type check) ──
# --workspace, like every CI step below: without it cargo builds the root
# package only, so the core crate's own tests are never compiled here and a
# red CI reaches develop unseen (the gate said "mirrors CI" while doing so).
Step "cargo check --workspace" {
    cargo check --workspace 2>&1 | Write-Host
    if ($LASTEXITCODE -ne 0) { throw "cargo check failed" }
}

# ── Step 3: cargo clippy ──
# Light tier scopes clippy to lib+bins: test-target lint regressions surface at
# the PR's full tier, and --all-targets' extra test-target compiles stay off the
# per-push path. The full tier keeps CI's own command.
if ($Full) {
    Step "cargo clippy --workspace" {
        cargo clippy --workspace --all-targets -- -D warnings 2>&1 | Write-Host
        if ($LASTEXITCODE -ne 0) { throw "cargo clippy found warnings" }
    }
}
else {
    Step "cargo clippy --workspace (lib, bins)" {
        cargo clippy --workspace --lib --bins -- -D warnings 2>&1 | Write-Host
        if ($LASTEXITCODE -ne 0) { throw "cargo clippy found warnings" }
    }
}

if (-not $Full) {
    # ── Light tier: tests mapped from the changed files ──
    . (Join-Path $PSScriptRoot 'qc-changed.ps1')
    # Not `$changed`: variables are case-insensitive, so that name IS the
    # [switch]$Changed parameter and the assignment crashes on the Object[].
    $diffFiles = & git diff --name-only 'origin/develop...HEAD'
    if ($LASTEXITCODE -ne 0) {
        # An unknown diff never skips: the lib suite is the bounded floor.
        Step "cargo test --workspace --lib (floor: diff unknown)" {
            cargo test --workspace --lib -- --nocapture 2>&1 | Write-Host
            if ($LASTEXITCODE -ne 0) { throw "library tests failed" }
        }
    }
    else {
        $targets = Get-ChangedTestTargets -ChangedFiles @($diffFiles)
        if ($targets.Floor) {
            Step "cargo test --workspace --lib (floor: changed build input)" {
                cargo test --workspace --lib -- --nocapture 2>&1 | Write-Host
                if ($LASTEXITCODE -ne 0) { throw "library tests failed" }
            }
        }
        if ($targets.Gate) {
            Step "cargo test --workspace --lib qc_gate_tests::" {
                cargo test --workspace --lib qc_gate_tests:: -- --nocapture 2>&1 | Write-Host
                if ($LASTEXITCODE -ne 0) { throw "the gate's own drift test failed" }
            }
        }
        foreach ($filter in $targets.UnitFilters) {
            Step "cargo test --workspace --lib $filter" {
                cargo test --workspace --lib $filter -- --nocapture 2>&1 | Write-Host
                if ($LASTEXITCODE -ne 0) { throw "library tests failed: $filter" }
            }
        }
        foreach ($name in $targets.IntegrationNames) {
            Step "cargo test --workspace --test $name" {
                cargo test --workspace --test $name -- --nocapture 2>&1 | Write-Host
                if ($LASTEXITCODE -ne 0) { throw "integration test failed: $name" }
            }
        }
        foreach ($note in $targets.Notes) { Write-Host "`n  note: $note" -ForegroundColor DarkGray }
        if (-not $targets.Floor -and -not $targets.Gate -and
            $targets.UnitFilters.Count -eq 0 -and $targets.IntegrationNames.Count -eq 0) {
            Write-Host "`n  no changed-file tests selected; check + clippy are this push's gate" -ForegroundColor DarkGray
        }
    }
}
else {
    # ── Full tier: every test, both feature configurations ──
    Step "cargo test --workspace --lib" {
        cargo test --workspace --lib -- --nocapture 2>&1 | Write-Host
        if ($LASTEXITCODE -ne 0) { throw "library tests failed" }
    }
    Step "cargo test --workspace (integration)" {
        cargo test --workspace --test '*' -- --nocapture 2>&1 | Write-Host
        if ($LASTEXITCODE -ne 0) { throw "integration tests failed" }
    }
    # The opt-in load-dynamic build (ONNX Runtime loaded at runtime) links
    # differently from the default build; check-only keeps it from rotting and
    # needs no ONNX Runtime library.
    Step "cargo clippy (load-dynamic)" {
        cargo clippy --no-default-features --features load-dynamic --all-targets -- -D warnings 2>&1 | Write-Host
        if ($LASTEXITCODE -ne 0) { throw "load-dynamic clippy found warnings" }
    }
}

# ── Summary ──
Write-Host ""
Write-Host "======================================" -ForegroundColor Yellow
Write-Host "  QC Summary" -ForegroundColor Yellow
Write-Host "======================================" -ForegroundColor Yellow

if ($failed.Count -eq 0) {
    Write-Host "  ALL CHECKS PASSED" -ForegroundColor Green
    Write-Host ""
    exit 0
}
else {
    Write-Host "  FAILED:" -ForegroundColor Red
    foreach ($name in $failed) {
        Write-Host "    - $name" -ForegroundColor Red
    }
    Write-Host ""
    Write-Host "  Push blocked. Fix the errors above." -ForegroundColor Red
    Write-Host ""
    exit 1
}
