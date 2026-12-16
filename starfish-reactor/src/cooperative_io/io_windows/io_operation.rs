//! Submission of overlapped I/O after the reactor has parked the caller.
//!
//! `OVERLAPPED.hEvent` doubles as the completion-packet routing slot: it must
//! be 0 while the overlapped I/O call is issued — Windows captures the field
//! at submission, and a set low bit at that moment would suppress the
//! completion-port notification entirely. The kernel never reads or writes
//! the field after submission, so once the I/O call has returned,
//! `CompletionPortIOManager::register_io_wait` stores the owning
//! `IOOperationFuture`'s address in it for the dequeue path to read back. All
//! post-submission accesses happen on the reactor thread — see the manager's
//! module docs (invariant 1) for the full ordering argument.

use std::{io, ptr};

use windows::Win32::Foundation::{HANDLE, STATUS_PENDING};
use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};

use crate::cooperative_io::io_deadlines::WaitDeadlines;
use crate::cooperative_io::io_operation_future::{IOCallback, IOOperationFuture};
#[cfg(all(test, not(loom)))]
use crate::cooperative_io::io_timeout::IOTimeout;

/// The typed callback and OVERLAPPED live in the pinned submit_and_wait
/// frame. The two managers need only this uniform registration descriptor.
pub(crate) struct IOOperation {
    pub(super) handle: HANDLE,
    pub(super) overlapped: *mut OVERLAPPED,
    pub(super) issue: IOCallback<()>,
}

/// Run the caller's submission callback once, during registration. A callback
/// must return Ok for both immediate success and pending I/O, and Err only if
/// the OS has no references to the operation. The pinned async frame retains
/// the callback and its borrows until completion, including cancellation.
pub(super) async fn submit_and_wait(
    handle: HANDLE,
    mut overlapped: OVERLAPPED,
    deadlines: WaitDeadlines,
    mut issue: impl FnMut(*mut OVERLAPPED) -> io::Result<()>,
) -> io::Result<usize> {
    let overlapped = ptr::addr_of_mut!(overlapped);
    IOCallback::run(
        deadlines,
        || issue(overlapped),
        |issue| IOOperation {
            handle,
            overlapped,
            issue,
        },
    )
    .await
}

impl IOOperationFuture {
    pub(super) fn is_completed(&mut self) -> bool {
        if self.has_result() {
            return true;
        }
        let operation = &self.operation;
        // SAFETY: registration pins OVERLAPPED through completion. Check the
        // same status field as HasOverlappedIoCompleted before querying it.
        let completed = unsafe { (*operation.overlapped).Internal != STATUS_PENDING.0 as usize };
        if completed {
            let mut transferred = 0;
            // SAFETY: the parked task retains the handle and OVERLAPPED.
            let result = unsafe {
                GetOverlappedResult(
                    operation.handle,
                    operation.overlapped,
                    &mut transferred,
                    false,
                )
            };
            self.set_io_result(
                result
                    .map(|_| transferred as usize)
                    .map_err(windows_error_to_io_error),
            );
        }
        completed
    }

    #[cfg(all(test, not(loom)))]
    pub(crate) fn new_for_test(timeout: &Option<IOTimeout>) -> Self {
        // The fixture is never submitted to the OS.
        Self::prepare(
            IOOperation {
                handle: HANDLE::default(),
                overlapped: ptr::null_mut(),
                issue: IOCallback::stub(|_| unreachable!()),
            },
            WaitDeadlines::resolve(timeout),
        )
    }
}

/// Convert a `windows::core::Error` from `GetOverlappedResult` to `io::Error`
/// with the correct `ErrorKind`.
///
/// The `windows` crate stores errors as HRESULTs.  `From<windows::core::Error>
/// for io::Error` passes the raw HRESULT i32 to `io::Error::from_raw_os_error`,
/// but Rust's `ErrorKind` mapping expects Win32 error codes, so the kinds come
/// out wrong (e.g. `ERROR_OPERATION_ABORTED` → `Other` instead of `TimedOut`).
///
/// This function extracts the Win32 code from Facility-Win32 HRESULTs
/// (`0x8007xxxx`) and additionally maps `ERROR_OPERATION_ABORTED` (995) to
/// `ErrorKind::TimedOut`, preserving the raw cancellation code. Both deadline expiry and
/// terminal drain can request cancellation.
pub(super) fn windows_error_to_io_error(err: windows::core::Error) -> io::Error {
    const FACILITY_WIN32: u32 = 0x8007_0000;
    const ERROR_OPERATION_ABORTED: i32 = 995;

    let hresult = err.code().0 as u32;
    let win32_code = if hresult & 0xFFFF_0000 == FACILITY_WIN32 {
        (hresult & 0xFFFF) as i32
    } else {
        return err.into();
    };

    if win32_code == ERROR_OPERATION_ABORTED {
        io::Error::new(
            io::ErrorKind::TimedOut,
            io::Error::from_raw_os_error(win32_code),
        )
    } else {
        io::Error::from_raw_os_error(win32_code)
    }
}
