//! Mac updates from GitHub: CI publishes every Mac build as the "mac-build" pre-release ("Solinear for Mac ·
//! build N", asset Solinear-mac.zip, .github/workflows/mac.yml). The app compares N with its own build number,
//! and on request downloads it, swaps the .app in place and reopens it.
use crate::store::MAC;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

const RELEASE: &str = "https://api.github.com/repos/v7ren/potato-remote-desktop-wrapper/releases/tags/mac-build";
const ASSET: &str = "Solinear-mac.zip";

/// This build's number (CI's run number); None for a local build, which never updates itself.
pub fn current() -> Option<u32> {
    option_env!("SOLINEAR_BUILD").and_then(|n| n.parse().ok())
}

/// (build, download url) of the release if it is newer than `current`.
pub fn newer(release: &Value, current: u32) -> Option<(u32, String)> {
    let name = release["name"].as_str()?;
    let build: u32 = name.rsplit_once("build ")?.1.trim().parse().ok()?;
    let url = release["assets"].as_array()?.iter().find(|a| a["name"] == ASSET)?["browser_download_url"].as_str()?;
    (build > current && url.starts_with("https://github.com/")).then(|| (build, url.to_string()))
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(timeout)).build().into()
}

fn latest() -> Option<(u32, String)> {
    let cur = current().filter(|_| MAC)?;
    let mut r = agent(Duration::from_secs(10)).get(RELEASE).header("Accept", "application/vnd.github+json").call().ok()?;
    newer(&r.body_mut().read_json::<Value>().ok()?, cur)
}

/// {"current": n|null, "available": n|null}
pub fn check() -> Value {
    json!({"current": current(), "available": latest().map(|l| l.0)})
}

/// Solinear.app around the running binary (Contents/MacOS/solinear).
fn this_app() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let app = exe.parent()?.parent()?.parent()?.to_path_buf();
    (app.extension()? == "app").then_some(app)
}

/// Downloads and unpacks the new build in a fresh temp folder, then starts a small script
/// that waits for this process to quit, swaps the .app and opens it. The caller quits right after.
pub fn install() -> Result<(), String> {
    let (_, url) = latest().ok_or("No newer version.")?;
    let old = this_app().ok_or("Solinear isn't running from an app bundle.")?;
    let dir = std::env::temp_dir().join(format!("solinear-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let zip = dir.join(ASSET);
    let mut r = agent(Duration::from_secs(900)).get(&url).call().map_err(|e| format!("Download failed: {e}"))?;
    let mut f = std::fs::File::create(&zip).map_err(|e| e.to_string())?;
    std::io::copy(&mut r.body_mut().with_config().limit(500 << 20).reader(), &mut f).map_err(|e| format!("Download failed: {e}"))?;
    drop(f);
    let ok = std::process::Command::new("ditto").args(["-x", "-k"]).arg(&zip).arg(&dir).status().is_ok_and(|s| s.success());
    let new = dir.join("Solinear.app");
    if !ok || !new.join("Contents/MacOS").exists() {
        return Err("The download isn't a Solinear app.".into());
    }
    swap_later(&new, &old)
}

fn swap_later(new: &Path, old: &Path) -> Result<(), String> {
    let script = r#"while kill -0 "$1" 2>/dev/null; do sleep 0.5; done
rm -rf "$3.old"
if mv "$3" "$3.old"; then
  if mv "$2" "$3"; then rm -rf "$3.old"; else mv "$3.old" "$3"; fi
fi
xattr -dr com.apple.quarantine "$3" 2>/dev/null
tccutil reset ScreenCapture app.solinear >/dev/null 2>&1; tccutil reset Accessibility app.solinear >/dev/null 2>&1
open "$3""#; // never leaves the Mac without an app
    // tccutil: each build is signed afresh, so macOS keeps the old build's Screen Recording/Accessibility entries,
    // which the new one can't use, and won't ask again until they're cleared; cleared, it asks on first use
    std::process::Command::new("/bin/sh").args(["-c", script, "solinear-update"])
        .arg(std::process::id().to_string()).arg(new).arg(old)
        .spawn().map(drop).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(name: &str) -> Value {
        json!({"name": name, "assets": [{"name": "other.zip", "browser_download_url": "https://github.com/x/other.zip"},
                                         {"name": ASSET, "browser_download_url": "https://github.com/x/Solinear-mac.zip"}]})
    }

    #[test]
    fn newer_only_for_a_higher_build_with_the_zip() {
        assert_eq!(newer(&rel("Solinear for Mac · build 42"), 41), Some((42, "https://github.com/x/Solinear-mac.zip".into())));
        assert_eq!(newer(&rel("Solinear for Mac · build 42"), 42), None);
        assert_eq!(newer(&rel("Solinear for Mac"), 1), None);
        assert_eq!(newer(&json!({"name": "build 9", "assets": []}), 1), None);
    }
}
