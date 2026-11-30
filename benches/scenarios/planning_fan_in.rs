use crate::benchmark_support::benchmark;

// A plan can admit the maximum fan-in through the shared guard. An ordinary
// add afterwards must refuse the next prerequisite.
benchmark!(an_atomic_plan_fan_in_at_the_bound_is_admitted, {
    assert_plan_fan_in_at_limit();
});
