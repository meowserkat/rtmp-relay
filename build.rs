//! Build script: embeds the browser video player (mpegts.js) into the executable, so the viewer
//! page and admin preview work without internet access at runtime.
//!
//! The file is cached in static/vendor/mpegts.min.js. If it is missing, it is downloaded once with
//! `curl` (built into Windows 10/11, macOS and Linux). If that fails, the build still succeeds and the
//! pages fall back to loading the player from the jsDelivr CDN.

use std::{env, fs, path::Path, process::Command};

const VERSION: &str = "1.8.0";

fn main() {
    let cached = Path::new("static/vendor/mpegts.min.js");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", cached.display());

    if !valid(cached) {
        let _ = fs::create_dir_all("static/vendor");
        let url = format!("https://cdn.jsdelivr.net/npm/mpegts.js@{VERSION}/dist/mpegts.min.js");
        let ok = Command::new("curl")
            .args(["-fsSL", "--retry", "2", "-o"])
            .arg(cached)
            .arg(&url)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !(ok && valid(cached)) {
            let _ = fs::remove_file(cached);
            println!(
                "cargo:warning=Could not download {url}. The player will load from the CDN at runtime \
                 (viewers need internet). Save that file as static/vendor/mpegts.min.js and rebuild to embed it."
            );
        }
    }

    let out = Path::new(&env::var("OUT_DIR").unwrap()).join("mpegts.min.js");
    let data = if valid(cached) { fs::read(cached).unwrap_or_default() } else { Vec::new() };
    fs::write(out, data).expect("write OUT_DIR/mpegts.min.js");
}

/// Sanity check so an HTML error page or truncated download is never embedded.
fn valid(p: &Path) -> bool {
    fs::read(p)
        .map(|b| b.len() > 50_000 && b.windows(6).any(|w| w == b"mpegts"))
        .unwrap_or(false)
}
