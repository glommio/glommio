//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! State bitflags stored in a task header.

/// Set if the task is scheduled for running.
///
/// A task is considered to be scheduled whenever its [`Task`](super::Task)
/// reference exists. It therefore also begins in scheduled state at the moment
/// of creation.
///
/// This flag can't be set when the task is completed. However, it can be set
/// while the task is running, in which case it will be rescheduled as soon as
/// polling finishes.
pub(crate) const SCHEDULED: u8 = 1 << 0;

/// Set if the task is running.
///
/// A task is in running state while its future is being polled.
///
/// This flag can't be set when the task is completed. However, it can be in
/// scheduled state while it is running, in which case it will be rescheduled as
/// soon as polling finishes.
pub(crate) const RUNNING: u8 = 1 << 1;

/// Set if the task has been completed.
///
/// This flag is set when polling returns `Poll::Ready`. The output of the
/// future is then stored inside the task until it becomes closed. In fact,
/// [`JoinHandle`](super::JoinHandle) picks up the output by marking the task as
/// closed.
///
/// This flag can't be set when the task is scheduled or running.
pub(crate) const COMPLETED: u8 = 1 << 2;

/// Set if the task is closed.
///
/// If a task is closed, that means it's either canceled or its output has been
/// consumed by the [`JoinHandle`](super::JoinHandle). A task becomes closed
/// when:
///
/// 1. It gets canceled by `Task::cancel()`, `Task::drop()`, or
///    `JoinHandle::cancel()`.
/// 2. Its output gets awaited by the [`JoinHandle`](super::JoinHandle).
/// 3. It panics while polling the future.
/// 4. It is completed and the [`JoinHandle`](super::JoinHandle) gets dropped.
pub(crate) const CLOSED: u8 = 1 << 3;

/// Set if the [`JoinHandle`](super::JoinHandle) still exists.
///
/// The handle also owns a counted reference, protecting an unread output even
/// after the executor has released its reference.
pub(crate) const HANDLE: u8 = 1 << 4;

/// Set before dropping the future, including during cancellation or unwinding.
pub(crate) const FUTURE_DROPPED: u8 = 1 << 5;

/// Set before dropping the owner-thread schedule closure.
pub(crate) const SCHEDULE_DROPPED: u8 = 1 << 6;

/// Set while the union contains an unread output.
pub(crate) const OUTPUT_PRESENT: u8 = 1 << 7;
