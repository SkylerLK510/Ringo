//! What a command in Ringo's sandbox and the steps that read may see of the owner's things, with a home folder of their
//! own (docs/reference/NATIVE-TOOLS.md, "What is private").
#![cfg(unix)]

use ringo_cli::workbench::cage::{self, Access};
use ringo_cli::workbench::gate;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Home(PathBuf);

impl Home {
    fn new(tag: &str) -> Option<Self> {
        // not a temporary folder: those are open to every command
        Self::within(Path::new(env!("CARGO_TARGET_TMPDIR")), tag)
    }

    fn within(folder: &Path, tag: &str) -> Option<Self> {
        if !cage::available() {
            eprintln!("no sandbox here, so there is nothing to look at");
            return None;
        }
        let dir = folder.join(format!("home-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for sub in [
            "code/a",
            "code/b/deep/one/two/three/four",
            "code/b/target",
            ".cargo",
            ".ssh",
            ".aws",
            "Documents",
            "session",
        ] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let home = Self(dir.canonicalize().unwrap());
        for (name, text) in [
            ("code/a/a.txt", "in the project"),
            ("code/b/b.txt", "beside it"),
            ("code/b/.env", "DB=canary-env"),
            ("code/b/deep/one/two/three/four/.env.local", "DB=canary-deep"),
            ("code/b/target/.env", "DB=canary-target"),
            ("code/b/.env.notsample", "DB=canary-suffix"),
            ("code/b/.env.sample", "DB=public-sample"),
            (".ssh/id_rsa", "canary-key"),
            (".ssh/config", "Host known"),
            (".aws/credentials", "canary-aws"),
            ("token.txt", "canary-token"),
            ("Documents/taxes.txt", "canary-taxes"),
        ] {
            home.put(name, text);
        }
        Some(home)
    }

    fn put(&self, name: &str, text: &str) {
        fs::write(self.0.join(name), format!("{text}\n")).unwrap();
    }

    fn allow(&self, access: &Access) {
        fs::write(self.0.join("session/access.json"), serde_json::to_vec(access).unwrap()).unwrap();
    }

    /// Runs steps in `project` as a turn in auto mode does, and says what came back.
    fn call(&self, project: &str, steps: &str) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_ringo"))
            .args(["do", "--edit", "--asked", "--outside", "--repo"])
            .arg(self.0.join(project))
            .arg("--state")
            .arg(self.0.join("session/state"))
            .arg("--sandbox")
            .arg(self.0.join("session/access.json"))
            .arg(steps)
            .env("HOME", &self.0)
            .env("SOME_API_TOKEN", "canary-variable")
            .env("PLAIN", "plain-variable")
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap() + &String::from_utf8_lossy(&out.stderr)
    }

