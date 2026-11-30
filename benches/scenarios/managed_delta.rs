use crate::benchmark_support::benchmark;

benchmark!(managed_delta_recovery_at_scale, {
    assert_managed_delta_costs(2_000, 1_000, true);
});
