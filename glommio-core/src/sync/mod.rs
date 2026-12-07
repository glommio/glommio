//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! Single-core `!Send` synchronization primitives requiring only `core` and
//! `alloc`.

mod gate;
mod once_cell;
mod rwlock;
mod semaphore;
pub(crate) mod wait_queue;

pub use self::{
    gate::{Gate, Pass},
    once_cell::OnceCell,
    rwlock::{LockResult, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockResult},
    semaphore::{Permit, Semaphore, StaticPermit},
};
