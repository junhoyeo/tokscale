#![cfg(unix)]

fn probe(case: &str) {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/helpers/tui_double_click_probe.py");
    let output = std::process::Command::new("python3")
        .arg("-I")
        .arg(script)
        .arg("--binary")
        .arg(env!("CARGO_BIN_EXE_tokscale"))
        .arg("--case")
        .arg(case)
        .output()
        .expect("start isolated PTY probe");
    assert!(
        output.status.success(),
        "case={case}\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn double_click_opens_model_trend_under_normal_load() {
    probe("normal-double-click");
}

#[test]
fn stalled_input_queue_does_not_turn_slow_clicks_into_double_click() {
    probe("stalled-slow-clicks");
}
