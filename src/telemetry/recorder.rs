//! The handle a coding tool run holds on its stream recorder.
//!
//! Two places need the recorder: the task that reads the tool's stdout feeds
//! it every line, and the code that started the tool tells it how the run
//! ended. The handle is what both hold. It also keeps a recorder bug away
//! from the job: a panic while recording turns the recorder off, and the run
//! goes on with every line kept.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::genai::RunFailure;

/// Reads one coding tool's event stream and records the conversation.
pub trait StreamRecorder: Send + 'static {
    /// Take one stdout line. Returns false for a line the saved log can do
    /// without.
    fn feed(&mut self, line: &str) -> bool;

    /// The run is over. `failure` says why it ended without a result, when
    /// it did. Everything recorded and not yet exported is exported now.
    /// Calling it again does nothing.
    fn finish(&mut self, failure: Option<&RunFailure>);
}

struct Shared {
    recorder: Mutex<Box<dyn StreamRecorder>>,
    broken: AtomicBool,
}

/// Cheap to clone. The recorder itself finishes as "aborted" when the last
/// clone is dropped without `finish`: the job was aborted mid-run.
#[derive(Clone)]
pub struct RecorderHandle {
    shared: Arc<Shared>,
}

impl RecorderHandle {
    pub fn new(recorder: impl StreamRecorder) -> Self {
        RecorderHandle {
            shared: Arc::new(Shared {
                recorder: Mutex::new(Box::new(recorder)),
                broken: AtomicBool::new(false),
            }),
        }
    }

    /// Take one stdout line. Never panics, and keeps the line when in doubt.
    pub fn feed(&self, line: &str) -> bool {
        if self.shared.broken.load(Ordering::Relaxed) {
            return true;
        }
        let fed = catch_unwind(AssertUnwindSafe(|| match self.shared.recorder.lock() {
            Ok(mut recorder) => recorder.feed(line),
            Err(_) => true,
        }));
        fed.unwrap_or_else(|_| {
            // The panic hook has reported it. Telemetry for the rest of this
            // run is lost, the run is not.
            self.shared.broken.store(true, Ordering::Relaxed);
            true
        })
    }

    /// The tool's process ended, and this is how.
    pub fn finish(&self, failure: Option<RunFailure>) {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let mut recorder = self
                .shared
                .recorder
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            recorder.finish(failure.as_ref());
        }));
    }

    /// The handle as a stdout line sink for `exec::Cmd::on_stdout_line`.
    pub fn sink(&self) -> impl FnMut(&str) -> bool + Send + 'static {
        let handle = self.clone();
        move |line| handle.feed(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Probe {
        lines: Arc<Mutex<Vec<String>>>,
        ends: Arc<Mutex<Vec<Option<String>>>>,
        finished: bool,
    }

    impl StreamRecorder for Probe {
        fn feed(&mut self, line: &str) -> bool {
            if line == "boom" {
                panic!("recorder bug");
            }
            self.lines.lock().unwrap().push(line.to_string());
            line != "skip"
        }

        fn finish(&mut self, failure: Option<&RunFailure>) {
            if self.finished {
                return;
            }
            self.finished = true;
            self.ends
                .lock()
                .unwrap()
                .push(failure.map(|f| f.kind.clone()));
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            self.finish(Some(&RunFailure::aborted()));
        }
    }

    #[test]
    fn a_recorder_bug_never_reaches_the_run() {
        let probe = Probe::default();
        let (lines, ends) = (probe.lines.clone(), probe.ends.clone());
        let handle = RecorderHandle::new(probe);
        let mut sink = handle.sink();
        assert!(sink("one"));
        assert!(!sink("skip"));
        // The panic is caught, the line is kept, and so is every later one.
        assert!(sink("boom"));
        assert!(sink("skip"));
        assert_eq!(*lines.lock().unwrap(), ["one", "skip"]);
        // What was recorded before the bug is still exported at the end.
        handle.finish(Some(RunFailure::new("CodingToolTimeout", "too slow")));
        handle.finish(None);
        assert_eq!(*ends.lock().unwrap(), [Some("CodingToolTimeout".into())]);
    }

    #[test]
    fn dropping_every_handle_finishes_the_recorder_as_aborted() {
        let probe = Probe::default();
        let ends = probe.ends.clone();
        let handle = RecorderHandle::new(probe);
        let sink = handle.sink();
        drop(handle);
        assert!(ends.lock().unwrap().is_empty());
        drop(sink);
        assert_eq!(*ends.lock().unwrap(), [Some("CodingToolAborted".into())]);
    }
}
