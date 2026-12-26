//! Ringo's pipeline runtime in Rust: review, design, work, task reports and `wait`, ported from the Python modules
//! of the same names (`context.py`, `pipelines.py`, `findings.py`, `backends.py`, `harness.py`, `workflow.py`,
//! `taskreport.py`, and `ringo.py wait`). Each module mirrors its Python original's functions and messages so every
//! model call receives the same bytes; the differential gates (`cli/tests/gate_*.rs`) check that against the Python
//! modules with a replaying backend.

pub mod backends;
pub mod context;
pub mod findings;
pub mod harness;
pub mod pipelines;
pub mod py;
pub mod pyjson;
pub mod taskreport;
pub mod terminal;
pub mod wait;
pub mod workflow;

use std::fmt;

/// What the native runtime's functions fail with on other platforms (the crate still builds there).
pub const NATIVE_ONLY: &str = "the native runtime runs on macOS and Linux; on Windows ringo uses the Python runtime";

/// The Python exception class an error stands for. `name()` is what Python prints as `type(exc).__name__`, which
/// some records include (state.json's error is "<name>: <message>"); `Error::type_name` adds the OSError subclass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exc {
    Value,
    Os,
    Key,
    Index,
    Type,
    Attribute,
    Runtime,
    Recursion,
    Memory,
    Overflow,
    /// `decimal.Overflow`, an ArithmeticError (not a ValueError).
    DecimalOverflow,
    UnicodeDecode,
    UnicodeEncode,
    JsonDecode,
    Syntax,
    Indentation,
    Tab,
    StopIteration,
    /// Not an Exception: only a BaseException handler sees it.
    KeyboardInterrupt,
    Context,
    Judge,
    Call,
    Stopped,
    Timeout,
    Budget,
    Admission,
    NeedVerdicts,
    /// Any other class a Python subprocess reported by name (`Exc::from_name`).
    Other(&'static str),
}

impl Exc {
    const KNOWN: [Exc; 27] = [
        Exc::Value,
        Exc::Os,
        Exc::Key,
        Exc::Index,
        Exc::Type,
        Exc::Attribute,
        Exc::Runtime,
        Exc::Recursion,
        Exc::Memory,
        Exc::Overflow,
        Exc::DecimalOverflow,
        Exc::UnicodeDecode,
        Exc::UnicodeEncode,
        Exc::JsonDecode,
        Exc::Syntax,
        Exc::Indentation,
        Exc::Tab,
        Exc::StopIteration,
        Exc::KeyboardInterrupt,
        Exc::Context,
        Exc::Judge,
        Exc::Call,
        Exc::Stopped,
        Exc::Timeout,
        Exc::Budget,
        Exc::Admission,
        Exc::NeedVerdicts,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Exc::Value => "ValueError",
            Exc::Os => "OSError",
            Exc::Key => "KeyError",
            Exc::Index => "IndexError",
            Exc::Type => "TypeError",
            Exc::Attribute => "AttributeError",
            Exc::Runtime => "RuntimeError",
            Exc::Recursion => "RecursionError",
            Exc::Memory => "MemoryError",
            Exc::Overflow => "OverflowError",
            Exc::DecimalOverflow => "Overflow",
            Exc::UnicodeDecode => "UnicodeDecodeError",
            Exc::UnicodeEncode => "UnicodeEncodeError",
            Exc::JsonDecode => "JSONDecodeError",
            Exc::Syntax => "SyntaxError",
            Exc::Indentation => "IndentationError",
            Exc::Tab => "TabError",
            Exc::StopIteration => "StopIteration",
            Exc::KeyboardInterrupt => "KeyboardInterrupt",
            Exc::Context => "ContextError",
            Exc::Judge => "JudgeError",
            Exc::Call => "CallError",
            Exc::Stopped => "Stopped",
            Exc::Timeout => "TimeoutExpired",
            Exc::Budget => "BudgetExceeded",
            Exc::Admission => "AdmissionRefused",
            Exc::NeedVerdicts => "NeedVerdicts",
            Exc::Other(name) => name,
        }
    }

    /// The class it directly derives from, where that is a class `Exc` names.
    fn parent(self) -> Option<Exc> {
        Some(match self {
            Exc::Context | Exc::UnicodeDecode | Exc::UnicodeEncode | Exc::JsonDecode => Exc::Value,
            Exc::Recursion => Exc::Runtime,
            Exc::Indentation => Exc::Syntax,
            Exc::Tab => Exc::Indentation,
            Exc::Call => Exc::Judge,
            Exc::Stopped => Exc::Timeout,
            Exc::Admission => Exc::Budget,
            _ => return None,
        })
    }

    /// Python's `except base` also catches subclasses: ContextError, the Unicode errors and JSONDecodeError are
    /// ValueErrors, RecursionError a RuntimeError, TabError an IndentationError a SyntaxError, CallError a
    /// JudgeError, AdmissionRefused a BudgetExceeded, Stopped a TimeoutExpired.
    pub fn is(self, base: Exc) -> bool {
        let mut exc = Some(self);
        while let Some(e) = exc {
            if e == base {
                return true;
            }
            exc = e.parent();
        }
        false
    }

    /// The class Python names `name` (an OSError subclass is `Os`: its errno names it again).
    pub fn from_name(name: &str) -> Exc {
        if let Some(exc) = Exc::KNOWN.iter().find(|e| e.name() == name) {
            return *exc;
        }
        if OS_SUBCLASSES.contains(&name) || name == "ConnectionError" {
            return Exc::Os;
        }
        // a class no port raises itself, reported once by a Python subprocess as the run ends
        Exc::Other(Box::leak(name.to_string().into_boxed_str()))
    }
}

