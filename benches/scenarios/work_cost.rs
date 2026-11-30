use crate::benchmark_support::benchmark;

fn matrix(sizes: &[usize]) {
    for &size in sizes {
        for shape in ["contributors", "runs", "mixed"] {
            for operation in ["note", "gate", "decompose", "waive"] {
                for boundary in ["core", "word"] {
                    measure(
                        Case {
                            shape,
                            size,
                            history: 0,
                            prior_waivers: 0,
                            evidence_bytes: 32,
                            unresolved: false,
                        },
                        operation,
                        boundary,
                    );
                }
            }
        }
    }
}

benchmark!(work_operation_count_matrix, {
    matrix(&[10, 100]);
    for (history, prior_waivers, evidence_bytes, unresolved) in [
        (10, 0, 32, false),
        (100, 0, 32, false),
        (0, 19, 32, false),
        (0, 19, 32, true),
        (0, 0, 1024, false),
    ] {
        for operation in ["note", "gate", "decompose", "waive"] {
            for boundary in ["core", "word"] {
                measure(
                    Case {
                        shape: "mixed",
                        size: 10,
                        history,
                        prior_waivers,
                        evidence_bytes,
                        unresolved,
                    },
                    operation,
                    boundary,
                );
            }
        }
    }
});

benchmark!(work_operation_count_matrix_scale, {
    matrix(&[1000]);
});
