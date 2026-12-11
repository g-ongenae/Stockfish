//! The engine process of `uci_stress`: started with its output read by a
//! thread into a channel, so that every read has a deadline and a hang fails
//! the run instead of blocking it.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// The engine under test, its output read by a thread into a channel.
pub struct Engine {
    child: Child,
    stdin: ChildStdin,
    out: Receiver<Option<String>>,
    /// The last lines, for the report of a failure
    pub log: Vec<String>,
}

impl Engine {
    // the child is waited for by wait_exit() or by Drop
    #[allow(clippy::zombie_processes)]
    pub fn start(cmd: &[String]) -> Engine {
        let mut child = Command::new(&cmd[0])
            .args(&cmd[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap_or_else(|e| panic!("cannot start {cmd:?}: {e}"));
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(l) => {
                        if tx.send(Some(l)).is_err() {
                            return;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.send(None);
        });
        Engine { child, stdin, out: rx, log: Vec::new() }
    }

    pub fn send(&mut self, cmd: &str) -> Result<(), String> {
        self.log.push(format!("> {cmd}"));
        writeln!(self.stdin, "{cmd}").and_then(|_| self.stdin.flush()).map_err(|e| format!("cannot send '{cmd}': {e}"))
    }

    /// The next line, within the deadline.
    pub fn line(&mut self, deadline: Instant, waiting_for: &str) -> Result<String, String> {
        let left = deadline.saturating_duration_since(Instant::now());
        match self.out.recv_timeout(left) {
            Ok(Some(l)) => {
                self.log.push(l.clone());
                if self.log.len() > 400 {
                    self.log.drain(..200);
                }
                Ok(l)
            }
            Ok(None) | Err(RecvTimeoutError::Disconnected) => {
                Err(format!("the engine exited, waiting for {waiting_for}"))
            }
            Err(RecvTimeoutError::Timeout) => Err(format!("no {waiting_for} before the deadline (hang)")),
        }
    }

    /// Reads until a line starting with `prefix`, returns the lines read.
    pub fn until(&mut self, prefix: &str, deadline: Instant) -> Result<Vec<String>, String> {
        let mut lines = Vec::new();
        loop {
            let l = self.line(deadline, prefix)?;
            let done = l.starts_with(prefix);
            lines.push(l);
            if done {
                return Ok(lines);
            }
        }
    }

    /// `isready`, whose answer must be the very next line.
    pub fn ready(&mut self, deadline: Instant) -> Result<(), String> {
        self.send("isready")?;
        let l = self.line(deadline, "readyok")?;
        if l != "readyok" {
            return Err(format!("'{l}' where readyok was expected (output after bestmove?)"));
        }
        Ok(())
    }

    /// Waits for the process to end after `quit`.
    pub fn wait_exit(&mut self, within: Duration) -> Result<(), String> {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.child.try_wait().map_err(|e| e.to_string())? {
                return if status.success() { Ok(()) } else { Err(format!("quit: exit status {status}")) };
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                return Err("quit: the engine did not exit (hang)".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
