//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience.
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.
//!
//! Tracks tasks whose thread-local resources still belong to an executor.

use crate::executor::LinuxBackend;

/// An executor's intrusive list of tasks requiring owner-thread cleanup.
pub(crate) type TaskRegistry = glommio_core::executor::CoreTaskRegistry<LinuxBackend>;
