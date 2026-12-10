//! Integration tests for the swage-sandbox crate.
//!
//! These tests exercise sandbox process startup.

// ---------------------------------------------------------------------------
// Bubblewrap startup with the host socket under /tmp
// Journey: the gateway's runtime directory lies under /tmp, or is too long
//          for a Unix socket path so the socket falls back under /tmp; bwrap
//          overlays /tmp with a tmpfs, yet the agent must still connect.
// ---------------------------------------------------------------------------

/// A stand-in sandbox agent: connects to the host socket, reports `Ready`,
/// and acknowledges `Shutdown`. Connecting is the behaviour under test.
const FAKE_AGENT: &str = r#"#!/usr/bin/env python3
import json, os, socket, sys
assert not os.path.exists(os.environ["HOST_TMP_PRIVATE"])
with open(os.environ["HOST_TMP_GRANTED"]) as granted:
    assert granted.read() == "granted"
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ["SWAGE_IPC_SOCKET"])
s.sendall(b'{"kind":"ready"}\n')
for line in s.makefile():
    if json.loads(line).get("kind") == "shutdown":
        s.sendall(b'{"kind":"shutdown_ack"}\n')
        sys.exit(0)
"#;

#[tokio::test]
async fn bubblewrap_agent_connects_when_socket_lies_under_tmp() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;
    use swage_sandbox::{BubblewrapSandbox, Sandbox, SandboxConfig, find_bwrap};

    if find_bwrap().is_err() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }

    // Pin the executable and grant under host /tmp even when TMPDIR is
    // elsewhere. Neither should require exposing the containing directory.
    let work = tempfile::tempdir_in("/tmp").unwrap();
    let private = work.path().join("private");
    let granted = work.path().join("granted");
    std::fs::write(&private, "host private").unwrap();
    std::fs::write(&granted, "granted").unwrap();
    let agent = work.path().join("fake-agent");
    let script = work.path().join("agent-script");
    std::fs::write(&script, FAKE_AGENT).unwrap();
    std::os::unix::fs::symlink(&script, &agent).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let tmp_root = tempfile::tempdir_in("/tmp").unwrap();
    let long_root = work.path().join("r".repeat(120));
    let layouts = [
        ("runtime directory under /tmp", tmp_root.path().join("run")),
        ("over-long runtime directory", long_root),
    ];

    // Both layouts run in this one test: they share process-wide env vars.
    unsafe { std::env::set_var("SWAGE_SANDBOX_AGENT_BINARY", &agent) };
    for (layout, runtime_dir) in layouts {
        std::fs::create_dir_all(&runtime_dir).unwrap();
        unsafe { std::env::set_var("XDG_RUNTIME_DIR", &runtime_dir) };

        let mut config = SandboxConfig::builder()
            .working_directory(work.path())
            .read_only_path(&granted)
            .tool_call_timeout(Duration::from_secs(10))
            .shutdown_grace_period(Duration::from_secs(2))
            .build()
            .unwrap();
        config
            .environment
            .insert("HOST_TMP_PRIVATE".into(), private.display().to_string());
        config
            .environment
            .insert("HOST_TMP_GRANTED".into(), granted.display().to_string());
        let mut sandbox = BubblewrapSandbox::new(config);
        let started = sandbox.spawn_agent().await;
        assert!(
            started.is_ok(),
            "{layout}: sandbox agent must connect to the host socket: {started:?}"
        );
        sandbox.shutdown().await.unwrap();
    }
}
