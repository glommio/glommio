//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! A hierarchical timing wheel with stable handles, specialized for
//! [`std::time::Instant`].

#[doc(inline)]
pub use glommio_core::timer::wheel::{CoarseQuery, Key, Millis, Overflow, Policy, Rounding};

/// Hierarchical timing wheel specialized for [`std::time::Instant`].
pub type TimingWheel<T, P> = glommio_core::timer::wheel::TimingWheel<T, P, std::time::Instant>;
