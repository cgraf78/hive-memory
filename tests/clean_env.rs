//! Test binaries must not see the environment of whoever runs them.
//!
//! `tests/lib/clean-env.sh` starts them with a short list of variables, as
//! cargo's runner for this repository (`.cargo/config.toml`).
#![cfg(unix)]

#[test]
fn this_test_binary_was_started_by_the_runner() {
    // The mark is the process ID, which `exec` keeps.
    assert_eq!(
        std::env::var("TEST_ENV_CLEAN_PID").ok(),
        Some(std::process::id().to_string()),
        "run the tests with `cargo test` from inside the repository, so that \
         .cargo/config.toml starts them through tests/lib/clean-env.sh"
    );
}
