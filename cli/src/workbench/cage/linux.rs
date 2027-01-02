//! The arguments for `bwrap`, which builds the file system a command sees a mount at a time: a later one lies over the
//! earlier, so the order here is that of `Sight`, where the last rule decides.

use super::*;
use std::collections::BTreeSet;

/// The whole system read-only, a device folder with only what every program needs (its own terminals and none of the
/// owner's), and a process list with only what runs inside: elsewhere the variables of any program can be read.
pub const START: [&str; 8] = [
    "--ro-bind",
    "/",
    "/",
    "--dev",
    "/dev",
    "--unshare-pid",
    "--proc",
    "/proc",
];

struct Mounts {
    out: Vec<String>,
    /// Empty folders laid over closed ones. They end up read-only, or what a command writes there would vanish unsaid.
    covers: BTreeSet<PathBuf>,
}

impl Mounts {
    fn put(&mut self, words: &[&str]) {
        self.out.extend(words.iter().map(|w| w.to_string()));
    }

    fn bind(&mut self, how: &str, path: &Path) {
        self.covers.retain(|cover| !cover.starts_with(path)); // it lies over them now
        let path = path.to_string_lossy();
        self.put(&[how, &path, &path]);
    }

    fn cover(&mut self, path: &Path) {
        let Ok(m) = path.symlink_metadata() else { return };
        let name = path.to_string_lossy();
        if m.is_dir() {
            self.put(&["--tmpfs", &name]);
            self.covers.insert(path.into());
        } else if !m.is_symlink() {
            self.put(&["--ro-bind", "/dev/null", &name]);
        }
    }
}

