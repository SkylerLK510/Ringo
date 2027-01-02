//! Image attachments live outside projects. Their markers survive queues, retries and /restart.
use crate::Adapter;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const PREFIX: &str = "[image:";
const MAX_BYTES: u64 = 20 * 1024 * 1024;
const MAX_IMAGES: usize = 8;
/// The most image bytes one Claude message may carry. Claude's stream echoes each message back on stdout
/// (`--replay-user-messages`) as one line, with the images in base64 (4 bytes for every 3), and a stdout line over
/// `framing::MAX_FRAME` fails the turn; 1 MiB stays free for the message's text and JSON. Codex is sent paths.
const MAX_CLAUDE_TOTAL: u64 = (crate::framing::MAX_FRAME as u64 - (1 << 20)) / 4 * 3;
static NEXT: AtomicU64 = AtomicU64::new(0);

pub fn has_images(text: &str) -> bool {
    text.contains(PREFIX)
}

/// `text` without its picture markers, and the pictures they name.
pub fn split(text: &str) -> (String, Vec<PathBuf>) {
    let (mut words, mut paths, mut rest) = (String::new(), Vec::new(), text);
    while let Some((before, tail)) = rest.split_once(PREFIX)
        && let Some((path, after)) = tail.split_once(']')
    {
        words.push_str(before);
        paths.push(PathBuf::from(path));
        rest = after;
    }
    words.push_str(rest);
    (words.trim().to_string(), paths)
}

pub fn marker(path: &Path) -> String {
    format!("{PREFIX}{}]", path.display())
}

fn read(path: &Path) -> Result<(Vec<u8>, &'static str, &'static str), String> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A mistakenly attached pipe must not freeze the shell, and symlinks are never followed.
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    decode(options.open(path).map_err(|e| format!("{}: {e}", path.display()))?)
}

/// The picture in a file that is already open: its bytes, its type by its first ones, and the usual ending.
pub(crate) fn decode(file: fs::File) -> Result<(Vec<u8>, &'static str, &'static str), String> {
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("attach an image file".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("each image must be at most 20 MiB".into());
    }
    let (mime, ext) = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ("image/png", "png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        ("image/jpeg", "jpg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        ("image/gif", "gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        ("image/webp", "webp")
    } else {
        return Err("attach a PNG, JPEG, GIF or WebP image".into());
    };
    Ok((bytes, mime, ext))
}

/// A single path, including paths quoted or escaped by the terminal when a file is dragged into it.
pub fn path(text: &str, cwd: &Path) -> PathBuf {
    let text = text.trim();
    let text = if text.len() >= 2
        && ((text.starts_with('\'') && text.ends_with('\'')) || (text.starts_with('"') && text.ends_with('"')))
    {
        text[1..text.len().saturating_sub(1)].to_string()
    } else {
        let mut chars = text.chars();
        let mut out = String::new();
        while let Some(c) = chars.next() {
            if c == '\\' {
                out.push(chars.next().unwrap_or(c));
            } else {
                out.push(c);
            }
        }
        out
    };
    let expanded = match text.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest),
        None => PathBuf::from(text),
    };
    if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(expanded)
    }
}

/// Copy once, so moving or deleting the original cannot change a queued attachment.
pub fn attach(source: &Path, session: &Path) -> Result<String, String> {
    let (bytes, _, ext) = read(source)?;
    let dir = session.join("images");
    crate::private_dir(&dir)?;
    let path = dir.join(format!(
        "{}-{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        ext
    ));
    if path.to_str().is_none_or(|s| s.contains([']', '\n', '\r'])) {
        return Err("the image storage path cannot contain ], newlines or non-Unicode characters".into());
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).map_err(|e| e.to_string())?;
    file.write_all(&bytes).map_err(|e| e.to_string())?;
    Ok(marker(&path))
}

