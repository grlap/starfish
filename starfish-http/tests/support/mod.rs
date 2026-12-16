//! Shared bounded-process support for opt-in HTTP interoperability tests.
//!
//! Timeout cleanup terminates the complete child tree on Unix and Windows.
//! After a normal direct-child exit, Windows also closes its Job Object and
//! terminates remaining descendants, while Unix leaves them to their owner
//! because the reaped leader's numeric process-group ID can be reused.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
#[cfg(windows)]
use std::os::windows::process::CommandExt as WindowsCommandExt;
#[cfg(windows)]
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
#[cfg(windows)]
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
#[cfg(windows)]
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{
    OpenThread, ResumeThread, CREATE_SUSPENDED, THREAD_SUSPEND_RESUME,
};

pub(crate) enum CommandOutcome {
    Exited(Output),
    TimedOut(Output),
}

static NEXT_CAPTURE_ID: AtomicU64 = AtomicU64::new(0);

struct OutputCapture {
    path: PathBuf,
    writer: Option<File>,
}

impl OutputCapture {
    fn new(stream_name: &str) -> io::Result<Self> {
        loop {
            let id = NEXT_CAPTURE_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "starfish-h3-command-{}-{id}-{stream_name}.log",
                std::process::id()
            ));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(writer) => {
                    return Ok(Self {
                        path,
                        writer: Some(writer),
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    fn stdio(&self) -> io::Result<Stdio> {
        self.writer
            .as_ref()
            .ok_or_else(|| io::Error::other("output capture is closed"))?
            .try_clone()
            .map(Stdio::from)
    }

    fn read(&self) -> io::Result<Vec<u8>> {
        fs::read(&self.path)
    }

    fn close_writer(&mut self) {
        drop(self.writer.take());
    }
}

/// A long-running child with file-backed diagnostics and tree-aware teardown.
pub(crate) struct BackgroundCommand {
    tree: Option<CommandTree>,
    stdout: OutputCapture,
    stderr: OutputCapture,
}

impl BackgroundCommand {
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        let mut stdout = OutputCapture::new("stdout")?;
        let mut stderr = OutputCapture::new("stderr")?;
        command.stdout(stdout.stdio()?).stderr(stderr.stdio()?);
        let tree = CommandTree::spawn(command)?;
        stdout.close_writer();
        stderr.close_writer();
        Ok(Self {
            tree: Some(tree),
            stdout,
            stderr,
        })
    }

    // This shared source module is compiled independently into each integration
    // test crate; only the quiche lane uses the long-running-child methods.
    #[allow(dead_code)]
    pub(crate) fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        self.tree
            .as_mut()
            .ok_or_else(|| io::Error::other("background command already consumed"))?
            .child
            .try_wait()
    }

    #[allow(dead_code)]
    pub(crate) fn stdout(&self) -> io::Result<Vec<u8>> {
        self.stdout.read()
    }

    #[allow(dead_code)]
    pub(crate) fn stderr(&self) -> io::Result<Vec<u8>> {
        self.stderr.read()
    }

    #[allow(dead_code)]
    pub(crate) fn terminate_with_output(mut self) -> io::Result<Output> {
        let mut tree = self
            .tree
            .take()
            .ok_or_else(|| io::Error::other("background command already consumed"))?;
        let (returned_tree, child_status) = try_wait_or_cleanup(tree)?;
        tree = returned_tree;
        let status = if let Some(status) = child_status {
            status
        } else {
            match tree.terminate() {
                Ok(TerminationRequest::Sent) => {
                    let (returned_tree, status) = wait_or_cleanup(tree)?;
                    tree = returned_tree;
                    status
                }
                Ok(TerminationRequest::ProcessGroupGone) => {
                    let (returned_tree, status, _) = finish_timeout_after_missing_group(tree)?;
                    tree = returned_tree;
                    status
                }
                Err(error) => {
                    let _ = kill_direct_or_reap_in_background(tree);
                    return Err(error);
                }
            }
        };
        drop(tree);
        Ok(Output {
            status,
            stdout: self.stdout.read()?,
            stderr: self.stderr.read()?,
        })
    }
}

impl Drop for BackgroundCommand {
    fn drop(&mut self) {
        let Some(mut tree) = self.tree.take() else {
            return;
        };
        if tree.child.try_wait().ok().flatten().is_none() {
            let termination = tree.terminate();
            let _ = finish_background_drop(tree, termination);
        }
    }
}

impl Drop for OutputCapture {
    fn drop(&mut self) {
        drop(self.writer.take());
        match fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            #[cfg(windows)]
            Err(_) => remove_capture_file_after_handles_close(self.path.clone()),
            #[cfg(not(windows))]
            Err(_) => {}
        }
    }
}

