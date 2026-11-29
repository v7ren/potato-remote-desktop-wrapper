//! Sending files and folders between the owner's devices, through each one's agent (`/file/put`). The receiver
//! writes into its "Received files" folder (Settings), never outside it and never over an existing file.
//! Chunks are small enough for the network helper (1 MB per request) and a slow relayed link.
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

pub const CHUNK: usize = 512 << 10;
/// The upload path's request cap (agent and helper): a chunk, base64'd, plus its JSON.
pub const MAX_UPLOAD_BODY: usize = 1 << 20;
const PART: &str = ".solinear-part";

/// Where received files go unless the owner picked a folder: Downloads/Solinear.
pub fn default_inbox() -> PathBuf {
    let home = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_default();
    PathBuf::from(home).join("Downloads").join("Solinear")
}

pub fn inbox(cfg: &crate::store::Cfg) -> PathBuf {
    cfg.get("inbox").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(default_inbox)
}

/// A sender's relative path ("photos/2024/a.jpg") as a path that stays inside the folder: None for absolute
/// paths, "..", drive letters or names Windows can't hold.
pub fn safe_rel(rel: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in rel.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        let bad = part == ".." || part.ends_with(PART) || part.trim_end_matches([' ', '.']).is_empty()
            || part.chars().any(|c| c.is_control() || "<>:\"|?*".contains(c));
        if bad {
            return None;
        }
        out.push(part);
    }
    (out.components().count() > 0 && out.components().all(|c| matches!(c, Component::Normal(_)))).then_some(out)
}

/// `want`, or "name (2).ext", "name (3).ext"... if taken.
fn unique(want: &Path) -> PathBuf {
    if !want.exists() {
        return want.to_path_buf();
    }
    let stem = want.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = want.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2..).map(|n| want.with_file_name(format!("{stem} ({n}){ext}"))).find(|p| !p.exists()).expect("a free name")
}

/// The receiving side: files being written, by transfer id.
#[derive(Default)]
pub struct Receiver {
    open: Mutex<HashMap<String, PathBuf>>, // id -> its .part file
}

impl Receiver {
    /// One chunk. Body: {id, path (relative), offset, data (base64), last: bool}. Ok: {saved?: final path}.
    pub fn put(&self, inbox: &Path, b: &Value) -> Result<Value, String> {
        let id = b["id"].as_str().filter(|s| (8..=64).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric()))
            .ok_or("bad id")?;
        let rel = safe_rel(b["path"].as_str().unwrap_or("")).ok_or("bad file name")?;
        let data = base64::engine::general_purpose::STANDARD.decode(b["data"].as_str().unwrap_or("")).map_err(|_| "bad data")?;
        if data.len() > CHUNK {
            return Err("chunk too big".into());
        }
        let offset = b["offset"].as_u64().ok_or("bad offset")?;
        let mut open = self.open.lock().unwrap();
        let part = match open.get(id) {
            Some(p) => p.clone(),
            None if offset == 0 => {
                let dest = inbox.join(&rel);
                std::fs::create_dir_all(dest.parent().unwrap_or(inbox)).map_err(|e| format!("can't create the folder: {e}"))?;
                let mut name = dest.file_name().unwrap_or_default().to_os_string();
                name.push(format!(".{}{PART}", &id[..8]));
                let p = dest.with_file_name(name);
                std::fs::File::create(&p).map_err(|e| format!("can't write there: {e}"))?;
                open.insert(id.to_string(), p.clone());
                p
            }
            None => return Err("unknown transfer (the receiving Solinear restarted?)".into()),
        };
        let mut f = std::fs::OpenOptions::new().write(true).open(&part).map_err(|e| e.to_string())?;
        let len = f.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
        if len != offset {
            return Err(format!("out of order: have {len}, got {offset}"));
        }
        f.write_all(&data).map_err(|e| format!("can't write: {e}"))?;
        drop(f);
        if b["last"] != true {
            return Ok(json!({"ok": true}));
        }
        open.remove(id);
        let dest = unique(&inbox.join(&rel));
        std::fs::rename(&part, &dest).map_err(|e| format!("can't finish the file: {e}"))?;
        Ok(json!({"ok": true, "saved": dest.to_string_lossy()}))
    }
}

