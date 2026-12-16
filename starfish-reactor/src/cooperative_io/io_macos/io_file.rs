//! macOS file I/O via kqueue event notifications.
//!
//! Regular files use one cursor syscall after parking. Waiting for a read
//! event at EOF can block until the file grows. Other descriptors still
//! use readiness notifications.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;

use kqueue_sys::EventFlag;
use kqueue_sys::FilterFlag;
use kqueue_sys::kevent;

use crate::cooperative_io::file_open_options::{AsyncOpenOptions, FileOpenOptions};
use crate::cooperative_io::io_deadlines::WaitDeadlines;
use crate::cooperative_io::io_timeout::IOTimeout;

use super::io_operation::submit_and_wait;

impl AsyncOpenOptions for OpenOptions {
    fn as_async_io(&mut self) -> FileOpenOptions<'_> {
        FileOpenOptions::new(self)
    }
}

/// Registers a File Handle with IOManager.
///
#[inline]
pub(crate) fn prepare_io_with_file(_: &File) -> Result<(), io::Error> {
    // Noop for KQueueIOManger.
    //
    Ok(())
}

/// The kernel owns the cursor. Cache the type of this open file description
/// so that repeated reads and writes need no additional metadata syscall.
pub(crate) struct FilePosition {
    regular: Option<bool>,
}

impl FilePosition {
    pub(crate) fn new() -> Self {
        Self { regular: None }
    }

    fn readiness(
        &mut self,
        file: &File,
        filter: kqueue_sys::EventFilter,
    ) -> io::Result<Option<kevent>> {
        let regular = match self.regular {
            Some(regular) => regular,
            None => *self.regular.insert(file.metadata()?.is_file()),
        };
        Ok((!regular).then(|| {
            kevent::new(
                file.as_raw_fd() as usize,
                filter,
                EventFlag::EV_ADD | EventFlag::EV_ENABLE | EventFlag::EV_CLEAR,
                FilterFlag::empty(),
            )
        }))
    }
}

pub(crate) async fn read_file(
    file: &mut File,
    position: &mut FilePosition,
    buf: &mut [u8],
    timeout: &Option<IOTimeout>,
) -> io::Result<usize> {
    let readiness = position.readiness(file, kqueue_sys::EventFilter::EVFILT_READ)?;
    submit_and_wait(readiness, WaitDeadlines::resolve(timeout), || {
        file.read(buf)
    })
    .await
}

pub(crate) async fn write_file(
    file: &mut File,
    position: &mut FilePosition,
    buf: &[u8],
    timeout: &Option<IOTimeout>,
) -> io::Result<usize> {
    let readiness = position.readiness(file, kqueue_sys::EventFilter::EVFILT_WRITE)?;
    submit_and_wait(readiness, WaitDeadlines::resolve(timeout), || {
        file.write(buf)
    })
    .await
}
