use crate::benchmark_support::benchmark;

benchmark!(
    folder_relations_bound_replacement_removes_before_adding_and_overflow_is_atomic,
    {
        assert_folder_relation_at_limit();
    }
);