/// Every file under `paths` (folders recursively), with the path it gets on the other side: a folder keeps its
/// own name as the top folder.
pub fn walk(paths: &[String]) -> Vec<(PathBuf, String)> {
    fn add(p: &Path, rel: String, out: &mut Vec<(PathBuf, String)>) {
        if p.is_dir() {
            let Ok(rd) = std::fs::read_dir(p) else { return };
            let mut kids: Vec<_> = rd.flatten().collect();
            kids.sort_by_key(|e| e.file_name());
            for e in kids {
                add(&e.path(), format!("{rel}/{}", e.file_name().to_string_lossy()), out);
            }
        } else if p.is_file() {
            out.push((p.to_path_buf(), rel));
        }
    }
    let mut out = vec![];
    for p in paths {
        let p = Path::new(p);
        if let Some(name) = p.file_name() {
            add(p, name.to_string_lossy().into_owned(), &mut out);
        }
    }
    out
}

/// Send `files` with `post` (an agent POST of /file/put). `progress(done_bytes, total_bytes)`.
/// The very last chunk also carries `from` and the file count, so the receiver can say "Received 3 files from X".
pub fn send(files: &[(PathBuf, String)], from: &str, post: &dyn Fn(Value) -> Result<Value, String>, progress: &dyn Fn(u64, u64)) -> Result<usize, String> {
    let total: u64 = files.iter().filter_map(|(p, _)| p.metadata().ok()).map(|m| m.len()).sum();
    let mut done = 0u64;
    let mut buf = vec![0u8; CHUNK];
    for (i, (path, rel)) in files.iter().enumerate() {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut offset = 0u64;
        loop {
            let mut n = 0;
            while n < CHUNK {
                let r = f.read(&mut buf[n..]).map_err(|e| e.to_string())?;
                if r == 0 {
                    break;
                }
                n += r;
            }
            let last = n < CHUNK;
            let mut body = json!({"id": id, "path": rel, "offset": offset,
                                  "data": base64::engine::general_purpose::STANDARD.encode(&buf[..n]), "last": last});
            if last && i + 1 == files.len() {
                body["from"] = from.into();
                body["batch_done"] = files.len().into();
            }
            post(body).map_err(|e| format!("{rel}: {e}"))?;
            offset += n as u64;
            done += n as u64;
            progress(done, total);
            if last {
                break;
            }
        }
    }
    Ok(files.len())
}

