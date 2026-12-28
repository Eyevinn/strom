//! Capture what a test logs, to check that no secret is in it.

use std::sync::{Arc, Mutex, OnceLock};

use tracing::Dispatch;
use tracing_subscriber::registry;

/// The lines logged on the capturing thread, at every level.
#[derive(Clone, Default)]
pub(crate) struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    pub(crate) fn text(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(|p| p.into_inner());
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

impl std::io::Write for Logs {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let mut bytes = self.0.lock().unwrap_or_else(|p| p.into_inner());
        bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Fail if a line of `logs` holds a test secret, and name every such line.
#[track_caller]
pub(crate) fn assert_no_secret(logs: &str) {
    let leaks: Vec<&str> = logs
        .lines()
        .filter(|line| line.contains("hunter2"))
        .collect();
    assert!(leaks.is_empty(), "secret logged:\n{}", leaks.join("\n"));
}

/// Capture this thread's log lines until the guard is dropped.
pub(crate) fn capture() -> (Logs, tracing::subscriber::DefaultGuard) {
    // With only one dispatcher alive, a log callsite first reached by another
    // test's thread could be cached as disabled and stay silent here.
    static SECOND: OnceLock<Dispatch> = OnceLock::new();
    SECOND.get_or_init(|| Dispatch::new(registry()));

    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    (logs, tracing::subscriber::set_default(subscriber))
}
