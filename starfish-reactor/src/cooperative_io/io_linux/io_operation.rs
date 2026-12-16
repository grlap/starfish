//! io_uring operation descriptor. The manager stages its entry once the
//! reactor has parked the task, recording any receipt at the ring push.

use io_uring::squeue;

use crate::cooperative_io::io_deadlines::WaitDeadlines;
use crate::cooperative_io::io_operation_future::{
    IOOperationFuture, Submission, SubmissionReceipt,
};
use crate::cooperative_io::io_timeout::IOTimeout;

pub(crate) struct IOOperation {
    pub(super) entry: Option<squeue::Entry>,
    pub(super) receipt: Option<SubmissionReceipt>,
}

impl IOOperationFuture {
    pub(super) fn new(entry: squeue::Entry, timeout: &Option<IOTimeout>) -> Self {
        Self::with_submission(
            entry,
            Submission::Untracked(WaitDeadlines::resolve(timeout)),
        )
    }

    pub(super) fn with_submission(entry: squeue::Entry, submission: Submission) -> Self {
        let (deadlines, receipt) = submission.into_parts();
        Self::prepare(
            IOOperation {
                entry: Some(entry),
                receipt,
            },
            deadlines,
        )
    }

    #[cfg(all(test, not(loom)))]
    pub(crate) fn new_for_test(timeout: &Option<IOTimeout>) -> Self {
        Self::new(io_uring::opcode::Nop::new().build(), timeout)
    }
}
