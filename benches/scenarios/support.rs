macro_rules! benchmark {
    ($name:ident, $body:block) => {
        #[test]
        #[ignore = "benchmark; see docs/development.md"]
        fn $name() {
            let started = std::time::Instant::now();
            $body
            eprintln!(
                "benchmark {}::{}: {:.3}s",
                module_path!(),
                stringify!($name),
                started.elapsed().as_secs_f64()
            );
        }
    };
}

pub(crate) use benchmark;
