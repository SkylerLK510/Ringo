use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command};

const CREATE_SUSPENDED: u32 = 0x4;
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CTRL_C: u32 = 0;
const CTRL_BREAK: u32 = 1;
const JOB_ACCOUNTING: i32 = 1;
const JOB_LIMITS: i32 = 9;
const KILL_ON_JOB_CLOSE: u32 = 0x2000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const THREAD_SUSPEND_RESUME: u32 = 2;
const SNAP_THREADS: u32 = 4;
const HANDLE_FLAG_INHERIT: u32 = 1;
const WAIT_TIMEOUT: u32 = 258;

#[repr(C)]
#[derive(Default)]
struct BasicLimits {
    process_time: i64,
    job_time: i64,
    flags: u32,
    min_set: usize,
    max_set: usize,
    active: u32,
    affinity: usize,
    priority: u32,
    scheduling: u32,
}

#[repr(C)]
#[derive(Default)]
struct Limits {
    basic: BasicLimits,
    io: [u64; 6],
    process_memory: usize,
    job_memory: usize,
    peak_process: usize,
    peak_job: usize,
}

#[repr(C)]
#[derive(Default)]
struct Accounting {
    times: [i64; 4],
    faults: u32,
    total: u32,
    active: u32,
    terminated: u32,
}

#[repr(C)]
#[derive(Default)]
struct ThreadEntry {
    size: u32,
    usage: u32,
    thread: u32,
    process: u32,
    base_priority: i32,
    delta_priority: i32,
    flags: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    fn CreateJobObjectW(security: *const c_void, name: *const u16) -> *mut c_void;
    fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> *mut c_void;
    fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn OpenThread(access: u32, inherit: i32, id: u32) -> *mut c_void;
    fn QueryInformationJobObject(job: *mut c_void, class: i32, out: *mut c_void, size: u32, got: *mut u32) -> i32;
    fn ResumeThread(thread: *mut c_void) -> u32;
    fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
    fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
    fn SetInformationJobObject(job: *mut c_void, class: i32, info: *const c_void, size: u32) -> i32;
    fn TerminateJobObject(job: *mut c_void, code: u32) -> i32;
    fn Thread32First(snapshot: *mut c_void, entry: *mut ThreadEntry) -> i32;
    fn Thread32Next(snapshot: *mut c_void, entry: *mut ThreadEntry) -> i32;
    fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
}

