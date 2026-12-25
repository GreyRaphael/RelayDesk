use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use relaydesk_proto::ControlMsg;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

const PTY_READ_CHUNK: usize = 4096;

struct ActivePty {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
}

/// Host-side native PTY manager (Windows ConPTY / Linux & macOS openpty).
pub struct HostTerminalManager {
    sessions: HashMap<u32, ActivePty>,
    ctrl_out: mpsc::Sender<ControlMsg>,
}

impl HostTerminalManager {
    pub fn new(ctrl_out: mpsc::Sender<ControlMsg>) -> Self {
        Self {
            sessions: HashMap::new(),
            ctrl_out,
        }
    }

    pub fn open(&mut self, id: u32, cols: u16, rows: u16) {
        self.close(id);
        match self.spawn_pty(id, cols, rows) {
            Ok(active) => {
                self.sessions.insert(id, active);
                info!(id, cols, rows, "opened remote PTY terminal");
            }
            Err(e) => {
                warn!(id, error = %e, "failed to open remote PTY terminal");
                let _ = self.ctrl_out.try_send(ControlMsg::TerminalClosed {
                    id,
                    exit_code: None,
                    error: Some(e.to_string()),
                });
            }
        }
    }

    pub fn write(&mut self, id: u32, data: &[u8]) {
        if let Some(pty) = self.sessions.get_mut(&id) {
            if let Err(e) = pty.writer.write_all(data).and_then(|()| pty.writer.flush()) {
                debug!(id, error = %e, "PTY write failed");
                self.close(id);
            }
        }
    }

    pub fn resize(&mut self, id: u32, cols: u16, rows: u16) {
        if let Some(pty) = self.sessions.get_mut(&id) {
            let size = PtySize {
                rows: rows.clamp(4, 500),
                cols: cols.clamp(10, 500),
                pixel_width: 0,
                pixel_height: 0,
            };
            if let Err(e) = pty.master.resize(size) {
                debug!(id, cols, rows, error = %e, "PTY resize failed");
            }
        }
    }

    pub fn close(&mut self, id: u32) {
        if let Some(mut pty) = self.sessions.remove(&id) {
            let _ = pty.child.kill();
            debug!(id, "closed remote PTY terminal");
        }
    }

    fn spawn_pty(&self, id: u32, cols: u16, rows: u16) -> anyhow::Result<ActivePty> {
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows: rows.clamp(4, 500),
            cols: cols.clamp(10, 500),
            pixel_width: 0,
            pixel_height: 0,
        })?;

        let cmd = build_default_shell_command();
        let child = pair.slave.spawn_command(cmd)?;
        // Drop slave side in parent so reader gets EOF immediately when shell exits.
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let tx = self.ctrl_out.clone();

        std::thread::Builder::new()
            .name(format!("relaydesk-pty-{id}"))
            .spawn(move || {
                let mut buf = [0u8; PTY_READ_CHUNK];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if tx
                                .blocking_send(ControlMsg::TerminalOutput {
                                    id,
                                    data: buf[..n].to_vec(),
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let _ = tx.blocking_send(ControlMsg::TerminalClosed {
                    id,
                    exit_code: Some(0),
                    error: None,
                });
            })?;

        Ok(ActivePty {
            master: pair.master,
            writer,
            child,
        })
    }
}

impl Drop for HostTerminalManager {
    fn drop(&mut self) {
        for (_, mut pty) in self.sessions.drain() {
            let _ = pty.child.kill();
        }
    }
}

fn build_default_shell_command() -> CommandBuilder {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = if std::process::Command::new("powershell.exe")
            .arg("-Version")
            .output()
            .is_ok()
        {
            let mut c = CommandBuilder::new("powershell.exe");
            c.arg("-NoLogo");
            c
        } else {
            CommandBuilder::new(std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string()))
        };
        if let Ok(home) = std::env::var("USERPROFILE") {
            let p = PathBuf::from(home);
            if p.is_dir() {
                cmd.cwd(p);
            }
        }
        cmd.env("TERM", "xterm-256color");
        cmd
    }
    #[cfg(not(target_os = "windows"))]
    {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty() && std::path::Path::new(s).exists())
            .or_else(|| {
                std::path::Path::new("/bin/bash")
                    .exists()
                    .then(|| "/bin/bash".to_string())
            })
            .unwrap_or_else(|| "/bin/sh".to_string());
        let mut cmd = CommandBuilder::new(shell);
        if let Ok(home) = std::env::var("HOME") {
            let p = PathBuf::from(home);
            if p.is_dir() {
                cmd.cwd(p);
            }
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn pty_executes_command_and_streams_output() {
        let (tx, mut rx) = mpsc::channel(64);
        let mut mgr = HostTerminalManager::new(tx);
        mgr.open(1, 80, 24);
        mgr.write(1, b"echo RELAYDESK_PTY_OK\nexit\n");

        let mut collected = Vec::new();
        let mut closed = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !closed {
            let msg = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .expect("timed out waiting for PTY output")
                .expect("PTY channel closed");
            match msg {
                ControlMsg::TerminalOutput { id: 1, data } => collected.extend_from_slice(&data),
                ControlMsg::TerminalClosed { id: 1, .. } => closed = true,
                _ => {}
            }
        }
        let text = String::from_utf8_lossy(&collected);
        assert!(
            text.contains("RELAYDESK_PTY_OK"),
            "expected marker in PTY output, got: {text:?}"
        );
    }
}