const OS_SUBCLASSES: [&str; 14] = [
    "BlockingIOError",
    "ChildProcessError",
    "BrokenPipeError",
    "ConnectionAbortedError",
    "ConnectionRefusedError",
    "ConnectionResetError",
    "FileExistsError",
    "FileNotFoundError",
    "IsADirectoryError",
    "NotADirectoryError",
    "InterruptedError",
    "PermissionError",
    "ProcessLookupError",
    "TimeoutError",
];

/// The OSError subclass Python raises for an errno (`OSError(errno, ...)` picks it), if any.
#[cfg(unix)]
pub fn os_subclass(errno: i32) -> Option<&'static str> {
    use libc::*;
    let i = match errno {
        EAGAIN | EALREADY | EINPROGRESS => 0,
        e if e == EWOULDBLOCK => 0,
        ECHILD => 1,
        EPIPE | ESHUTDOWN => 2,
        ECONNABORTED => 3,
        ECONNREFUSED => 4,
        ECONNRESET => 5,
        EEXIST => 6,
        ENOENT => 7,
        EISDIR => 8,
        ENOTDIR => 9,
        EINTR => 10,
        EACCES | EPERM => 11,
        ESRCH => 12,
        ETIMEDOUT => 13,
        _ => return None,
    };
    Some(OS_SUBCLASSES[i])
}

#[cfg(not(unix))]
pub fn os_subclass(_errno: i32) -> Option<&'static str> {
    None
}

#[derive(Clone, Debug, PartialEq)]
pub struct Error {
    pub exc: Exc,
    pub msg: String,
    /// Structured payload some exceptions carry in Python (e.g. CallError's attempt record), as JSON.
    pub data: Option<serde_json::Value>,
}

impl Error {
    pub fn new(exc: Exc, msg: impl Into<String>) -> Error {
        Error {
            exc,
            msg: msg.into(),
            data: None,
        }
    }
    pub fn value(msg: impl Into<String>) -> Error {
        Error::new(Exc::Value, msg)
    }
    pub fn os(msg: impl Into<String>) -> Error {
        Error::new(Exc::Os, msg)
    }
    /// An OSError from an io::Error, with Python's text (`py::os_error`) and so its errno.
    pub fn io(e: &std::io::Error, filename: Option<&str>) -> Error {
        Error::os(py::os_error(e, filename))
    }
    pub fn with_data(mut self, data: serde_json::Value) -> Error {
        self.data = Some(data);
        self
    }
    pub fn is(&self, base: Exc) -> bool {
        self.exc.is(base)
    }

    /// `type(exc).__name__`, as records and messages print it: an OSError is named by the errno its text shows,
    /// as Python names the subclass it raises (FileNotFoundError, PermissionError, ...).
    pub fn type_name(&self) -> &'static str {
        if self.exc == Exc::Os
            && let Some(name) = self
                .msg
                .strip_prefix("[Errno ")
                .and_then(|m| m.split(']').next()?.parse().ok())
                .and_then(os_subclass)
        {
            return name;
        }
        self.exc.name()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error::io(&e, None)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// How `ringo review|design|work` runs, decided before any model call (the release gate).
#[derive(Debug)]
pub enum Selection {
    /// This binary runs the pipeline; the value is the implementation identity its records carry.
    Native(serde_json::Value),
    /// Python's `ringo.py` must run it: an active release decides which code runs, and verifying and approving a
    /// release stays in one place (releases.py), which then runs either its Python modules or its bundled binary.
    Python,
}

/// The release gate for the native runtime. RINGO_PINNED (set by releases.py when it runs a native release's
/// bundled binary) is honoured only when this program is that bundle's binary. Without it, any release state
/// that exists hands the run to Python; with none, this binary runs as checkout code, as ringo.py would run its
/// own checkout. On platforms other than macOS and Linux the Python runtime always runs.
fn sha256_file(path: &std::path::Path) -> Result<String> {
    use sha2::Digest;
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut reader = std::io::BufReader::with_capacity(64 * 1024, file);
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn select(home: &std::path::Path) -> Result<Selection> {
    if !cfg!(unix) {
        return Ok(Selection::Python);
    }
    let exe = std::env::current_exe().and_then(|p| p.canonicalize())?;
    if let Some(pinned) = std::env::var_os("RINGO_PINNED") {
        let binary_sha256 = sha256_file(&exe)?;
        let mut meta = pyjson::loads(&pinned.to_string_lossy())?;
        verify_pinned(&meta, &exe, &binary_sha256)?;
        let map = meta
            .as_object_mut()
            .ok_or_else(|| Error::value("RINGO_PINNED is not an object"))?;
        map.insert("binary_sha256".into(), binary_sha256.into());
        return Ok(Selection::Native(meta));
    }
    // releases.state_root(): the same refusals, so a bad RINGO_RELEASE_HOME fails here as it fails in Python.
    let root = crate::state_root();
    if root.is_symlink() {
        return Err(Error::value("release state cannot be a symlink"));
    }
    let resolved = py::realpath(&root)?;
    let here = py::realpath(home)?;
    if resolved == here || resolved.starts_with(&here) {
        return Err(Error::value("release state must be outside the source repository"));
    }
    let active = resolved.join("active.json");
    if active.exists() || active.is_symlink() {
        return Ok(Selection::Python);
    }
    let binary_sha256 = sha256_file(&exe)?;
    let mut files = serde_json::Map::new();
    for (dir, ext) in [("prompts", "md"), ("plans", "json")] {
        let mut names: Vec<_> = std::fs::read_dir(home.join(dir))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == ext) && p.is_file())
            .collect();
        names.sort();
        for path in names {
            let name = format!("{dir}/{}", path.file_name().unwrap().to_string_lossy());
            files.insert(name, sha256_hex(&std::fs::read(&path)?).into());
        }
    }
    let code = serde_json::json!({"binary": binary_sha256, "files": files});
    Ok(Selection::Native(serde_json::json!({
        "mode": "checkout",
        "id": format!("checkout:native:{}", sha256_hex(canonical(&code).as_bytes())),
        "root": here.to_string_lossy(),
        "quality_claim": null,
        "runtime": "native",
        "binary_sha256": binary_sha256,
    })))
}

