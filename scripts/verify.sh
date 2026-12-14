#!/usr/bin/env bash
# The whole verification of the app as one command, for a person, an agent and CI alike.
#
# Each step's output goes in full to target/verify/<step>.txt, one line per step says how it went, and the first step
# that fails stops the run with its exit code. VERIFY_SKIP=<step>,... skips steps by name and says so.
# The end-to-end steps run the release build; `render` needs Chrome (CHROME, or Google Chrome or Chromium installed).
set -u
cd "$(dirname "$0")/.."

out=target/verify
mkdir -p "$out"

skipped() {
    [[ ",${VERIFY_SKIP:-}," == *",$1,"* ]]
}

# The line of a step's output that says how it went.
summary() {
    case "$1" in
    test | e2e | render)
        awk '/^test result:/ {
                 for (i = 1; i < NF; i++) {
                     if ($(i + 1) ~ /^passed;$/) passed += $i
                     if ($(i + 1) ~ /^failed;$/) failed += $i
                     if ($(i + 1) ~ /^ignored;$/) ignored += $i
                 }
             }
             END { printf "%d passed, %d failed, %d ignored", passed, failed, ignored }' "$2"
        ;;
    js) grep -E '^# (tests|pass|fail) ' "$2" | tr '\n' ' ' ;;
    *) grep -m1 -E '^(error|warning|Diff in)' "$2" ;;
    esac
}

run() {
    local step=$1
    shift
    if skipped "$step"; then
        printf '%-7s skipped (VERIFY_SKIP)\n' "$step"
        return 0
    fi
    "$@" >"$out/$step.txt" 2>&1
    local code=$?
    printf '%-7s exit %-3d %s\n' "$step" "$code" "$(summary "$step" "$out/$step.txt")"
    if [ "$code" -ne 0 ]; then
        echo "verify: $step failed; its output is in $out/$step.txt" >&2
        exit "$code"
    fi
}

run fmt cargo fmt --check
run clippy cargo clippy --locked --all-targets -- -D warnings
run test cargo test --locked
run js node --test tests/js/*.test.js
run e2e cargo test --locked --release --test e2e -- --ignored --exact e2e
run render cargo test --locked --release --test e2e -- --ignored --exact render
echo "verify: every step passed"
