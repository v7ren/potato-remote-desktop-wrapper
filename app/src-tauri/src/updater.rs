//! Desktop updates from GitHub. CI (Mac) and release-windows.ps1 (Windows) publish every build as a pre-release:
//! "mac-build" / "windows-build", titled "Solinear for Mac|Windows · build N", with the installer (Solinear-mac.zip /
//! Solinear-windows.msi) and its detached ed25519 signature (<name>.sig, base64). The app compares N with its own
//! build number and, on request, downloads, checks the signature against update-key.pub, installs and reopens.
//! Never installs while streaming (commands.rs checks), never downgrades, never trusts an unsigned file.
use crate::store::MAC;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering::SeqCst};
use std::time::Duration;

const REPO: &str = "https://api.github.com/repos/v7ren/potato-remote-desktop-wrapper/releases/tags/";
const TAG: &str = if MAC { "mac-build" } else { "windows-build" };
const ASSET: &str = if MAC { "Solinear-mac.zip" } else { "Solinear-windows.msi" };
/// base64 ed25519 public key; the matching private key signs releases (`solinear sign`) and never enters the repo.
const PUBLIC_KEY: &str = include_str!("../update-key.pub");

/// 0 idle, 1 downloading, 2 installing; and the download's progress, for the update strip.
static STAGE: AtomicU8 = AtomicU8::new(0);
static DONE: AtomicU64 = AtomicU64::new(0);
static TOTAL: AtomicU64 = AtomicU64::new(0);

/// This build's number (CI's run number, release-windows.ps1's N); None for a build without one, which never updates itself.
pub fn current() -> Option<u32> {
    option_env!("SOLINEAR_BUILD").and_then(|n| n.parse().ok())
}

struct Found {
    build: u32,
    url: String,
    sig: String,
    notes: String,
}

/// The release if it is newer than `current` and has `asset` plus `asset`.sig, both on github.com.
fn newer(release: &Value, asset: &str, current: u32) -> Option<Found> {
    let build: u32 = release["name"].as_str()?.rsplit_once("build ")?.1.trim().parse().ok()?;
    let url = |name: &str| {
        let u = release["assets"].as_array()?.iter().find(|a| a["name"] == name)?["browser_download_url"].as_str()?;
        u.starts_with("https://github.com/").then(|| u.to_string())
    };
    let notes = release["body"].as_str().unwrap_or("").trim().chars().take(800).collect();
    (build > current).then_some(())?;
    Some(Found { build, url: url(asset)?, sig: url(&format!("{asset}.sig"))?, notes })
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(timeout)).build().into()
}

fn latest() -> Option<Found> {
    let cur = current()?;
    let mut r = agent(Duration::from_secs(10)).get(&format!("{REPO}{TAG}")).header("Accept", "application/vnd.github+json").call().ok()?;
    newer(&r.body_mut().read_json::<Value>().ok()?, ASSET, cur)
}

/// {"current": n|null, "available": n|null, "notes": text}
pub fn check() -> Value {
    let f = latest();
    json!({"current": current(), "available": f.as_ref().map(|f| f.build), "notes": f.map(|f| f.notes)})
}

/// {"stage": "downloading"|"installing"|null, "done": bytes, "total": bytes}
pub fn progress() -> Value {
    let stage = [None, Some("downloading"), Some("installing")][STAGE.load(SeqCst) as usize % 3];
    json!({"stage": stage, "done": DONE.load(SeqCst), "total": TOTAL.load(SeqCst)})
}

fn b64(s: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD.decode(s.trim()).ok()
}

/// Checks `sig` (base64) over `data` against `key` (a base64 line; blank lines and # comments are skipped).
fn verify(key: &str, data: &[u8], sig: &str) -> Result<(), String> {
    let key = key.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')).unwrap_or("");
    let key = b64(key).and_then(|k| k.try_into().ok()).and_then(|k: [u8; 32]| VerifyingKey::from_bytes(&k).ok()).ok_or("The app's update key is invalid.")?;
    let sig = b64(sig).and_then(|s| s.try_into().ok()).ok_or("The signature is missing or malformed.")?;
    key.verify(data, &Signature::from_bytes(&sig)).map_err(|_| "The signature doesn't match.".to_string())
}

