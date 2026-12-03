//! Small async wrapper around child processes: captured output, optional
//! stdin, timeouts, and process-group cleanup for long-running agents.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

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
    on_stdout_line: Option<LineSink>,
    stop: Option<std::sync::Arc<tokio::sync::Notify>>,
}

/// Called with every stdout line as it arrives. Returning false leaves the
/// line out of the captured `Output::stdout`.
type LineSink = Box<dyn FnMut(&str) -> bool + Send>;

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
            on_stdout_line: None,
            stop: None,
        }
    }

    /// Read stdout line by line while the child runs, instead of all at
    /// once when it ends. Used to follow a coding tool's event stream.
    pub fn on_stdout_line(mut self, sink: impl FnMut(&str) -> bool + Send + 'static) -> Self {
        self.on_stdout_line = Some(Box::new(sink));
        self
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

    /// End the child, the way a timeout does, as soon as `stop` is notified.
    /// The output then looks like that of a child that was killed, and the
    /// caller knows why it asked.
    pub fn stop_on(mut self, stop: std::sync::Arc<tokio::sync::Notify>) -> Self {
        self.stop = Some(stop);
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
        let span = crate::telemetry::process_span(&self.program, &self.args, &self.display());
        let result = self.run_untraced().await;
        span.finish(&result);
        result
    }

    async fn run_untraced(mut self) -> Result<Output> {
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

        let so = child.stdout.take().context("child stdout missing")?;
        let se = child.stderr.take().context("child stderr missing")?;
        // The readers fill shared buffers, so what was read is still there
        // when a reader has to be given up on after a timeout.
        let stdout_buf = Captured::default();
        let stderr_buf = Captured::default();
        let out_task = tokio::spawn(read_pipe(
            so,
            stdout_buf.clone(),
            self.on_stdout_line.take(),
        ));
        let err_task = tokio::spawn(read_pipe(se, stderr_buf.clone(), None));

        let limit = self.timeout;
        let time_up = async move {
            match limit {
                Some(limit) => tokio::time::sleep(limit).await,
                None => std::future::pending().await,
            }
        };
        let stop = self.stop.clone();
        let stop_asked = async move {
            match stop {
                Some(stop) => stop.notified().await,
                None => std::future::pending().await,
            }
        };
        let mut timed_out = false;
        let exited = tokio::select! {
            status = child.wait() => Some(status?),
            _ = time_up => {
                timed_out = true;
                None
            }
            _ = stop_asked => None,
        };
        let status = match exited {
            Some(status) => status,
            None => {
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
                child.wait().await?
            }
        };

        // Leftover grandchildren would keep the pipes open forever.
        drop(guard);

        let (stdout, stderr) = tokio::join!(
            collect(out_task, &stdout_buf, timed_out),
            collect(err_task, &stderr_buf, timed_out)
        );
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

/// How long to wait for the pipes to close once a child was killed for
/// running over its timeout.
const PIPE_GRACE: Duration = Duration::from_secs(2);

/// What a reader task has read so far.
type Captured = std::sync::Arc<std::sync::Mutex<Vec<u8>>>;

/// Read a pipe to its end into `captured`. With a `sink`, stdout is read
/// line by line and the sink decides which lines are kept.
async fn read_pipe(
    pipe: impl tokio::io::AsyncRead + Unpin,
    captured: Captured,
    mut sink: Option<LineSink>,
) {
    let keep = |bytes: &[u8]| {
        if let Ok(mut buf) = captured.lock() {
            buf.extend_from_slice(bytes);
        }
    };
    let mut reader = tokio::io::BufReader::new(pipe);
    match sink.as_mut() {
        None => {
            let mut chunk = vec![0u8; 16 * 1024];
            loop {
                match reader.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => keep(&chunk[..n]),
                }
            }
        }
        Some(sink) => {
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let text = String::from_utf8_lossy(&line);
                        if sink(text.trim_end_matches(['\n', '\r'])) {
                            keep(&line);
                        }
                    }
                }
            }
        }
    }
}

/// What a reader task collected. After a timeout kill the wait is bounded:
/// a grandchild that survived (there is no group to kill unless `own_group`
/// was asked for) can hold the pipe open long after the child is gone. The
/// reader is then stopped, and what it had read by then is returned.
async fn collect(
    mut task: tokio::task::JoinHandle<()>,
    captured: &Captured,
    killed: bool,
) -> Vec<u8> {
    if !killed {
        let _ = task.await;
    } else if tokio::time::timeout(PIPE_GRACE, &mut task).await.is_err() {
        task.abort();
    }
    captured
        .lock()
        .map(|mut buf| std::mem::take(&mut *buf))
        .unwrap_or_default()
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

    #[tokio::test]
    async fn timeout_does_not_wait_for_a_grandchild_that_holds_the_pipes() {
        // Without its own group only the direct child is killed. The
        // grandchild keeps stdout and stderr open long after that.
        let started = std::time::Instant::now();
        let out = Cmd::new("sh")
            .args(["-c", "sleep 20 & wait"])
            .timeout(Duration::from_millis(200))
            .run()
            .await
            .unwrap();
        assert!(out.timed_out);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "run() waited {:?} for the pipes to close",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn streams_stdout_lines_as_they_arrive() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let started = std::time::Instant::now();
        let out = Cmd::new("sh")
            .args(["-c", "echo one; sleep 0.4; echo skip; printf 'last'"])
            .on_stdout_line(move |line| {
                sink.lock()
                    .unwrap()
                    .push((line.to_string(), started.elapsed()));
                line != "skip"
            })
            .run()
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        let lines: Vec<&str> = seen.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(lines, ["one", "skip", "last"]);
        // The first line was seen before the child printed the second.
        assert!(seen[1].1 - seen[0].1 >= Duration::from_millis(250));
        // A line the sink turns down is left out of the captured output.
        assert_eq!(out.stdout, "one\nlast");
    }

    #[tokio::test]
    async fn a_timeout_keeps_what_was_read_and_releases_the_line_sink() {
        // The sink owns something that must be let go when the run ends,
        // as the telemetry recorder of a coding tool is.
        struct Flag(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Flag(released.clone());
        let out = Cmd::new("sh")
            .args(["-c", "echo one; echo two; echo three; sleep 30"])
            .own_group()
            .timeout(Duration::from_millis(300))
            .on_stdout_line(move |line| {
                let _held = &flag;
                line != "two"
            })
            .run()
            .await
            .unwrap();
        assert!(out.timed_out);
        assert_eq!(out.stdout, "one\nthree\n");
        assert!(released.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_timeout_keeps_what_was_read_when_a_grandchild_holds_the_pipes() {
        // The reader has to be given up on. What it read is not thrown away.
        for streaming in [false, true] {
            let mut cmd = Cmd::new("sh")
                .args(["-c", "echo partial; echo oops >&2; sleep 20 & wait"])
                .timeout(Duration::from_millis(200));
            if streaming {
                cmd = cmd.on_stdout_line(|_| true);
            }
            let out = cmd.run().await.unwrap();
            assert!(out.timed_out);
            assert_eq!(out.stdout, "partial\n");
            assert_eq!(out.stderr, "oops\n");
        }
    }

    #[test]
    fn head_and_tail_respect_boundaries() {
        assert_eq!(head("héllo", 2), "h");
        assert_eq!(tail("héllo", 4), "llo");
        assert_eq!(tail("abc", 10), "abc");
    }
}
