use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;
use uuid::Uuid;

include!("build_version.rs");

fn main() {
    // Set version and build information
    set_version_info();

    if std::env::var_os("CARGO_FEATURE_VOICE_ISOLATION").is_some() {
        fetch_voice_isolation_model();
    }

    // Embed Windows resources (icon, version info)
    #[cfg(windows)]
    embed_windows_resources();

    // Export the discrete-GPU request symbols defined in main.rs from strom.exe.
    // A Rust binary exports nothing by default, and the GPU drivers only read
    // the executable's export table.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        for symbol in [
            "NvOptimusEnablement",
            "AmdPowerXpressRequestHighPerformance",
        ] {
            println!("cargo:rustc-link-arg-bin=strom=/EXPORT:{symbol}");
        }
    }

    let frontend_dir = PathBuf::from("../frontend");
    let types_dir = PathBuf::from("../types");
    let dist_dir = PathBuf::from("dist");
    let hash_file = PathBuf::from(".frontend-build-hash");

    // Tell cargo to rerun this build script if frontend files change
    println!("cargo:rerun-if-changed=../frontend/src");
    println!("cargo:rerun-if-changed=../frontend/Cargo.toml");
    println!("cargo:rerun-if-changed=../frontend/index.html");
    println!("cargo:rerun-if-changed=../frontend/Trunk.toml");
    // Frontend depends on strom-types — rebuild WASM if shared types change.
    println!("cargo:rerun-if-changed=../types/src");
    println!("cargo:rerun-if-changed=../types/Cargo.toml");
    // Also rerun if dist directory changes (manual builds)
    println!("cargo:rerun-if-changed=dist");
    // Rerun if static assets change (WHEP player, etc.)
    println!("cargo:rerun-if-changed=static");
    // Rerun if icon assets change (favicons, app icons)
    println!("cargo:rerun-if-changed=../assets");
    // Rerun if HEAD or refs change (new commits)
    watch_git_head();
    // Rerun if the included version-field helper changes
    println!("cargo:rerun-if-changed=build_version.rs");
    // Rerun if the Docker build args carrying git provenance change
    println!("cargo:rerun-if-env-changed=GIT_HASH");
    println!("cargo:rerun-if-env-changed=GIT_TAG");
    println!("cargo:rerun-if-env-changed=GIT_BRANCH");
    // Rerun if Windows icon changes
    println!("cargo:rerun-if-changed=strom.ico");

    // Compute current hash of frontend sources (including shared types crate)
    let current_hash = compute_frontend_hash(&frontend_dir, &types_dir);

    // Check if rebuild is needed
    let needs_rebuild = !dist_dir.exists()
        || is_dir_empty(&dist_dir).unwrap_or(true)
        || hash_changed(&hash_file, current_hash);

    if needs_rebuild {
        println!(
            "cargo:warning=Frontend code changed or dist missing - rebuilding WASM with trunk..."
        );
        build_frontend(&frontend_dir);
        save_hash(&hash_file, current_hash);
        println!("cargo:warning=WASM build complete");
    } else {
        println!("cargo:warning=Frontend unchanged - skipping WASM rebuild");
    }
}

