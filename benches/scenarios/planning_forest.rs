use crate::benchmark_support::benchmark;

benchmark!(atomic_plan_forest_at_production_scale, {
    assert_forest_scan(&[256, 768], &maximum_forest());
});