#[cfg(windows)]
fn remove_capture_file_after_handles_close(path: PathBuf) {
    // A detached reaper can outlive the command wrapper after a process-tree
    // termination error. Windows refuses to unlink the capture while that
    // process still owns the inherited handle, so retry asynchronously rather
    // than leaking the file or blocking the test's timeout path.
    thread::spawn(move || {
        const RETRIES: usize = 120;
        const RETRY_DELAY: Duration = Duration::from_millis(500);

        for _ in 0..RETRIES {
            match fs::remove_file(&path) {
                Ok(()) => return,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return,
                Err(_) => thread::sleep(RETRY_DELAY),
            }
        }

        eprintln!(
            "starfish-http: abandoned external-command capture after cleanup retries: {}",
            path.display()
        );
    });
}

enum TerminationRequest {
    Sent,
    ProcessGroupGone,
}

struct CommandTree {
    child: Child,
    #[cfg(windows)]
    job: OwnedHandle,
}

impl CommandTree {
    fn spawn(command: &mut Command) -> io::Result<Self> {
        #[cfg(unix)]
        command.process_group(0);

        #[cfg(windows)]
        {
            command.creation_flags(CREATE_SUSPENDED);
        }

        #[cfg(windows)]
        let job = create_kill_on_close_job()?;

        let child = command.spawn()?;

        #[cfg(windows)]
        {
            // SAFETY: both handles are live and owned by `job` and `child` for
            // the duration of this call. Assignment makes future descendants
            // inherit the job's kill-on-close lifetime boundary.
            if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0
            {
                let error = io::Error::last_os_error();
                let mut child = child;
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }

            if let Err(error) = resume_suspended_process(child.id()) {
                // SAFETY: `job` is live and the child was assigned above. It
                // is still suspended, so terminating the job cannot race any
                // child or descendant execution.
                let _ = unsafe { TerminateJobObject(job.as_raw_handle(), 1) };
                let mut child = child;
                let _ = child.wait();
                return Err(error);
            }
        }

        Ok(Self {
            child,
            #[cfg(windows)]
            job,
        })
    }

    fn terminate(&mut self) -> io::Result<TerminationRequest> {
        #[cfg(unix)]
        {
            let process_group = i32::try_from(self.child.id())
                .map_err(|_| io::Error::other("child process ID does not fit pid_t"))?;
            // SAFETY: `CommandTree::spawn` places the child in a new process
            // group whose ID is the child's PID. The group leader has not been
            // reaped on this path, so the PGID cannot yet be recycled.
            if unsafe { libc::killpg(process_group, libc::SIGKILL) } == 0 {
                return Ok(TerminationRequest::Sent);
            }

            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(TerminationRequest::ProcessGroupGone);
            }
            Err(error)
        }

        #[cfg(windows)]
        {
            // SAFETY: `self.job` is a live Job Object handle created by this
            // helper. Terminating it ends every process assigned to the job.
            if unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) } != 0 {
                return Ok(TerminationRequest::Sent);
            }

            let error = io::Error::last_os_error();
            if self.child.try_wait()?.is_some() {
                Ok(TerminationRequest::ProcessGroupGone)
            } else {
                Err(error)
            }
        }

        #[cfg(not(any(unix, windows)))]
        {
            match self.child.kill() {
                Ok(()) => Ok(TerminationRequest::Sent),
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                    Ok(TerminationRequest::ProcessGroupGone)
                }
                Err(error) => Err(error),
            }
        }
    }
}

fn finish_background_drop(tree: CommandTree, termination: io::Result<TerminationRequest>) -> bool {
    match termination {
        Ok(TerminationRequest::Sent) => {
            // Tree termination was confirmed, so waiting for the direct child
            // only reaps an already-terminating process.
            wait_or_cleanup(tree).is_ok()
        }
        Ok(TerminationRequest::ProcessGroupGone) => {
            finish_timeout_after_missing_group(tree).is_ok()
        }
        Err(_) => kill_direct_or_reap_in_background(tree),
    }
}

fn kill_direct_or_reap_in_background(mut tree: CommandTree) -> bool {
    if tree.child.kill().is_ok() {
        return tree.child.wait().is_ok();
    }

    // A failed direct kill must not turn Drop into an unbounded wait. Keep the
    // process handle (and Windows Job Object) alive on a detached reaper.
    thread::spawn(move || {
        let _ = tree.child.wait();
    });
    false
}

fn finish_try_wait(
    tree: CommandTree,
    result: io::Result<Option<std::process::ExitStatus>>,
) -> io::Result<(CommandTree, Option<std::process::ExitStatus>)> {
    match result {
        Ok(status) => Ok((tree, status)),
        Err(error) => {
            let _ = kill_direct_or_reap_in_background(tree);
            Err(error)
        }
    }
}

