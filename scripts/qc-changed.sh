#!/usr/bin/env bash
# scripts/qc-changed.sh — changed-file test selection for the light QC tier.
#
# Sourced by scripts/qc.sh; pinning twin of scripts/qc-changed.ps1
# (Get-ChangedTestTargets) — two languages, one contract; change both mappings
# together. src/qc_gate_tests.rs pins the scripts' shared full-tier commands,
# scripts/test-qc-changed.sh pins this mapping, test-qc-changed.ps1 pins the
# PowerShell one.
#
# Sets: GATE, FLOOR, UNIT_FILTERS, INTEGRATION_NAMES, NOTES (all optional for the
# caller to initialise). Sibling <n>_tests.rs existence resolves against
# QC_ROOT (default: $PWD).
#
#   gate paths        → run src/qc_gate_tests (the gate's own drift test)
#   csharp paths      → note only: CI's change-gated csharp-integration-tests job
#                       (dotnet publish + CODESEARCH_SCIP_CSHARP; not local)
#   build inputs      → floor: the whole lib suite
#   tests/<x>.rs      → cargo test --workspace --test <x>   (ROOT LEVEL ONLY:
#                       tests/common/, tests/helpers/, tests/fixtures/ hold no
#                       test binaries — cargo auto-discovers tests/*.rs one
#                       level deep, and a "no test target named" error here is
#                       a false red on a valid change)
#   src **/<n>.rs with a
#   sibling <n>_tests.rs,
#   or <n>_tests.rs itself → cargo test --workspace --lib <n_tests>::
#   other .rs         → nothing: check + clippy already re-type the change
#
# A gate edit that breaks its parity test may not slip through a selection that
# no longer selects anything; a toolchain bump maps to no test, so its floor is
# the lib suite, never a silent skip.
select_changed_tests() {
    GATE=0
    FLOOR=0
    local -a unit_all=()
    INTEGRATION_NAMES=()
    NOTES=()
    local file leaf dir stem
    for file in "$@"; do
        case "$file" in
            helpers/csharp/*|core/src/symbols/*|tests/symbols_csharp_test.rs)
                [ ${#NOTES[@]} -eq 0 ] && NOTES+=("csharp helper changes are gated by CI's csharp-integration-tests job (dotnet publish; not run locally)")
                continue ;;
            Cargo.toml|Cargo.lock|core/Cargo.toml|core/Cargo.lock|server/Cargo.toml|server/Cargo.lock|rust-toolchain|rust-toolchain.toml|.cargo/*)
                FLOOR=1; continue ;;
            scripts/qc.ps1|scripts/qc.sh|scripts/qc-changed.sh|scripts/qc-changed.ps1|scripts/test-qc-changed.sh|scripts/test-qc-changed.ps1|.github/workflows/ci.yml|src/qc_gate_tests.rs|.githooks/*)
                GATE=1; continue ;;
        esac
        case "$file" in *.rs) ;; *) continue ;; esac
        case "$file" in
            tests/*/*) continue ;;
            tests/*.rs)
                stem="${file##*/}"; stem="${stem%.rs}"
                INTEGRATION_NAMES+=("$stem")
                continue ;;
            src/*|core/src/*|server/src/*) ;;
            *) continue ;;
        esac
        leaf="${file##*/}"; leaf="${leaf%.rs}"
        dir="$(dirname "$file")"
        case "$leaf" in
            *_tests) unit_all+=("$leaf"::) ;;
            *)
                [ -f "${QC_ROOT:-$PWD}/$dir/${leaf}_tests.rs" ] && unit_all+=("${leaf}_tests"::) ;;
        esac
    done
    # Dedupe preserving order: foo.rs and foo_tests.rs both changed are one filter.
    UNIT_FILTERS=()
    local v seen
    for v in "${unit_all[@]:-}"; do
        [ -z "$v" ] && continue
        seen=0
        for s in "${UNIT_FILTERS[@]:-}"; do
            [ "$s" = "$v" ] && { seen=1; break; }
        done
        [ $seen -eq 0 ] && UNIT_FILTERS+=("$v")
    done
}
