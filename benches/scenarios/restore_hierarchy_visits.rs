use crate::benchmark_support::benchmark;

benchmark!(restore_hierarchy_visits, {
    assert_restore_visits(&[
        Shape {
            name: "wide-forest",
            roots: 64,
            open_per_root: 3,
            cancelled_per_root: 0,
        },
        Shape {
            name: "single-root",
            roots: 1,
            open_per_root: OPEN_LIMIT,
            cancelled_per_root: 0,
        },
        Shape {
            name: "roots-only",
            roots: 256,
            open_per_root: 0,
            cancelled_per_root: 0,
        },
        Shape {
            name: "closed-history",
            roots: 1,
            open_per_root: 0,
            cancelled_per_root: OPEN_LIMIT,
        },
        Shape {
            name: "wide-forest-half",
            roots: 32,
            open_per_root: 3,
            cancelled_per_root: 0,
        },
        Shape {
            name: "single-root-half",
            roots: 1,
            open_per_root: 127,
            cancelled_per_root: 0,
        },
    ]);
});
