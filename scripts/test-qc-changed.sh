#!/usr/bin/env bash
# test-qc-changed.sh — pins the bash light-tier mapping in scripts/qc-changed.sh,
# mirroring scripts/test-qc-changed.ps1 case for case (two languages, one
# contract). Runs against a throwaway fixture tree; no cargo, no network.
# Run from anywhere:  bash scripts/test-qc-changed.sh
# The regression case is tests/common/: a nested path under tests/ holds no
# test binary and must select nothing — case patterns have no pathname
# semantics, so without the tests/*/* arm the gate false-reds with "no test
# target named common".

set -uo pipefail

REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
FIXTURE=$(mktemp -d)
PASS=0
FAIL=0

cleanup() { rm -rf "$FIXTURE"; }
trap cleanup EXIT

ok()  { PASS=$((PASS + 1)); echo "  PASS: $1"; }
bad() { FAIL=$((FAIL + 1)); echo "  FAIL: $1"; }

echo "== fixture =="
QC_ROOT="$FIXTURE"
mkdir -p "$FIXTURE/src" "$FIXTURE/tests/common" "$FIXTURE/core/src/db" "$FIXTURE/helpers/csharp"
for f in src/api.rs src/api_tests.rs src/solo.rs src/solo_tests.rs src/lonely.rs \
         "src/a b.rs" "src/a b_tests.rs" \
         tests/net.rs tests/common/util.rs core/src/db/thing.rs core/src/db/thing_tests.rs \
         helpers/csharp/a.cs Cargo.lock README.md; do
    echo x > "$FIXTURE/$f"
done
. "$REPO_ROOT/scripts/qc-changed.sh"

run() { select_changed_tests "$@"; }

expect_unit() { # $1 description, $2 expected filter
    if [ "${UNIT_FILTERS[*]:-}" = "$2" ]; then ok "$1"; else bad "$1 (got '${UNIT_FILTERS[*]:-}', want '$2')"; fi
}

run src/api.rs
if [ "$GATE" = 0 ] && [ "$FLOOR" = 0 ] && [ "${INTEGRATION_NAMES[*]:-}" = "" ] && [ "${NOTES[*]:-}" = "" ]; then
    ok "sibling suite maps to its lib filter (no extras)"
else
    bad "sibling suite mapping set unexpected extras"
fi
expect_unit "sibling suite filter" "api_tests::"

run src/lonely.rs
if [ "${UNIT_FILTERS[*]:-}" = "" ] && [ "$GATE" = 0 ] && [ "$FLOOR" = 0 ]; then
    ok "orphan source selects nothing"
else
    bad "orphan source selected something"
fi

run src/solo_tests.rs; expect_unit "a _tests file selects itself" "solo_tests::"
run core/src/db/thing.rs; expect_unit "nested crate source maps via its own sibling" "thing_tests::"

run tests/net.rs
if [ "${INTEGRATION_NAMES[*]:-}" = "net" ]; then ok "integration test maps by stem"; else bad "integration test stem"; fi