/// Native provider input, shared by initial messages and messages sent during a running turn.
/// `text` may include Ringo's handoff; only the current owner's message supplies new image blocks.
pub fn content(adapter: Adapter, text: &str, message: &str) -> Result<Value, String> {
    let mut paths = Vec::new();
    let mut rest = message;
    while let Some((_, tail)) = rest.split_once(PREFIX) {
        let (path, tail) = tail
            .split_once(']')
            .ok_or("incomplete image attachment; attach the image again")?;
        if !paths.contains(&path) {
            paths.push(path);
        }
        rest = tail;
    }
    if paths.is_empty() {
        return Ok(match adapter {
            Adapter::Claude => json!(text),
            _ => json!([{"type": "text", "text": text}]),
        });
    }
    if !adapter.capabilities().supports_images {
        return Err("image attachments are supported by @claude and @codex; choose one of them".into());
    }
    if paths.len() > MAX_IMAGES {
        return Err("send at most 8 images in one message".into());
    }
    let mut blocks = vec![json!({"type": "text", "text": text})];
    let mut total = 0u64;
    for path in paths {
        let path = Path::new(path);
        if !path.is_absolute() {
            return Err("image attachment paths must be absolute; use /attach PATH".into());
        }
        let (bytes, mime, _) = read(path)?;
        total += bytes.len() as u64;
        if adapter != Adapter::Codex && total > MAX_CLAUDE_TOTAL {
            return Err(format!(
                "the images in one message to @claude may total at most {} MiB (its stream echoes \
                                them back); send fewer or smaller images",
                MAX_CLAUDE_TOTAL >> 20
            ));
        }
        blocks.push(match adapter {
            Adapter::Codex => json!({"type": "localImage", "path": path}),
            _ => json!({"type": "image", "source": {"type": "base64", "media_type": mime, "data": STANDARD.encode(bytes)}}),
        });
    }
    Ok(json!(blocks))
}

/// Clipboard access is explicit (Ctrl-V or /attach clipboard), never polled in the background.
#[cfg(target_os = "macos")]
pub fn clipboard(session: &Path) -> Result<String, String> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let dir = session.join("images");
    crate::private_dir(&dir)?;
    let temporary = dir.join(format!(
        "clipboard-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let script = r#"on run argv
set target to open for access POSIX file (item 1 of argv) with write permission
try
    set eof target to 0
    write (the clipboard as «class PNGf») to target
    close access target
on error problem
    close access target
    error problem
end try
end run"#;
    let result = (|| {
        {
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            opts.open(&temporary).map_err(|e| e.to_string())?;
        }
        let mut cmd = Command::new("/usr/bin/osascript");
        cmd.args(["-e", script])
            .arg(&temporary)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::agent_env(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                if !status.success() {
                    return Err("no image on the clipboard; copy a screenshot, or use /attach PATH".into());
                }
                return attach(&temporary, session);
            }
            if start.elapsed() > Duration::from_secs(5) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("clipboard access timed out; use /attach PATH".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    })();
    let _ = fs::remove_file(temporary);
    result
}

#[cfg(not(target_os = "macos"))]
pub fn clipboard(session: &Path) -> Result<String, String> {
    clipboard_from_tools(session, clipboard_image_tools())
}

/// Tools that print a PNG of the clipboard, in the order they are tried.
#[cfg(not(target_os = "macos"))]
fn clipboard_image_tools() -> Vec<Vec<String>> {
    #[cfg(windows)]
    {
        vec![powershell_clipboard()]
    }
    #[cfg(not(windows))]
    {
        let mut tools = vec![
            vec!["wl-paste".into(), "--type".into(), "image/png".into()],
            vec![
                "xclip".into(),
                "-selection".into(),
                "clipboard".into(),
                "-t".into(),
                "image/png".into(),
                "-o".into(),
            ],
        ];
        if crate::is_wsl() {
            tools.push(powershell_clipboard());
        }
        tools
    }
}

#[cfg(not(target_os = "macos"))]
fn powershell_clipboard() -> Vec<String> {
    let program = if cfg!(windows) { "powershell" } else { "powershell.exe" };
    vec![
        program.into(),
        "-NoProfile".into(),
        "-Command".into(),
        "Add-Type -AssemblyName System.Windows.Forms; \
         $img = [System.Windows.Forms.Clipboard]::GetImage(); \
         if ($img -eq $null) { exit 1 }; \
         $ms = New-Object System.IO.MemoryStream; \
         $img.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png); \
         $bytes = $ms.ToArray(); \
         [Console]::OpenStandardOutput().Write($bytes, 0, $bytes.Length)"
            .into(),
    ]
}

/// Run the first tool that is there, with the same 5 s and 20 MiB limits as macOS, and keep only a real picture.
#[cfg(any(test, not(target_os = "macos")))]
pub(crate) fn clipboard_from_tools(session: &Path, tools: Vec<Vec<String>>) -> Result<String, String> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    let total = tools.len();
    let mut missing = 0usize;
    for tool in tools {
        let Some((program, args)) = tool.split_first() else {
            continue;
        };
        let mut child = match Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => {
                missing += 1;
                continue;
            }
        };
        let stdout = child.stdout.take();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(pipe) = stdout {
                let mut pipe = pipe.take(MAX_BYTES + 1);
                let _ = pipe.read_to_end(&mut bytes);
            }
            let _ = tx.send(bytes);
        });
        let start = Instant::now();
        let bytes = loop {
            if start.elapsed() > Duration::from_secs(5) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("clipboard access timed out; use /attach PATH".into());
            }
            if let Ok(bytes) = rx.try_recv() {
                break bytes;
            }
            if child.try_wait().map_err(|e| e.to_string())?.is_some() {
                match rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(bytes) => break bytes,
                    Err(_) => break Vec::new(),
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let status = child.wait().map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err("each image must be at most 20 MiB".into());
        }
        if status.success() && !bytes.is_empty() {
            return attach_bytes(&bytes, session);
        }
    }
    if missing == total {
        return Err(missing_clipboard_tool());
    }
    Err("no image on the clipboard; copy a screenshot, or use /attach PATH".into())
}

