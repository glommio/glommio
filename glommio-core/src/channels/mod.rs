//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Channel primitives that require only `core` and `alloc`.

/// Single-core intra-executor async channel.
pub mod local_channel;

/// Lock-free single-producer, single-consumer bounded ring buffer.
pub mod spsc_queue;

use core::{error::Error, fmt};

/// Why a `try_recv` returned no item.
///
/// Returned by [`local_channel::LocalReceiver::try_recv`] and cross-core
/// shared-channel `try_recv`. The two cases call for different action: an empty
/// channel may still yield items later, a closed one never will.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TryRecvError {
    /// Nothing is queued right now, but the sender is still there and may
    /// send more.
    Empty,
    /// The sender is gone and everything it sent has been received.
    Closed,
}

impl fmt::Display for TryRecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TryRecvError::Empty => "receiving on an empty channel",
            TryRecvError::Closed => "receiving on a closed channel",
        })
    }
}

impl Error for TryRecvError {}

/// Establishes the capacity of a channel.
#[derive(Debug)]
pub(crate) enum ChannelCapacity {
    Unbounded,
    Bounded(usize),
}
