//! Small async wrapper around child processes: captured output, optional
//! stdin, timeouts, and process-group cleanup for long-running agents.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug, Clone)]
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == 0 && !self.timed_out
    }
}

pub struct Cmd {
    program: OsString,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    envs: Vec<(OsString, OsString)>,
    env_remove: Vec<OsString>,
    stdin: Option<Vec<u8>>,
    timeout: Option<Duration>,
    own_group: bool,
}

/// Kills a whole process group when dropped. Used for coding agents, which
/// spawn their own children.
struct GroupGuard(Option<i32>);

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.0 {
            // SAFETY: plain syscall on a pid we spawned as a group leader.
            unsafe {
                libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }
}

impl Cmd {
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Cmd {
            program: program.as_ref().to_os_string(),
            args: Vec::new(),
            cwd: None,
            envs: Vec::new(),
            env_remove: Vec::new(),
            stdin: None,
            timeout: Some(Duration::from_secs(120)),
            own_group: false,
        }
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for a in args {
            self.args.push(a.as_ref().to_os_string());
        }
        self
    }

    pub fn cwd(mut self, dir: impl AsRef<Path>) -> Self {
        self.cwd = Some(dir.as_ref().to_path_buf());
        self
    }

    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.envs
            .push((key.as_ref().to_os_string(), value.as_ref().to_os_string()));
        self
    }

    /// Remove a variable the child would otherwise inherit.
    pub fn env_remove(mut self, key: impl AsRef<OsStr>) -> Self {
        self.env_remove.push(key.as_ref().to_os_string());
        self
    }

    pub fn stdin(mut self, data: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(data.into());
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Run the child as the leader of its own process group, and kill the
    /// whole group on timeout, on exit, or when this future is dropped.
    pub fn own_group(mut self) -> Self {
        self.own_group = true;
        self
    }

    pub fn display(&self) -> String {
        let mut s = self.program.to_string_lossy().to_string();
        for a in &self.args {
            s.push(' ');
            let a = a.to_string_lossy();
            if a.len() > 120 {
                s.push_str(&format!("<{} bytes>", a.len()));
            } else if a.contains(' ') {
                s.push_str(&format!("'{a}'"));
            } else {
                s.push_str(&a);
            }
        }
        s
    }

    pub async fn run(self) -> Result<Output> {
        let display = self.display();
        let mut cmd = tokio::process::Command::new(&self.program);
        cmd.args(&self.args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if self.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .kill_on_drop(true);
        if let Some(dir) = &self.cwd {
            cmd.current_dir(dir);
        }
        for k in &self.env_remove {
            cmd.env_remove(k);
        }
        for (k, v) in &self.envs {
            cmd.env(k, v);
        }
        if self.own_group {
            cmd.process_group(0);
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to start `{display}`"))?;
        let pgid = child.id().map(|p| p as i32);
        let guard = GroupGuard(if self.own_group { pgid } else { None });

        if let Some(data) = self.stdin
            && let Some(mut si) = child.stdin.take()
        {
            tokio::spawn(async move {
                let _ = si.write_all(&data).await;
                let _ = si.shutdown().await;
            });
        }

        let mut so = child.stdout.take().context("child stdout missing")?;
        let mut se = child.stderr.take().context("child stderr missing")?;
        let out_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = so.read_to_end(&mut buf).await;
            buf
        });
        let err_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = se.read_to_end(&mut buf).await;
            buf
        });

        let (status, timed_out) = match self.timeout {
            Some(limit) => match tokio::time::timeout(limit, child.wait()).await {
                Ok(status) => (status?, false),
                Err(_) => {
                    if self.own_group {
                        if let Some(pgid) = pgid {
                            // SAFETY: plain syscall on our own child group.
                            unsafe {
                                libc::killpg(pgid, libc::SIGTERM);
                            }
                        }
                        if tokio::time::timeout(Duration::from_secs(5), child.wait())
                            .await
                            .is_err()
                        {
                            let _ = child.start_kill();
                        }
                    } else {
                        let _ = child.start_kill();
                    }
                    (child.wait().await?, true)
                }
            },
            None => (child.wait().await?, false),
        };

        // Leftover grandchildren would keep the pipes open forever.
        drop(guard);

        let stdout = out_task.await.unwrap_or_default();
        let stderr = err_task.await.unwrap_or_default();
        Ok(Output {
            code: status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&stdout).to_string(),
            stderr: String::from_utf8_lossy(&stderr).to_string(),
            timed_out,
        })
    }

    /// Like `run`, but a non-zero exit or a timeout becomes an error that
    /// carries the command line and its stderr.
    pub async fn run_ok(self) -> Result<Output> {
        let display = self.display();
        let out = self.run().await?;
        if out.timed_out {
            bail!("`{display}` timed out");
        }
        if out.code != 0 {
            let detail = if out.stderr.trim().is_empty() {
                out.stdout.trim()
            } else {
                out.stderr.trim()
            };
            bail!(
                "`{display}` exited with {}: {}",
                out.code,
                tail(detail, 2000)
            );
        }
        Ok(out)
    }
}

/// Last `max` characters of `s`, on a char boundary.
pub fn tail(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// First `max` characters of `s`, on a char boundary.
pub fn head(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn captures_output_and_exit_code() {
        let out = Cmd::new("sh")
            .args(["-c", "echo hi; echo err >&2; exit 3"])
            .run()
            .await
            .unwrap();
        assert_eq!(out.code, 3);
        assert_eq!(out.stdout.trim(), "hi");
        assert_eq!(out.stderr.trim(), "err");
        assert!(!out.ok());
    }

    #[tokio::test]
    async fn passes_stdin() {
        let out = Cmd::new("cat").stdin("hello").run().await.unwrap();
        assert_eq!(out.stdout, "hello");
    }

    #[tokio::test]
    async fn times_out_and_kills_group() {
        let out = Cmd::new("sh")
            .args(["-c", "sleep 30 & sleep 30"])
            .own_group()
            .timeout(Duration::from_millis(200))
            .run()
            .await
            .unwrap();
        assert!(out.timed_out);
    }

    #[test]
    fn head_and_tail_respect_boundaries() {
        assert_eq!(head("héllo", 2), "h");
        assert_eq!(tail("héllo", 4), "llo");
        assert_eq!(tail("abc", 10), "abc");
    }
}
