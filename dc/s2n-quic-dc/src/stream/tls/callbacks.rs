// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use std::{ffi::c_void, io, mem::MaybeUninit};
use tokio::io::ReadBuf;

/// The source of the ciphertext s2n-tls reads.
pub trait TlsRead {
    /// This gets no task context, so ensure a wakeup is scheduled before returning `WouldBlock`.
    fn read(&mut self, buf: &mut ReadBuf<'_>) -> io::Result<()>;
}

/// The destination of the ciphertext s2n-tls writes.
pub trait TlsWrite {
    /// This gets no task context, so ensure a wakeup is scheduled before returning `WouldBlock`.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize>;
}

pub(crate) struct CallbackResetGuard<'a> {
    conn: &'a mut s2n_tls::connection::Connection,
    reset_write: bool,
    reset_read: bool,
}

// These setters ensure that we capture the given reference for the duration of
// `CallbackResetGuard`, ensuring it can't get dropped earlier. In the mutable case, it also can't
// be accessed at all.
impl<'a> CallbackResetGuard<'a> {
    fn set_context_mut<T>(self, context: &'a mut T) -> Self {
        // SAFETY: These are reset in Drop, and we ensure that context lives at least that long by
        // capturing it for the same lifetime as connection.
        //
        // This also relies on a module-wide invariant that the T here is the same as used in callbacks
        // set in surrounding code.
        unsafe {
            if self.reset_write {
                self.conn
                    .set_send_context(context as *mut _ as *mut std::ffi::c_void)
                    .expect("infallible");
            }
            if self.reset_read {
                self.conn
                    .set_receive_context(context as *mut _ as *mut std::ffi::c_void)
                    .expect("infallible");
            }
            self
        }
    }
}

impl std::ops::Deref for CallbackResetGuard<'_> {
    type Target = s2n_tls::connection::Connection;

    fn deref(&self) -> &Self::Target {
        self.conn
    }
}

impl std::ops::DerefMut for CallbackResetGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn
    }
}

impl Drop for CallbackResetGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: Resetting the callbacks is effectively infallible in Rust, they are only doing
        // more than a field write if managed send I/O is enabled in s2n-tls (which it never is for
        // s2n-tls Rust bindings). We need to reset them for soundness so our only option is to
        // abort if we got that wrong.
        //
        // If we panicked then the unwind could run destructors invoking the old callbacks, which
        // would potentially reference already freed memory: the context is pointing to the stack.
        unsafe {
            if self.reset_write {
                self.conn
                    .set_send_context(std::ptr::null_mut())
                    .unwrap_or_else(|_| std::process::abort());
                self.conn
                    .set_send_callback(Some(unreachable_send_io_cb))
                    .unwrap_or_else(|_| std::process::abort());
            }
            if self.reset_read {
                self.conn
                    .set_receive_context(std::ptr::null_mut())
                    .unwrap_or_else(|_| std::process::abort());
                self.conn
                    .set_receive_callback(Some(unreachable_recv_io_cb))
                    .unwrap_or_else(|_| std::process::abort());
            }
        }
    }
}

unsafe extern "C" fn unreachable_recv_io_cb(_: *mut core::ffi::c_void, _: *mut u8, _: u32) -> i32 {
    unreachable!(
        "s2n-tls should not call I/O callbacks outside of application controlled send/receive"
    );
}

unsafe extern "C" fn unreachable_send_io_cb(
    _: *mut core::ffi::c_void,
    _: *const u8,
    _: u32,
) -> i32 {
    unreachable!(
        "s2n-tls should not call I/O callbacks outside of application controlled send/receive"
    );
}

impl<'a> CallbackResetGuard<'a> {
    pub(crate) fn read_from<R: TlsRead>(
        conn: &'a mut s2n_tls::connection::Connection,
        reader: &'a mut R,
    ) -> Self {
        let mut guard = CallbackResetGuard {
            conn,
            reset_write: false,
            reset_read: true,
        };
        guard
            .set_receive_callback(Some(read_callback::<R>))
            .expect("infallible");
        guard.set_context_mut(reader)
    }

    pub(crate) fn write_to<W: TlsWrite>(
        conn: &'a mut s2n_tls::connection::Connection,
        writer: &'a mut W,
    ) -> Self {
        let mut guard = CallbackResetGuard {
            conn,
            reset_write: true,
            reset_read: false,
        };
        guard
            .set_send_callback(Some(write_callback::<W>))
            .expect("infallible");
        guard.set_context_mut(writer)
    }

    pub(crate) fn io<T: TlsRead + TlsWrite>(
        conn: &'a mut s2n_tls::connection::Connection,
        io: &'a mut T,
    ) -> Self {
        let mut guard = CallbackResetGuard {
            conn,
            reset_write: true,
            reset_read: true,
        };
        guard
            .set_receive_callback(Some(read_callback::<T>))
            .expect("infallible");
        guard
            .set_send_callback(Some(write_callback::<T>))
            .expect("infallible");
        guard.set_context_mut(io)
    }
}

/// The function should return the number of bytes received, or set errno and return an error code < 0.
unsafe extern "C" fn read_callback<R: TlsRead>(ctx: *mut c_void, buf: *mut u8, len: u32) -> i32 {
    #[expect(
        clippy::unwrap_used,
        reason = "ctx is the non-null context pointer we set on the connection before s2n-tls invokes this callback"
    )]
    // SAFETY: The guard installed a pointer to an `R` that outlives it, and removes it before
    // dropping.
    let reader = unsafe { ctx.cast::<R>().as_mut() }.unwrap();
    // Clamp the length such that we can never fail when converting the written length into an i32
    // for the return type.
    let len = len.min(i32::MAX as u32) as usize;
    // SAFETY: s2n-tls provides `len` writable bytes at `buf`.
    let buf = unsafe { std::slice::from_raw_parts_mut(buf.cast::<MaybeUninit<u8>>(), len) };
    let mut buf = ReadBuf::uninit(buf);
    let result = reader.read(&mut buf).map(|()| buf.filled().len());
    complete(result, len)
}

/// The function should return the number of bytes sent or set errno and return an error code < 0.
unsafe extern "C" fn write_callback<W: TlsWrite>(
    ctx: *mut c_void,
    buf: *const u8,
    len: u32,
) -> i32 {
    #[expect(
        clippy::unwrap_used,
        reason = "ctx is the non-null context pointer we set on the connection before s2n-tls invokes this callback"
    )]
    // SAFETY: See `read_callback`.
    let writer = unsafe { ctx.cast::<W>().as_mut() }.unwrap();
    // Clamp the length such that we can never fail when converting the written length into an i32
    // for the return type.
    let len = len.min(i32::MAX as u32) as usize;
    // SAFETY: s2n-tls provides `len` readable bytes at `buf`.
    let buf = unsafe { std::slice::from_raw_parts(buf, len) };
    match writer.write(buf) {
        // s2n-tls retries a send that wrote nothing, so this would otherwise loop forever.
        Ok(0) if len > 0 => complete(Err(io::ErrorKind::WriteZero.into()), len),
        result => complete(result, len),
    }
}

fn complete(result: io::Result<usize>, len: usize) -> i32 {
    match result {
        // Clamped to `len`, which is at most i32::MAX.
        Ok(n) => n.min(len) as i32,
        Err(e) => {
            let errno = if e.kind() == io::ErrorKind::WouldBlock {
                nix::errno::Errno::EWOULDBLOCK
            } else {
                nix::errno::Errno::try_from(e).unwrap_or(nix::errno::Errno::EIO)
            };
            errno.set();
            -1
        }
    }
}