run src/api.rs src/api_tests.rs
if [ ${#UNIT_FILTERS[@]} -eq 1 ]; then ok "source and its sibling are one filter"; else bad "dedupe: got ${#UNIT_FILTERS[@]} filters"; fi

for p in scripts/qc.ps1 .github/workflows/ci.yml src/qc_gate_tests.rs scripts/qc-changed.sh; do
    run "$p"
    if [ "$GATE" = 1 ]; then ok "gate path sets the gate flag: $p"; else bad "gate path did not set Gate: $p"; fi
done

for p in Cargo.toml Cargo.lock .cargo/config.toml core/Cargo.lock; do
    run "$p"
    if [ "$FLOOR" = 1 ]; then ok "build input sets the floor flag: $p"; else bad "build input did not set Floor: $p"; fi
done

run helpers/csharp/a.cs tests/symbols_csharp_test.rs
if [ ${#NOTES[@]} -eq 1 ] && [ "${UNIT_FILTERS[*]:-}" = "" ] && [ "${INTEGRATION_NAMES[*]:-}" = "" ]; then
    ok "csharp paths note instead of selecting"
else
    bad "csharp paths selected a test or lost the note"
fi

run
if [ "${UNIT_FILTERS[*]:-}" = "" ] && [ "${INTEGRATION_NAMES[*]:-}" = "" ] && [ "$GATE" = 0 ] && [ "$FLOOR" = 0 ] && [ "${NOTES[*]:-}" = "" ]; then
    ok "an empty diff selects nothing"
else
    bad "empty diff selected something"
fi

run README.md docs/x.md
if [ "${UNIT_FILTERS[*]:-}" = "" ] && [ "$GATE" = 0 ] && [ "$FLOOR" = 0 ]; then
    ok "unrelated files select nothing"
else
    bad "unrelated files selected something"
fi

# The regression this file exists for: a nested tests/ path is not a test binary.
run tests/common/util.rs
if [ "${INTEGRATION_NAMES[*]:-}" = "" ] && [ "$GATE" = 0 ] && [ "$FLOOR" = 0 ]; then
    ok "nested tests/ path selects nothing"
else
    bad "nested tests/ path selected a (nonexistent) test binary"
fi

# ── light_tier_plan_*: the ordered rows qc.sh executes ──
# The space-name case is the eval-quoting pin: the command must carry the
# filter single-quoted ('a b_tests::'), or eval splits it and cargo's
# substring matching silently runs a different (possibly empty) selection
# with exit 0.
plan_step_rows() { # rows on stdin -> only step rows, printed as name|command
    while IFS=$'\t' read -r kind name cmd; do
        [ "$kind" = "step" ] && echo "$name|$cmd"
    done
}

rows=$(light_tier_plan_changed src/api.rs | plan_step_rows)
if [ "$rows" = "cargo test --workspace --lib api_tests::|cargo test --workspace --lib 'api_tests::' -- --nocapture 2>&1" ]; then
    ok "plan: sibling pair yields its quoted lib step"
else
    bad "plan: sibling pair (got '$rows')"
fi

rows=$(light_tier_plan_changed "src/a b.rs" | plan_step_rows)
case "$rows" in
    "cargo test --workspace --lib a b_tests::|cargo test --workspace --lib 'a b_tests::' -- --nocapture 2>&1")
        ok "plan: a space-named sibling stays one quoted word" ;;
    *) bad "plan: space-named sibling (got '$rows')" ;;
esac

rows=$(light_tier_plan_changed tests/net.rs | plan_step_rows)
case "$rows" in
    "cargo test --workspace --test net|cargo test --workspace --test 'net' -- --nocapture 2>&1")
        ok "plan: integration binary quoted by stem" ;;
    *) bad "plan: integration binary (got '$rows')" ;;
esac

rows=$(light_tier_plan_floor "diff unknown")
[ "$rows" = "step	cargo test --workspace --lib (floor: diff unknown)	cargo test --workspace --lib -- --nocapture 2>&1" ] \
    && ok "plan: diff-unknown yields only the lib floor" || bad "plan: diff-unknown floor (got '$rows')"

rows=$(light_tier_plan_changed Cargo.lock scripts/qc.ps1 | plan_step_rows)
echo "$rows" | sed -n 1p | sed -n '/floor: changed build input/=' >/dev/null \
    && echo "$rows" | sed -n '/qc_gate_tests::/=' >/dev/null \
    && ok "plan: build input floors, gate path adds the drift test" \
    || bad "plan: floor+gate rows (got '$rows')"

rows=$(light_tier_plan_changed helpers/csharp/a.cs)
echo "$rows" | sed -n '/^note	csharp/p' >/dev/null && [ "$(echo "$rows" | plan_step_rows | sed -n '$=')" = "" ] \
    && ok "plan: csharp paths become a note row" || bad "plan: csharp note (got '$rows')"

rows=$(light_tier_plan_changed)
echo "$rows" | sed -n '/^info	no changed-file tests selected/p' >/dev/null \
    && ok "plan: an empty diff becomes the no-selection info row" || bad "plan: empty diff (got '$rows')"

echo ""
echo "qc-changed tests: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
