//! What the log holds of what Codex itself prints. A test binary of its own,
//! since the log is the whole process's.
#![cfg(feature = "fake-app-server")]

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use swage_codex::{AppServerConfig, AppServerSupervisor};
use swage_core::RegisteredSecretValues;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Log {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for Log {
    fn write(&mut self, written: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(written);
        Ok(written.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Codex may print the key it was given, on either of its outputs.
#[tokio::test]
async fn a_key_codex_prints_is_not_in_the_log() {
    let log = Log::default();
    let writer = log.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();
    let folder = tempfile::tempdir().unwrap();
    // The token has changed on disk and the program prints it before
    // anyone has told the gateway about the renewal.
    std::fs::write(
        folder.path().join("auth.json"),
        r#"{"tokens":{"access_token":"renewed-key-8Jz7"}}"#,
    )
    .unwrap();
    let program = folder.path().join("codex");
    let fake = env!("CARGO_BIN_EXE_fake-app-server");
    swage_sandbox::fixtures::write_executable(
        &program,
        &format!(
            "#!/bin/sh\n[ \"$1\" = --version ] && echo 'codex-cli 1.0.0' && exit\n\
             echo 'refused stored-key-4Rt9 and renewed-key-8Jz7' >&2\n\
             echo 'not a frame, stored-key-4Rt9'\n\
             exec '{fake}' \"$@\"\n"
        ),
    );
    let secrets = RegisteredSecretValues::default();
    let _held = secrets.hold("stored-key-4Rt9");
    let supervisor = AppServerSupervisor::new(
        AppServerConfig {
            command: program.display().to_string(),
            state_dir: folder.path().to_path_buf(),
            request_timeout: Duration::from_secs(2),
        },
        secrets,
    );
    supervisor
        .ensure_running()
        .await
        .expect("start the program");
    let told = async {
        while !(log.text().contains("refused") && log.text().contains("malformed")) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let told = tokio::time::timeout(Duration::from_secs(5), told).await;
    supervisor.shutdown().await;
    let log = log.text();
    told.unwrap_or_else(|_| panic!("both lines are told of: {log}"));
    assert!(!log.contains("stored-key-4Rt9"), "{log}");
    assert!(!log.contains("renewed-key-8Jz7"), "{log}");
}
