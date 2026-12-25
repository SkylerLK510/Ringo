//! What `ringo` answers on the command line for words and options it does not know.
use std::process::{Command, Stdio};

#[test]
fn unknown_words_and_options_get_ringo_s_own_answer_not_ringo_py_s() {
    let ringo = env!("CARGO_BIN_EXE_ringo");
    for (args, says) in [
        (&["frobnicate"][..], "unknown command 'frobnicate'.\nRun `ringo --help`"),
        (&["reveiw"][..], "unknown command 'reveiw'. Did you mean 'review'?"),
        (&["--frob"][..], "unknown option '--frob'."),
        (&["--updte"][..], "unknown option '--updte'. Did you mean 'update'?"),
        (&["--resume"][..], "opens the shell, which needs a terminal"),
        (&["-r", "extra"][..], "opens the shell, which needs a terminal"),
        (&["--resume", "extra"][..], "opens the shell, which needs a terminal"),
        (
            &["--restart-from", "extra"][..],
            "restart needs a saved session path and a terminal",
        ),
        (&["--resume", "a", "b"][..], "opens the shell, which needs a terminal"),
    ] {
        let out = Command::new(ringo)
            .args(args)
            .env_remove("RINGO_CHILD")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(err.contains(says) && !err.contains("ringo.py"), "{args:?}: {err}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let out = Command::new(ringo)
            .arg(std::ffi::OsStr::from_bytes(b"re\xffview"))
            .env_remove("RINGO_CHILD")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.code() == Some(2) && err.contains("unknown command"),
            "a word that is not UTF-8: {err}"
        );
    }
    let help = Command::new(ringo)
        .arg("help")
        .env_remove("RINGO_CHILD")
        .output()
        .unwrap();
    assert!(help.status.success() && String::from_utf8_lossy(&help.stdout).contains("Interactive shell:"));
}

#[test]
fn setup_help_and_invalid_arguments_do_not_start_the_interview() {
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ringo"))
            .arg("setup")
            .args(args)
            .env_remove("RINGO_CHILD")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let help = run(&["--help"]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("usage: ringo setup"));
    let invalid = run(&["--help", "extra"]);
    assert_eq!(invalid.status.code(), Some(2));
    assert!(invalid.stdout.is_empty());
}

#[cfg(unix)]
#[test]
fn setup_eof_does_not_log_into_a_discovered_agent() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("ringo-setup-eof-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let program = dir.join("claude");
    let called = dir.join("called");
    fs::write(&program, b"#!/bin/sh\ntouch \"$SETUP_CALLED\"\n").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ringo"))
        .arg("setup")
        .env_remove("RINGO_CHILD")
        .env("PATH", format!("{}:/bin:/usr/bin", dir.display()))
        .env("HOME", &dir)
        .env("RINGO_RELEASE_HOME", dir.join("state"))
        .env("SETUP_CALLED", &called)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(!called.exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn tools_help_explains_its_json_protocol() {
    let out = Command::new(env!("CARGO_BIN_EXE_ringo"))
        .args(["tools", "--help"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && help.contains("usage: ringo tools") && help.contains("JSON from stdin"),
        "{out:?}"
    );
}

#[test]
fn child_can_request_exact_help_or_version() {
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ringo"))
            .args(args)
            .env("RINGO_CHILD", "1")
            .env("RINGO_PIPELINE_CHILD", "1")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    for flag in ["--help", "-h", "--version", "-V", "help", "version"] {
        assert!(run(&[flag]).status.success(), "{flag}");
    }
    for args in [["--help", "extra"], ["update", "--help"], ["review", "--help"]] {
        let out = run(&args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("refusing recursive execution"));
    }
}

#[test]
fn standalone_environment_selection_directs_users_to_the_shell() {
    let out = Command::new(env!("CARGO_BIN_EXE_ringo"))
        .args(["env", "use", "remote"])
        .env_remove("RINGO_CHILD")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("/env use NAME"));
}

#[test]
fn update_check_honors_its_scope_and_reports_feed_failure() {
    let dir = std::env::temp_dir().join(ringo_cli::task::request_id());
    std::fs::create_dir_all(&dir).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ringo"))
            .args(["update", "--check"])
            .args(args)
            .env_remove("RINGO_CHILD")
            .env("RINGO_RELEASE_HOME", dir.join("state"))
            .env("RINGO_RELEASE_URL", format!("file://{}", dir.join("missing").display()))
            .env("RINGO_NO_UPDATE_CHECK", "1")
            .output()
            .unwrap()
    };
    let failed = run(&["--ringo-only"]);
    assert_eq!(failed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&failed.stdout).contains("update not checked"));
    assert!(!dir.join("state/engine-versions.json").exists());
    let failed = run(&["--ringo-only", "--json"]);
    assert_eq!(failed.status.code(), Some(1));
    let json: serde_json::Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert!(json["ringo"]["error"].is_string());
    assert!(json["agents"].as_array().unwrap().is_empty());
    let agents = run(&["--agents-only"]);
    assert!(agents.status.success());
    assert!(!String::from_utf8_lossy(&agents.stdout).contains("update not checked"));
    std::fs::remove_dir_all(dir).unwrap();
}
