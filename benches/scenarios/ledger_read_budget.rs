use crate::benchmark_support::benchmark;

benchmark!(ledger_distinct_reads_at_production_limits, {
    assert_distinct_byte_limit(MAX_RECORD_BYTES);
    assert_distinct_record_limit();
});