/// RINGO_PINNED is honoured only for a release releases.py could have run: the release state's own bundle for that
/// id (no symlinked stand-in), whose release.json hashes to the id and names this exact binary, and, for an active
/// release, the active pointer and its approval record. An environment variable alone authorises nothing.
fn verify_pinned(meta: &serde_json::Value, exe: &std::path::Path, binary_sha256: &str) -> Result<()> {
    let refuse = |why: &str| Error::value(format!("RINGO_PINNED refused: {why}"));
    let text = |k: &str| meta.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let hex64 = |v: &str| v.len() == 64 && v.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let id = text("id");
    if !hex64(id) {
        return Err(refuse("no release id"));
    }
    let state = py::realpath(&crate::state_root())?;
    let bundle = state.join("bundles").join(id);
    let real = bundle
        .canonicalize()
        .map_err(|_| refuse("its release is not staged here"))?;
    // releases.py passes the bundle's resolved path itself; anything else, a symlink to it included, is refused
    if real != bundle || std::path::Path::new(text("root")) != bundle {
        return Err(refuse("its root is not this release state's bundle"));
    }
    if bundle.join("bin/ringo").canonicalize().ok().as_deref() != Some(exe) {
        return Err(refuse("this program is not the release's bundled binary"));
    }
    // A record written by releases.atomic_json is canonical JSON and a newline: its id is the hash of those bytes.
    let record = |path: std::path::PathBuf, want: &str| -> Result<serde_json::Value> {
        let bytes = std::fs::read(&path).map_err(|_| refuse("a release record is missing"))?;
        if path.is_symlink() || sha256_hex(bytes.strip_suffix(b"\n").unwrap_or(&bytes)) != want {
            return Err(refuse("a release record does not match its id"));
        }
        pyjson::loads(&String::from_utf8_lossy(&bytes))
    };
    let manifest = record(bundle.join("release.json"), id)?;
    let native = serde_json::json!({"binary": "bin/ringo", "gate": "native-gate.json"});
    if manifest.get("native") != Some(&native)
        || manifest.pointer("/files/bin~1ringo").and_then(|v| v.as_str()) != Some(binary_sha256)
    {
        return Err(refuse("the release does not pin this binary"));
    }
    match text("mode") {
        "preview" => Ok(()), // `release preview`: an explicit test of a staged bundle, never active
        "release" => {
            let approval = text("approval");
            let pointer = pyjson::loads(&std::fs::read_to_string(state.join("active.json")).unwrap_or_default())
                .map_err(|_| refuse("no active release"))?;
            let active = pointer.get("active").cloned().unwrap_or_default();
            if !hex64(approval) || active != serde_json::json!({"release": id, "approval": approval}) {
                return Err(refuse("it is not the active release"));
            }
            let approved = record(state.join("approvals").join(format!("{approval}.json")), approval)?;
            if approved.get("release").and_then(|v| v.as_str()) != Some(id) {
                return Err(refuse("its approval is for another release"));
            }
            Ok(())
        }
        _ => Err(refuse("unknown mode")),
    }
}

/// latency.canonical(): sorted keys, no spaces, ASCII only.
pub fn canonical(value: &serde_json::Value) -> String {
    pyjson::dumps_with(
        value,
        pyjson::Opts {
            separators: Some((",", ":")),
            sort_keys: true,
            ..Default::default()
        },
    )
}

pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}
