use crate::benchmark_support::benchmark;

benchmark!(source_heads_history_at_production_scale, {
    assert_source_heads_over_half_capacity(crate::storage::work::task_sync::ledger::MAX_RECORDS);
});
