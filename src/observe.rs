//! Watching one coding tool run: the transcript, the hooks, and what the
//! shims left in the spool.
//!
//! A hook is a command the operator registers in the config for one or more
//! kinds of event. It gets the event as one JSON object on standard input,
//! in the transcript's format, and the job in `TRACEWAY_SRE_JOB_ID`,
//! `TRACEWAY_SRE_JOB_KEY` and `TRACEWAY_SRE_PROJECT_ID`. What it prints can
//! steer the run:
//!
//! - `{"action": "stop", "reason": "..."}` ends the coding tool at once. The
//!   run fails as stopped, with the reason.
//! - For a `question`, `{"answer": "..."}` or plain text is what the tool is
//!   told.
//!
//! Hooks run one at a time, in the order the events happened, on a thread
//! of their own. A hook for `traceway_call` or `question` has finished
//! before the tool sees its command return. The others run while the tool
//! goes on. A hook that fails or runs out of time is logged and ignored: a
//! broken hook must not break a job.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::config::AgentConfig;
use crate::shim::write_atomic;
use crate::transcript::Transcript;

const TICK: Duration = Duration::from_millis(20);

/// The kinds of event a hook can listen to. They are the transcript's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookEvent {
    Start,
    Message,
    Reasoning,
    ToolCall,
    TracewayCall,
    Question,
    Error,
    End,
}

impl HookEvent {
    fn of(kind: &str) -> Option<HookEvent> {
        Some(match kind {
            "start" => HookEvent::Start,
            "message" => HookEvent::Message,
            "reasoning" => HookEvent::Reasoning,
            "tool_call" => HookEvent::ToolCall,
            "traceway_call" => HookEvent::TracewayCall,
            "question" => HookEvent::Question,
            "error" => HookEvent::Error,
            "end" => HookEvent::End,
            _ => return None,
        })
    }
}

fn default_hook_timeout() -> u64 {
    30
}

#[derive(Debug, Clone, Deserialize)]
pub struct HookConfig {
    /// Events the command is run for.
    pub on: Vec<HookEvent>,
    /// The command and its arguments. Not run through a shell.
    pub run: Vec<String>,
    #[serde(default = "default_hook_timeout")]
    pub timeout_seconds: u64,
}

/// Whether any hook listens to `event`.
pub fn listens(hooks: &[HookConfig], event: HookEvent) -> bool {
    hooks.iter().any(|h| h.on.contains(&event))
}

/// How long a shim waits for the hooks of one of its calls: all of them
/// could run out of time, one after the other.
pub fn shim_wait_seconds(hooks: &[HookConfig], event: HookEvent) -> u64 {
    let total: u64 = hooks
        .iter()
        .filter(|h| h.on.contains(&event))
        .map(|h| h.timeout_seconds)
        .sum();
    if total == 0 { 0 } else { total + 5 }
}

/// Which job the events belong to.
#[derive(Debug, Clone, Default)]
pub struct JobIdent {
    pub id: String,
    pub key: String,
    pub project_id: String,
}

/// What an observed run needs to know.
#[derive(Debug, Clone, Default)]
pub struct ObserveSpec {
    /// Where to write the transcript. `None` writes none.
    pub transcript_path: Option<PathBuf>,
    pub hooks: Vec<HookConfig>,
    /// Where the shims leave their records.
    pub spool: Option<PathBuf>,
    pub job: JobIdent,
}

impl ObserveSpec {
    pub fn is_empty(&self) -> bool {
        self.transcript_path.is_none() && self.hooks.is_empty()
    }
}

#[derive(Default)]
struct Stop {
    notify: Arc<Notify>,
    reason: Mutex<Option<String>>,
}

impl Stop {
    fn ask(&self, reason: String) {
        if let Ok(mut slot) = self.reason.lock()
            && slot.is_none()
        {
            *slot = Some(reason);
            self.notify.notify_one();
        }
    }
}

struct Worker {
    events: Receiver<Value>,
    transcript: Transcript,
    hooks: Vec<HookConfig>,
    spool: Option<PathBuf>,
    job: JobIdent,
    stop: Arc<Stop>,
    finishing: Arc<AtomicBool>,
    seen: HashSet<String>,
}

