//! Atomic replacement and transactions for small local state files.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

/// Hold an exclusive lock on a stable sibling file. Replacing the data file leaves the lock inode intact.
pub fn lock(path: &Path) -> io::Result<File> {
    fs::create_dir_all(parent(path)?)?;
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    let mut options = private_options();
    // Windows needs a readable or writable handle that does not have append-only access.
    let handle = options.read(true).write(true).create(true).open(name)?;
    handle.lock()?;
    Ok(handle)
}

pub fn replace(path: &Path, contents: &[u8]) -> io::Result<()> {
    let directory = parent(path)?;
    fs::create_dir_all(directory)?;
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".part-{}", crate::task::request_id()));
    let mut file = private_options().write(true).create_new(true).open(&name)?;
    let written = file.write_all(contents).and_then(|()| file.sync_all());
    drop(file);
    let outcome = written.and_then(|()| fs::rename(&name, path));
    if outcome.is_err() {
        let _ = fs::remove_file(&name);
    }
    outcome?;
    #[cfg(unix)]
    File::open(directory)?.sync_all()?;
    Ok(())
}

fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options
}

fn parent(path: &Path) -> io::Result<&Path> {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "state path needs a directory"))
}
