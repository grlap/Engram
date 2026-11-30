use crate::benchmark_support::benchmark;

benchmark!(custody_budget_history_at_production_scale, {
    assert_audit_replay(14 * 1024 * 1024, 2 * 1024 * 1024, 64 * 1024);
});