/// One observed run. Cheap to share: the task reading the tool's output
/// feeds it, and the code that started the tool ends it.
pub struct Observer {
    transcript: Transcript,
    hooks: Vec<HookConfig>,
    job: JobIdent,
    stop: Arc<Stop>,
    finishing: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Observer {
    pub fn start(spec: &ObserveSpec, cfg: &AgentConfig, prompt: &str) -> Result<Arc<Observer>> {
        let (tx, rx) = channel();
        let transcript =
            Transcript::create(spec.transcript_path.as_deref(), cfg, prompt, Some(tx))?;
        let stop = Arc::new(Stop::default());
        let finishing = Arc::new(AtomicBool::new(false));
        let mut worker = Worker {
            events: rx,
            transcript: transcript.clone(),
            hooks: spec.hooks.clone(),
            spool: spec.spool.clone(),
            job: spec.job.clone(),
            stop: stop.clone(),
            finishing: finishing.clone(),
            seen: HashSet::new(),
        };
        let handle = std::thread::Builder::new()
            .name("observe".into())
            .spawn(move || worker.run())?;
        Ok(Arc::new(Observer {
            transcript,
            hooks: spec.hooks.clone(),
            job: spec.job.clone(),
            stop,
            finishing,
            worker: Mutex::new(Some(handle)),
        }))
    }

    /// Take one line of the tool's event stream.
    pub fn feed(&self, line: &str) {
        self.transcript.feed(line);
    }

    /// Notified when a hook asked for the run to stop.
    pub fn stop_signal(&self) -> Arc<Notify> {
        self.stop.notify.clone()
    }

    /// Why a hook stopped the run, when one did.
    pub fn stop_reason(&self) -> Option<String> {
        self.stop.reason.lock().ok().and_then(|r| r.clone())
    }

    /// The run is over. Everything still in the spool is taken in, the
    /// transcript is closed, and the hooks for `end` run. Calling it again
    /// does nothing.
    pub fn finish(&self, failure: Option<(&str, &str)>) {
        let Some(handle) = self.worker.lock().ok().and_then(|mut w| w.take()) else {
            return;
        };
        // The worker takes in what the tool's last commands left behind
        // before the transcript ends.
        self.finishing.store(true, Ordering::SeqCst);
        let _ = handle.join();
        if let Some(end) = self.transcript.finish(failure) {
            Hooks {
                list: &self.hooks,
                job: &self.job,
                stop: &self.stop,
            }
            .run(&end);
        }
    }
}

impl Drop for Observer {
    /// Dropped without `finish`: the job was aborted. Let the worker end.
    fn drop(&mut self) {
        self.finishing.store(true, Ordering::SeqCst);
    }
}

struct Hooks<'a> {
    list: &'a [HookConfig],
    job: &'a JobIdent,
    stop: &'a Stop,
}

impl Hooks<'_> {
    /// Run every hook that listens to the event. Returns what the last one
    /// that printed anything printed.
    fn run(&self, event: &Value) -> Option<String> {
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .and_then(HookEvent::of)?;
        let mut said = None;
        for hook in self.list.iter().filter(|h| h.on.contains(&kind)) {
            let Some(output) = run_hook(hook, self.job, event) else {
                continue;
            };
            let output = output.trim();
            if output.is_empty() {
                continue;
            }
            if let Ok(reply) = serde_json::from_str::<Value>(output)
                && reply.get("action").and_then(Value::as_str) == Some("stop")
            {
                let reason = reply
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("a hook stopped the run");
                self.stop.ask(reason.to_string());
            }
            said = Some(output.to_string());
        }
        said
    }
}