/// Set version and build information as environment variables
fn set_version_info() {
    // Docker builds carry no repository: `.dockerignore` excludes `.git/` so the layer cache
    // is not invalidated on every commit. The publish workflow passes these in as build args
    // instead, and they take precedence over the shell-out that cannot succeed there.
    let git_hash = version_field_from_env("GIT_HASH")
        .or_else(|| git_value(&["rev-parse", "--short=8", "HEAD"]))
        .unwrap_or_else(|| "unknown".to_string());

    let git_tag = version_field_from_env("GIT_TAG")
        .or_else(|| git_value(&["describe", "--tags", "--exact-match"]))
        .unwrap_or_default();

    let git_branch = version_field_from_env("GIT_BRANCH")
        .or_else(|| git_value(&["rev-parse", "--abbrev-ref", "HEAD"]))
        .unwrap_or_else(|| "unknown".to_string());

    // Get build timestamp (ISO 8601 format)
    let build_timestamp = chrono::Utc::now().to_rfc3339();

    // Check if working directory is dirty
    let git_dirty = Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .map(|output| !output.stdout.is_empty())
        .unwrap_or(false);

    // Generate a unique build ID (UUID) for this build
    // This is used by the frontend to detect when the backend has been rebuilt
    // and trigger a reload to ensure frontend/backend are in sync
    let build_id = Uuid::new_v4().to_string();

    // Set environment variables for compile-time embedding
    println!("cargo:rustc-env=GIT_HASH={}", git_hash);
    println!("cargo:rustc-env=GIT_TAG={}", git_tag);
    println!("cargo:rustc-env=GIT_BRANCH={}", git_branch);
    println!("cargo:rustc-env=GIT_DIRTY={}", git_dirty);
    println!("cargo:rustc-env=BUILD_TIMESTAMP={}", build_timestamp);
    println!("cargo:rustc-env=BUILD_ID={}", build_id);

    // Print warnings for visibility during build
    println!(
        "cargo:warning=Building version: {} ({})",
        if git_tag.is_empty() {
            std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "unknown".to_string())
        } else {
            git_tag.clone()
        },
        git_hash
    );
}

