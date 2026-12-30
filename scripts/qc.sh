#!/usr/bin/env bash
# scripts/qc.sh — Local QC gate, tiered like CI
#
# Bash equivalent of scripts/qc.ps1 — runs on Linux/macOS.
#
# Two tiers, one contract with .github/workflows/ci.yml:
#   --changed — the light tier: fmt + type check + clippy on lib/bins + tests mapped
#     from the changed files (select_changed_tests below). This is the pre-push gate
#     and CI's test-light job (which runs scripts/qc.ps1 -Changed, this script's
#     twin). A diff that cannot be computed falls back to the lib suite, never to a
#     silent skip.
#   --full — the full tier: fmt + check + clippy on all targets + the load-dynamic
#     clippy + every lib and integration test. Mirrors ci.yml's test-linux and
#     test-windows jobs; run it before opening a PR.
#
# Every cargo invocation below is the CI workflow's own command (same flags, same
# --workspace scope); src/qc_gate_tests.rs fails when ci.yml's full-tier commands
# drift from these scripts. Do not "simplify" a command here without changing
# ci.yml too.
#
# Usage:
#   bash scripts/qc.sh --changed   # light tier (default)
#   bash scripts/qc.sh --full      # full CI mirror
#
# Exit code 0 = all clear, non-zero = failure (blocks push via pre-push hook)

set -uo pipefail

REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
# Changed-file test selection (light tier): scripts/qc-changed.sh, the bash twin
# of scripts/qc-changed.ps1; its mapping is pinned by scripts/test-qc-changed.sh
# (the PowerShell one by scripts/test-qc-changed.ps1). One contract, two
# languages: change mappings together. Sets GATE, FLOOR, UNIT_FILTERS,
# INTEGRATION_NAMES, NOTES.
QC_ROOT="${QC_ROOT:-$REPO_ROOT}"
. "$REPO_ROOT/scripts/qc-changed.sh"

# ── Parse arguments ──────────────────────────────────────────────────────────
FULL=false
while [[ $# -gt 0 ]]; do
    case "$1" in
        --changed|-Changed) shift ;;
        --full|-Full) FULL=true; shift ;;
        *) echo "Unknown option: $1" >&2; exit 1 ;;
    esac
done

# ── Colors ───────────────────────────────────────────────────────────────────
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
GRAY='\033[0;90m'
NC='\033[0m'

FAILED=()

# NOTE: do NOT redirect TMP/TMPDIR here. Test tempdirs must stay outside any
# registered codesearch repo: doctor/hook-state tests walk up the tree and
# would adopt this repo's own .git/.codesearch.db. Build artifacts are
# AV-safe via .cargo/config.toml's in-repo target-dir.

step() {
    local name="$1"
    echo ""
    echo -e "${CYAN}==============================="
    echo -e "  $name"
    echo -e "===============================${NC}"

    local start_ms
    start_ms=$(date +%s%N 2>/dev/null || date +%s)

    shift
    local cmd="$*"
    if eval "$cmd"; then
        local end_ms
        end_ms=$(date +%s%N 2>/dev/null || date +%s)
        # date +%s%N gives nanoseconds; date +%s gives seconds (fallback)
        if [[ "$start_ms" == *N ]]; then
            # %N not supported (macOS) — use seconds
            local elapsed=$(( end_ms - start_ms ))
            echo -e "  ${GREEN}PASSED (${elapsed}s)${NC}"
        else
            local elapsed_ms=$(( (end_ms - start_ms) / 1000000 ))
            echo -e "  ${GREEN}PASSED (${elapsed_ms}ms)${NC}"
        fi
    else
        local end_ms
        end_ms=$(date +%s%N 2>/dev/null || date +%s)
        if [[ "$start_ms" == *N ]]; then
            local elapsed=$(( end_ms - start_ms ))
            echo -e "  ${RED}FAILED (${elapsed}s)${NC}"
        else
            local elapsed_ms=$(( (end_ms - start_ms) / 1000000 ))
            echo -e "  ${RED}FAILED (${elapsed_ms}ms)${NC}"
        fi
        FAILED+=("$name")
    fi
}

echo ""
echo -e "${YELLOW}======================================"
if $FULL; then
    echo -e "  codesearch QC gate (--full: mirrors ci.yml)"
