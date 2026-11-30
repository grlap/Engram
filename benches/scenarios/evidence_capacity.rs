use crate::benchmark_support::benchmark;

benchmark!(evidence_import_capacity_at_production_scale, {
    assert_record_capacity();
    assert_byte_capacity();
});