/// Watch the repository's HEAD and refs for new commits.
///
/// The paths are asked from git: in a submodule or worktree `.git` is a
/// file pointing elsewhere, and a `rerun-if-changed` path that does not
/// exist makes cargo rebuild the crate on every build. A worktree has its
/// own HEAD but shares the refs (`--git-common-dir`). Without git (Docker
/// builds) nothing is watched; the GIT_* env vars cover that case.
fn watch_git_head() {
    for (dir_arg, name) in [("--git-dir", "HEAD"), ("--git-common-dir", "refs")] {
        let Some(dir) = git_value(&["rev-parse", dir_arg]) else {
            continue;
        };
        let path = Path::new(&dir).join(name);
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

/// Run `git` with `args` and return its trimmed output, or `None` if it did not succeed.
fn git_value(args: &[&str]) -> Option<String> {
    Command::new("git")
        .args(args)
        .output()
        .ok()
        .and_then(|output| {
            if output.status.success() {
                String::from_utf8(output.stdout).ok()
            } else {
                None
            }
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Compute a hash of all frontend source files
fn compute_frontend_hash(frontend_dir: &Path, types_dir: &Path) -> u64 {
    let mut hasher = DefaultHasher::new();

    // Hash all .rs files in src/
    let src_dir = frontend_dir.join("src");
    if src_dir.exists() {
        hash_directory(&src_dir, &mut hasher);
    }

    // Hash configuration files
    hash_file(&frontend_dir.join("Cargo.toml"), &mut hasher);
    hash_file(&frontend_dir.join("index.html"), &mut hasher);
    hash_file(&frontend_dir.join("Trunk.toml"), &mut hasher);

    // Frontend depends on strom-types — hash its sources so changes there
    // (e.g. shared constants or schema types) trigger a WASM rebuild.
    let types_src = types_dir.join("src");
    if types_src.exists() {
        hash_directory(&types_src, &mut hasher);
    }
    hash_file(&types_dir.join("Cargo.toml"), &mut hasher);

    hasher.finish()
}

/// Recursively hash all files in a directory
fn hash_directory(dir: &Path, hasher: &mut DefaultHasher) {
    if let Ok(entries) = fs::read_dir(dir) {
        let mut entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();
        // Sort for deterministic hashing
        entries.sort_by_key(|e| e.path());

        for entry in entries {
            let path = entry.path();
            if path.is_file() {
                hash_file(&path, hasher);
            } else if path.is_dir() {
                hash_directory(&path, hasher);
            }
        }
    }
}

/// Hash a single file's contents
fn hash_file(path: &Path, hasher: &mut DefaultHasher) {
    if let Ok(contents) = fs::read(path) {
        // Hash the path name for uniqueness
        path.to_string_lossy().hash(hasher);
        // Hash the contents
        contents.hash(hasher);
    }
}

/// Check if the hash has changed since last build
fn hash_changed(hash_file: &Path, current_hash: u64) -> bool {
    match fs::read_to_string(hash_file) {
        Ok(stored_hash_str) => {
            if let Ok(stored_hash) = stored_hash_str.trim().parse::<u64>() {
                stored_hash != current_hash
            } else {
                true // Invalid hash file, rebuild
            }
        }
        Err(_) => true, // No hash file, rebuild
    }
}

/// Save the current hash to file
fn save_hash(hash_file: &Path, hash: u64) {
    let _ = fs::write(hash_file, hash.to_string());
}

/// Check if a directory is empty
fn is_dir_empty(dir: &Path) -> Result<bool, std::io::Error> {
    Ok(fs::read_dir(dir)?.next().is_none())
}

/// Check if a directory contains any `.wasm` files (indicating a pre-built frontend)
fn dir_contains_wasm(dir: &Path) -> bool {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .any(|e| e.path().extension().is_some_and(|ext| ext == "wasm"))
        })
        .unwrap_or(false)
}

/// Build the frontend using trunk
fn build_frontend(frontend_dir: &Path) {
    // Check if trunk is available
    let trunk_check = Command::new("trunk").arg("--version").output();

    if trunk_check.is_err() {
        let dist_dir = PathBuf::from("dist");

        // If dist/ already contains pre-built WASM files (e.g. from a Docker
        // multi-stage build), keep them instead of overwriting with a placeholder.
        if dist_dir.exists() && dir_contains_wasm(&dist_dir) {
            println!("cargo:warning=trunk not found - using pre-built frontend from dist/");
            return;
        }

        println!("cargo:warning=trunk not found - skipping frontend build");
        println!("cargo:warning=Install trunk with: cargo install trunk");
        println!("cargo:warning=Backend will compile without embedded frontend");

        // Create dist directory with a placeholder index.html
        if !dist_dir.exists() {
            fs::create_dir(&dist_dir).expect("Failed to create dist directory");
        }
        fs::write(dist_dir.join("index.html"), generate_placeholder_html())
            .expect("Failed to create placeholder index.html");

        return;
    }

    // Use a separate CARGO_TARGET_DIR for the inner WASM build so it doesn't
    // contend for the same target/release/.cargo-lock the outer cargo holds.
    // Without this the inner cargo blocks indefinitely on the lock → deadlock.
    let status = Command::new("trunk")
        .arg("build")
        .arg("--release")
        .env("CARGO_TARGET_DIR", "../target/frontend-wasm")
        .current_dir(frontend_dir)
        .status()
        .expect("Failed to execute trunk build. Make sure trunk is installed: cargo install trunk");

    if !status.success() {
        panic!("trunk build failed");
    }
}

/// Generate a placeholder HTML page shown when the WASM frontend was not compiled.
/// This happens when `trunk` is not installed or the `wasm32-unknown-unknown` target is missing.
fn generate_placeholder_html() -> String {
    r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>Strom - Frontend Not Available</title>
    <style>
        * { margin: 0; padding: 0; box-sizing: border-box; }
        body {
            font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
            background: #1b1b1b;
            color: #8c8c8c;
            min-height: 100vh;
            display: flex;
            align-items: center;
            justify-content: center;
        }
        .container {
            max-width: 640px;
            padding: 2.5rem;
            background: #1b1b1b;
            border-radius: 12px;
            border: 1px solid #3c3c3c;
        }
        h1 { color: #ffffff; margin-bottom: 1rem; font-size: 1.5rem; }
        p { line-height: 1.7; margin-bottom: 1rem; color: #8c8c8c; }
        .reason { color: #8c8c8c; }
        code {
            background: #0a0a0a;
            padding: 0.15em 0.4em;
            border-radius: 4px;
            font-size: 0.9em;
            color: #5aaaff;
        }
        pre {
            background: #0a0a0a;
            padding: 1rem;
            border-radius: 8px;
            overflow-x: auto;
            margin: 1rem 0;
            line-height: 1.6;
        }
        pre code { background: none; padding: 0; }
        a { color: #5aaaff; text-decoration: none; }
        a:hover { text-decoration: underline; }
        .note {
            margin-top: 1.5rem;
            padding-top: 1rem;
            border-top: 1px solid #3c3c3c;
            font-size: 0.9rem;
            color: #545454;
        }
    </style>
</head>
<body>
    <div class="container">
        <h1>Web GUI Not Available</h1>
        <p>
            The Strom backend is running, but the web-based frontend (WASM) was not
            included in this build.
        </p>
        <p class="reason">This usually means one of the following:</p>
        <ul style="margin: 0.5rem 0 1rem 1.5rem; line-height: 2; color: #b0b0b0;">
            <li><code>trunk</code> was not installed when the backend was compiled</li>
            <li>The <code>wasm32-unknown-unknown</code> Rust target was not installed</li>
        </ul>
        <p>To build with the web frontend, install the required tools and recompile:</p>
        <pre><code>rustup target add wasm32-unknown-unknown
cargo install trunk
cargo build --release</code></pre>
        <p>
            See the
            <a href="https://github.com/Eyevinn/strom#readme" target="_blank" rel="noopener">
                Strom repository
            </a>
            for full setup instructions.
        </p>
        <p class="note">
            The REST API and native GUI (if enabled) are still fully functional.
        </p>
    </div>
</body>
</html>"#
        .to_string()
}

/// Embed Windows resources (icon, version info) into the executable
#[cfg(windows)]
fn embed_windows_resources() {
    use winresource::WindowsResource;

    let mut res = WindowsResource::new();

    // Set the application icon
    res.set_icon("strom.ico");

    // Set version information
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    res.set("ProductName", "Strom");
    res.set("FileDescription", "Strom - GStreamer Flow Engine");
    res.set("CompanyName", "Eyevinn Technology");
    res.set("LegalCopyright", "Copyright (c) Eyevinn Technology");
    res.set("ProductVersion", &version);
    res.set("FileVersion", &version);

    if let Err(e) = res.compile() {
        eprintln!("cargo:warning=Failed to compile Windows resources: {}", e);
    }
}

/// DPDFNet 48 kHz model (Apache-2.0, Ceva), as re-hosted by sherpa-onnx.
const VOICE_MODEL_URL: &str =
    "https://github.com/k2-fsa/sherpa-onnx/releases/download/speech-enhancement-models/dpdfnet2_48khz_hr.onnx";
const VOICE_MODEL_SHA256: &str = "0b399f8a58dc4d70d8cd97541f5c39869406145193b957d00a03b66070944928";

/// Put the voice isolation model in OUT_DIR for `include_bytes!`. Downloads it
/// with curl unless STROM_VOICE_ISOLATION_MODEL names a local copy (offline
/// builds). Either way the file must match the pinned hash.
fn fetch_voice_isolation_model() {
    use sha2::{Digest, Sha256};

    println!("cargo:rerun-if-env-changed=STROM_VOICE_ISOLATION_MODEL");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("dpdfnet2_48khz_hr.onnx");
    let matches = |p: &Path| {
        fs::read(p)
            .map(|b| format!("{:x}", Sha256::digest(&b)) == VOICE_MODEL_SHA256)
            .unwrap_or(false)
    };
    if matches(&out) {
        return;
    }
    if let Some(local) = std::env::var_os("STROM_VOICE_ISOLATION_MODEL") {
        if let Err(e) = fs::copy(&local, &out) {
            panic!("cannot copy STROM_VOICE_ISOLATION_MODEL ({local:?}): {e}");
        }
    } else {
        let status = Command::new("curl")
            .args(["-fsSL", "--retry", "3", "-o"])
            .arg(&out)
            .arg(VOICE_MODEL_URL)
            .status();
        let failure = match status {
            Ok(status) if status.success() => None,
            Ok(status) => Some(format!("curl failed: {status}")),
            Err(e) => Some(format!("cannot run curl: {e}")),
        };
        if let Some(failure) = failure {
            panic!(
                "cannot download the voice isolation model from {VOICE_MODEL_URL}: {failure}. \
                 Set STROM_VOICE_ISOLATION_MODEL to a local copy, or build without the \
                 `voice-isolation` feature."
            );
        }
    }
    assert!(
        matches(&out),
        "voice isolation model does not match sha256 {VOICE_MODEL_SHA256}"
    );
}
