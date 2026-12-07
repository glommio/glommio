//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.

/// # Examples
///
/// ```
/// use glommio::ByteSliceExt;
///
/// let buf = [7u8; 4096];
/// let mut dst = [0u8; 64];
/// let n = buf.read_at(0, &mut dst);
/// assert_eq!(n, 64);
///
/// let n = buf.read_at(4090, &mut dst);
/// assert_eq!(n, 6);
/// ```
#[doc(inline)]
pub use glommio_core::ByteSliceExt;

/// # Examples
///
/// ```
/// use glommio::ByteSliceMutExt;
///
/// let mut buf = [0u8; 4096];
/// let src = [1u8; 64];
/// let n = buf.write_at(0, &src);
/// assert_eq!(n, 64);
///
/// let n = buf.write_at(4090, &src);
/// assert_eq!(n, 6);
/// ```
#[doc(inline)]
pub use glommio_core::ByteSliceMutExt;