fn try_wait_or_cleanup(
    mut tree: CommandTree,
) -> io::Result<(CommandTree, Option<std::process::ExitStatus>)> {
    let result = tree.child.try_wait();
    finish_try_wait(tree, result)
}

fn finish_wait(
    tree: CommandTree,
    result: io::Result<std::process::ExitStatus>,
) -> io::Result<(CommandTree, std::process::ExitStatus)> {
    match result {
        Ok(status) => Ok((tree, status)),
        Err(error) => {
            let _ = kill_direct_or_reap_in_background(tree);
            Err(error)
        }
    }
}

fn wait_or_cleanup(mut tree: CommandTree) -> io::Result<(CommandTree, std::process::ExitStatus)> {
    let result = tree.child.wait();
    finish_wait(tree, result)
}

#[cfg(windows)]
fn create_kill_on_close_job() -> io::Result<OwnedHandle> {
    // SAFETY: null attributes and name request a private Job Object with
    // default security. The returned handle is checked before ownership is
    // transferred to `OwnedHandle`.
    let raw_job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if raw_job.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_job` is a fresh, non-null owned handle returned above.
    let job = unsafe { OwnedHandle::from_raw_handle(raw_job) };

    // SAFETY: the all-zero representation is valid for this Win32 POD
    // structure; fields not selected by `LimitFlags` must remain zero.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let limits_size = u32::try_from(std::mem::size_of_val(&limits))
        .map_err(|_| io::Error::other("Job Object limits size does not fit u32"))?;

    // SAFETY: `job` is live and `limits` points to a correctly sized instance
    // of the information class passed to the kernel.
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            limits_size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }

    Ok(job)
}

#[cfg(windows)]
fn resume_suspended_process(process_id: u32) -> io::Result<()> {
    // SAFETY: this requests a read-only snapshot of the system thread table;
    // the returned handle is checked before ownership is transferred.
    let raw_snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if raw_snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_snapshot` is a fresh valid handle returned above.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw_snapshot) };

    // SAFETY: the all-zero representation is valid for this Win32 POD type;
    // the API requires `dwSize` to identify the caller's structure version.
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = u32::try_from(std::mem::size_of::<THREADENTRY32>())
        .map_err(|_| io::Error::other("thread entry size does not fit u32"))?;

    // SAFETY: `snapshot` is live and `entry` is a writable structure with the
    // required size field initialized.
    if unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) } == 0 {
        return Err(io::Error::last_os_error());
    }

    loop {
        if entry.th32OwnerProcessID == process_id {
            // SAFETY: the thread ID came from the live snapshot. The returned
            // handle is checked before ownership is transferred.
            let raw_thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if raw_thread.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `raw_thread` is a fresh, non-null owned handle.
            let thread = unsafe { OwnedHandle::from_raw_handle(raw_thread) };
            // SAFETY: `thread` grants THREAD_SUSPEND_RESUME and identifies the
            // initial thread of the process created with CREATE_SUSPENDED.
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }

        // SAFETY: `snapshot` and `entry` remain valid for enumeration.
        if unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) } == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("could not find initial thread for suspended process {process_id}"),
            ));
        }
    }
}

fn finish_timeout_after_missing_group(
    tree: CommandTree,
) -> io::Result<(CommandTree, std::process::ExitStatus, bool)> {
    let (mut tree, child_status) = try_wait_or_cleanup(tree)?;
    if let Some(status) = child_status {
        return Ok((tree, status, false));
    }

    // An executable can move itself out of the process group created before
    // exec. Preserve the deadline by falling back to the direct child.
    match tree.child.kill() {
        Ok(()) => match tree.child.wait() {
            Ok(status) => Ok((tree, status, true)),
            Err(error) => {
                thread::spawn(move || {
                    let _ = tree.child.wait();
                });
                Err(error)
            }
        },
        Err(kill_error) => {
            let (tree, child_status) = try_wait_or_cleanup(tree)?;
            if let Some(status) = child_status {
                Ok((tree, status, false))
            } else {
                let _ = kill_direct_or_reap_in_background(tree);
                Err(kill_error)
            }
        }
    }
}