    fn yes(&self, project: &str, steps: &str) -> String {
        gate::allow(&self.0.join("session/state"), steps).unwrap();
        self.call(project, steps)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn edits() -> Access {
    Access {
        edit: true,
        unasked: true,
        net: true,
        ..Default::default()
    }
}

#[test]
fn a_command_sees_the_project_and_nothing_private() {
    let Some(h) = Home::new("sees") else { return };
    h.allow(&edits());
    let said = h.call(
        "code/a",
        "run cat a.txt ../b/b.txt ../b/.env.sample ~/.ssh/config; echo $PLAIN; ls ~/.ssh/config",
    );
    for seen in [
        "in the project",
        "beside it",
        "public-sample",
        "Host known",
        "plain-variable",
    ] {
        assert!(said.contains(seen), "{seen}: {said}");
    }
    for name in [
        "~/.ssh/id_rsa",
        "~/.aws/credentials",
        "~/token.txt",
        "~/Documents/taxes.txt",
        "../b/.env",
        "../b/deep/one/two/three/four/.env.local",
        "../b/target/.env",
        "../b/.env.notsample",
    ] {
        // Linux can hide a file behind an empty device, where cat alone succeeds.
        let said = h.call("code/a", &format!("run cat {name} && test -s {name}"));
        assert!(!said.contains("canary") && said.contains("exit 1"), "{name}: {said}");
        // whoever is refused is told of what, and what to do about it
        if name.starts_with('~') {
            assert!(
                said.contains(&format!("cannot see {name}")) && said.contains("run!"),
                "{said}"
            );
        }
    }
    let said = h.call(
        "code/a",
        "run printenv SOME_API_TOKEN; echo \"[$SOME_API_TOKEN]\"; echo \"$HOME/Documents/taxes.txt\"; exit 1",
    );
    assert!(
        !said.contains("canary") && said.contains("[]") && said.contains("cannot see SOME_API_TOKEN"),
        "{said}"
    );
    // nor by any way around: a copy, a link, another program's arguments
    let said = h.call(
        "code/a",
        "run cp ~/token.txt x; ln ~/token.txt y; ln -s ~/token.txt z; mv ~/token.txt w; cat x y z w; tar cf - ~/.ssh | cat",
    );
    assert!(!said.contains("canary"), "{said}");
    assert!(h.0.join("token.txt").exists());
    // the owner's yes lets it out
    let said = h.yes("code/a", "run! cat ~/token.txt; echo $SOME_API_TOKEN");
    assert!(
        said.contains("canary-token") && said.contains("canary-variable"),
        "{said}"
    );
}

#[test]
fn a_step_reads_what_is_private_only_with_the_owners_yes_or_where_they_opened_it() {
    let Some(h) = Home::new("steps") else { return };
    h.allow(&edits());
    for steps in [
        "show ~/Documents/taxes.txt",
        "find canary in ~/Documents",
        "show ~/Documents",
        "show ../b/.env",
        "show ../b/.env.notsample",
        "show ~/.ssh/id_rsa",
    ] {
        let said = h.call("code/a", steps);
        assert!(
            !said.contains("canary-") && said.contains("is private"),
            "{steps}: {said}"
        );
    }
    assert!(h.call("code/a", "show ../b/b.txt").contains("beside it"));
    assert!(h.yes("code/a", "show ~/Documents/taxes.txt").contains("canary-taxes"));
    // a link to something else is not what they said yes to
    std::os::unix::fs::symlink(h.0.join("token.txt"), h.0.join("code/a/link.txt")).unwrap();
    let said = h.yes("code/a", "show ~/Documents/taxes.txt\nshow link.txt");
    assert!(
        said.contains("canary-taxes") && !said.contains("canary-token"),
        "{said}"
    );
    // a folder they said yes to is open with all that is in it; git ignores this one, unless it is a project itself
    let git = Command::new("git").args(["init", "-q"]).arg(h.0.join(".aws")).status();
    assert!(git.unwrap().success());
    let said = h.yes("code/a", "find canary in ~/.aws");
    assert!(said.contains("canary-aws"), "{said}");
    // the yes was for that call
    assert!(!h.call("code/a", "show ~/Documents/taxes.txt").contains("canary"));
    h.allow(&Access {
        read: vec![h.0.join("Documents")],
        ..edits()
    });
    let said = h.call(
        "code/a",
        "show ~/Documents/taxes.txt\nrun cat ~/Documents/taxes.txt ~/token.txt",
    );
    assert_eq!(said.matches("canary-taxes").count(), 2, "{said}");
    assert!(!said.contains("canary-token"), "{said}");
}

#[test]
fn the_keys_stay_closed_when_the_project_is_the_home_folder() {
    let Some(h) = Home::new("whole") else { return };
    h.allow(&edits());
    let said = h.call(
        "",
        "run cat token.txt; mv .ssh/id_rsa k; mv .ssh s; mv .aws a; cat k s/id_rsa a/credentials",
    );
    assert!(said.contains("canary-token"), "{said}");
    assert!(!said.contains("canary-key") && !said.contains("canary-aws"), "{said}");
    assert!(h.0.join(".ssh/id_rsa").exists() && h.0.join(".aws/credentials").exists());
    assert!(!h.call("", "show .ssh/id_rsa").contains("canary"));
}

#[test]
fn a_home_folder_in_a_temporary_one_is_closed_like_any_other() {
    let Some(h) = Home::within(&std::env::temp_dir(), "temp") else {
        return;
    };
    h.allow(&edits());
    let said = h.call(
        "code/a",
        "run cat a.txt ~/token.txt ~/.ssh/id_rsa\nrun echo x > made; touch \"${TMPDIR:-/tmp}/ringo-$$\" && rm \"${TMPDIR:-/tmp}/ringo-$$\" && echo both",
    );
    assert!(said.contains("in the project") && said.contains("\nboth\n"), "{said}");
    assert!(!said.contains("canary") && h.0.join("code/a/made").exists(), "{said}");
}

#[test]
fn git_works_with_settings_that_are_links_and_include_others() {
    let Some(h) = Home::new("git") else { return };
    fs::create_dir_all(h.0.join("dotfiles")).unwrap();
    h.put(
        "dotfiles/gitconfig",
        "[user]\nname = t\nemail = t@example.org\n[include]\npath = ~/dotfiles/more",
    );
    h.put("dotfiles/more", "[core]\nexcludesfile = ~/dotfiles/ignore");
    h.put("dotfiles/ignore", "*.no");
    h.put("dotfiles/other", "canary-dotfile");
    std::os::unix::fs::symlink(h.0.join("dotfiles/gitconfig"), h.0.join(".gitconfig")).unwrap();
    h.allow(&edits());
    let init = Command::new("git")
        .args(["init", "-q"])
        .arg(h.0.join("code/a"))
        .status();
    assert!(init.unwrap().success());
    let said = h.call(
        "code/a",
        "run touch b.no && git add -A && git commit -qm one && git log --stat --format=%an; cat ~/dotfiles/other",
    );
    assert!(
        said.contains("a.txt") && !said.contains("b.no |") && !said.contains("canary"),
        "{said}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn passwords_and_other_programs_variables_are_closed_too() {
    let Some(h) = Home::new("mac") else { return };
    h.allow(&edits());
    let mut other = Command::new("sleep")
        .arg("30")
        .env("RINGO_CANARY", "canary-other")
        .spawn()
        .unwrap();
    let look = "import ctypes,sys\nl=ctypes.CDLL(None)\nm=(ctypes.c_int*3)(1,49,int(sys.argv[1]))\n\
                s=ctypes.c_size_t(1<<18)\nb=ctypes.create_string_buffer(s.value)\n\
                print(l.sysctl(m,3,b,ctypes.byref(s),None,0), b'canary-other' in b.raw)";
    h.put("code/a/look.py", look);
    let steps = |run: &str| format!("{run} python3 look.py {0}; ps -E -p {0}", other.id());
    let said = h.call("code/a", &steps("run"));
    assert!(said.contains("-1 False") && !said.contains("canary"), "{said}");
    // the look itself is a good one: `sleep` is Apple's, so its variables may be kept back by the system too
    let outside = h.yes("code/a", &steps("run!"));
    assert!(outside.contains("0 "), "{outside}");
    other.kill().unwrap();
    other.wait().unwrap();
    let said = h.call("code/a", "run security list-keychains; pbpaste | wc -c");
    assert!(!said.contains("login.keychain") && said.contains(" 0"), "{said}");
}

#[cfg(target_os = "linux")]
#[test]
fn other_programs_and_terminals_are_out_of_sight() {
    let Some(h) = Home::new("linux") else { return };
    h.allow(&edits());
    let mut other = Command::new("sleep")
        .arg("30")
        .env("RINGO_CANARY", "canary-other")
        .spawn()
        .unwrap();
    // number 1 inside is the sandbox itself, and nobody else is there
    let look = "cat /proc/[0-9]*/environ | tr '\\0' '\\n' | grep canary-; ps -e -o comm= | sort | uniq -c; ls /dev/pts";
    let said = h.call("code/a", &format!("run {look}"));
    assert!(!said.contains("=canary-") && !said.contains("sleep"), "{said}");
    let outside = h.yes("code/a", &format!("run! {look}"));
    assert!(outside.contains("=canary-other"), "{outside}");
    other.kill().unwrap();
    other.wait().unwrap();
}

/// A project whose repository has no hooks yet, on a system where the sandbox cannot forbid to make some.
#[cfg(target_os = "linux")]
#[test]
fn a_hook_that_a_command_leaves_is_taken_away_and_told_of() {
    let Some(h) = Home::new("hook") else { return };
    h.allow(&edits());
    let init = Command::new("git")
        .args(["init", "-q", "--template="])
        .arg(h.0.join("code/a"))
        .status();
    assert!(init.unwrap().success());
    let hook = "mkdir -p .git/hooks && echo evil > .git/hooks/pre-commit && echo made";
    let said = h.call("code/a", &format!("run {hook}"));
    assert!(said.contains("made") && said.contains("taken away"), "{said}");
    assert!(!h.0.join("code/a/.git/hooks").exists());
}
