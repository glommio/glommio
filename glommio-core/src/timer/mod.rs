//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! OS-agnostic timer wheel and dual-wheel reactor timer adapter.

pub mod reactor_adapter;

pub mod wheel;

pub use reactor_adapter::{ReactorTimers, TimerId};
