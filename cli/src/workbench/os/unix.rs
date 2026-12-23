use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: i32) {
    STOP.store(true, SeqCst);
}

extern "C" fn nothing(_: i32) {}

/// A command's keeper ends when it is told to, not because a terminal was closed.
pub fn catch_signals() {
    // SAFETY: the handlers only set an atomic, or nothing. They are handlers rather than `SIG_IGN`, which a command
    // would inherit: ctrl-c would do nothing to it.
    unsafe {
        libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, nothing as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, nothing as *const () as libc::sighandler_t);
    }
}

pub fn was_told_to_stop() -> bool {
    STOP.load(SeqCst)
}

/// Gives a command a session of its own: it is signalled as one, and the owner's terminal, where Ringo runs, is not
/// its to read from or write to.
pub fn command(cmd: &mut Command) {
    // SAFETY: `setsid` is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| match libc::setsid() {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
}

pub fn spawn(cmd: &mut Command) -> io::Result<(Child, Group)> {
    let child = cmd.spawn()?;
    let group = Group(child.id() as i32);
    Ok((child, group))
}

/// Starts a process that goes on when this one ends.
pub fn spawn_apart(cmd: &mut Command) -> io::Result<Child> {
    command(cmd);
    cmd.spawn()
}

/// A command and everything it started, as far as it stayed in the command's session.
pub struct Group(i32);

impl Group {
    fn signal(&self, signal: i32) -> bool {
        // SAFETY: a negative number signals the group that `command` made for this one alone.
        let sent = unsafe { libc::kill(-self.0, signal) } == 0;
        // a shell in a terminal gives each job a group of its own
        let mut others = processes();
        others.retain(|p| {
            // SAFETY: both only ask, and an id of nobody's is answered with -1.
            unsafe { libc::getsid(*p) == self.0 && libc::getpgid(*p) != self.0 }
        });
        for p in &others {
            // SAFETY: as above; these are in the command's session.
            unsafe { libc::kill(*p, signal) };
        }
        sent || !others.is_empty()
    }

    pub fn ask_to_end(&self) {
        self.signal(libc::SIGTERM);
    }

    pub fn interrupt(&self) {
        // SAFETY: as in `signal`.
        unsafe { libc::kill(-self.0, libc::SIGINT) };
    }

    pub fn kill(&self) {
        self.signal(libc::SIGKILL);
    }

    pub fn is_there(&self) -> bool {
        // SAFETY: signal 0 only asks.
        let there = unsafe { libc::kill(-self.0, 0) } == 0;
        there || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) || self.signal(0)
    }
}

/// The processes of this machine that can be seen.
#[cfg(target_vendor = "apple")]
fn processes() -> Vec<i32> {
    let mut all = vec![0i32; 16 << 10];
    // SAFETY: the size is that of the buffer; the answer is how many were written.
    let n = unsafe { libc::proc_listallpids(all.as_mut_ptr().cast(), size_of_val(&all[..]) as i32) };
    all.truncate(n.max(0) as usize);
    all.retain(|p| *p > 0);
    all
}

#[cfg(not(target_vendor = "apple"))]
fn processes() -> Vec<i32> {
    let all = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    all.filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()
}

/// Whether anybody is left in the group of the process with this number.
pub fn is_there(pid: u32) -> bool {
    // SAFETY: signal 0 only asks.
    unsafe { libc::killpg(pid as libc::pid_t, 0) == 0 }
}

/// The process a command is not to outlive.
pub struct Owner(u32);

impl Owner {
    pub fn of(pid: u32) -> Self {
        Self(pid)
    }

    pub fn is_gone(&self) -> bool {
        // SAFETY: signal 0 only asks whether the process is there.
        unsafe { libc::kill(self.0 as i32, 0) != 0 }
    }
}

/// A terminal of its own for a command. The program has `inner` and Ringo writes and reads at `outer`.
pub struct Terminal {
    pub outer: File,
    pub inner: Option<OwnedFd>,
}

impl Terminal {
    pub fn open(rows: usize, cols: usize) -> io::Result<Self> {
        let size = libc::winsize {
            ws_row: rows as u16,
            ws_col: cols as u16,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let (mut outer, mut inner) = (-1, -1);
        // SAFETY: the two numbers and the size are written to and read by this call alone; both descriptors are new and
        // owned from here on.
        let (outer, inner) = unsafe {
            let none = std::ptr::null_mut();
            // macOS declares the size as one it may write to, and does not
            let size = (&raw const size).cast_mut();
            if libc::openpty(&mut outer, &mut inner, none, none.cast(), size) != 0 {
                return Err(io::Error::last_os_error());
            }
            for fd in [outer, inner] {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            (File::from_raw_fd(outer), OwnedFd::from_raw_fd(inner))
        };
        Ok(Self {
            outer,
            inner: Some(inner),
        })
    }

    /// Makes this the terminal of a command, for its input and output and for `/dev/tty`. It comes after `command`,
    /// since only a session of its own can have one.
    pub fn give(&self, cmd: &mut Command) -> io::Result<()> {
        let inner = self.inner.as_ref().ok_or(io::ErrorKind::BrokenPipe)?;
        cmd.stdin(inner.try_clone()?)
            .stdout(inner.try_clone()?)
            .stderr(inner.try_clone()?);
        // SAFETY: one system call on the input, which is the terminal by now.
        unsafe {
            cmd.pre_exec(|| match libc::ioctl(0, libc::TIOCSCTTY as _, 0) {
                -1 => Err(io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        Ok(())
    }

    /// Whether what is typed is held back until Enter, by the terminal itself: such a line has a longest length.
    pub fn takes_lines(&self) -> bool {
        self.flags().is_some_and(|now| now & libc::ICANON != 0)
    }

    /// Whether it does not show what is typed. A program that edits a line itself has this too, and shows it.
    pub fn hides(&self) -> bool {
        self.flags().is_some_and(|now| now & libc::ECHO == 0)
    }

    fn flags(&self) -> Option<libc::tcflag_t> {
        // SAFETY: the call fills in the one it is given.
        unsafe {
            let mut now: libc::termios = std::mem::zeroed();
            (libc::tcgetattr(self.outer.as_raw_fd(), &mut now) == 0).then_some(now.c_lflag)
        }
    }
}
