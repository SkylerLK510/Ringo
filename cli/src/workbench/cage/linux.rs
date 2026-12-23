//! The arguments for `bwrap`, which builds the file system a command sees a mount at a time: a later one lies over the
//! earlier, so the order here is that of `Sight`, where the last rule decides.

use super::*;
use std::collections::{BTreeSet, VecDeque};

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

/// `.env` files of the projects beside this one, as far as a short look finds them: those near the top come first.
fn env_files(near: &Path, root: &Path) -> Vec<PathBuf> {
    const DEEPEST: usize = 4;
    const MOST: usize = 20_000;
    let (mut out, mut seen, mut todo) = (Vec::new(), 0, VecDeque::from([(near.to_path_buf(), 0)]));
    while let Some((dir, depth)) = todo.pop_front() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            seen += 1;
            let (path, name) = (entry.path(), entry.file_name().to_string_lossy().into_owned());
            match entry.file_type() {
                Ok(t) if t.is_dir() => {
                    let skipped = path == root || matches!(name.as_str(), "node_modules" | ".git" | "target" | ".venv");
                    if depth < DEEPEST && seen < MOST && !skipped {
                        todo.push_back((path, depth + 1));
                    }
                }
                Ok(t) if t.is_file() && crate::workbench::sight::is_env(&name) => out.push(path),
                _ => {}
            }
        }
    }
    out
}

pub fn arguments(root: &Path, private: &Path, access: &Access) -> Vec<String> {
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
            match path.exists() {
                true => m.bind("--bind", path),
                // a tool that makes its cache here has one for as long as the command runs
                false if path.parent().is_some_and(Path::exists) => m.put(&["--tmpfs", &path.to_string_lossy()]),
                false => {}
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
    for (i, (path, open)) in sight.rules().iter().enumerate() {
        if i == sight.wide {
            open_to_write(&mut m, &later);
        }
        let seen = visible(&sight.rules()[..i], path);
        match open {
            true if writable.contains(path) => m.bind("--bind", path),
            // the folder worked in may lie in one that is written
            true if path.exists() && (!seen || path == root) => m.bind("--ro-bind", path),
            false if seen => m.cover(path),
            _ => {}
        }
        if *open && Some(path) == sight.near.as_ref() {
            env_files(path, root).iter().for_each(|env| m.cover(env));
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
