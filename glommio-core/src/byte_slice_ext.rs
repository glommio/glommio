//! Unless explicitly stated otherwise all files in this repository are licensed
//! under the MIT/Apache-2.0 License, at your convenience
//!
//! This product includes software developed at [Datadog](https://www.datadoghq.com/). Copyright 2020 Datadog, Inc.

/// Utility methods for working with byte slices/buffers.
pub trait ByteSliceExt {
    /// Copies the contents of `self` into the byte-slice `destination`.
    ///
    /// The copy starts at position `offset` into the `source` and copies
    /// as many bytes as possible until either we don't have more bytes to copy
    /// or `destination` doesn't have more space to hold them.
    ///
    /// ## Returns
    ///
    /// The amount of bytes written.
    ///
    /// # Examples (`glommio-core`)
    ///
    /// Note: when depending on the `glommio` facade crate, import
    /// `glommio::ByteSliceExt` instead.
    ///
    /// ```
    /// use glommio_core::ByteSliceExt;
    ///
    /// let buf = [7u8; 4096];
    /// let mut dst = [0u8; 64];
    /// let n = buf.read_at(0, &mut dst);
    /// assert_eq!(n, 64);
    ///
    /// let n = buf.read_at(4090, &mut dst);
    /// assert_eq!(n, 6);
    /// ```
    fn read_at<D: AsMut<[u8]> + ?Sized>(&self, offset: usize, destination: &mut D) -> usize;
}

/// Utility methods for working with mutable byte slices/buffers.
pub trait ByteSliceMutExt {
    /// Writes data to this buffer from a user-provided byte slice, starting at
    /// a particular offset
    ///
    /// ## Returns
    ///
    /// The amount of bytes written.
    ///
    /// # Examples (`glommio-core`)
    ///
    /// Note: when depending on the `glommio` facade crate, import
    /// `glommio::ByteSliceMutExt` instead.
    ///
    /// ```
    /// use glommio_core::ByteSliceMutExt;
    ///
    /// let mut buf = [0u8; 4096];
    /// let src = [1u8; 64];
    /// let n = buf.write_at(0, &src);
    /// assert_eq!(n, 64);
    ///
    /// let n = buf.write_at(4090, &src);
    /// assert_eq!(n, 6);
    /// ```
    fn write_at<S: AsRef<[u8]> + ?Sized>(&mut self, offset: usize, src: &S) -> usize;

    /// Writes the specified value into all bytes of this buffer
    fn memset(&mut self, value: u8);
}

#[inline]
fn slice_read_at(source: &[u8], offset: usize, destination: &mut [u8]) -> usize {
    if offset > source.len() {
        0
    } else {
        let len = core::cmp::min(destination.len(), source.len() - offset);
        destination[0..len].copy_from_slice(&source[offset..][..len]);
        len
    }
}

#[inline]
fn slice_write_at(destination: &mut [u8], offset: usize, source: &[u8]) -> usize {
    if offset > destination.len() {
        0
    } else {
        let len = core::cmp::min(source.len(), destination.len() - offset);
        destination[offset..offset + len].copy_from_slice(&source[0..len]);
        len
    }
}

#[inline]
fn slice_memset(destination: &mut [u8], value: u8) {
    for b in destination.iter_mut() {
        *b = value;
    }
}

/// Blanket implementation for any `AsRef<[u8]>` type.
///
/// Marked `#[inline]` so cross-crate callers can inline the copy.
impl<T: AsRef<[u8]> + ?Sized> ByteSliceExt for T {
    #[inline]
    fn read_at<D: AsMut<[u8]> + ?Sized>(&self, offset: usize, destination: &mut D) -> usize {
        slice_read_at(self.as_ref(), offset, destination.as_mut())
    }
}

/// Blanket implementation for any `AsMut<[u8]>` type.
///
/// Marked `#[inline]` so cross-crate callers can inline the write and fill.
impl<T: AsMut<[u8]> + ?Sized> ByteSliceMutExt for T {
    #[inline]
    fn write_at<S: AsRef<[u8]> + ?Sized>(&mut self, offset: usize, src: &S) -> usize {
        slice_write_at(self.as_mut(), offset, src.as_ref())
    }

    #[inline]
    fn memset(&mut self, value: u8) {
        slice_memset(self.as_mut(), value)
    }
}