#[cfg(any(test, not(target_os = "macos")))]
fn missing_clipboard_tool() -> String {
    #[cfg(windows)]
    {
        "clipboard images need PowerShell; use /attach PATH".into()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if crate::is_wsl() {
            "install wl-clipboard, xclip, or use Windows PowerShell; or /attach PATH".into()
        } else {
            "install wl-clipboard (wl-paste) or xclip; or use /attach PATH".into()
        }
    }
    #[cfg(target_os = "macos")]
    {
        "clipboard images are supported on macOS; use /attach PATH here".into()
    }
}

#[cfg(any(test, not(target_os = "macos")))]
fn attach_bytes(bytes: &[u8], session: &Path) -> Result<String, String> {
    let dir = session.join("images");
    crate::private_dir(&dir)?;
    let temporary = dir.join(format!(
        "clipboard-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    {
        use std::io::Write;
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = opts.open(&temporary).map_err(|e| e.to_string())?;
        file.write_all(bytes).map_err(|e| e.to_string())?;
    }
    let result = attach(&temporary, session);
    let _ = fs::remove_file(&temporary);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    // A real one-pixel PNG, with no private screenshot content.
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aOmsAAAAASUVORK5CYII=";

    fn dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ringo-images-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn split_takes_the_pictures_out_of_the_words() {
        let text = format!("What is {} this?", marker(Path::new("/a b/c.png")));
        assert_eq!(split(&text), ("What is  this?".into(), vec!["/a b/c.png".into()]));
        assert_eq!(split("plain [image:"), ("plain [image:".into(), vec![]));
    }

    #[test]
    fn attachment_is_private_and_independent_of_the_original_and_encodes_for_both_providers() {
        let dir = dir();
        let source = dir.join("Screenshot with spaces.png");
        fs::write(&source, STANDARD.decode(PNG).unwrap()).unwrap();
        let session = dir.join("private");
        let marker = attach(&source, &session).unwrap();
        fs::remove_file(source).unwrap();
        let text = format!("What went wrong? {marker}");
        let codex = content(Adapter::Codex, &text, &text).unwrap();
        let copied = Path::new(codex[1]["path"].as_str().unwrap());
        assert!(copied.starts_with(&session));
        assert_eq!(codex[1]["type"], "localImage");
        assert_eq!(STANDARD.encode(fs::read(copied).unwrap()), PNG);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(copied).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(
                fs::metadata(copied.parent().unwrap()).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let claude = content(Adapter::Claude, &text, &text).unwrap();
        assert_eq!(claude[0]["text"], text);
        assert_eq!(
            claude[1],
            json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}})
        );
        let duplicate = format!("{marker} {marker}");
        assert_eq!(
            content(Adapter::Codex, &duplicate, &duplicate)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn images_to_claude_stay_small_enough_for_the_echoed_stream_line() {
        // the echo of a message at the cap, its base64 and 1 MiB of text, still fits one stream frame
        assert!(MAX_CLAUDE_TOTAL.div_ceil(3) * 4 + (1 << 20) <= crate::framing::MAX_FRAME as u64);
        let dir = dir();
        let mut paths = Vec::new();
        for n in 0..2 {
            let path = dir.join(format!("big-{n}.png"));
            let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
            bytes.resize((MAX_CLAUDE_TOTAL / 2 + 1) as usize, 0);
            fs::write(&path, bytes).unwrap();
            paths.push(marker(&path));
        }
        let message = paths.join(" ");
        assert!(
            content(Adapter::Claude, "look", &message)
                .unwrap_err()
                .contains("@claude may total at most 11 MiB")
        );
        assert!(
            content(Adapter::Codex, "look", &message).is_ok(),
            "codex is sent paths, never the bytes"
        );
        assert!(
            content(Adapter::Claude, "look", &paths[0]).is_ok(),
            "one of them alone fits"
        );
    }

    #[test]
    fn invalid_missing_large_and_unsupported_attachments_fail_clearly() {
        let dir = dir();
        let source = dir.join("fake.png");
        fs::write(&source, b"these are not image bytes").unwrap();
        assert!(attach(&source, &dir).unwrap_err().contains("PNG"));
        assert!(attach(&dir, &dir).is_err());
        assert!(attach(&dir.join("missing.png"), &dir).is_err());
        #[cfg(unix)]
        {
            let fifo = dir.join("pipe.png");
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&fifo)
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(attach(&fifo, &dir).unwrap_err().contains("image file"));
        }
        let large = fs::File::create(&source).unwrap();
        large.set_len(MAX_BYTES + 1).unwrap();
        assert!(attach(&source, &dir).unwrap_err().contains("20 MiB"));
        assert!(
            content(Adapter::Codex, "[image:broken", "[image:broken")
                .unwrap_err()
                .contains("incomplete")
        );
        assert!(
            content(Adapter::Codex, "[image:relative.png]", "[image:relative.png]")
                .unwrap_err()
                .contains("absolute")
        );
        assert!(
            content(Adapter::Agy, "[image:/unused]", "[image:/unused]")
                .unwrap_err()
                .contains("@claude")
        );
        let many: String = (0..9).map(|n| format!("[image:/image{n}.png] ")).collect();
        assert!(content(Adapter::Codex, &many, &many).unwrap_err().contains("at most 8"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dragged_quoted_escaped_and_relative_paths_keep_spaces_and_unicode() {
        let cwd = Path::new("/project");
        for text in [
            "'/tmp/Screen shot 猫.png' ",
            "\"/tmp/Screen shot 猫.png\"",
            "/tmp/Screen\\ shot\\ 猫.png ",
        ] {
            assert_eq!(path(text, cwd), Path::new("/tmp/Screen shot 猫.png"));
        }
        assert_eq!(path("shot.png", cwd), cwd.join("shot.png"));
        assert_eq!(path("'", cwd), cwd.join("'"));
    }

    #[cfg(unix)]
    fn standin(dir: &Path, name: &str, body: &str) -> Vec<String> {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        vec![path.to_string_lossy().into_owned()]
    }

    #[cfg(unix)]
    #[test]
    fn standin_clipboard_tools_work_hang_are_missing_and_reject_non_pictures() {
        let dir = dir();
        let session = dir.join("session");
        fs::create_dir_all(&session).unwrap();
        let png = STANDARD.decode(PNG).unwrap();
        let png_path = dir.join("one.png");
        fs::write(&png_path, &png).unwrap();
        let ok = standin(&dir, "ok-paste", &format!("cat '{}'", png_path.display()));
        let marker = clipboard_from_tools(&session, vec![ok]).unwrap();
        assert!(marker.starts_with("[image:"), "{marker}");

        let hang = standin(&dir, "hang-paste", "sleep 10");
        let start = std::time::Instant::now();
        let err = clipboard_from_tools(&session, vec![hang]).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(start.elapsed() < std::time::Duration::from_secs(8));

        let missing = clipboard_from_tools(&session, vec![vec!["ringo-no-such-paste".into()]]).unwrap_err();
        assert!(
            missing.contains("wl-paste")
                || missing.contains("xclip")
                || missing.contains("PowerShell")
                || missing.contains("macOS"),
            "{missing}"
        );

        let junk = standin(&dir, "junk-paste", "printf 'not a picture'");
        let err = clipboard_from_tools(&session, vec![junk]).unwrap_err();
        assert!(err.contains("PNG") || err.contains("image"), "{err}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn attach_rejects_symlinked_image() {
        let dir = std::env::temp_dir().join(format!("ringo-img-symlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let session = dir.join("session");
        fs::create_dir_all(&session).unwrap();
        let real = dir.join("real.png");
        let link = dir.join("link.png");
        fs::write(&real, STANDARD.decode(PNG).unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(attach(&link, &session).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