/// A handle that is closed with its owner, or why there is none.
fn owned(handle: *mut c_void) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle as isize == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the callers pass what a call just gave them, which is nobody else's to close.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn done(answer: i32) -> io::Result<()> {
    match answer {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

unsafe extern "system" fn nothing(_: u32) -> i32 {
    1 // taken care of: only the command ends by it
}

/// Ctrl-c reaches everything in a console. A command's keeper has one of its own, without a window, and stays.
pub fn catch_signals() {
    // SAFETY: the handler does nothing. The first call takes back a "ctrl-c is ignored" that the command would inherit.
    unsafe {
        SetConsoleCtrlHandler(None, 0);
        SetConsoleCtrlHandler(Some(nothing), 1);
    }
}

/// Nobody asks a process to end by a signal here; the `stop` file does it.
pub fn was_told_to_stop() -> bool {
    false
}

/// Every process started here is given all handles marked for it, whatever it needs. This process's own pipes are not
/// for a command that outlives it: whoever reads them would wait for their end.
pub fn keep_own_pipes() {
    let all = [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ];
    for handle in all {
        // SAFETY: it changes one mark on this process's own handle, and fails on one that is none.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
}

pub fn command(_: &mut Command) {}

/// Starts a command in a job, which holds everything it starts. It begins only once it is in there, or what it starts
/// first could be outside.
pub fn spawn(cmd: &mut Command) -> io::Result<(Child, Group)> {
    let group = Group::new()?;
    let mut child = cmd.creation_flags(CREATE_SUSPENDED).spawn()?;
    // SAFETY: both handles are open.
    let held = done(unsafe { AssignProcessToJobObject(group.0.as_raw_handle(), child.as_raw_handle()) });
    if let Err(e) = held.and_then(|()| resume(child.id())) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    Ok((child, group))
}

/// Lets a process that was started suspended begin.
fn resume(pid: u32) -> io::Result<()> {
    // SAFETY: the list is only read, into an entry that says its own size.
    unsafe {
        let list = owned(CreateToolhelp32Snapshot(SNAP_THREADS, 0))?;
        let mut entry = ThreadEntry {
            size: size_of::<ThreadEntry>() as u32,
            ..Default::default()
        };
        let mut more = Thread32First(list.as_raw_handle(), &mut entry);
        while more != 0 {
            if entry.process == pid {
                let thread = owned(OpenThread(THREAD_SUSPEND_RESUME, 0, entry.thread))?;
                return match ResumeThread(thread.as_raw_handle()) {
                    u32::MAX => Err(io::Error::last_os_error()),
                    _ => Ok(()),
                };
            }
            entry.size = size_of::<ThreadEntry>() as u32;
            more = Thread32Next(list.as_raw_handle(), &mut entry);
        }
    }
    Err(io::Error::other("the new process has no thread"))
}

/// Starts a process that goes on when this one ends, and when the job this one is in ends, if that lets it.
pub fn spawn_apart(cmd: &mut Command) -> io::Result<Child> {
    let apart = cmd.creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB).spawn();
    apart.or_else(|_| cmd.creation_flags(CREATE_NO_WINDOW).spawn())
}

/// A command and everything it started. All of it ends when this is dropped, or this process ends.
pub struct Group(OwnedHandle);

impl Group {
    fn new() -> io::Result<Self> {
        let limits = Limits {
            basic: BasicLimits {
                flags: KILL_ON_JOB_CLOSE,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: a job without a name, and limits of the size that is given.
        unsafe {
            let job = owned(CreateJobObjectW(std::ptr::null(), std::ptr::null()))?;
            let size = size_of::<Limits>() as u32;
            let info = (&raw const limits).cast();
            done(SetInformationJobObject(job.as_raw_handle(), JOB_LIMITS, info, size))?;
            Ok(Self(job))
        }
    }

    pub fn ask_to_end(&self) {
        // SAFETY: it reaches the programs in this process's console, which has only the command and this one.
        unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK, 0) };
    }

    pub fn interrupt(&self) {
        // SAFETY: as above.
        unsafe { GenerateConsoleCtrlEvent(CTRL_C, 0) };
    }

    pub fn kill(&self) {
        // SAFETY: the job is open.
        unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) };
    }

    pub fn is_there(&self) -> bool {
        let mut now = Accounting::default();
        let (size, out) = (size_of::<Accounting>() as u32, (&raw mut now).cast());
        // SAFETY: the answer has the size that is given.
        let said = unsafe {
            QueryInformationJobObject(self.0.as_raw_handle(), JOB_ACCOUNTING, out, size, std::ptr::null_mut())
        };
        said == 0 || now.active > 0
    }
}

/// Whether the process with this number is there.
pub fn is_there(pid: u32) -> bool {
    !Owner::of(pid).is_gone()
}

/// The process a command is not to outlive. Its number may be another's once it is gone, but not while this is held.
pub struct Owner(Option<OwnedHandle>);

impl Owner {
    pub fn of(pid: u32) -> Self {
        // SAFETY: it only opens the process to wait for it.
        Self(owned(unsafe { OpenProcess(SYNCHRONIZE, 0, pid) }).ok())
    }

    pub fn is_gone(&self) -> bool {
        match &self.0 {
            // SAFETY: the handle is open, and it is asked without waiting.
            Some(process) => unsafe { WaitForSingleObject(process.as_raw_handle(), 0) != WAIT_TIMEOUT },
            None => true,
        }
    }
}
