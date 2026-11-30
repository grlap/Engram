use crate::benchmark_support::benchmark;

benchmark!(relation_bases_across_record_counts, {
    assert_relation_bases(&[
        Shape {
            name: "blocked",
            items: 64,
            blockers_per_item: 2,
        },
        Shape {
            name: "plain",
            items: 192,
            blockers_per_item: 0,
        },
    ]);
});