/// `solinear sign <key file> <file>` writes <file>.sig; `solinear sign --new <key file>` makes a key pair:
/// <key file> (the private seed, base64: keep it out of the repo) and <key file>.pub (for update-key.pub).
/// Prints only errors (the release build has no console); the exit code says whether it worked.
pub fn sign_cli(args: &[String]) -> i32 {
    let run = || -> Result<(), String> {
        let io = |e: std::io::Error| e.to_string();
        let enc = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        match args {
            [new, key] if new == "--new" => {
                if Path::new(key).exists() {
                    return Err("key file exists".into());
                }
                let k = SigningKey::from_bytes(&rand::random());
                std::fs::write(key, enc(&k.to_bytes())).map_err(io)?;
                std::fs::write(format!("{key}.pub"), enc(k.verifying_key().as_bytes())).map_err(io)
            }
            [key, file] => {
                let seed = b64(&std::fs::read_to_string(key).map_err(io)?).and_then(|s| s.try_into().ok()).ok_or("bad key file")?;
                let sig = SigningKey::from_bytes(&seed).sign(&std::fs::read(file).map_err(io)?);
                std::fs::write(format!("{file}.sig"), enc(&sig.to_bytes())).map_err(io)
            }
            _ => Err("usage: solinear sign <key file> <file> | --new <key file>".into()),
        }
    };
    match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            2
        }
    }
}

/// The folder for one update's download: Windows keeps it on the app's own drive (the install lands there, and the
/// system drive may be full), the Mac in the user's temp folder.
fn work_dir() -> PathBuf {
    let name = format!("solinear-update-{}", std::process::id());
    let tmp = std::env::temp_dir();
    let drive = |p: &Path| p.components().next().map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase());
    match std::env::current_exe() {
        Ok(exe) if !MAC && drive(&exe) != drive(&tmp) => PathBuf::from(exe.components().next().unwrap().as_os_str()).join("\\").join(name),
        _ => tmp.join(name),
    }
}

fn download(url: &str, to: &Path) -> Result<(), String> {
    let fail = |e: &dyn std::fmt::Display| format!("Download failed: {e}");
    let mut r = agent(Duration::from_secs(900)).get(url).call().map_err(|e| fail(&e))?;
    TOTAL.store(r.body().content_length().unwrap_or(0), SeqCst);
    DONE.store(0, SeqCst);
    let mut src = r.body_mut().with_config().limit(1 << 30).reader();
    let mut f = std::fs::File::create(to).map_err(|e| fail(&e))?;
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = src.read(&mut buf).map_err(|e| fail(&e))?;
        if n == 0 {
            return Ok(());
        }
        f.write_all(&buf[..n]).map_err(|e| fail(&e))?;
        DONE.fetch_add(n as u64, SeqCst);
    }
}

/// Downloads the new build into `dir` and checks its signature; Err if anything is off.
fn fetch(f: &Found, dir: &Path) -> Result<PathBuf, String> {
    let file = dir.join(ASSET);
    download(&f.url, &file)?;
    let sig = agent(Duration::from_secs(30)).get(&f.sig).call().and_then(|mut r| r.body_mut().read_to_string())
        .map_err(|e| format!("Couldn't get the signature: {e}"))?;
    verify(PUBLIC_KEY, &std::fs::read(&file).map_err(|e| e.to_string())?, &sig).map_err(|e| format!("Not installed. {e}"))?;
    Ok(file)
}

/// Downloads and verifies the newer build, calls `before` (it may refuse: the caller's never-mid-stream check, and
/// stopping the streaming server), then starts the installer, which waits for this process to quit. The caller quits
/// right after. The download is deleted when it fails, and by the installer script when it is done.
pub fn install(before: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    if STAGE.swap(1, SeqCst) != 0 {
        return Err("Already updating.".into());
    }
    let dir = work_dir();
    let r = (|| {
        let f = latest().ok_or("No newer version.")?;
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let file = fetch(&f, &dir)?;
        before()?;
        STAGE.store(2, SeqCst);
        if MAC { start_mac(&file, &dir) } else { start_windows(&file, &dir) }
    })();
    if r.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
        STAGE.store(0, SeqCst);
    }
    r
}

/// msiexec upgrades the installed Solinear in place (same upgrade code), then Solinear is started again: the MSI
/// itself doesn't reopen it. One hidden PowerShell waits for this process to quit first (msiexec would otherwise find
/// its files in use), then removes the download. If msiexec fails or the user declines the prompt, the old app reopens.
fn start_windows(msi: &Path, dir: &Path) -> Result<(), String> {
    let script = "$p = Get-Process -Id $env:SOLINEAR_PID -ErrorAction SilentlyContinue; if ($p) { [void]$p.WaitForExit(60000) }; \
        Start-Process msiexec -ArgumentList '/i', ('\"' + $env:SOLINEAR_MSI + '\"'), '/passive', '/norestart' -Wait; \
        Remove-Item -Recurse -Force $env:SOLINEAR_DIR -ErrorAction SilentlyContinue; Start-Process $env:SOLINEAR_EXE";
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    crate::store::quiet(std::process::Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", script]))
        .env("SOLINEAR_PID", std::process::id().to_string()).env("SOLINEAR_MSI", msi).env("SOLINEAR_DIR", dir).env("SOLINEAR_EXE", exe)
        .spawn().map(drop).map_err(|e| e.to_string())
}

/// Solinear.app around the running binary (Contents/MacOS/solinear).
fn this_app() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let app = exe.parent()?.parent()?.parent()?.to_path_buf();
    (app.extension()? == "app").then_some(app)
}

