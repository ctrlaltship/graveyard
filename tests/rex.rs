//! Exercise the real provider against a private Rex server and stand-in agents.
#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used, clippy::expect_used)]
mod common;

use common::{GRAVEYARD, Sandbox, agent_bin, wait_for};
use graveyard::runtime;
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(12);

struct Server {
    process: Child,
    endpoint: String,
    _directory: TempDir,
}

impl Server {
    fn start() -> Self {
        // Unix socket paths have a length limit on macOS.
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let socket = directory.path().join("rex.sock");
        let endpoint = format!("unix://{}", socket.display());
        let config = directory.path().join("init.lua");
        fs::write(&config, "").unwrap();
        let process = Command::new("rex")
            .args(["server", "run", "--listen", &endpoint, "--state-dir"])
            .arg(directory.path().join("state"))
            .arg("--restore=false")
            .env("REX_CONFIG", config)
            .env_remove("REX_BLOCK")
            .env_remove("REX_SERVER")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("install Rex before running this test");
        let server = Self {
            process,
            endpoint,
            _directory: directory,
        };
        wait_for("the private Rex socket", TIMEOUT, || socket.exists());
        server
    }

    fn rex(&self, args: &[&str]) -> String {
        let output = Command::new("rex")
            .args(["--autostart=false", "-S", &self.endpoint])
            .args(args)
            .env_remove("REX_BLOCK")
            .env_remove("REX_SESSION")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "rex {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn open_sidebar(&self, sandbox: &Sandbox, label: &str, path: &str, shell: &Path) -> String {
        let out: Value = serde_json::from_str(&self.rex(&[
            "new",
            label,
            "--cwd",
            sandbox.workspace.to_str().unwrap(),
            "--shell=none",
            "--json",
            "--",
            "/usr/bin/env",
            // Disable account setup and launchctl while still running the actual sidebar.
            "-u",
            "HOME",
            &format!("REX_SERVER={}", self.endpoint),
            "GHOSTTY_SURFACE_ID=inherited",
            &format!("PATH={path}"),
            &format!("SHELL={}", shell.display()),
            GRAVEYARD,
            "--state-dir",
            sandbox.state().to_str().unwrap(),
        ]))
        .unwrap();
        let block = out["initial_windows"][0]["block_ids"][0]
            .as_str()
            .unwrap()
            .to_owned();
        self.wait_screen(label, &block, "graveyard");
        block
    }

    fn wait_screen(&self, session: &str, block: &str, text: &str) {
        let mut screen;
        let start = std::time::Instant::now();
        loop {
            screen = self.rex(&["capture", "-s", session, "-b", block]);
            if screen.contains(text) {
                return;
            }
            assert!(
                start.elapsed() < TIMEOUT,
                "waiting for {text:?} in {session}: {screen}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn key(&self, session: &str, block: &str, key: &str) {
        self.rex(&["send-key", "-s", session, "-b", block, key]);
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let stopped = Command::new("rex")
            .args(["--autostart=false", "-S", &self.endpoint, "server", "stop"])
            .output();
        if !stopped.is_ok_and(|output| output.status.success()) {
            let _ = self.process.kill();
        }
        let _ = self.process.wait();
    }
}

fn executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
#[ignore = "requires the Rex CLI on macOS; uses a private server"]
fn two_sidebars_can_show_the_same_crew_and_hide_their_panes_independently() {
    let sandbox = Sandbox::new();
    let bin = sandbox.root.path().join("bin");
    fs::create_dir(&bin).unwrap();
    fs::copy(agent_bin().join("claude"), bin.join("claude")).unwrap();
    executable(
        &bin.join("acpee"),
        r#"#!/bin/sh
case "$*" in
  --version) echo 'acpee 0.4.5' ;;
  *status*) echo '{"agents":[{"id":"worker-1","name":"fixture-builder","profile_id":"codex","role":"builder","status":"ready"}]}' ;;
esac
"#,
    );
    let shell = bin.join("fixture-shell");
    executable(&shell, "#!/bin/sh\nexec /bin/sh -c \"$2\"\n");
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let server = Server::start();
    let first = server.open_sidebar(&sandbox, "first", &path, &shell);
    server.key("first", &first, "n");
    server.key("first", &first, "enter");
    wait_for("first attach", TIMEOUT, || {
        runtime::list_live_viewports(sandbox.state())
            .iter()
            .any(|v| v.pane_id.is_some())
    });
    let host = runtime::list_live_ptys(sandbox.state()).pop().unwrap();
    let daemon = runtime::coordinator_dir(sandbox.state(), &host.pty_id).unwrap();
    fs::write(daemon.join("daemon.lock"), "").unwrap();
    server.wait_screen("first", &first, "fixture-builder");

    let second = server.open_sidebar(&sandbox, "second", &path, &shell);
    server.wait_screen("second", &second, "fixture-builder");
    server.key("second", &second, "enter");
    wait_for("both grids", TIMEOUT, || {
        runtime::list_live_viewports(sandbox.state())
            .iter()
            .filter(|v| v.pane_id.is_some())
            .count()
            == 2
    });
    server.key("first", &first, "h");
    wait_for("second grid alone", TIMEOUT, || {
        let slots = runtime::list_live_viewports(sandbox.state());
        slots.len() == 1
            && slots[0]
                .sidebar_id
                .is_some_and(|id| format!("block:{id}") == second)
    });
    let slot = runtime::list_live_viewports(sandbox.state()).pop().unwrap();
    let block = format!("block:{}", slot.pane_id.unwrap());
    server.rex(&[
        "api",
        "call",
        "-s",
        "second",
        "block.close",
        &serde_json::json!({"block_id":block}).to_string(),
    ]);
    wait_for("native close", TIMEOUT, || {
        runtime::list_live_viewports(sandbox.state()).is_empty()
    });
    server.key("first", &first, "enter");
    wait_for("reattach", TIMEOUT, || {
        runtime::list_live_viewports(sandbox.state())
            .iter()
            .any(|v| v.pane_id.is_some())
    });
    assert_eq!(
        runtime::live_pty(sandbox.state(), &host.pty_id)
            .unwrap()
            .child_key,
        host.child_key
    );
}