/// Hide a neighboring directory if we cannot check all its entries for private files.
/// The project and explicit grants are mounted separately after these covers.
fn env_files(near: &Path, root: &Path, mut left: usize) -> Vec<PathBuf> {
    fn scan(dir: &Path, root: &Path, depth: usize, left: &mut usize, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
        let start = out.len();
        let mut children = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if *left == 0 || entry.file_name().to_str().is_none() {
                out.truncate(start);
                out.push(dir.into());
                return Ok(());
            }
            *left -= 1;
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let kind = entry.file_type()?;
            if kind.is_dir() && path != root {
                if depth >= 16 || matches!(&*name, "node_modules" | ".git" | "target" | ".venv") {
                    out.push(path);
                } else {
                    children.push(path);
                }
            } else if kind.is_file() && crate::workbench::sight::is_env(&name) {
                if !out.contains(&path) {
                    out.push(path);
                }
            } else if kind.is_symlink()
                && crate::workbench::sight::is_env(&name)
                && let Some(target) = crate::workbench::tree::real(&path)
                // a link to `/dev/null` blanks the file already, and one to a folder is no file of variables: a cover
                // over either would take it away from every command
                && target.is_file()
                && !target.starts_with(root)
                && !out.contains(&target)
            {
                out.push(target);
            }
        }
        for path in children {
            let start = out.len();
            if *left == 0 || scan(&path, root, depth + 1, left, out).is_err() {
                out.truncate(start);
                out.push(path);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    if scan(near, root, 0, &mut left, &mut out).is_err() {
        return vec![near.into()];
    }
    out
}

pub fn arguments(root: &Path, private: &Path, access: &Access) -> Vec<String> {
    build(root, private, access, &[])
}

/// `own` are folders a whole agent writes in besides: its sign-in and settings, and its job's folder.
fn build(root: &Path, private: &Path, access: &Access, own: &[PathBuf]) -> Vec<String> {
    let mut m = Mounts {
        out: vec!["bwrap".into()],
        covers: BTreeSet::new(),
    };
    m.put(&START);
    // a graphics card or a virtual machine is no way to anything of the owner's; a camera or a microphone is
    for entry in std::fs::read_dir("/dev").into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if matches!(&*name, "dri" | "fuse" | "kfd" | "kvm") || name.starts_with("nvidia") {
            m.bind("--dev-bind-try", &entry.path());
        }
    }
    let gits = git_dirs(root);
    let sight = sight(root, &gits, private, access);
    let writable: Vec<PathBuf> = match access.edit {
        true => {
            let given = access
                .write
                .iter()
                .map(|p| crate::workbench::tree::real(p).unwrap_or(p.clone()));
            std::iter::once(root.to_path_buf())
                .chain(gits.iter().cloned())
                .chain(given)
                .collect()
        }
        false => Vec::new(),
    };
    let visible = |rules: &[(PathBuf, bool)], path: &Path| {
        let last = rules.iter().rev().find(|(rule, _)| path.starts_with(rule));
        last.is_none_or(|(_, open)| *open)
    };
    let open_to_write = |m: &mut Mounts, all: &[PathBuf]| {
        for path in all {
            // Missing cache paths can be files. Bubblewrap cannot make a mount point
            // for them under a read-only parent. Journals can also vanish during setup.
            if path.exists() {
                m.bind("--bind-try", path);
            }
        }
    };
    // Those in a closed folder come once it is closed, or they would be under its cover. The others come before all
    // rules: laid over a closed folder that is in them, they would bring it back.
    let rules = &sight.rules()[..sight.wide];
    let (later, first): (Vec<_>, Vec<_>) = super::writable(access)
        .into_iter()
        .partition(|p| rules.iter().any(|(closed, open)| !open && p.starts_with(closed)));
    open_to_write(&mut m, &first);
    if sight.rules().is_empty() {
        open_to_write(&mut m, &writable); // there is no home folder, so nothing is closed
    }
    let temp_dirs = temporary();
    for (i, (path, open)) in sight.rules().iter().enumerate() {
        if i == sight.wide {
            open_to_write(&mut m, &later);
        }
        let seen = visible(&sight.rules()[..i], path);
        match open {
            true if writable.contains(path) || temp_dirs.contains(path) && path != root => m.bind("--bind", path),
            // the folder worked in may lie in one that is written
            true if path.exists() && (!seen || path == root || m.covers.iter().any(|c| path.starts_with(c))) => {
                m.bind("--ro-bind", path)
            }
            false if seen => m.cover(path),
            _ => {}
        }
        if *open && Some(path) == sight.near.as_ref() {
            env_files(path, root, 20_000)
                .iter()
                .filter(|env| visible(&sight.rules()[..=i], env))
                .for_each(|env| m.cover(env));
        }
    }
    let mut links = sight.links.clone();
    links.retain(|(link, to)| !sight.is_open(link) && sight.is_open(to) && to.exists());
    links.dedup();
    for (link, to) in links {
        m.put(&["--symlink", &to.to_string_lossy(), &link.to_string_lossy()]);
    }
    // in WSL the file that names the DNS server is on a disk of Windows
    if let Some(dns) = crate::workbench::tree::real(Path::new("/etc/resolv.conf"))
        && !sight.is_open(&dns)
        && dns.exists()
    {
        m.bind("--ro-bind", &dns);
    }
    let own: Vec<PathBuf> = own
        .iter()
        .map(|p| crate::workbench::tree::real(p).unwrap_or(p.clone()))
        .filter(|p| p.exists())
        .collect();
    for path in &own {
        m.bind("--bind-try", path);
    }
    // the copy a turn works in may lie in its job's folder: it is no more open than it was, and git's files in it are
    // closed below
    if own.iter().any(|p| root.starts_with(p)) {
        m.bind(if access.edit { "--bind" } else { "--ro-bind" }, root);
    }
    if access.edit {
        let link = root.join(".git");
        if link.is_file() {
            m.bind("--ro-bind", &link);
        }
        let runs = git_runs(&gits);
        // a folder that is a mount cannot be moved
        git_folders(&gits, &runs).into_iter().for_each(|p| m.bind("--bind", p));
        runs.iter().for_each(|p| m.bind("--ro-bind", p));
    }
    // sockets are asked to do things, and these belong to programs that would do them outside
    // SAFETY: it only returns a number.
    let user = unsafe { libc::getuid() };
    let talks = PathBuf::from(format!("/run/user/{user}"));
    for path in ["/run/docker.sock", "/run/podman", "/run/containerd", "/tmp/.X11-unix"] {
        let path = Path::new(path);
        if path.exists() {
            m.cover(path);
        }
    }
    m.cover(&PathBuf::from(format!("/tmp/tmux-{user}")));
    m.cover(&talks);
    // the agent signs with the keys and does not hand them out
    if let Some(agent) = std::env::var_os("SSH_AUTH_SOCK").map(PathBuf::from)
        && agent.starts_with(&talks)
        && agent.exists()
    {
        m.bind("--ro-bind", &agent);
    }
    for path in m.covers.clone() {
        m.put(&["--remount-ro", &path.to_string_lossy()]);
    }
    if !access.net {
        m.put(&["--unshare-net"]);
    }
    m.put(&["--"]);
    m.out
}

/// Kernel-enforced Linux `bwrap` arguments for third-party AI provider binaries (`claude`, `codex`, `grok`, `agy`, ...).
/// Keeps outbound network available for the provider API while isolating `$HOME`, secrets, other providers, and host sockets.
pub fn agent_arguments(root: &Path, private: &Path, access: &Access, provider_rw: &[PathBuf]) -> Vec<String> {
    let provider_access = Access {
        net: true,
        ..access.clone()
    };
    let own: Vec<PathBuf> = provider_rw.iter().cloned().chain([private.to_path_buf()]).collect();
    build(root, private, &provider_access, &own)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agents_own_folders_never_lie_over_what_is_closed_in_its_copy() {
        let job = std::env::temp_dir().join(format!("ringo-agent-mounts-{}", crate::task::request_id()));
        let copy = job.join("wt");
        std::fs::create_dir_all(&copy).unwrap();
        let (job, copy) = (job.canonicalize().unwrap(), copy.canonicalize().unwrap());
        std::fs::write(copy.join(".git"), "gitdir: /nowhere\n").unwrap();
        let mounts = |edit: bool| {
            let access = Access {
                edit,
                ..Default::default()
            };
            agent_arguments(&copy, &job, &access, &[])
        };
        let last = |args: &[String], how: &str, path: &Path| {
            let path = path.to_string_lossy();
            args.windows(3)
                .rposition(|w| w[0] == how && w[1] == path && w[2] == path)
        };
        let args = mounts(true);
        let opened = last(&args, "--bind-try", &job).unwrap();
        assert!(
            last(&args, "--ro-bind", &copy.join(".git")).unwrap() > opened,
            "{args:?}"
        );
        let args = mounts(false);
        assert!(last(&args, "--ro-bind", &copy).unwrap() > last(&args, "--bind-try", &job).unwrap());
        assert_eq!(args.last().unwrap(), "--");
        std::fs::remove_dir_all(job).unwrap();
    }

    #[test]
    fn unfinished_scans_cover_the_unchecked_directory_and_skip_the_project() {
        let near = std::env::temp_dir().join(format!("ringo-scan-{}", crate::task::request_id()));
        let root = near.join("project");
        let other = near.join("neighbor");
        for dir in [&root, &other] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(".env"), "private").unwrap();
            std::fs::write(dir.join("a"), "public").unwrap();
        }
        assert_eq!(env_files(&near, &root, 3), std::slice::from_ref(&other));
        assert_eq!(env_files(&near, &root, 4), [other.join(".env")]);
        std::fs::remove_dir_all(near).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn env_scan_covers_symlinked_env_targets_outside_the_project() {
        let near = std::env::temp_dir().join(format!("ringo-scan-link-{}", crate::task::request_id()));
        let root = near.join("project");
        let other = near.join("neighbor");
        let shared = near.join("shared");
        for dir in [&root, &other, &shared] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let secret = shared.join("dev.conf");
        std::fs::write(&secret, "API_KEY=secret").unwrap();
        let in_project = root.join("local.conf");
        std::fs::write(&in_project, "OK=1").unwrap();
        std::os::unix::fs::symlink(&secret, other.join(".env")).unwrap();
        std::os::unix::fs::symlink(&in_project, other.join(".env.local")).unwrap();
        // neither is a file to hide, and a cover would take the device or the folder from every command
        std::os::unix::fs::symlink("/dev/null", other.join(".env.test")).unwrap();
        std::os::unix::fs::symlink("/", other.join(".env.root")).unwrap();
        std::os::unix::fs::symlink(near.join("gone"), other.join(".env.gone")).unwrap();

        let root_real = crate::workbench::tree::real(&root).unwrap();
        let secret_real = crate::workbench::tree::real(&secret).unwrap();
        let covered = env_files(&near, &root_real, 100);
        assert_eq!(covered, [secret_real]);
        std::fs::remove_dir_all(near).unwrap();
    }
}
