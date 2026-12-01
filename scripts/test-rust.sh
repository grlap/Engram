#!/usr/bin/env sh
set -eu

# Keep SQLite-heavy tests deterministic on hosts with a small inherited file
# descriptor limit, while still bounding libtest concurrency.

repo_root=$(CDPATH= cd "$(dirname "$0")/.." && pwd)
cd "$repo_root"

phases="ordinary scale"
if [ "$#" -gt 0 ]; then
    if [ "$1" = "--phase" ]; then
        if [ "$#" -ne 2 ]; then
            echo "Usage: test-rust.sh --phase ordinary|scale|scale-claims|scale-roots|scale-planning" >&2
            exit 2
        fi
        case "$2" in
            ordinary|scale|scale-claims|scale-roots|scale-planning) phases=$2 ;;
            *)
                echo "Usage: test-rust.sh --phase ordinary|scale|scale-claims|scale-roots|scale-planning" >&2
                exit 2
                ;;
        esac
        shift 2
    else
        phases=ordinary
    fi
fi

. "$repo_root/scripts/test-rust-host.sh"

target_fd_limit=${ENGRAM_TEST_FD_LIMIT:-16384}
test_threads=${ENGRAM_TEST_THREADS:-${RUST_TEST_THREADS:-$(default_test_threads)}}

require_positive_integer() {
    variable_name=$1
    variable_value=$2
    case "$variable_value" in
        ''|*[!0-9]*|0)
            echo "$variable_name must be a positive integer; got '$variable_value'." >&2
            exit 2
            ;;
    esac
}

require_positive_integer ENGRAM_TEST_FD_LIMIT "$target_fd_limit"
require_positive_integer ENGRAM_TEST_THREADS "$test_threads"

current_soft_limit=$(ulimit -S -n 2>/dev/null || echo unknown)
hard_limit=$(ulimit -H -n 2>/dev/null || echo unknown)
desired_soft_limit=$target_fd_limit

case "$hard_limit" in
    ''|*[!0-9]*) ;;
    *)
        if [ "$hard_limit" -lt "$desired_soft_limit" ]; then
            desired_soft_limit=$hard_limit
        fi
        ;;
esac

case "$current_soft_limit" in
    ''|*[!0-9]*) ;;
    *)
        if [ "$current_soft_limit" -lt "$desired_soft_limit" ]; then
            if ! raise_fd_soft_limit; then
                echo "Warning: could not raise the file-descriptor soft limit from $current_soft_limit towards $desired_soft_limit." >&2
            fi
        fi
        ;;
esac

effective_soft_limit=$(ulimit -S -n 2>/dev/null || echo unknown)
echo "Rust test gate: fd soft limit=$effective_soft_limit, test threads=$test_threads"

RUST_TEST_THREADS=$test_threads
export RUST_TEST_THREADS
for phase in $phases; do
    case "$phase" in
        ordinary) node scripts/test-temp.mjs -- cargo test "$@" ;;
        scale)
            echo "Rust scale gate: claim, root-delta and planning scale budgets (parallel)"
            # Run all three isolated scale families together in one libtest pass so they execute in parallel.
            node scripts/test-temp.mjs -- cargo test --lib -- --ignored --nocapture \
                claim_validated_mutations_are_bounded_at_project_scale root_delta_scale_ planning_scale_
            ;;
        scale-claims)
            echo "Rust scale gate: claim-validated mutation decode budgets"
            node scripts/test-temp.mjs -- cargo test --lib claim_validated_mutations_are_bounded_at_project_scale -- \
                --ignored --nocapture
            ;;
        scale-roots)
            echo "Rust scale gate: root delta write bounds and historical cost measurements"
            # Intentionally include future ignored tests in the root_delta_scale_ family (substring filter).
            node scripts/test-temp.mjs -- cargo test --lib root_delta_scale_ -- --ignored --nocapture
            ;;
        scale-planning)
            echo "Rust scale gate: planning bounds reached one mutation at a time"
            # Intentionally include future ignored tests in the planning_scale_ family (substring filter).
            node scripts/test-temp.mjs -- cargo test --lib planning_scale_ -- --ignored --nocapture
            ;;
    esac
done
