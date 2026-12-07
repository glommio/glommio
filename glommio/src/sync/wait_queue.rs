//! Intrusive single-core wait queue re-exported privately from `glommio-core`.

pub(crate) use glommio_core::__private::wait_queue::{wake_each, WaitNode, WaitQueue};
