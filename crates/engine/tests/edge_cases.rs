//! Edge-case tests and a differential check against a
//! deliberately naive reference model of price-time priority matching.
//!
//! The reference model is `reference/mod.rs`, shared with the property tests.
//!
//! The suite runs once per book implementation: the body lives in
//! `suites/edge_cases.rs` and sees the book under test as `OrderBook`.

mod reference;

mod baseline {
    use engine::BaselineBook as OrderBook;
    include!("suites/edge_cases.rs");
}

mod dense {
    use engine::DenseBook as OrderBook;
    include!("suites/edge_cases.rs");
}

/// The dense book with a tiny window, so most prices take the fallback path and
/// the window re-centres constantly.
mod dense_small_window {
    /// `DenseBook` with a 64-tick window; derefs to it for everything else.
    struct OrderBook(engine::DenseBook);

    impl OrderBook {
        fn new() -> Self {
            Self::with_limits(engine::Limits::default())
        }

        fn with_limits(limits: engine::Limits) -> Self {
            Self(engine::DenseBook::with_config(
                limits,
                engine::DenseConfig {
                    window_ticks: 64,
                    order_capacity: 16,
                },
            ))
        }
    }

    impl std::ops::Deref for OrderBook {
        type Target = engine::DenseBook;
        fn deref(&self) -> &engine::DenseBook {
            &self.0
        }
    }

    impl std::ops::DerefMut for OrderBook {
        fn deref_mut(&mut self) -> &mut engine::DenseBook {
            &mut self.0
        }
    }

    include!("suites/edge_cases.rs");
}
