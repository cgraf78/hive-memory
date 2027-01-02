//! Lets a command return although one of its threads cannot.
//!
//! A thread that waits for a dead network mount sits in a system call that
//! nothing can interrupt, and a process does not end before its last thread.
//! Giving up on the mount after some time therefore helps only the one who
//! reads the output: the shell would still wait. So such a command works in a
//! child process, and the process that the caller waits for leaves as soon as
//! the result is known. What is stuck ends by itself when the mount answers.

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

/// How long to wait for a child to end after it gave its result. Without a
/// stuck thread it ends at once.
const LEAVE_WAIT_MS: libc::c_int = 200;

/// Run `work` in a child process and return its exit status, without waiting
/// for threads that it leaves behind.
///
/// Must be called before the process starts a thread: a child has only the
/// thread that made it. Where no child can be had, the work is done here, and a
/// stuck thread then does hold up the end.
pub fn run(work: impl FnOnce() -> u8) -> u8 {
    let (Ok((mut result, decided)), Ok((parent, present))) = (io::pipe(), io::pipe()) else {
        return work();
    };
    // SAFETY: the process has one thread, so the child starts with consistent
    // memory and no lock that another thread holds.
    match unsafe { libc::fork() } {
        -1 => work(),
        0 => {
            drop((result, present));
            end_with(parent);
            // A panic has printed its message; it must not run on into what the
            // parent has left to do.
            let status = panic::catch_unwind(AssertUnwindSafe(work)).unwrap_or(101);
            release(decided, status);
        }
        child => {
            // The child ends when `present` closes, so it stays open until the
            // end of this process.
            drop((decided, parent));
            let mut status = [0];
            match result.read_exact(&mut status) {
                Ok(()) => {
                    // Collect it, because not every system has someone who
                    // collects orphans, for example a container without init.
                    if ended(&result) {
                        let _ = wait(child);
                    }
                    status[0]
                }
                // It was stopped before it came to a result.
                Err(_) => wait(child).unwrap_or(1),
            }
        }
    }
}

/// End this process when nobody holds the other end of `parent` any more: when
/// the process that waits for this one has ended, for example because `timeout`
/// stopped it. What was asked of a command must not go on after its end.
fn end_with(mut parent: io::PipeReader) {
    let watch = move || {
        // Nothing is ever written to it, so this waits for its end.
        while parent
            .read(&mut [0])
            .is_err_and(|err| err.kind() == io::ErrorKind::Interrupted)
        {}
        // SAFETY: ends the process at once, as the signal did to the other one.
        unsafe { libc::_exit(1) }
    };
    // Without a thread to be had, the command's own limits end it.
    let _ = thread::Builder::new().spawn(watch);
}

/// Hand the status over and leave.
fn release(mut decided: io::PipeWriter, status: u8) -> ! {
    let _ = io::stdout().flush();
    // Whoever reads the output waits until nobody can write to it any more, and
    // a stuck thread keeps this process, with all its open files, alive.
    if let Ok(null) = std::fs::File::options()
        .read(true)
        .write(true)
        .open("/dev/null")
    {
        for stream in 0..3 {
            // SAFETY: both are open files of this process.
            unsafe { libc::dup2(null.as_raw_fd(), stream) };
        }
    }
    let _ = decided.write_all(&[status]);
    // SAFETY: ends the process; everything is flushed. The pipe stays open until
    // then: that it closes tells the parent that no thread is stuck.
    unsafe { libc::_exit(i32::from(status)) }
}

/// Whether the child lets go of its end of the pipe soon.
fn ended(result: &io::PipeReader) -> bool {
    let mut pipe = libc::pollfd {
        fd: result.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid entry. An interrupted wait counts as no.
    unsafe { libc::poll(&raw mut pipe, 1, LEAVE_WAIT_MS) == 1 }
}

/// Ask something of a store that may hang, on a thread that may be left behind.
/// Without a thread to be had it is asked here, and then without a limit.
pub fn ask<T: Send + 'static>(question: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
    let (sender, receiver) = mpsc::channel();
    // A thread that cannot be started takes what it was given with it.
    let question = Arc::new(Mutex::new(Some(question)));
    let answer = {
        let question = Arc::clone(&question);
        move || {
            let question = question
                .lock()
                .ok()
                .and_then(|mut question| question.take());
            if let Some(question) = question {
                // The one who asked may have given up.
                let _ = sender.send(question());
            }
        }
    };
    if thread::Builder::new().spawn(answer.clone()).is_err() {
        answer();
    }
    receiver
}

/// Status of a child that ended by itself, in the way a shell gives it.
fn wait(child: libc::pid_t) -> io::Result<u8> {
    let mut status = 0;
    // SAFETY: `status` is valid for the call, and `child` is this process's own.
    while unsafe { libc::waitpid(child, &raw mut status, 0) } == -1 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    let code = if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        libc::WEXITSTATUS(status)
    };
    Ok(u8::try_from(code).unwrap_or(1))
}