fn start_mac(zip: &Path, dir: &Path) -> Result<(), String> {
    let old = this_app().ok_or("Solinear isn't running from an app bundle.")?;
    let ok = std::process::Command::new("ditto").args(["-x", "-k"]).arg(zip).arg(dir).status().is_ok_and(|s| s.success());
    let new = dir.join("Solinear.app");
    if !ok || !new.join("Contents/MacOS").exists() {
        return Err("The download isn't a Solinear app.".into());
    }
    swap_later(&new, &old, dir)
}

fn swap_later(new: &Path, old: &Path, dir: &Path) -> Result<(), String> {
    let script = r#"while kill -0 "$1" 2>/dev/null; do sleep 0.5; done
rm -rf "$3.old"
if mv "$3" "$3.old"; then
  if mv "$2" "$3"; then rm -rf "$3.old"; else mv "$3.old" "$3"; fi
fi
rm -rf "$4"
xattr -dr com.apple.quarantine "$3" 2>/dev/null
tccutil reset ScreenCapture app.solinear >/dev/null 2>&1; tccutil reset Accessibility app.solinear >/dev/null 2>&1
open "$3""#; // never leaves the Mac without an app
    // tccutil: each build is signed afresh, so macOS keeps the old build's Screen Recording/Accessibility entries,
    // which the new one can't use, and won't ask again until they're cleared; cleared, it asks on first use
    std::process::Command::new("/bin/sh").args(["-c", script, "solinear-update"])
        .arg(std::process::id().to_string()).arg(new).arg(old).arg(dir)
        .spawn().map(drop).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(name: &str, assets: &[&str]) -> Value {
        json!({"name": name, "body": " Faster. ", "assets": assets.iter().map(|a| json!({"name": a, "browser_download_url": format!("https://github.com/x/{a}")})).collect::<Vec<_>>()})
    }

    #[test]
    fn newer_only_for_a_higher_build_with_the_file_and_its_signature() {
        let both = |n: &str| rel(n, &["other.zip", "Solinear-mac.zip", "Solinear-mac.zip.sig", "Solinear-windows.msi", "Solinear-windows.msi.sig"]);
        let f = newer(&both("Solinear for Mac · build 42"), "Solinear-mac.zip", 41).unwrap();
        assert_eq!((f.build, f.url.as_str(), f.sig.as_str(), f.notes.as_str()), (42, "https://github.com/x/Solinear-mac.zip", "https://github.com/x/Solinear-mac.zip.sig", "Faster."));
        let w = newer(&both("Solinear for Windows · build 7"), "Solinear-windows.msi", 6).unwrap();
        assert_eq!((w.build, w.url.as_str()), (7, "https://github.com/x/Solinear-windows.msi"));
        assert!(newer(&both("Solinear for Mac · build 42"), "Solinear-mac.zip", 42).is_none()); // same
        assert!(newer(&both("Solinear for Mac · build 42"), "Solinear-mac.zip", 50).is_none()); // downgrade
        assert!(newer(&both("Solinear for Mac"), "Solinear-mac.zip", 1).is_none());
        assert!(newer(&rel("Solinear for Mac · build 42", &["Solinear-mac.zip"]), "Solinear-mac.zip", 1).is_none()); // unsigned
        assert!(newer(&rel("Solinear for Windows · build 9", &["Solinear-mac.zip", "Solinear-mac.zip.sig"]), "Solinear-windows.msi", 1).is_none());
        let off = json!({"name": "build 9", "assets": [{"name": "a", "browser_download_url": "https://evil.example/a"}, {"name": "a.sig", "browser_download_url": "https://github.com/a.sig"}]});
        assert!(newer(&off, "a", 1).is_none()); // only github.com
    }

    #[test]
    fn signature_good_bad_and_missing() {
        let k = SigningKey::from_bytes(&[7; 32]); // a throwaway test key
        let other = SigningKey::from_bytes(&[8; 32]);
        let enc = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let key = format!("# comment\n\n{}\n", enc(k.verifying_key().as_bytes()));
        let sig = enc(&k.sign(b"the msi").to_bytes());
        assert_eq!(verify(&key, b"the msi", &sig), Ok(()));
        assert!(verify(&key, b"the msi!", &sig).is_err()); // file changed
        assert!(verify(&key, b"the msi", &enc(&other.sign(b"the msi").to_bytes())).is_err()); // someone else's key
        assert!(verify(&key, b"the msi", "").is_err()); // missing
        assert!(verify(&key, b"the msi", "not base64!").is_err());
        assert!(verify("", b"the msi", &sig).is_err());
        assert!(verify(PUBLIC_KEY, b"the msi", &sig).is_err()); // the placeholder key trusts nothing
    }
}