/// Run one hook. `None` when it could not run, failed or ran out of time.
fn run_hook(hook: &HookConfig, job: &JobIdent, event: &Value) -> Option<String> {
    let (program, args) = hook.run.split_first()?;
    let mut child = match Command::new(program)
        .args(args)
        .env("TRACEWAY_SRE_JOB_ID", &job.id)
        .env("TRACEWAY_SRE_JOB_KEY", &job.key)
        .env("TRACEWAY_SRE_PROJECT_ID", &job.project_id)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            tracing::warn!("hook `{program}` could not start: {err}");
            return None;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        // A hook that does not read its input must not block the run.
        let payload = event.to_string();
        std::thread::spawn(move || {
            let _ = stdin.write_all(payload.as_bytes());
        });
    }
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut pipe) = stdout {
            use std::io::Read;
            let _ = pipe.read_to_string(&mut text);
        }
        text
    });
    let limit = Duration::from_secs(hook.timeout_seconds.max(1));
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < limit => std::thread::sleep(TICK),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let output = reader.join().unwrap_or_default();
    match status {
        Some(status) if status.success() => Some(output),
        Some(status) => {
            tracing::warn!("hook `{program}` failed: {status}");
            None
        }
        None => {
            tracing::warn!(
                "hook `{program}` did not finish within {} seconds",
                hook.timeout_seconds
            );
            None
        }
    }
}

/// The answer in what a `question` hook printed: `{"answer": "..."}`, or the
/// text itself.
fn answer_of(output: &str) -> String {
    match serde_json::from_str::<Value>(output) {
        Ok(Value::Object(map)) => map
            .get("answer")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        _ => output.to_string(),
    }
}

