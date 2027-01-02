//! Commands that work in a child process: how they end, and that no child is left.
//!
//! Alone in its file, because one test makes its process the one that orphans are
//! handed to, and all of them wait for children.

#![cfg(unix)]

mod common;

use std::sync::Mutex;

static CHILDREN: Mutex<()> = Mutex::new(());

#[test]
fn the_end_of_the_child_is_the_end_of_the_command() {
    let _alone = CHILDREN.lock();
    assert_eq!(hive_memory::released::run(|| 0), 0);
    assert_eq!(hive_memory::released::run(|| 5), 5);
    let panicked = hive_memory::released::run(|| panic!("a fault, wanted by this test"));
    assert_eq!(panicked, 101);
    // SAFETY: ends the child that this runs in.
    let killed = hive_memory::released::run(|| unsafe {
        libc::kill(libc::getpid(), libc::SIGKILL);
        0
    });
    assert_eq!(killed, 128 + 9);
}

/// A thread that a dead mount holds keeps the child, and with it the child's end
/// of the pipe. Here a process of its own holds that end.
#[test]
fn a_child_that_cannot_end_holds_nobody_up() {
    use std::io::{self, Read};
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    let _alone = CHILDREN.lock();
    let (mut until, test) = io::pipe().expect("pipe");
    let started = Instant::now();
    let status = hive_memory::released::run(move || {
        // SAFETY: the new process only closes, reads, and ends.
        unsafe {
            if libc::fork() == 0 {
                libc::close(test.as_raw_fd());
                // Ends with the test, and in any case after a minute.
                libc::alarm(60);
                let _ = until.read(&mut [0]);
                libc::_exit(0);
            }
        }
        3
    });
    let taken = started.elapsed();
    assert_eq!(status, 3);
    assert!(taken < Duration::from_secs(20), "{taken:?}");
    // Nobody waited for the child, and the other tests here count children.
    // SAFETY: no pointers.
    while unsafe { libc::waitpid(-1, std::ptr::null_mut(), 0) } > 0 {}
}

#[test]
#[cfg(any(target_os = "linux", target_os = "android"))]
fn a_command_collects_the_child_that_it_worked_in() {
    use std::fs;
    use std::process::Stdio;

    let _alone = CHILDREN.lock();
    // SAFETY: plain system call without pointers.
    let adopted = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) };
    assert_eq!(adopted, 0);
    let dir = tempfile::tempdir().expect("scratch folder");
    let root = dir.path().join("personal");
    let config = dir.path().join("config.toml");
    let folder = |name: &str| dir.path().join(name).display().to_string();
    fs::write(
        &config,
        format!(
            "default_store = \"personal\"\ndata_dir = \"{}\"\nstate_dir = \"{}\"\n\
             cache_dir = \"{}\"\n[stores.personal]\nroot = \"{}\"\n",
            folder("data"),
            folder("state"),
            folder("cache"),
            root.display()
        ),
    )
    .expect("write config");
    let hm = |args: &[&str]| {
        let status = common::hermetic_hm_process()
            .arg("--config")
            .arg(&config)
            .args(args)
            .stdout(Stdio::null())
            .status()
            .expect("run hm");
        assert!(status.success(), "{args:?}: {status}");
    };
    let root = root.to_str().expect("utf8 root");
    hm(&["stores", "init", "personal", "--root", root]);
    for _ in 0..20 {
        hm(&["doctor", "--quick"]);
        // SAFETY: no pointers; only asks whether this process has any child.
        let left = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(left, -1, "a child was left behind");
    }
}
