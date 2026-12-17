//! A --private app that is not there is said before anything else: no brain
//! is reached or started, and nothing claims the app is shared.

#[cfg(windows)]
#[test]
fn a_missing_private_app_fails_before_the_brain_and_the_disclosure() {
    use std::net::TcpListener;
    use std::process::Command;

    let brain = TcpListener::bind("127.0.0.1:0").unwrap();
    brain.set_nonblocking(true).unwrap();
    let url = format!("ws://{}/v1/session", brain.local_addr().unwrap());
    let output = Command::new(env!("CARGO_BIN_EXE_freefall-windows"))
        .args(["--brain", &url, "--text", "hi", "--private", "freefall-no-such-app"])
        .output()
        .unwrap();
    let error = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{error}");
    assert!(
        error.contains(r#"no visible window of an app named "freefall-no-such-app""#),
        "{error}"
    );
    assert!(!error.contains("is sharing"), "{error}");
    assert!(brain.accept().is_err(), "the brain was reached: {error}");
}