impl Worker {
    fn hooks(&self) -> Hooks<'_> {
        Hooks {
            list: &self.hooks,
            job: &self.job,
            stop: &self.stop,
        }
    }

    fn run(&mut self) {
        loop {
            // Read the flag first: what arrived before it was set is still
            // taken in by the pass below.
            let finishing = self.finishing.load(Ordering::SeqCst);
            self.pass();
            if finishing {
                return;
            }
            std::thread::sleep(TICK);
        }
    }

    fn pass(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            self.hooks().run(&event);
        }
        let Some(spool) = self.spool.clone() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(&spool) else {
            return;
        };
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".call.json") || n.ends_with(".ask.json"))
            .filter(|n| !self.seen.contains(n))
            .collect();
        names.sort();
        for name in names {
            let path = spool.join(&name);
            self.seen.insert(name.clone());
            let Some(mut event) = std::fs::read(&path)
                .ok()
                .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
            else {
                continue;
            };
            if name.ends_with(".ask.json") {
                self.question(&path, &mut event);
            } else {
                self.transcript.record(event.clone());
                self.hooks().run(&event);
                let _ = std::fs::write(path.with_extension("done"), b"");
            }
        }
    }

    fn question(&self, path: &Path, event: &mut Value) {
        let answer = self
            .hooks()
            .run(event)
            .map(|output| answer_of(&output))
            .unwrap_or_default();
        event["answer"] = json!(answer);
        self.transcript.record(event.clone());
        let _ = write_atomic(&path.with_extension("answer"), answer.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hook(on: &[HookEvent], script: &str) -> HookConfig {
        HookConfig {
            on: on.to_vec(),
            run: vec!["sh".into(), "-c".into(), script.into()],
            timeout_seconds: 5,
        }
    }

    fn cfg() -> AgentConfig {
        serde_yaml_ng::from_str("tool: codex\n").unwrap()
    }

    #[test]
    fn a_hook_gets_the_event_and_the_job_and_can_stop_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("seen.txt");
        let hooks = vec![
            hook(
                &[HookEvent::ToolCall],
                &format!(
                    "cat > {0}; echo \" $TRACEWAY_SRE_JOB_ID\" >> {0}; echo '{{\"action\": \"stop\", \"reason\": \"enough\"}}'",
                    seen.display()
                ),
            ),
            // Fails, prints nothing useful, and is ignored.
            hook(
                &[HookEvent::ToolCall],
                "cat > /dev/null; echo broken; exit 3",
            ),
            hook(&[HookEvent::Message], "exit 0"),
        ];
        let job = JobIdent {
            id: "job-1".into(),
            key: "k".into(),
            project_id: "p".into(),
        };
        let stop = Stop::default();
        let started = Instant::now();
        let said = Hooks {
            list: &hooks,
            job: &job,
            stop: &stop,
        }
        .run(&json!({"type": "tool_call", "id": "item_1", "name": "shell"}));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
        assert!(said.unwrap().contains("\"stop\""));
        assert_eq!(stop.reason.lock().unwrap().as_deref(), Some("enough"));
        let text = std::fs::read_to_string(&seen).unwrap();
        assert!(text.contains("\"id\":\"item_1\""), "{text}");
        assert!(text.contains(" job-1"), "{text}");
        // An event nobody listens to runs nothing.
        assert!(
            Hooks {
                list: &hooks,
                job: &job,
                stop: &stop
            }
            .run(&json!({"type": "end"}))
            .is_none()
        );
    }

    #[test]
    fn a_hook_that_hangs_is_given_up_on() {
        let mut slow = hook(&[HookEvent::End], "sleep 30");
        slow.timeout_seconds = 1;
        let started = Instant::now();
        assert!(run_hook(&slow, &JobIdent::default(), &json!({"type": "end"})).is_none());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        let missing = HookConfig {
            on: vec![HookEvent::End],
            run: vec!["/nonexistent/hook".into()],
            timeout_seconds: 1,
        };
        assert!(run_hook(&missing, &JobIdent::default(), &json!({"type": "end"})).is_none());
    }

    #[test]
    fn answers_are_read_as_json_or_text() {
        assert_eq!(answer_of(r#"{"answer": "Yes, both."}"#), "Yes, both.");
        assert_eq!(answer_of("Only the first."), "Only the first.");
        assert_eq!(answer_of(r#"{"action": "stop"}"#), "");
    }

    #[test]
    fn the_spool_becomes_transcript_lines_and_answers() {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().join("spool");
        std::fs::create_dir_all(&spool).unwrap();
        let transcript = dir.path().join("transcript.jsonl");
        let observer = Observer::start(
            &ObserveSpec {
                transcript_path: Some(transcript.clone()),
                hooks: vec![hook(
                    &[HookEvent::Question],
                    "cat > /dev/null; echo 'Go ahead.'",
                )],
                spool: Some(spool.clone()),
                job: JobIdent::default(),
            },
            &cfg(),
            "prompt",
        )
        .unwrap();
        // Half-written files are never taken in.
        std::fs::write(spool.join("0001.call.tmp"), b"{").unwrap();
        write_atomic(
            &spool.join("0002.call.json"),
            br#"{"type":"traceway_call","binary":"traceway","argv":["endpoints","list"],"exit_code":0,"output":"[]"}"#,
        )
        .unwrap();
        write_atomic(
            &spool.join("0003.ask.json"),
            br#"{"type":"question","text":"Archive both?"}"#,
        )
        .unwrap();
        let answer = spool.join("0003.ask.answer");
        let started = Instant::now();
        while !answer.exists() && started.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(TICK);
        }
        assert_eq!(std::fs::read_to_string(&answer).unwrap(), "Go ahead.");
        assert!(spool.join("0002.call.done").exists());
        // Left at the very end: still taken in.
        write_atomic(
            &spool.join("0004.call.json"),
            br#"{"type":"traceway_call","binary":"traceway","argv":["logs","query"],"exit_code":1,"output":""}"#,
        )
        .unwrap();
        observer.finish(None);
        observer.finish(Some(("Ignored", "twice")));
        assert!(observer.stop_reason().is_none());

        let events: Vec<Value> = std::fs::read_to_string(&transcript)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let kinds: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(
            kinds,
            ["start", "traceway_call", "question", "traceway_call", "end"]
        );
        assert_eq!(events[2]["answer"], "Go ahead.");
        assert_eq!(events[3]["argv"][0], "logs");
    }

    #[test]
    fn shims_wait_as_long_as_their_hooks_may_take() {
        let hooks = vec![
            hook(&[HookEvent::TracewayCall], "true"),
            hook(&[HookEvent::TracewayCall, HookEvent::End], "true"),
            hook(&[HookEvent::Question], "true"),
        ];
        assert_eq!(shim_wait_seconds(&hooks, HookEvent::TracewayCall), 15);
        assert_eq!(shim_wait_seconds(&hooks, HookEvent::Question), 10);
        assert_eq!(shim_wait_seconds(&hooks, HookEvent::ToolCall), 0);
        assert!(listens(&hooks, HookEvent::End));
        assert!(!listens(&hooks, HookEvent::Start));
    }
}