pub(crate) fn output_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> io::Result<CommandOutcome> {
    let mut process = BackgroundCommand::spawn(command)?;
    let mut tree = process
        .tree
        .take()
        .expect("newly spawned background command owns its command tree");
    let deadline = Instant::now() + timeout;

    let (status, timed_out) = loop {
        let (returned_tree, child_status) = try_wait_or_cleanup(tree)?;
        tree = returned_tree;
        if let Some(status) = child_status {
            // `try_wait` reaps the group leader. Do not signal its former PGID:
            // that numeric ID can now be reused by an unrelated process group.
            break (status, false);
        }
        if Instant::now() >= deadline {
            match tree.terminate() {
                Ok(TerminationRequest::Sent) => {
                    let (returned_tree, status) = wait_or_cleanup(tree)?;
                    tree = returned_tree;
                    break (status, true);
                }
                Ok(TerminationRequest::ProcessGroupGone) => {
                    let (returned_tree, status, timed_out) =
                        finish_timeout_after_missing_group(tree)?;
                    tree = returned_tree;
                    break (status, timed_out);
                }
                Err(group_kill_error) => {
                    let (returned_tree, child_status) = try_wait_or_cleanup(tree)?;
                    tree = returned_tree;
                    if let Some(status) = child_status {
                        break (status, false);
                    }

                    // Best-effort direct cleanup keeps the child from becoming
                    // a zombie even when group termination itself failed.
                    let _ = kill_direct_or_reap_in_background(tree);
                    return Err(group_kill_error);
                }
            }
        }
        thread::sleep(Duration::from_millis(10));
    };

    // On Windows, closing the kill-on-close Job Object terminates any
    // descendants that outlived the direct child before capture-file cleanup.
    drop(tree);

    let output = Output {
        status,
        stdout: process.stdout.read()?,
        stderr: process.stderr.read()?,
    };
    if timed_out {
        Ok(CommandOutcome::TimedOut(output))
    } else {
        Ok(CommandOutcome::Exited(output))
    }
}

pub(crate) fn command_available(command: &Path, timeout: Duration) -> bool {
    // Absence skips an opt-in lane, but a located executable that hangs is a
    // broken test environment and must fail with its captured diagnostics.
    match output_with_timeout(Command::new(command).arg("--help"), timeout) {
        Ok(CommandOutcome::Exited(_)) => true,
        Ok(CommandOutcome::TimedOut(output)) => panic!(
            "timed out probing {:?}.\nstdout:\n{}\nstderr:\n{}",
            command,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => panic!("failed to probe {:?}: {error}", command),
    }
}

#[cfg(all(test, unix))]
#[allow(dead_code)]
pub(crate) fn assert_background_drop_termination_error_falls_back_without_blocking() {
    let mut command = Command::new("sh");
    command.args(["-c", "exec sleep 10"]);
    let tree = CommandTree::spawn(&mut command).unwrap();
    let started = Instant::now();

    let synchronously_reaped = finish_background_drop(
        tree,
        Err(io::Error::other("injected tree termination failure")),
    );

    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(synchronously_reaped);
}

#[cfg(all(test, unix))]
#[allow(dead_code)]
pub(crate) fn assert_try_wait_error_cleans_up_without_blocking() {
    let mut command = Command::new("sh");
    command.args(["-c", "exec sleep 10"]);
    let tree = CommandTree::spawn(&mut command).unwrap();
    let child_pid = i32::try_from(tree.child.id()).unwrap();
    let started = Instant::now();

    let error = match finish_try_wait(tree, Err(io::Error::other("injected try_wait failure"))) {
        Ok(_) => panic!("the injected try_wait failure must propagate"),
        Err(error) => error,
    };

    assert_eq!(error.kind(), io::ErrorKind::Other);
    assert!(started.elapsed() < Duration::from_secs(5));
    // SAFETY: this only probes the exact child PID after the cleanup helper
    // synchronously killed and reaped it; no pointer or buffer is involved.
    let probe = unsafe { libc::kill(child_pid, 0) };
    let probe_error = io::Error::last_os_error();
    assert_eq!(probe, -1);
    assert_eq!(probe_error.raw_os_error(), Some(libc::ESRCH));
}

#[cfg(all(test, unix))]
#[allow(dead_code)]
pub(crate) fn assert_wait_error_cleans_up_without_blocking() {
    let mut command = Command::new("sh");
    command.args(["-c", "exec sleep 10"]);
    let tree = CommandTree::spawn(&mut command).unwrap();
    let child_pid = i32::try_from(tree.child.id()).unwrap();
    let started = Instant::now();

    let error = match finish_wait(tree, Err(io::Error::other("injected wait failure"))) {
        Ok(_) => panic!("the injected wait failure must propagate"),
        Err(error) => error,
    };

    assert_eq!(error.kind(), io::ErrorKind::Other);
    assert!(started.elapsed() < Duration::from_secs(5));
    // SAFETY: this only probes the exact child PID after the cleanup helper
    // synchronously killed and reaped it; no pointer or buffer is involved.
    let probe = unsafe { libc::kill(child_pid, 0) };
    let probe_error = io::Error::last_os_error();
    assert_eq!(probe, -1);
    assert_eq!(probe_error.raw_os_error(), Some(libc::ESRCH));
}
