//! Reading PDF files: the text of each page, and pages as pictures. On a Mac the system does it, elsewhere poppler's
//! tools where they are installed. The reader runs in Ringo's sandbox: a PDF is somebody else's data.

use super::{cage, exec};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MOST_BYTES: u64 = 200 << 20;
/// The longer side of a page's picture, in points: small print stays readable, and it costs about 1,300 tokens.
const PICTURE: u32 = 1100;

pub struct Page {
    pub n: usize,
    pub text: String,
}

pub struct Pdf {
    pub pages: usize,
    /// The pages asked for.
    pub read: Vec<Page>,
}

/// A private copy of a PDF, which is what the readers are given.
pub struct Copy(PathBuf);

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const SCRIPT: &str = r#"
ObjC.import('PDFKit'); ObjC.import('AppKit');
function run(a) {
  const d = $.PDFDocument.alloc.initWithURL($.NSURL.fileURLWithPath(a[0]));
  if (d.isNil()) return JSON.stringify({why: 'it is not a PDF that can be read'});
  if (d.isLocked) return JSON.stringify({why: 'it is locked with a password'});
  const n = Number(d.pageCount), out = [];
  for (let i = Number(a[1]); i <= Math.min(n, Number(a[2])); i++) {
    const p = d.pageAtIndex(i - 1), size = Number(a[3]);
    if (size) {
      const picture = p.thumbnailOfSizeForBox($.NSMakeSize(size, size), 0);
      if (picture.isNil()) return JSON.stringify({why: 'page ' + i + ' could not be rendered'});
      const tiff = picture.TIFFRepresentation;
      if (tiff.isNil()) return JSON.stringify({why: 'page ' + i + ' gave no image data'});
      const rep = $.NSBitmapImageRep.imageRepWithData(tiff);
      if (rep.isNil()) return JSON.stringify({why: 'page ' + i + ' could not be decoded'});
      const png = rep.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $());
      if (png.isNil()) return JSON.stringify({why: 'page ' + i + ' could not be encoded as PNG'});
      if (!png.writeToFileAtomically(a[4] + '/' + i + '.png', false)) {
        return JSON.stringify({why: 'page ' + i + ' picture could not be written'});
      }
    } else {
      const s = p.string;
      out.push({n: i, text: s.isNil() ? '' : ObjC.unwrap(s)});
    }
  }
  return JSON.stringify({pages: n, read: out});
}"#;

/// Runs a program on the copy, and returns what it printed.
fn output(copy: &Copy, program: &str, args: &[&str]) -> Result<String, String> {
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let command = [program]
        .iter()
        .chain(args)
        .map(|a| quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    let wrap = match cage::available() {
        true => cage::wrap(
            &copy.0,
            Path::new("/nonexistent"),
            &cage::Access {
                edit: true,
                ..Default::default()
            },
        ),
        false => Vec::new(),
    };
    let ran = exec::run(
        &format!("{command} 2>/dev/null"),
        &copy.0,
        Duration::from_secs(60),
        &wrap,
    )
    .map_err(|e| format!("{program}: {e}"))?;
    match (ran.code, ran.timed_out) {
        (Some(0), _) => Ok(ran.output),
        (_, true) => Err("reading it took more than a minute; ask for fewer pages".into()),
        (Some(127), _) => Err(format!("{program} is not installed; it comes with poppler")),
        _ => Err("it is not a PDF that can be read".into()),
    }
}

impl Copy {
    /// Copies an open PDF under `state`.
    pub fn new(file: std::fs::File, state: &Path) -> Result<Self, String> {
        let dir = state.join(format!("pdf-{}", crate::task::request_id()));
        super::state::private_dir(&dir).map_err(|e| e.to_string())?;
        let copy = Self(dir);
        let mut bytes = Vec::new();
        file.take(MOST_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MOST_BYTES {
            return Err(format!("it is larger than {} MB", MOST_BYTES >> 20));
        }
        std::fs::write(copy.file(), bytes).map_err(|e| e.to_string())?;
        Ok(copy)
    }

    fn file(&self) -> PathBuf {
        self.0.join("a.pdf")
    }

    fn mac(&self, from: usize, to: usize, size: u32) -> Result<serde_json::Value, String> {
        let (file, dir) = (self.file(), self.0.to_string_lossy().into_owned());
        let (from, to, size) = (from.to_string(), to.to_string(), size.to_string());
        let args = [
            "-l",
            "JavaScript",
            "-e",
            SCRIPT,
            &file.to_string_lossy(),
            &from,
            &to,
            &size,
            &dir,
        ]
        .map(String::from);
        let said = output(self, "/usr/bin/osascript", &args.each_ref().map(String::as_str))?;
        let said: serde_json::Value = serde_json::from_str(said.trim()).map_err(|_| "it could not be read")?;
        match said["why"].as_str() {
            Some(why) => Err(why.into()),
            None => Ok(said),
        }
    }

    /// The text of pages `from..=to`, and how many pages there are.
    pub fn text(&self, from: usize, to: usize) -> Result<Pdf, String> {
        if cfg!(target_os = "macos") {
            let said = self.mac(from, to, 0)?;
            let page = |p: &serde_json::Value| {
                Some(Page {
                    n: p["n"].as_u64()? as usize,
                    text: exec::clean(p["text"].as_str()?),
                })
            };
            return Ok(Pdf {
                pages: said["pages"].as_u64().unwrap_or(0) as usize,
                read: said["read"].as_array().into_iter().flatten().filter_map(page).collect(),
            });
        }
        let info = output(self, "pdfinfo", &["a.pdf"])?;
        let pages = info.lines().find_map(|l| l.strip_prefix("Pages:")?.trim().parse().ok());
        let pages: usize = pages.ok_or("it is not a PDF that can be read")?;
        let (a, b) = (from.to_string(), to.min(pages).to_string());
        output(self, "pdftotext", &["-layout", "-f", &a, "-l", &b, "a.pdf", "a.txt"])?;
        let text = std::fs::read_to_string(self.0.join("a.txt")).map_err(|e| e.to_string())?;
        // it ends each page with a form feed
        let read = text.split('\u{c}').zip(from..=to.min(pages));
        let read = read.map(|(text, n)| Page {
            n,
            text: exec::clean(text),
        });
        Ok(Pdf {
            pages,
            read: read.collect(),
        })
    }

    /// One page as a PNG picture.
    pub fn picture(&self, page: usize) -> Result<Vec<u8>, String> {
        if cfg!(target_os = "macos") {
            self.mac(page, page, PICTURE)?;
        } else {
            let (n, size) = (page.to_string(), PICTURE.to_string());
            let args = [
                "-png",
                "-singlefile",
                "-scale-to",
                &size,
                "-f",
                &n,
                "-l",
                &n,
                "a.pdf",
                &n,
            ];
            output(self, "pdftoppm", &args)?;
        }
        std::fs::read(self.0.join(format!("{page}.png"))).map_err(|e| format!("page {page} gave no picture: {e}"))
    }
}
