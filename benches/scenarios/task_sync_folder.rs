use crate::benchmark_support::benchmark;

benchmark!(task_sync_folder_exchange_at_scale, {
    assert_folder_route_counts(200, 2_000);
});

benchmark!(task_sync_export_git_starts_at_scale, {
    assert_export_git_counts([(200, &[1]), (2_000, &[1, 100, 2_000])]);
});

benchmark!(task_sync_import_git_starts_at_scale, {
    import::assert_ordinary_import_git_starts(
        200,
        2_000,
        &[
            (1, "one selected change"),
            (100, "hundred changes"),
            (2_000, "all changed"),
        ],
    );
});
