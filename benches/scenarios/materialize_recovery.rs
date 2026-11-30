use crate::benchmark_support::benchmark;

benchmark!(materialize_recovery_across_publication_boundaries, {
    for existing in [false, true] {
        let mut boundaries = vec![
            "journal-published",
            "setup-checked",
            "public-checked",
            "complete-published",
        ];
        if existing {
            boundaries.extend([
                "replacement-ready-0",
                "before-setup-link-0",
                "setup-linked-0",
                "replacement-ready-1",
                "before-setup-link-1",
                "setup-linked-1",
                "before-tasks-rename",
                "tasks-renamed",
                "before-project-link",
                "project-linked",
            ]);
        } else {
            boundaries.extend(["before-engram-rename", "engram-renamed"]);
        }
        for boundary in boundaries {
            let fixture = recover_publication(existing, boundary);
            assert_unchanged_repeat(&fixture, fixture.owned.path());
        }
    }
});
