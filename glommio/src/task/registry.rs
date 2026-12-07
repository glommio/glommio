//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Tracks tasks whose thread-local resources still belong to an executor.

use std::{ops::Deref, pin::Pin, rc::Rc};

use crate::executor::{ExecutorContext, WeakExecutorContext};

/// An executor's intrusive list of tasks requiring owner-thread cleanup.
#[derive(Debug)]
pub(crate) struct TaskRegistry {
    inner: Pin<Box<glommio_core::task::TaskRegistry<WeakExecutorContext>>>,
}

impl TaskRegistry {
    pub(crate) fn new(context: WeakExecutorContext) -> Self {
        Self {
            inner: Box::pin(glommio_core::task::TaskRegistry::new(context)),
        }
    }

    /// Returns a pinned reference to the underlying `glommio-core` registry.
    #[inline]
    pub(crate) fn as_core(&self) -> Pin<&glommio_core::task::TaskRegistry<WeakExecutorContext>> {
        self.inner.as_ref()
    }

    /// Retains the resources needed while task cleanup can destroy its executor.
    pub(crate) fn context(self: &Rc<Self>) -> Option<ExecutorContext> {
        self.inner.context().upgrade(self)
    }
}

impl Deref for TaskRegistry {
    type Target = glommio_core::task::TaskRegistry<WeakExecutorContext>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
