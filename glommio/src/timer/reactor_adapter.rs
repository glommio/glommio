//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! Dual-wheel reactor timer adapter specialized for [`std::time::Instant`].

pub(crate) use glommio_core::timer::TimerId;

/// Dual-wheel reactor timer storage specialized for [`std::time::Instant`].
pub(crate) type ReactorTimers = glommio_core::timer::ReactorTimers<std::time::Instant>;
