//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! OS-agnostic timer wheel, dual-wheel reactor timer adapter, [`Timer`],
//! [`sleep`], and [`timeout`].

pub mod reactor_adapter;
mod timer_impl;

pub mod wheel;

pub use reactor_adapter::{ReactorTimers, TimerId};
pub use timer_impl::{sleep, timeout, Timer};

pub(crate) mod internal {
    pub use super::timer_impl::internal::{timer_has_parked, timer_id, timer_set_parked};
}
