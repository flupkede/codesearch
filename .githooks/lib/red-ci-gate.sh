# red-ci-gate.sh — shared pre-push red-CI guard (sourced, never executed).
# Used by pre-push: when a push advances develop, the latest "CI" workflow run
# for the remote HEAD sha must not be a failure — pushing more work onto a
# known-red branch is how a broken CI sat unfixed for days with nobody
# looking.
#
# Same governing rule as the leak scan: configuration problems warn, a
# known-red run blocks. Missing gh, a failed query, no run for the sha yet, or
# a run still in progress → loud warning, push continues; the mandatory
# post-push CI watch (AGENTS.develop.md, "Branching & PR workflow") owns the
# in-progress case.
#
# POSIX sh: sourced by #!/bin/sh hooks and by bash test harnesses alike.

red_ci_gate() { # $1 = remote HEAD sha the push advances (empty/zero = skip)
    REMOTE_SHA=${1:-}
    [ -n "$REMOTE_SHA" ] || return 0
    [ "$REMOTE_SHA" != "0000000000000000000000000000000000000000" ] || return 0

    if ! command -v gh >/dev/null 2>&1; then
        echo ""
        echo "WARNING: red-CI gate SKIPPED — 'gh' not found, could not verify"
        echo "  that origin/develop is green. Watch CI after this push."
        echo ""
        return 0
    fi

    CI_LINE=$(gh run list --branch develop --limit 20 \
        --json databaseId,headSha,status,conclusion,workflowName \
        --jq ".[] | select(.workflowName == \"CI\" and .headSha == \"$REMOTE_SHA\") | [.status, (.conclusion // \"\"), (.databaseId | tostring)] | @tsv" \
        2>/dev/null | head -n 1)

    if [ -z "$CI_LINE" ]; then
        echo ""
        echo "WARNING: red-CI gate could not verify origin/develop is green."
        echo "  No 'CI' run found for $REMOTE_SHA (gh error, network,"
        echo "  or not started yet). Watch the run after this push."
        echo ""
        return 0
    fi

    CI_STATUS=$(printf '%s\n' "$CI_LINE" | cut -f1)
    CI_CONCLUSION=$(printf '%s\n' "$CI_LINE" | cut -f2)
    CI_RUN_ID=$(printf '%s\n' "$CI_LINE" | cut -f3)

    if [ "$CI_CONCLUSION" = "failure" ]; then
        echo ""
        echo "BLOCKED: CI is red on origin/develop ($REMOTE_SHA)."
        echo "  Fix the failure BEFORE pushing more work onto it:"
        echo "    gh run view $CI_RUN_ID --log-failed"
        echo "  Use 'git push --no-verify' to skip (not recommended)."
        echo ""
        return 1
    fi

    if [ "$CI_STATUS" != "completed" ]; then
        echo ""
        echo "WARNING: CI for origin/develop is still '$CI_STATUS'."
        echo "  After this push, watch the run to conclusion and fix"
        echo "  any failure in the same session (AGENTS.develop.md)."
        echo ""
    fi
    return 0
}