/// The OS's own file or folder picker (no extra library): paths chosen, empty if cancelled.
pub fn pick(folder: bool) -> Vec<String> {
    use std::process::Command;
    let out = if cfg!(windows) {
        let ps = if folder {
            "Add-Type -AssemblyName System.Windows.Forms; $o = New-Object Windows.Forms.Form -Property @{TopMost=$true}; \
             $d = New-Object Windows.Forms.FolderBrowserDialog; $d.Description = 'Send a folder'; \
             if ($d.ShowDialog($o) -eq 'OK') { [Console]::Out.Write($d.SelectedPath) }"
        } else {
            "Add-Type -AssemblyName System.Windows.Forms; $o = New-Object Windows.Forms.Form -Property @{TopMost=$true}; \
             $d = New-Object Windows.Forms.OpenFileDialog; $d.Multiselect = $true; $d.Title = 'Send files'; \
             if ($d.ShowDialog($o) -eq 'OK') { [Console]::Out.Write(($d.FileNames -join \"`n\")) }"
        };
        let mut c = Command::new("powershell");
        c.args(["-NoProfile", "-STA", "-Command", ps]).env("PSModulePath", "");
        crate::store::quiet(&mut c).output()
    } else {
        let js = if folder {
            "var a = Application.currentApplication(); a.includeStandardAdditions = true; \
             try { a.chooseFolder({withPrompt: 'Send a folder'}).toString() } catch (e) { '' }"
        } else {
            "var a = Application.currentApplication(); a.includeStandardAdditions = true; \
             try { a.chooseFile({withPrompt: 'Send files', multipleSelectionsAllowed: true}).map(function (f) { return f.toString(); }).join('\\n') } catch (e) { '' }"
        };
        Command::new("osascript").args(["-l", "JavaScript", "-e", js]).output()
    };
    let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    text.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("solinear-files-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn relative_paths_stay_inside() {
        assert_eq!(safe_rel("photos/2024/a.jpg"), Some(PathBuf::from("photos").join("2024").join("a.jpg")));
        assert_eq!(safe_rel(r"docs\b.txt"), Some(PathBuf::from("docs").join("b.txt")));
        for bad in ["", "..", "a/../../b", "C:/x", "/", "a/b:c", "x.solinear-part", "a/ . /b", "con\u{0}"] {
            assert_eq!(safe_rel(bad), None, "{bad:?}");
        }
        assert_eq!(safe_rel("/etc/passwd"), Some(PathBuf::from("etc").join("passwd"))); // absolute becomes relative
    }

    #[test]
    fn a_folder_goes_across_in_chunks_and_never_overwrites() {
        let (src, inbox) = (tmp(), tmp());
        std::fs::create_dir_all(src.join("album/sub")).unwrap();
        let big: Vec<u8> = (0..(CHUNK * 2 + 123)).map(|i| (i % 251) as u8).collect();
        std::fs::write(src.join("album/sub/big.bin"), &big).unwrap();
        std::fs::write(src.join("album/note.txt"), b"hi").unwrap();
        std::fs::write(src.join("empty.txt"), b"").unwrap();
        let rx = Receiver::default();
        let files = walk(&[src.join("album").to_string_lossy().into_owned(), src.join("empty.txt").to_string_lossy().into_owned()]);
        assert_eq!(files.iter().map(|f| f.1.as_str()).collect::<Vec<_>>(), ["album/note.txt", "album/sub/big.bin", "empty.txt"]);
        let calls = std::cell::Cell::new(0);
        let post = |b: Value| { calls.set(calls.get() + 1); rx.put(&inbox, &b) };
        assert_eq!(send(&files, "me", &post, &|_, _| {}).unwrap(), 3);
        assert_eq!(calls.get(), 1 + 3 + 1); // big.bin: 3 chunks
        assert_eq!(std::fs::read(inbox.join("album/sub/big.bin")).unwrap(), big);
        assert_eq!(std::fs::read(inbox.join("album/note.txt")).unwrap(), b"hi");
        assert!(inbox.join("empty.txt").exists());
        send(&files[..1], "me", &post, &|_, _| {}).unwrap(); // again: kept as a copy
        assert!(inbox.join("album/note (2).txt").exists());
        let leftovers: Vec<_> = walk(&[inbox.to_string_lossy().into_owned()]).into_iter().filter(|f| f.1.ends_with(PART)).collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn receiver_refuses_bad_chunks() {
        let (inbox, rx) = (tmp(), Receiver::default());
        let b64 = |d: &[u8]| base64::engine::general_purpose::STANDARD.encode(d);
        let put = |v: Value| rx.put(&inbox, &v);
        assert!(put(json!({"id": "abc", "path": "a.txt", "offset": 0, "data": b64(b"x")})).is_err()); // short id
        assert!(put(json!({"id": "aaaaaaaa", "path": "../a.txt", "offset": 0, "data": b64(b"x")})).is_err());
        assert!(put(json!({"id": "aaaaaaaa", "path": "a.txt", "offset": 5, "data": b64(b"x")})).is_err()); // never started
        assert!(put(json!({"id": "aaaaaaaa", "path": "a.txt", "offset": 0, "data": b64(b"xy")})).is_ok());
        assert!(put(json!({"id": "aaaaaaaa", "path": "a.txt", "offset": 1, "data": b64(b"z")})).is_err()); // gap/overlap
        assert!(put(json!({"id": "aaaaaaaa", "path": "a.txt", "offset": 2, "data": b64(b"z"), "last": true})).is_ok());
        assert_eq!(std::fs::read(inbox.join("a.txt")).unwrap(), b"xyz");
    }
}