else
    echo -e "  codesearch QC gate (--changed: light tier)"
fi
echo -e "======================================${NC}"

# ── Step 1: cargo fmt --all --check (CI: test-linux) ──
step "cargo fmt --all --check" "cargo fmt --all -- --check 2>&1"

# ── Step 2: cargo check (fast type check) ──
# --workspace, like every CI step below: without it cargo builds the root
# package only, so the core crate's own tests are never compiled here and a
# red CI reaches develop unseen (the gate said "mirrors CI" while doing so).
step "cargo check --workspace" "cargo check --workspace 2>&1"

# ── Step 3: cargo clippy ──
# Light tier scopes clippy to lib+bins: test-target lint regressions surface at
# the PR's full tier, and --all-targets' extra test-target compiles stay off the
# per-push path. The full tier keeps CI's own command.
if $FULL; then
    step "cargo clippy --workspace" "cargo clippy --workspace --all-targets -- -D warnings 2>&1"
else
    step "cargo clippy --workspace (lib, bins)" "cargo clippy --workspace --lib --bins -- -D warnings 2>&1"
fi

if ! $FULL; then
    # ── Light tier: tests mapped from the changed files ──
    if ! CHANGED_RAW=$(git diff --name-only origin/develop...HEAD); then
        # An unknown diff never skips: the lib suite is the bounded floor.
        step "cargo test --workspace --lib (floor: diff unknown)" "cargo test --workspace --lib -- --nocapture 2>&1"
    else
        mapfile -t CHANGED_ARR <<< "$CHANGED_RAW"
        select_changed_tests "${CHANGED_ARR[@]}"
        if [ "$FLOOR" -eq 1 ]; then
            step "cargo test --workspace --lib (floor: changed build input)" "cargo test --workspace --lib -- --nocapture 2>&1"
        fi
        if [ "$GATE" -eq 1 ]; then
            step "cargo test --workspace --lib qc_gate_tests::" "cargo test --workspace --lib qc_gate_tests:: -- --nocapture 2>&1"
        fi
        for f in "${UNIT_FILTERS[@]:-}"; do
            [ -z "$f" ] && continue
            step "cargo test --workspace --lib $f" "cargo test --workspace --lib $f -- --nocapture 2>&1"
        done
        for n in "${INTEGRATION_NAMES[@]:-}"; do
            [ -z "$n" ] && continue
            step "cargo test --workspace --test $n" "cargo test --workspace --test $n -- --nocapture 2>&1"
        done
        for note in "${NOTES[@]:-}"; do
            [ -z "$note" ] && continue
            echo ""
            echo -e "  ${GRAY}note: $note${NC}"
        done
        if [ "$FLOOR" -eq 0 ] && [ "$GATE" -eq 0 ] && [ -z "${UNIT_FILTERS[@]:-}" ] && [ -z "${INTEGRATION_NAMES[@]:-}" ]; then
            echo ""
            echo -e "  ${GRAY}no changed-file tests selected; check + clippy are this push's gate${NC}"
        fi
    fi
else
    # ── Full tier: every test, both feature configurations ──
    step "cargo test --workspace --lib" "cargo test --workspace --lib -- --nocapture 2>&1"
    step "cargo test --workspace (integration)" "cargo test --workspace --test '*' -- --nocapture 2>&1"
    # The opt-in load-dynamic build (ONNX Runtime loaded at runtime) links
    # differently from the default build; check-only keeps it from rotting and
    # needs no ONNX Runtime library.
    step "cargo clippy (load-dynamic)" "cargo clippy --no-default-features --features load-dynamic --all-targets -- -D warnings 2>&1"
fi

# ── Summary ──
echo ""
echo -e "${YELLOW}======================================"
echo -e "  QC Summary"
echo -e "======================================${NC}"

if [[ ${#FAILED[@]} -eq 0 ]]; then
    echo -e "  ${GREEN}ALL CHECKS PASSED${NC}"
    echo ""
    exit 0
else
    echo -e "  ${RED}FAILED:${NC}"
    for name in "${FAILED[@]}"; do
        echo -e "    ${RED}- $name${NC}"
    done
    echo ""
    echo -e "  ${RED}Push blocked. Fix the errors above.${NC}"
    echo ""
    exit 1
fi
