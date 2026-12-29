//! The strom-full image's start scripts (`docker/strom-full/entrypoint.sh` and
//! `cef-env.sh`), run through `bash` from the checkout with stand-ins for
//! `Xvfb` and `nvidia-smi` first on `PATH` (#2059). No X server, GPU or cefsrc
//! is used.
//!
//! The stand-ins cannot reproduce the crash on an NVIDIA server. These check
//! how Xvfb is started, what the started command inherits, and what happens
//! when Xvfb dies.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(60);

/// Stays up with its socket, as a working Xvfb does. It drops the output pipes
/// and is killed by `Rig::drop`.
const XVFB_RUNS: &str = r#"echo $$ > "$RIG/xvfb.pid"
: > "$STROM_XVFB_SOCKET"
exec sleep 120 > /dev/null 2>&1"#;
const XVFB_FAILS: &str = "exit 1";
/// Opens its socket and then dies, the order of a crash while an extension
/// loads.
const XVFB_DIES_AFTER_SOCKET: &str = r#": > "$STROM_XVFB_SOCKET"
sleep 0.3
exit 1"#;

const ERROR_LINE: &str = "ERROR: Xvfb did not start";

/// Writes an executable script. A child shell writes it, so that this process
/// never holds it open for writing: a test forking beside this one would
/// inherit that and make the exec fail with "Text file busy".
fn write_stub(path: &Path, body: &str) {
    let mut child = Command::new("sh")
        .args(["-c", r#"cat > "$0" && chmod 755 "$0""#])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("run sh");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(format!("#!/bin/sh\n{body}\n").as_bytes())
        .expect("write stub");
    assert!(child.wait().expect("wait for sh").success());
}

struct Rig {
    dir: tempfile::TempDir,
}

struct Run {
    code: Option<i32>,
    output: String,
}

impl Rig {
    fn new(xvfb: &str, gpu: bool) -> Self {
        let dir = tempfile::tempdir().expect("create a directory");
        let bin = dir.path().join("bin");
        fs::create_dir(&bin).expect("create bin");
        let record = r#"echo "$*" > "$RIG/xvfb.args"
echo "${__EGL_VENDOR_LIBRARY_FILENAMES-unset}" > "$RIG/xvfb.egl""#;
        write_stub(&bin.join("Xvfb"), &format!("{record}\n{xvfb}"));
        write_stub(
            &bin.join("nvidia-smi"),
            if gpu { "exit 0" } else { "exit 1" },
        );
        write_stub(&bin.join("dbus-daemon"), "exit 0");
        write_stub(&bin.join("avahi-daemon"), "exit 0");
        fs::write(dir.path().join("50_mesa.json"), "{}").expect("write vendor file");
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.path(name))
            .unwrap_or_else(|e| panic!("read {name}: {e}"))
            .trim()
            .to_string()
    }

    /// Runs `entrypoint.sh <command>` with the GL settings of the base image.
    fn entrypoint(&self, command: &[&str]) -> Run {
        let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docker/strom-full");
        // Files, not pipes: nothing left running can keep the read open.
        let log = File::create(self.path("log")).expect("create log");
        let mut child = Command::new("bash")
            .arg(scripts.join("entrypoint.sh"))
            .args(command)
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path("bin").display()),
            )
            .env("RIG", self.dir.path())
            .env("STROM_CEF_ENV_SH", scripts.join("cef-env.sh"))
            .env("STROM_XVFB_DISPLAY_NUM", "4242")
            .env("STROM_XVFB_LOCK", self.path("lock"))
            .env("STROM_XVFB_SOCKET", self.path("socket"))
            .env("STROM_XVFB_EGL_VENDOR", self.path("50_mesa.json"))
            .env("GST_CEF_CACHE_LOCATION", self.path("cef-cache"))
            .env("GST_GL_WINDOW", "egl-device")
            .env("GST_GL_PLATFORM", "egl")
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("clone log"))
            .stderr(log)
            .spawn()
            .expect("run bash");
        let start = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().expect("wait for entrypoint.sh") {
                break status;
            }
            if start.elapsed() > DEADLINE {
                let _ = child.kill();
                let _ = child.wait();
                panic!("entrypoint.sh did not finish: {}", self.read("log"));
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        Run {
            code: status.code(),
            output: self.read("log"),
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Ok(pid) = fs::read_to_string(self.path("xvfb.pid")) {
            let _ = Command::new("kill").arg(pid.trim()).status();
        }
    }
}

fn assert_started_without_xvfb(xvfb: &str) {
    for gpu in [true, false] {
        let rig = Rig::new(xvfb, gpu);
        let marker = rig.path("marker");
        let run = rig.entrypoint(&[
            "sh",
            "-c",
            r#"echo ran > "$0""#,
            marker.to_str().expect("utf-8 path"),
        ]);
        let errors: Vec<&str> = run
            .output
            .lines()
            .filter(|line| line.starts_with(ERROR_LINE))
            .collect();
        assert_eq!(errors.len(), 1, "gpu={gpu}: {}", run.output);
        assert!(errors[0].contains("HTML rendering"), "{}", errors[0]);
        assert_eq!(run.code, Some(0), "gpu={gpu}: {}", run.output);
        assert_eq!(rig.read("marker"), "ran", "gpu={gpu}: {}", run.output);
    }
}

#[test]
fn a_failing_xvfb_is_reported_and_the_command_still_runs() {
    assert_started_without_xvfb(XVFB_FAILS);
}

#[test]
fn an_xvfb_that_dies_after_opening_its_socket_is_reported() {
    assert_started_without_xvfb(XVFB_DIES_AFTER_SOCKET);
}

#[test]
fn with_a_gpu_only_xvfb_is_pointed_at_mesa() {
    let rig = Rig::new(XVFB_RUNS, true);
    let run = rig.entrypoint(&["env"]);
    assert_eq!(run.code, Some(0), "{}", run.output);
    assert!(!run.output.contains(ERROR_LINE), "{}", run.output);
    assert_eq!(
        rig.read("xvfb.egl"),
        rig.path("50_mesa.json").to_str().expect("utf-8 path"),
        "{}",
        run.output
    );
    let has = |wanted: &str| run.output.lines().any(|line| line == wanted);
    assert!(has("GST_GL_WINDOW=egl-device"), "{}", run.output);
    assert!(has("GST_GL_PLATFORM=egl"), "{}", run.output);
    assert!(
        !run.output.contains("__EGL_VENDOR_LIBRARY_FILENAMES"),
        "the command inherited Xvfb's EGL setting: {}",
        run.output
    );
}

#[test]
fn without_a_gpu_glx_is_still_offered() {
    let rig = Rig::new(XVFB_RUNS, false);
    let run = rig.entrypoint(&["env"]);
    assert_eq!(run.code, Some(0), "{}", run.output);
    assert!(!run.output.contains(ERROR_LINE), "{}", run.output);
    // GLX is on unless the command line turns it off.
    assert_eq!(rig.read("xvfb.args"), ":4242 -screen 0 1920x1080x24");
    let has = |wanted: &str| run.output.lines().any(|line| line == wanted);
    assert!(has("GST_GL_WINDOW=x11"), "{}", run.output);
    assert!(has("GST_GL_PLATFORM=glx"), "{}", run.output);
}
