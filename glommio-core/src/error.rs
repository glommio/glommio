//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! `no_std + alloc` error types shared across `glommio-core` primitives.

use alloc::string::String;
use core::{error::Error, fmt, time::Duration};

/// Resource Type used for errors that `WouldBlock` and includes extra
/// diagnostic data for richer error messages.
#[derive(Debug)]
pub enum ResourceType<T> {
    /// Semaphore resource that includes the requested and available shares
    /// as debugging metadata for the [`Semaphore`](crate::sync::Semaphore)
    /// type.
    Semaphore {
        /// Requested shares
        requested: u64,
        /// Available semaphore shares
        available: u64,
    },

    /// Lock variant for reporting errors from the
    /// [`RwLock`](crate::sync::RwLock) type.
    RwLock,

    /// Channel variant for reporting errors from
    /// [`local_channel`](crate::channels::local_channel) and
    /// `shared_channel` channel types.
    Channel(T),

    /// File variant used for reporting errors for the Buffered
    /// (`BufferedFile`) and Direct (`DmaFile`) file I/O variants.
    File(String),

    /// Gate variant for reporting errors for the
    /// [`Gate`](crate::sync::Gate) type.
    Gate,
}

/// Note this is a tricky impl in the sense that you will not get the
/// information you expect from just using this display impl on a value. On the
/// other hand the display impl for the entire error will give correct results.
impl<T> fmt::Display for ResourceType<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ResourceType::Semaphore { .. } => "Semaphore",
            ResourceType::RwLock => "RwLock",
            ResourceType::Channel(_) => "Channel",
            ResourceType::File(_) => "File",
            ResourceType::Gate => "Gate",
        })
    }
}

/// Error variants for executor queues.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum QueueErrorKind {
    /// Queue is still active
    StillActive,
    /// Queue is not found
    NotFound,
}

impl fmt::Display for QueueErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QueueErrorKind::StillActive => f.write_str("still active"),
            QueueErrorKind::NotFound => f.write_str("not found"),
        }
    }
}

/// Error types that can be created by the executor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutorErrorKind {
    /// Error variants for executor queues.
    QueueError {
        /// index of the queue
        index: usize,

        /// the kind of error encountered
        kind: QueueErrorKind,
    },
    /// The executor Id is invalid
    InvalidId(usize),
}

impl fmt::Display for ExecutorErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExecutorErrorKind::QueueError { index, kind } => {
                write!(f, "Queue #{index} is {kind}")
            }
            ExecutorErrorKind::InvalidId(x) => {
                write!(f, "indexing executor with id {x}, which is invalid")
            }
        }
    }
}

/// Error returned by [`Semaphore`](crate::sync::Semaphore) operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SemaphoreError {
    /// The semaphore was closed before the requested units were acquired.
    Closed {
        /// Requested units.
        requested: u64,
        /// Available units at the time of failure.
        available: u64,
    },
    /// The non-blocking acquisition could not be satisfied immediately.
    WouldBlock {
        /// Requested units.
        requested: u64,
        /// Available units at the time of failure.
        available: u64,
    },
}

impl fmt::Display for SemaphoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SemaphoreError::Closed {
                requested,
                available,
            } => write!(
                f,
                "Semaphore is closed (requested: {requested}, available: {available})"
            ),
            SemaphoreError::WouldBlock {
                requested,
                available,
            } => write!(
                f,
                "Semaphore operation would block (requested: {requested}, available: {available})"
            ),
        }
    }
}

impl Error for SemaphoreError {}

/// Error returned by [`RwLock`](crate::sync::RwLock) operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockError {
    /// The lock has been closed.
    Closed,
    /// A non-blocking lock attempt could not acquire the lock immediately.
    WouldBlock,
    /// Closing the lock failed because guards are still active.
    CanNotBeClosed(&'static str),
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LockError::Closed => f.write_str("RwLock is closed"),
            LockError::WouldBlock => f.write_str("RwLock operation would block"),
            LockError::CanNotBeClosed(reason) => write!(
                f,
                "Can not be closed because certain conditions are not satisfied. {reason}"
            ),
        }
    }
}

impl Error for LockError {}

/// Error returned by [`Gate`](crate::sync::Gate) operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateError {
    /// The gate is closing or already closed.
    Closed,
}

impl fmt::Display for GateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GateError::Closed => f.write_str("Gate is closed"),
        }
    }
}

impl Error for GateError {}

/// Error returned by [`LocalSender`](crate::channels::local_channel::LocalSender)
/// operations, returning the unsent item back to the caller.
pub enum SendError<T> {
    /// The receiver has been dropped.
    Closed(T),
    /// A bounded channel has no available room for a non-blocking send.
    WouldBlock(T),
}

impl<T> SendError<T> {
    /// Consumes the error and returns the unsent item.
    pub fn into_inner(self) -> T {
        match self {
            SendError::Closed(item) | SendError::WouldBlock(item) => item,
        }
    }
}

impl<T> fmt::Debug for SendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SendError::Closed(_) => f.write_str("SendError::Closed(..)"),
            SendError::WouldBlock(_) => f.write_str("SendError::WouldBlock(..)"),
        }
    }
}

impl<T> fmt::Display for SendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SendError::Closed(_) => f.write_str("Channel is closed"),
            SendError::WouldBlock(_) => f.write_str("Channel operation would block"),
        }
    }
}

impl<T> Error for SendError<T> {}

/// Error indicating an operation did not complete within its deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimedOut(pub Duration);

impl fmt::Display for TimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Operation timed out after {:#?}", self.0)
    }
}

impl Error for TimedOut {}
