//! What `ringo` answers on the command line for words and options it does not know.
use std::process::{Command, Stdio};

#[test]
fn unknown_words_and_options_get_ringo_s_own_answer_not_ringo_py_s() {
    let ringo = env!("CARGO_BIN_EXE_ringo");
    for (args, says) in [(&["frobnicate"][..], "unknown command 'frobnicate'.\nRun `ringo --help`"),
                         (&["reveiw"][..], "unknown command 'reveiw'. Did you mean 'review'?"),
                         (&["--frob"][..], "unknown option '--frob'."),
                         (&["--updte"][..], "unknown option '--updte'. Did you mean 'update'?"),
                         (&["--resume"][..], "opens the shell, which needs a terminal"),
                         (&["-r", "extra"][..], "-r takes nothing after it"),
                         (&["--resume", "a", "b"][..], "--resume takes nothing after it")] {
        let out = Command::new(ringo).args(args).env_remove("RINGO_CHILD").stdin(Stdio::null()).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(err.contains(says) && !err.contains("ringo.py"), "{args:?}: {err}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let out = Command::new(ringo).arg(std::ffi::OsStr::from_bytes(b"re\xffview")).env_remove("RINGO_CHILD")
            .stdin(Stdio::null()).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.code() == Some(2) && err.contains("unknown command"), "a word that is not UTF-8: {err}");
    }
    let help = Command::new(ringo).arg("help").env_remove("RINGO_CHILD").output().unwrap();
    assert!(help.status.success() && String::from_utf8_lossy(&help.stdout).contains("Interactive shell:"));
}
