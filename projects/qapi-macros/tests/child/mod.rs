//! Run-time warnings go to standard error once per process, so a test of
//! them runs its body again in a child process of its own and reads what
//! that child printed.
#![allow(dead_code, reason = "each test binary uses a part of the helpers")]

/// Whether this process is the child that runs a test's body.
pub fn is_child() -> bool {
    std::env::var_os("QAPI_MACROS_TEST_CHILD").is_some()
}

/// Run the test `name` of this binary alone in a child process and return
/// its standard error.
pub fn stderr_of(name: &str) -> String {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture", "--test-threads=1"])
        .env("QAPI_MACROS_TEST_CHILD", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{name} failed in the child: {stderr}");
    stderr
}

/// Run the test `name` of this binary alone in a child process whose
/// standard error is a pipe that nothing reads, and return whether it ran
/// and passed, with what it printed. The body of the test calls
/// [`wait_for_parent`] first, so that the pipe has lost its reader by the
/// time the body writes.
pub fn passes_without_stderr(name: &str) -> (bool, String) {
    use std::process::Stdio;
    let mut child =
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture", "--test-threads=1"])
            .env("QAPI_MACROS_TEST_CHILD", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
    drop(child.stderr.take());
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    let printed = String::from_utf8_lossy(&output.stdout).into_owned();
    // A name that no test has passes as well, having run nothing.
    let ran = printed.contains("test result: ok. 1 passed;");
    (output.status.success() && ran, printed)
}

/// In the child of [`passes_without_stderr`]: wait until the parent has
/// closed its end of standard error, which it does before it closes the
/// child's standard input.
pub fn wait_for_parent() {
    use std::io::Read;
    std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
}
