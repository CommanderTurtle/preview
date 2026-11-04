use std::process::Command;

// Only the Windows build needs to mutate the builder with a creation flag.
#[allow(unused_mut)]
fn cli() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_orc-preview"));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command
}

#[test]
fn cli_help_and_errors_remain_pipeable() {
    let help = cli().arg("--help").output().unwrap();
    assert!(help.status.success());
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(text.contains("--single-dir"));
    assert!(text.contains("--gui"));
    let error = cli().arg("--not-a-preview-option").output().unwrap();
    assert!(!error.status.success());
    assert!(String::from_utf8_lossy(&error.stderr).contains("unexpected argument"));
}

#[test]
#[cfg(windows)]
fn powershell_launcher_waits_and_receives_exit_status() {
    use std::os::windows::process::CommandExt;
    let output = Command::new("powershell.exe")
        .creation_flags(0x08000000)
        .args(["-NoProfile", "-NonInteractive", "-Command",
            "& $env:PREVIEW_CLI_TEST_EXE --version; [Console]::WriteLine('CLI_EXIT=' + $LASTEXITCODE)"])
        .env("PREVIEW_CLI_TEST_EXE", env!("CARGO_BIN_EXE_orc-preview"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{:?}", output);
    assert!(text.contains("orc-preview 0.1.0"), "{text}");
    assert!(text.contains("CLI_EXIT=0"), "{text}");
}
