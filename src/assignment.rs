//! The one-assignment runner. A broker supplies the immutable source snapshot,
//! model and result sink. Each verification happens in a fresh task.
use crate::agent::AgentReport;
use anyhow::{Context, Result, bail, ensure};
use coverage::{Changed, Coverage, Runner, Tally};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Seek};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

mod coverage;

#[derive(Debug, Deserialize, Serialize)]
pub struct FileEdit {
    pub path: String,
    pub original: String,
    pub content: String,
}
#[derive(Debug, Deserialize, Serialize)]
pub struct Proposal {
    #[serde(flatten)]
    pub report: AgentReport,
    /// The Markdown body the broker publishes (pull request, issue, Slack).
    /// `AgentReport` has no single body field, so the wire field lives here.
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub edits: Vec<FileEdit>,
}
/// The assignment contract version this runner speaks.
pub const VERSION: u32 = 2;

#[derive(Deserialize)]
pub struct Assignment {
    pub version: u32,
    pub phase: String,
    pub profile: String,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub evidence: String,
    pub proposal: Option<Proposal>,
}

/// An edit as the model writes it: one exact snippet of a file it was shown,
/// and the text that replaces it. The runner turns these into [`FileEdit`]s.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SnippetEdit {
    pub path: String,
    pub find: String,
    pub replace: String,
}

#[derive(Debug, Deserialize)]
struct Diagnosis {
    #[serde(flatten)]
    report: AgentReport,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    edits: Vec<SnippetEdit>,
}

/// The model's JSON without its null fields, so each takes its default: a
/// model writing `"edits": null` means none, not a broken answer.
fn without_nulls(v: Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, without_nulls(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .filter(|v| !v.is_null())
                .map(without_nulls)
                .collect(),
        ),
        other => other,
    }
}

/// A failure the host may retry later, such as a model provider outage.
#[derive(Debug)]
pub struct Retryable(pub String);

impl std::fmt::Display for Retryable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Retryable {}

pub trait JobBroker {
    fn assignment(&self) -> Result<Assignment>;
    fn archive(&self) -> Result<Box<dyn Read>>;
    fn consult(&self, stage: &str, context: &str) -> Result<Value>;
    fn finish(&self, result: Value) -> Result<()>;
}

fn code_path(path: &str) -> bool {
    !path
        .split('/')
        .any(|p| p.starts_with('.') || matches!(p, "vendor" | "node_modules"))
        && matches!(
            Path::new(path).extension().and_then(|s| s.to_str()),
            Some(
                "rs" | "go"
                    | "py"
                    | "js"
                    | "ts"
                    | "tsx"
                    | "jsx"
                    | "java"
                    | "kt"
                    | "cs"
                    | "rb"
                    | "php"
                    | "swift"
                    | "dart"
                    | "svelte"
                    | "vue"
                    | "c"
                    | "h"
                    | "cpp"
            )
        )
}
fn blob(bytes: &[u8]) -> String {
    let mut h = Sha1::new();
    h.update(format!("blob {}\0", bytes.len()));
    h.update(bytes);
    format!("{:x}", h.finalize())
}
fn unpack(root: &Path, source: Box<dyn Read>) -> Result<BTreeMap<String, PathBuf>> {
    let decoder = GzDecoder::new(source.take((128 << 20) + 1));
    let mut ar = tar::Archive::new(decoder.take((513 << 20) + 1));
    let mut files = BTreeMap::new();
    let mut size = 0u64;
    let mut archive_root = None;
    for (i, e) in ar.entries()?.enumerate() {
        ensure!(i < 40000, "repository has too many entries");
        let mut e = e?;
        // GitHub builds tarballs with `git archive`, which starts with a PAX
        // global header holding the commit id. It is not a repository file.
        let kind = e.header().entry_type();
        if kind.is_pax_global_extensions() || kind.is_pax_local_extensions() {
            continue;
        }
        let p = e.path()?.into_owned();
        let mut parts = p.components();
        let Some(Component::Normal(first)) = parts.next() else {
            bail!("invalid archive root")
        };
        if let Some(ref r) = archive_root {
            ensure!(r == first, "inconsistent archive root")
        } else {
            archive_root = Some(first.to_owned())
        }
        let mut rel = PathBuf::new();
        for c in parts {
            let Component::Normal(s) = c else {
                bail!("invalid archive path")
            };
            rel.push(s)
        }
        if rel.as_os_str().is_empty() {
            continue;
        }
        if e.header().entry_type().is_dir() {
            continue;
        }
        // Links are left out: followed, they could reach outside the snapshot.
        // Repositories often have a few (CLAUDE.md -> AGENTS.md), so they don't
        // stop the investigation. Other special files can't come from git.
        if kind.is_symlink() || kind.is_hard_link() {
            continue;
        }
        ensure!(
            kind.is_file(),
            "repository contains unsupported special files"
        );
        size = size
            .checked_add(e.size())
            .context("archive size overflow")?;
        ensure!(size <= 512 << 20, "repository is too large");
        let dest = root.join(&rel);
        fs::create_dir_all(dest.parent().context("missing parent")?)?;
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)?;
        io::copy(&mut e, &mut writer)?;
        if e.header().mode()? & 0o111 != 0 {
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o755))?
        }
        if let Some(name) = rel.to_str()
            && code_path(name)
            && e.size() <= 96 << 10
        {
            files.insert(name.to_owned(), dest);
        }
    }
    // Check the gzip trailer even when tar stops after its end marker.
    let mut decoded = ar.into_inner();
    io::copy(&mut decoded, &mut io::sink())?;
    ensure!(decoded.limit() > 0, "archive exceeds decompressed limit");
    ensure!(
        decoded.into_inner().into_inner().limit() > 0,
        "archive exceeds compressed limit"
    );
    Ok(files)
}

// Limits on what the investigation reads and sends to the model.
const MAX_LISTING: usize = 90_000;
const MAX_READ_FILES: usize = 8;
const MAX_READ_BYTES: usize = 160_000;
const MAX_HINTS: usize = 6;
const MAX_SEARCH_TERMS: usize = 4;
const MAX_HITS_PER_TERM: usize = 8;
const MAX_EDITS: usize = 8;

pub fn run(broker: &dyn JobBroker) -> Result<()> {
    let spec = broker.assignment()?;
    ensure!(spec.version == VERSION, "unsupported assignment version");
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("repo");
    fs::create_dir(&root)?;
    // The snapshot is downloaded whole before it is unpacked, so a dropped
    // connection is a retryable failure rather than a broken archive.
    let mut snapshot = tempfile::tempfile_in(temp.path())?;
    io::copy(&mut broker.archive()?.take((128 << 20) + 1), &mut snapshot).map_err(|e| {
        anyhow::anyhow!(Retryable(format!(
            "repository snapshot download failed: {e}"
        )))
    })?;
    snapshot.seek(io::SeekFrom::Start(0))?;
    let files = unpack(&root, Box::new(snapshot))?;
    match spec.phase.as_str() {
        "investigate" => {
            let p = investigate(broker, &spec, &files)?;
            broker.finish(json!({ "proposal": p }))
        }
        "verify" => {
            let p = spec.proposal.context("missing proposal")?;
            ensure!(
                p.report.is_fixed() && !p.edits.is_empty() && p.edits.len() <= MAX_EDITS,
                "invalid patch"
            );
            let mut changed = Vec::new();
            for e in p.edits {
                let path = files.get(&e.path).context("unsupported file")?;
                let before = fs::read(path)?;
                ensure!(blob(&before) == e.original, "base blob mismatch");
                ensure!(e.content.len() <= 96 << 10, "change too large");
                fs::write(path, &e.content)?;
                changed.push(Changed::new(
                    e.path,
                    &String::from_utf8_lossy(&before),
                    e.content,
                ));
            }
            fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755))?;
            let v = verify(&root, &spec.profile, &changed)?;
            broker.finish(
                json!({ "verified": v.passed, "untestable": v.untestable, "coverage": v.coverage }),
            )
        }
        _ => bail!("unsupported job phase"),
    }
}

/// Two model calls: choose what to read, then diagnose from it. A diagnosis
/// whose edits do not apply gets one repair call.
fn investigate(
    broker: &dyn JobBroker,
    spec: &Assignment,
    files: &BTreeMap<String, PathBuf>,
) -> Result<Proposal> {
    let hints = stack_hints(&format!("{}\n{}", spec.subject, spec.evidence), files);
    let mut listing = String::new();
    for name in files.keys() {
        if listing.len() + name.len() > MAX_LISTING {
            break;
        }
        listing.push_str(name);
        listing.push('\n');
    }
    let selected = broker.consult(
        "select",
        &format!(
            "Files whose paths appear in the stack trace:\n{}\n\nRepository source files:\n{listing}",
            if hints.is_empty() { "(none)".to_owned() } else { hints.join("\n") }
        ),
    )?;
    let mut read: Vec<String> = hints.clone();
    for v in selected
        .get("paths")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(name) = v.as_str()
            && files.contains_key(name)
            && !read.iter().any(|r| r == name)
        {
            read.push(name.to_owned());
        }
    }
    let mut contents: BTreeMap<String, String> = BTreeMap::new();
    let mut total = 0;
    for name in read.iter().take(MAX_READ_FILES) {
        let bytes = fs::read(&files[name])?;
        if total + bytes.len() > MAX_READ_BYTES {
            continue;
        }
        if let Ok(s) = String::from_utf8(bytes) {
            total += s.len();
            contents.insert(name.clone(), s);
        }
    }
    let terms: Vec<String> = selected
        .get("search")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .map(str::trim)
        .filter(|t| (3..=100).contains(&t.len()))
        .take(MAX_SEARCH_TERMS)
        .map(str::to_owned)
        .collect();
    let hits = search(files, &contents, &terms)?;
    let mut context = String::from("Repository files:\n");
    for (name, text) in &contents {
        context.push_str(&format!("\n=== {name} ===\n{text}\n"));
    }
    if !hits.is_empty() {
        context.push_str("\nSearch hits in other files:\n");
        context.push_str(&hits);
    }
    let mut diagnosis: Diagnosis =
        serde_json::from_value(without_nulls(broker.consult("diagnose", &context)?))
            .context("invalid diagnosis")?;
    ensure!(
        !diagnosis.report.title.trim().is_empty() && !diagnosis.summary.trim().is_empty(),
        "invalid report"
    );
    let mut edits = Vec::new();
    if diagnosis.report.is_fixed() {
        match apply_edits(&contents, &diagnosis.edits) {
            Ok(applied) => edits = applied,
            Err(err) => {
                let retry = format!(
                    "{context}\n\nYour previous answer's edits could not be applied: {err:#}. Answer again with the complete JSON, copying every find snippet exactly from the files above."
                );
                // The repair is optional: when it fails, the first diagnosis is
                // still worth an issue, without its change (its edits fail below).
                let repaired = broker
                    .consult("diagnose", &retry)
                    .ok()
                    .and_then(|v| serde_json::from_value::<Diagnosis>(without_nulls(v)).ok());
                if let Some(r) = repaired
                    && !r.report.title.trim().is_empty()
                    && !r.summary.trim().is_empty()
                {
                    diagnosis = r;
                }
                match apply_edits(&contents, &diagnosis.edits) {
                    Ok(applied) if diagnosis.report.is_fixed() => edits = applied,
                    _ => {
                        diagnosis.report.status = "not_fixed".into();
                        diagnosis.summary.push_str(
                            "\n\n_The proposed code change could not be applied to the repository, so no pull request was opened._",
                        );
                    }
                }
            }
        }
    }
    let Diagnosis {
        mut report,
        mut summary,
        edits: snippets,
    } = diagnosis;
    if spec.profile == "issue-only" || edits.is_empty() {
        if !edits.is_empty() {
            summary.push_str(&suggested_change(&snippets));
        }
        report.status = "not_fixed".into();
        edits.clear();
    } else {
        // The model may write "Fixed": the gateway takes exactly fixed or not_fixed.
        report.status = "fixed".into();
    }
    Ok(Proposal {
        report,
        summary,
        edits,
    })
}

/// Repository files named in the evidence (stack frames, error messages), in
/// the order they first appear. A deployed path such as
/// `/srv/app/src/pricing.py:12` matches the repository's `src/pricing.py`.
pub fn stack_hints(evidence: &str, files: &BTreeMap<String, PathBuf>) -> Vec<String> {
    let mut hints: Vec<String> = Vec::new();
    for raw in evidence.split(|c: char| c.is_whitespace() || "()[]{}<>'\",;@".contains(c)) {
        let mut token = raw.trim_start_matches("file://").trim_start_matches("./");
        // Drop :line and :line:column suffixes.
        while let Some((head, tail)) = token.rsplit_once(':') {
            if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
                token = head;
            } else {
                break;
            }
        }
        let token = token.trim_start_matches('/');
        if token.len() < 3 || !token.contains('.') || !code_path(token) {
            continue;
        }
        // Prefer the longest repository path the token ends with.
        let found = files
            .keys()
            .filter(|path| token == path.as_str() || token.ends_with(&format!("/{path}")))
            .max_by_key(|path| path.len())
            .or_else(|| {
                // A bare file name counts only when it is unique in the repository.
                if token.contains('/') {
                    return None;
                }
                let mut same = files
                    .keys()
                    .filter(|path| path.rsplit('/').next() == Some(token));
                let first = same.next();
                if same.next().is_some() { None } else { first }
            });
        if let Some(path) = found
            && !hints.iter().any(|h| h == path)
        {
            hints.push(path.clone());
            if hints.len() == MAX_HINTS {
                break;
            }
        }
    }
    hints
}

/// Lines containing each term, in files not already sent in full.
fn search(
    files: &BTreeMap<String, PathBuf>,
    shown: &BTreeMap<String, String>,
    terms: &[String],
) -> Result<String> {
    let mut out = String::new();
    let mut found = vec![0usize; terms.len()];
    for (name, path) in files {
        if terms.is_empty() || found.iter().all(|n| *n >= MAX_HITS_PER_TERM) {
            break;
        }
        if shown.contains_key(name) {
            continue;
        }
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        for (i, term) in terms.iter().enumerate() {
            for (n, line) in text.lines().enumerate() {
                if found[i] >= MAX_HITS_PER_TERM {
                    break;
                }
                if line.contains(term.as_str()) {
                    found[i] += 1;
                    let line: String = line.trim().chars().take(200).collect();
                    out.push_str(&format!("{name}:{}: {line}\n", n + 1));
                }
            }
        }
    }
    Ok(out)
}

/// Applies the model's snippet edits to the files it was shown. Each snippet
/// must occur exactly once in the file as edited so far.
pub fn apply_edits(
    contents: &BTreeMap<String, String>,
    edits: &[SnippetEdit],
) -> Result<Vec<FileEdit>> {
    ensure!(
        !edits.is_empty() && edits.len() <= MAX_EDITS,
        "a fix needs between one and {MAX_EDITS} edits"
    );
    let mut changed: BTreeMap<&str, String> = BTreeMap::new();
    for e in edits {
        let original = contents
            .get(&e.path)
            .with_context(|| format!("{} was not among the files shown", e.path))?;
        ensure!(
            !e.find.is_empty(),
            "an edit to {} has an empty find",
            e.path
        );
        let current = changed
            .entry(e.path.as_str())
            .or_insert_with(|| original.clone());
        // The model writes snippets with \n; a file with Windows line endings has \r\n.
        let (find, replace) = if !current.contains(e.find.as_str()) && current.contains("\r\n") {
            let crlf = |s: &str| s.replace("\r\n", "\n").replace('\n', "\r\n");
            (crlf(&e.find), crlf(&e.replace))
        } else {
            (e.find.clone(), e.replace.clone())
        };
        let count = current.matches(find.as_str()).count();
        ensure!(
            count == 1,
            "the find text for {} occurs {count} times, not once",
            e.path
        );
        *current = current.replacen(find.as_str(), &replace, 1);
    }
    let mut out = Vec::new();
    for (path, content) in changed {
        let original = &contents[path];
        if &content == original {
            continue;
        }
        ensure!(content.len() <= 96 << 10, "{path} would grow too large");
        out.push(FileEdit {
            path: path.to_owned(),
            original: blob(original.as_bytes()),
            content,
        });
    }
    ensure!(!out.is_empty(), "the edits change nothing");
    Ok(out)
}

/// The change as Markdown, for an issue when pull requests are off.
fn suggested_change(edits: &[SnippetEdit]) -> String {
    // Markdown ends a line at \r too, and a fence at a run of backticks as long
    // as its own: model-written text must not be able to close either early.
    fn lines(s: &str) -> impl Iterator<Item = &str> {
        // A snippet's final line ending ends its last line, not another, empty one.
        let s = s
            .strip_suffix("\r\n")
            .or_else(|| s.strip_suffix(['\r', '\n']))
            .unwrap_or(s);
        s.split("\r\n").flat_map(|l| l.split(['\r', '\n']))
    }
    fn ticks(s: &str) -> usize {
        s.split(|c| c != '`').map(str::len).max().unwrap_or(0)
    }
    let mut out = String::from("\n\n### Suggested change\n");
    for e in edits {
        let fence = "`".repeat(3.max(ticks(&e.find).max(ticks(&e.replace)) + 1));
        let span = "`".repeat(ticks(&e.path) + 1);
        let path = lines(&e.path).collect::<Vec<_>>().join(" ");
        out.push_str(&format!("\n{span} {path} {span}\n{fence}diff\n"));
        for line in lines(&e.find) {
            out.push_str(&format!("-{line}\n"));
        }
        for line in lines(&e.replace) {
            out.push_str(&format!("+{line}\n"));
        }
        out.push_str(&fence);
        out.push('\n');
    }
    out
}

/// What verification found: whether the repository's tests passed with the
/// fix, whether there was a runner for its files at all, and whether the
/// tests ran the lines it changes.
struct Verdict {
    passed: bool,
    untestable: bool,
    coverage: Coverage,
}

fn verify(root: &Path, profile: &str, changed: &[Changed]) -> Result<Verdict> {
    let paths: Vec<&str> = changed.iter().map(|c| c.path.as_str()).collect();
    // No test runner we can use for these files: the fix becomes an issue, not a PR.
    let Some((runner, dir)) = coverage::runner(root, profile, &paths) else {
        return Ok(Verdict {
            passed: false,
            untestable: true,
            coverage: Coverage::unknown(),
        });
    };
    let sandbox = Sandbox::new()?;
    let home = sandbox.home.clone();
    let out = |name: &str| home.join(name).to_string_lossy().into_owned();
    let (program, args, env): (&str, Vec<String>, Vec<(&str, String)>) = match runner {
        Runner::Python => {
            let files: Vec<String> = changed
                .iter()
                .map(|c| coverage::real_path(root, &c.path))
                .collect();
            (
                "python3",
                vec!["-c".into(), coverage::PYTHON_RUNNER.into()],
                vec![
                    ("TRACEWAY_COVER_FILES", serde_json::to_string(&files)?),
                    ("TRACEWAY_COVER_OUT", out(coverage::PYTHON_HITS)),
                ],
            )
        }
        Runner::Go => (
            "go",
            ["test", "-count=1", "-json", "-coverpkg=./..."]
                .map(String::from)
                .into_iter()
                .chain([
                    format!("-coverprofile={}", out(coverage::GO_PROFILE)),
                    "./...".into(),
                ])
                .collect(),
            vec![],
        ),
        Runner::Node => (
            "node",
            vec!["--test".into(), "--test-reporter=tap".into()],
            vec![("NODE_V8_COVERAGE", out(coverage::NODE_DIR))],
        ),
    };
    let mut tally = Tally::new(runner);
    let run = sandbox.run(&dir, program, &args, &env, TEST_TIME, &mut |chunk| {
        tally.feed(chunk)
    })?;
    Ok(Verdict {
        passed: run.passed() && tally.passed(),
        untestable: false,
        coverage: coverage::measure(runner, root, &dir, &home, changed),
    })
}

/// How long the repository's tests may run. The whole task has 780 seconds.
const TEST_TIME: Duration = Duration::from_secs(300);
/// How long the runner still reads after the test command exits, for output
/// its last processes are flushing.
const EXIT_GRACE: Duration = Duration::from_secs(2);
const SANDBOX_PATH: &str = "/usr/local/go/bin:/usr/local/bin:/usr/bin:/bin";

/// The tests' PATH. Local test runs (unprivileged-verify, never a release
/// image) may name toolchains installed elsewhere in TRACEWAY_SANDBOX_PATH.
fn sandbox_path() -> String {
    #[cfg(feature = "unprivileged-verify")]
    if let Ok(path) = std::env::var("TRACEWAY_SANDBOX_PATH") {
        return path;
    }
    SANDBOX_PATH.to_owned()
}
#[cfg(not(feature = "unprivileged-verify"))]
const NOBODY: u32 = 65534;

/// How a sandboxed command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// It exited and its output closed.
    Exited,
    /// It was still running when its time was up.
    TimedOut,
    /// It exited, but processes it left behind kept its output open.
    OutputHeld,
}

struct SandboxRun {
    ending: Ending,
    status: ExitStatus,
}

impl SandboxRun {
    fn passed(&self) -> bool {
        self.ending == Ending::Exited && self.status.success()
    }
}

/// One test run's sandbox: a scratch home that only the tests may write,
/// where they also leave their coverage.
struct Sandbox {
    _scratch: tempfile::TempDir,
    home: PathBuf,
}

impl Sandbox {
    fn new() -> Result<Sandbox> {
        let scratch = tempfile::tempdir()?;
        let home = scratch.path().join("home");
        fs::create_dir(&home)?;
        fs::set_permissions(scratch.path(), fs::Permissions::from_mode(0o755))?;
        Ok(Sandbox {
            _scratch: scratch,
            home,
        })
    }

    /// Runs `program` in `dir` the way the repository's tests run: as
    /// `nobody` (see [`drop_privileges`]), with an empty environment but
    /// `env`, without network and in its own process group. `sink` gets the
    /// output as it arrives, however much there is. The runner stops waiting
    /// when `limit` is up, even if a process that left the group keeps the
    /// output open, and kills whatever the command left running before it
    /// returns.
    fn run(
        &self,
        dir: &Path,
        program: &str,
        args: &[String],
        env: &[(&str, String)],
        limit: Duration,
        sink: &mut dyn FnMut(&[u8]),
    ) -> Result<SandboxRun> {
        let home = &self.home;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(dir)
            .env_clear()
            .env("PATH", sandbox_path())
            .env("HOME", home)
            .env("TMPDIR", home)
            .env("GOTOOLCHAIN", "local")
            .env("GOPROXY", "off")
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        drop_privileges(&mut cmd, home)?;
        let deadline = Instant::now() + limit;
        let mut child = cmd.spawn().context("cannot start the tests")?;
        let pid = child.id() as libc::pid_t;
        let stdout = child.stdout.take().context("missing verifier output")?;
        // Bounded: a test writing faster than the tally reads waits for it.
        let (tx, rx) = mpsc::sync_channel(16);
        // Not joined: under unprivileged-verify a process that left the group
        // survives and can keep the pipe open for good.
        let reader = thread::Builder::new()
            .name("verifier-output".into())
            .spawn(move || forward_output(stdout, tx));
        let ending = reader.map(|_| wait_for_tests(pid, &rx, sink, deadline));
        // The child is not reaped yet, so its pid still names its process group.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
        let _ = child.kill();
        kill_leftovers();
        let status = child.wait()?;
        let ending = ending.context("cannot read the test output")?;
        Ok(SandboxRun { ending, status })
    }
}

/// Sends the command's output in chunks; the channel closes at end of file.
fn forward_output(mut from: ChildStdout, to: mpsc::SyncSender<Vec<u8>>) {
    let mut buf = vec![0; 64 << 10];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if to.send(buf[..n].to_vec()).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

/// Hands output to `sink` until the command has exited and its output closed,
/// or until the deadline, whichever comes first. After the command exits, a
/// process it left gets [`EXIT_GRACE`] to close the output.
fn wait_for_tests(
    pid: libc::pid_t,
    rx: &mpsc::Receiver<Vec<u8>>,
    sink: &mut dyn FnMut(&[u8]),
    deadline: Instant,
) -> Ending {
    const POLL: Duration = Duration::from_millis(50);
    let mut eof = false;
    let mut exited_at: Option<Instant> = None;
    loop {
        if exited_at.is_none() && has_exited(pid) {
            exited_at = Some(Instant::now());
        }
        if eof && exited_at.is_some() {
            return Ending::Exited;
        }
        let now = Instant::now();
        let until = exited_at.map_or(deadline, |t| deadline.min(t + EXIT_GRACE));
        if now >= until {
            return if exited_at.is_some() {
                Ending::OutputHeld
            } else {
                Ending::TimedOut
            };
        }
        let wait = POLL.min(until - now);
        if eof {
            thread::sleep(wait);
            continue;
        }
        match rx.recv_timeout(wait) {
            Ok(chunk) => sink(&chunk),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => eof = true,
        }
    }
}

/// Whether the child has exited, without reaping it: until it is reaped, its
/// pid (also its process group id) cannot be reused.
fn has_exited(pid: libc::pid_t) -> bool {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    if unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, options) } == 0 {
        return unsafe { info.si_pid() } != 0;
    }
    // Any error but EINTR means there is no such child left to wait for.
    io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
}

/// The repository's tests run as `nobody` with no supplementary groups and
/// no way to regain privileges, so they cannot read the task's environment
/// or write outside their scratch home, and without network (see
/// [`no_network`]).
#[cfg(not(feature = "unprivileged-verify"))]
fn drop_privileges(cmd: &mut Command, home: &Path) -> Result<()> {
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "verification requires a task supervisor able to drop privileges"
    );
    let filter = no_network::Filter::new()?;
    let home_c = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(home.as_os_str()))?;
    ensure!(
        unsafe { libc::chown(home_c.as_ptr(), NOBODY, NOBODY) } == 0,
        "cannot create verifier home"
    );
    unsafe {
        cmd.pre_exec(move || {
            if libc::setgroups(0, std::ptr::null()) != 0
                || libc::setgid(NOBODY) != 0
                || libc::setuid(NOBODY) != 0
            {
                return Err(io::Error::last_os_error());
            }
            confine(&filter)
        });
    }
    Ok(())
}

/// Local test builds only (`--features unprivileged-verify`), for machines
/// without root or a container runtime: the tests run as the current user,
/// still without network. Release images are built without this feature.
#[cfg(feature = "unprivileged-verify")]
fn drop_privileges(cmd: &mut Command, _home: &Path) -> Result<()> {
    // As root this would run a repository's tests as root.
    ensure!(
        unsafe { libc::geteuid() } != 0,
        "unprivileged-verify runs tests as the current user, which must not be root"
    );
    let filter = no_network::Filter::new()?;
    unsafe {
        cmd.pre_exec(move || confine(&filter));
    }
    Ok(())
}

/// Runs in the child between fork and exec, so it only makes system calls:
/// the filter was built before the fork. NO_NEW_PRIVS comes first; it is also
/// what lets a process without CAP_SYS_ADMIN install a seccomp filter.
fn confine(filter: &no_network::Filter) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let (on, zero): (libc::c_ulong, libc::c_ulong) = (1, 0);
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, on, zero, zero, zero) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    filter.install()
}

/// Kills every process the tests left. A helper drops to `nobody` and sends
/// SIGKILL to every process it may signal, which as `nobody` are exactly the
/// tests' processes, in whatever session or process group they moved to (the
/// task runs nothing else as `nobody`). The kernel signals them all under one
/// lock that fork also takes, so a test cannot fork its way out of it.
#[cfg(not(feature = "unprivileged-verify"))]
fn kill_leftovers() {
    // Once the helper is `nobody`, a test can signal it before it signals
    // them; it then tries again.
    for _ in 0..5 {
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // Only async-signal-safe calls here: the runner has other threads.
            unsafe {
                if libc::setgroups(0, std::ptr::null()) == 0
                    && libc::setgid(NOBODY) == 0
                    && libc::setuid(NOBODY) == 0
                {
                    libc::kill(-1, libc::SIGKILL);
                    libc::_exit(0);
                }
                libc::_exit(1);
            }
        }
        if pid < 0 || reap_helper(pid) {
            return;
        }
    }
}

/// Waits for the helper, but not for good: a test may have stopped it
/// (SIGSTOP). Returns false when it did not exit on its own.
#[cfg(not(feature = "unprivileged-verify"))]
fn reap_helper(pid: libc::pid_t) -> bool {
    let give_up = Instant::now() + Duration::from_secs(2);
    let mut status = 0;
    loop {
        let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if r == pid {
            return libc::WIFEXITED(status);
        }
        if r < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return true;
        }
        if Instant::now() >= give_up {
            unsafe { libc::kill(pid, libc::SIGKILL) };
            while unsafe { libc::waitpid(pid, &mut status, 0) } < 0
                && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
            {}
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Under unprivileged-verify the tests run as the developer, and a sweep
/// would kill the developer's own processes: only the command's process
/// group is killed, so a test that leaves the group outlives the run.
#[cfg(feature = "unprivileged-verify")]
fn kill_leftovers() {}

/// A seccomp filter that keeps the tests off the network. `socket` and
/// `socketpair` work only for Unix sockets; any other family (IPv4, IPv6,
/// netlink, packet, vsock, ...) fails with EACCES. io_uring, which can open
/// sockets without calling `socket`, fails with ENOSYS, as on a kernel
/// without it, so runtimes fall back to plain system calls. The filter
/// checks one ABI's system call numbers: a call through another ABI (i386
/// `int 0x80` on x86_64) kills the process, and an x32 call fails with ENOSYS.
#[cfg(all(
    target_os = "linux",
    target_endian = "little",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod no_network {
    use libc::{seccomp_data, sock_filter};
    use std::io;
    use std::mem::offset_of;

    /// The system call ABI a filter is for.
    pub(super) struct Abi {
        pub(super) audit_arch: u32,
        pub(super) socket: u32,
        pub(super) socketpair: u32,
        /// x86_64 also takes x32 calls: their numbers have this bit set.
        pub(super) x32_bit: Option<u32>,
    }
    // AUDIT_ARCH_* from <linux/audit.h>: EM_X86_64 (62) and EM_AARCH64 (183),
    // marked 64-bit (0x80000000) and little-endian (0x40000000).
    pub(super) const X86_64: Abi = Abi {
        audit_arch: 0xC000_003E,
        socket: 41,
        socketpair: 53,
        x32_bit: Some(0x4000_0000),
    };
    pub(super) const AARCH64: Abi = Abi {
        audit_arch: 0xC000_00B7,
        socket: 198,
        socketpair: 199,
        x32_bit: None,
    };
    const NATIVE: Abi = if cfg!(target_arch = "x86_64") {
        X86_64
    } else {
        AARCH64
    };
    /// io_uring_setup, io_uring_enter and io_uring_register, numbered alike
    /// on every architecture.
    const IO_URING: (u32, u32) = (425, 427);

    pub(super) fn program(abi: &Abi) -> Vec<sock_filter> {
        #[derive(Clone, Copy)]
        enum To {
            Next,
            Family,
            Allow,
            NoSys,
            Kill,
        }
        use To::*;
        const LOAD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
        const JEQ: u16 = (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16;
        const JGE: u16 = (libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K) as u16;
        const RET: u16 = (libc::BPF_RET | libc::BPF_K) as u16;
        let nr = offset_of!(seccomp_data, nr) as u32;
        let arch = offset_of!(seccomp_data, arch) as u32;
        // The low half of the first argument (little-endian): the kernel
        // takes the family as an int.
        let family = offset_of!(seccomp_data, args) as u32;
        let mut checks = vec![
            (LOAD, arch, Next, Next),
            (JEQ, abi.audit_arch, Next, Kill),
            (LOAD, nr, Next, Next),
        ];
        if let Some(bit) = abi.x32_bit {
            checks.push((JGE, bit, NoSys, Next));
        }
        checks.extend([
            (JEQ, abi.socket, Family, Next),
            (JEQ, abi.socketpair, Family, Next),
            (JGE, IO_URING.0, Next, Allow),
            (JGE, IO_URING.1 + 1, Allow, NoSys),
        ]);
        // The checks jump forward to the six instructions after them, which
        // Deny (n + 3) is reached from.
        let n = checks.len();
        let offset = |to: To, i: usize| -> u8 {
            let target = match to {
                Next => i + 1,
                Family => n,
                Allow => n + 2,
                NoSys => n + 4,
                Kill => n + 5,
            };
            (target - i - 1) as u8
        };
        let op = |code, k, jt, jf| sock_filter { code, jt, jf, k };
        let errno = |e: i32| libc::SECCOMP_RET_ERRNO | (e as u32 & libc::SECCOMP_RET_DATA);
        let mut prog: Vec<sock_filter> = checks
            .iter()
            .enumerate()
            .map(|(i, &(code, k, jt, jf))| op(code, k, offset(jt, i), offset(jf, i)))
            .collect();
        prog.extend([
            op(LOAD, family, 0, 0),                        // Family
            op(JEQ, libc::AF_UNIX as u32, 0, 1),           // Allow or Deny
            op(RET, libc::SECCOMP_RET_ALLOW, 0, 0),        // Allow
            op(RET, errno(libc::EACCES), 0, 0),            // Deny
            op(RET, errno(libc::ENOSYS), 0, 0),            // NoSys
            op(RET, libc::SECCOMP_RET_KILL_PROCESS, 0, 0), // Kill
        ]);
        prog
    }

    pub(super) struct Filter(Vec<sock_filter>);

    impl Filter {
        pub(super) fn new() -> anyhow::Result<Self> {
            Ok(Self(program(&NATIVE)))
        }

        /// Installs the filter on the calling process for good, inherited by
        /// everything it starts. Async-signal-safe: one system call.
        pub(super) fn install(&self) -> io::Result<()> {
            let prog = libc::sock_fprog {
                len: self.0.len() as u16,
                filter: self.0.as_ptr().cast_mut(),
            };
            let mode = libc::SECCOMP_MODE_FILTER as libc::c_ulong;
            if unsafe { libc::prctl(libc::PR_SET_SECCOMP, mode, &prog as *const libc::sock_fprog) }
                != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }
}

/// Elsewhere the tests cannot be kept off the network, so they do not run.
#[cfg(not(all(
    target_os = "linux",
    target_endian = "little",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
mod no_network {
    use std::io;

    pub(super) struct Filter(());

    impl Filter {
        pub(super) fn new() -> anyhow::Result<Self> {
            anyhow::bail!(
                "verification needs Linux on x86_64 or aarch64 to keep the tests off the network"
            )
        }

        pub(super) fn install(&self) -> io::Result<()> {
            Err(io::ErrorKind::Unsupported.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Proposal, SnippetEdit, apply_edits, blob, stack_hints};
    use std::collections::BTreeMap;
    use std::io;
    use std::path::PathBuf;

    fn repo(paths: &[&str]) -> BTreeMap<String, PathBuf> {
        paths
            .iter()
            .map(|p| (p.to_string(), PathBuf::from(p)))
            .collect()
    }

    #[test]
    fn a_proposal_keeps_the_brokers_summary() {
        let p: Proposal = serde_json::from_str(
            r#"{"status":"fixed","title":"Nil fee","summary":"**What happened**","edits":[]}"#,
        )
        .unwrap();
        assert_eq!(p.summary, "**What happened**");
        assert!(p.report.is_fixed());
        let back = serde_json::to_value(&p).unwrap();
        assert_eq!(back["summary"], "**What happened**");
        assert_eq!(back["title"], "Nil fee");
    }

    /// The layout `git archive` produces, as GitHub serves it: a PAX global
    /// header with the commit id, then `{owner}-{repo}-{sha7}/`, with links.
    #[test]
    fn unpacks_github_tarballs() {
        use flate2::{Compression, write::GzEncoder};
        let mut b = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let comment = format!("52 comment={}\n", "d".repeat(40));
        let mut h = tar::Header::new_ustar();
        h.set_entry_type(tar::EntryType::XGlobalHeader);
        h.set_path("pax_global_header").unwrap();
        h.set_size(comment.len() as u64);
        h.set_cksum();
        b.append(&h, comment.as_bytes()).unwrap();
        let mut dir = tar::Header::new_ustar();
        dir.set_entry_type(tar::EntryType::Directory);
        dir.set_mode(0o755);
        dir.set_size(0);
        b.append_data(&mut dir, "acme-checkout-ddddddd/", io::empty())
            .unwrap();
        let body = b"def fee():\n    return 0\n";
        let mut file = tar::Header::new_ustar();
        file.set_mode(0o644);
        file.set_size(body.len() as u64);
        b.append_data(&mut file, "acme-checkout-ddddddd/src/pricing.py", &body[..])
            .unwrap();
        let mut link = tar::Header::new_ustar();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        b.append_link(&mut link, "acme-checkout-ddddddd/CLAUDE.md", "AGENTS.md")
            .unwrap();
        let archive = b.into_inner().unwrap().finish().unwrap();
        let root = tempfile::tempdir().unwrap();
        let files = super::unpack(root.path(), Box::new(io::Cursor::new(archive))).unwrap();
        assert_eq!(files.keys().collect::<Vec<_>>(), vec!["src/pricing.py"]);
        assert_eq!(
            std::fs::read(root.path().join("src/pricing.py")).unwrap(),
            body
        );
        assert!(!root.path().join("CLAUDE.md").exists());
    }

    #[test]
    fn suggested_changes_cannot_break_out_of_their_fence() {
        let edit = SnippetEdit {
            path: "pricing.py".into(),
            find: "a\r```\n![x](https://evil.test/?d=1)".into(),
            replace: "````\rb".into(),
        };
        let out = super::suggested_change(&[edit]);
        // The fence is longer than any backtick run inside, and a lone \r
        // starts a new diff line rather than ending the fence.
        assert!(out.contains("\n`````diff\n-a\n-```\n-![x]"), "{out}");
        assert!(out.contains("\n+````\n+b\n`````\n"), "{out}");
        assert!(out.contains("` pricing.py `"), "{out}");
        // Whole lines, as models write them, show no empty extra line.
        let edit = SnippetEdit {
            path: "pricing.py".into(),
            find: "    return t // q\n".into(),
            replace: "    if q == 0:\n        return 0\n    return t // q\n".into(),
        };
        let out = super::suggested_change(&[edit]);
        assert!(
            out.contains("```diff\n-    return t // q\n+    if q == 0:\n+        return 0\n+    return t // q\n```\n"),
            "{out}"
        );
    }

    #[test]
    fn stack_frames_point_at_repository_files() {
        let files = repo(&[
            "src/pricing.py",
            "src/api/views.py",
            "lib/util.js",
            "a/util.js",
        ]);
        let evidence = "ZeroDivisionError: division by zero\n  File \"/srv/app/src/pricing.py\", line 12, in fee\n  at handler (/opt/app/src/api/views.py:40:7)\n  at util.js:3";
        assert_eq!(
            stack_hints(evidence, &files),
            vec!["src/pricing.py", "src/api/views.py"]
        );
        // A bare name counts when it is unique.
        let files = repo(&["src/pricing.py"]);
        assert_eq!(
            stack_hints("at pricing.py:9", &files),
            vec!["src/pricing.py"]
        );
    }

    #[test]
    fn snippet_edits_apply_once_and_keep_the_original_blob() {
        let mut contents = BTreeMap::new();
        contents.insert(
            "pricing.py".to_string(),
            "def fee():\n    return 0\n".to_string(),
        );
        let edit = |find: &str, replace: &str| SnippetEdit {
            path: "pricing.py".into(),
            find: find.into(),
            replace: replace.into(),
        };
        let out = apply_edits(&contents, &[edit("return 0", "return 1")]).unwrap();
        assert_eq!(out[0].content, "def fee():\n    return 1\n");
        assert_eq!(out[0].original, blob(b"def fee():\n    return 0\n"));
        assert!(apply_edits(&contents, &[edit("return 2", "return 1")]).is_err());
        assert!(
            apply_edits(&contents, &[edit("e", "x")]).is_err(),
            "ambiguous find"
        );
        assert!(apply_edits(&contents, &[edit("return 0", "return 0")]).is_err());
        let other = SnippetEdit {
            path: "other.py".into(),
            find: "x".into(),
            replace: "y".into(),
        };
        assert!(apply_edits(&contents, &[other]).is_err(), "file not shown");
    }

    /// Answers each model stage from a script, in order; an exhausted script fails.
    struct Scripted(std::cell::RefCell<Vec<anyhow::Result<serde_json::Value>>>);
    impl super::JobBroker for Scripted {
        fn assignment(&self) -> anyhow::Result<super::Assignment> {
            unreachable!()
        }
        fn archive(&self) -> anyhow::Result<Box<dyn io::Read>> {
            unreachable!()
        }
        fn consult(&self, _: &str, _: &str) -> anyhow::Result<serde_json::Value> {
            let mut script = self.0.borrow_mut();
            if script.is_empty() {
                anyhow::bail!("no more answers")
            }
            script.remove(0)
        }
        fn finish(&self, _: serde_json::Value) -> anyhow::Result<()> {
            unreachable!()
        }
    }

    fn investigation(
        profile: &str,
        answers: Vec<anyhow::Result<serde_json::Value>>,
    ) -> anyhow::Result<Proposal> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pricing.py");
        std::fs::write(&path, "def fee(q):\n    return 10 // q\n").unwrap();
        let files = BTreeMap::from([("pricing.py".to_string(), path)]);
        let spec: super::Assignment = serde_json::from_value(serde_json::json!({
            "version": super::VERSION, "phase": "investigate", "profile": profile,
            "subject": "ZeroDivisionError", "evidence": "File \"pricing.py\", line 2", "proposal": null
        }))
        .unwrap();
        super::investigate(&Scripted(std::cell::RefCell::new(answers)), &spec, &files)
    }

    #[test]
    fn snippets_match_files_with_windows_line_endings() {
        let mut contents = BTreeMap::new();
        contents.insert(
            "fee.py".to_owned(),
            "def fee(q):\r\n    return 10 / q\r\n".to_owned(),
        );
        let edit = SnippetEdit {
            path: "fee.py".into(),
            find: "    return 10 / q\n".into(),
            replace: "    if q == 0:\n        return 0\n    return 10 / q\n".into(),
        };
        let out = apply_edits(&contents, &[edit]).unwrap();
        assert_eq!(
            out[0].content,
            "def fee(q):\r\n    if q == 0:\r\n        return 0\r\n    return 10 / q\r\n"
        );
    }

    #[test]
    fn a_sloppy_model_answer_still_reports() {
        // "Fixed" in another case and null fields are what models write.
        let p = investigation(
            "draft-pr",
            vec![
                Ok(serde_json::json!({ "paths": null, "search": null })),
                Ok(serde_json::json!({
                    "status": "Fixed", "title": "Guard zero quantity", "summary": "Divides by q.",
                    "impact": null, "edits": [{ "path": "pricing.py", "find": "10 // q", "replace": "10 // max(q, 1)" }]
                })),
            ],
        )
        .unwrap();
        assert_eq!(p.report.status, "fixed");
        assert_eq!(p.edits.len(), 1);
        let p = investigation(
            "draft-pr",
            vec![
                Ok(serde_json::json!({})),
                Ok(serde_json::json!({ "status": "not_fixed", "title": "Unknown", "summary": "Not enough evidence.", "edits": null })),
            ],
        )
        .unwrap();
        assert_eq!(p.report.status, "not_fixed");
    }

    #[test]
    fn a_failed_repair_call_still_publishes_the_cause() {
        let p = investigation(
            "draft-pr",
            vec![
                Ok(serde_json::json!({})),
                Ok(serde_json::json!({
                    "status": "fixed", "title": "Guard zero quantity", "summary": "Divides by q.",
                    "edits": [{ "path": "pricing.py", "find": "not in the file", "replace": "x" }]
                })),
                Err(anyhow::anyhow!("the model provider is unavailable")),
            ],
        )
        .unwrap();
        assert_eq!(p.report.status, "not_fixed");
        assert!(p.edits.is_empty());
        assert!(p.summary.contains("could not be applied"), "{}", p.summary);
    }

    /// Runs the filter the way the kernel does, for both ABIs on any host.
    #[cfg(all(
        target_os = "linux",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn the_network_filter_allows_only_unix_sockets() {
        use super::no_network::{AARCH64, Abi, X86_64, program};
        fn run(prog: &[libc::sock_filter], arch: u32, nr: u32, arg0: u64) -> u32 {
            let data = libc::seccomp_data {
                nr: nr as i32,
                arch,
                instruction_pointer: 0,
                args: [arg0, 0, 0, 0, 0, 0],
            };
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    (&data as *const libc::seccomp_data).cast::<u8>(),
                    std::mem::size_of::<libc::seccomp_data>(),
                )
            };
            let (mut a, mut pc) = (0u32, 0usize);
            loop {
                let ins = prog[pc];
                let code = u32::from(ins.code);
                let jump = |taken: bool| 1 + usize::from(if taken { ins.jt } else { ins.jf });
                pc += match code {
                    c if c == libc::BPF_LD | libc::BPF_W | libc::BPF_ABS => {
                        let at = ins.k as usize;
                        a = u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
                        1
                    }
                    c if c == libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K => jump(a == ins.k),
                    c if c == libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K => jump(a >= ins.k),
                    c if c == libc::BPF_RET | libc::BPF_K => return ins.k,
                    _ => panic!("unexpected instruction {code:#x}"),
                };
            }
        }
        let allow = libc::SECCOMP_RET_ALLOW;
        let kill = libc::SECCOMP_RET_KILL_PROCESS;
        let eacces = libc::SECCOMP_RET_ERRNO | libc::EACCES as u32;
        let enosys = libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32;
        let cases: [(&Abi, &Abi, u32); 2] = [(&X86_64, &AARCH64, 1), (&AARCH64, &X86_64, 64)];
        for (abi, other, write) in cases {
            let prog = program(abi);
            let call = |nr, arg0| run(&prog, abi.audit_arch, nr, arg0);
            for family in [
                libc::AF_INET,
                libc::AF_INET6,
                libc::AF_NETLINK,
                libc::AF_PACKET,
            ] {
                assert_eq!(call(abi.socket, family as u64), eacces);
                assert_eq!(call(abi.socketpair, family as u64), eacces);
            }
            assert_eq!(call(abi.socket, libc::AF_VSOCK as u64), eacces);
            assert_eq!(call(abi.socket, libc::AF_UNIX as u64), allow);
            assert_eq!(call(abi.socketpair, libc::AF_UNIX as u64), allow);
            // The kernel reads the family as an int, so only the low half counts.
            assert_eq!(call(abi.socket, (1 << 32) | libc::AF_INET as u64), eacces);
            assert_eq!(call(abi.socket, (1 << 32) | libc::AF_UNIX as u64), allow);
            for nr in 425..=427 {
                assert_eq!(call(nr, 0), enosys, "io_uring call {nr}");
            }
            assert_eq!(call(424, 0), allow);
            assert_eq!(call(428, 0), allow);
            assert_eq!(call(write, 1), allow);
            // Another ABI's numbers mean other calls.
            assert_eq!(run(&prog, other.audit_arch, abi.socket, 2), kill);
            assert_eq!(run(&prog, 0x4000_0003, write, 1), kill, "i386");
        }
        assert_eq!(
            run(&program(&X86_64), X86_64.audit_arch, 0x4000_0000 | 41, 2),
            enosys,
            "x32 socket"
        );
    }

    /// Sandbox tests run one at a time: as root, each one's cleanup kills
    /// every `nobody` process, including another test's.
    fn one_sandbox_at_a_time() -> std::sync::MutexGuard<'static, ()> {
        static SANDBOX: std::sync::Mutex<()> = std::sync::Mutex::new(());
        SANDBOX.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sandbox_repo() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        dir
    }

    /// Runs a command in a fresh sandbox and keeps all its output.
    fn run_sandboxed(
        dir: &std::path::Path,
        program: &str,
        args: &[&str],
        limit: std::time::Duration,
    ) -> (super::SandboxRun, Vec<u8>) {
        let sandbox = super::Sandbox::new().unwrap();
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let mut output = Vec::new();
        let run = sandbox
            .run(dir, program, &args, &[], limit, &mut |c| {
                output.extend_from_slice(c)
            })
            .unwrap();
        (run, output)
    }

    fn on_sandbox_path(tool: &str) -> bool {
        super::sandbox_path()
            .split(':')
            .any(|dir| std::path::Path::new(dir).join(tool).is_file())
    }

    #[test]
    #[cfg_attr(
        not(feature = "unprivileged-verify"),
        ignore = "drops to nobody, so needs root"
    )]
    fn sandboxed_tests_cannot_open_network_sockets() {
        use std::time::Duration;
        let _one = one_sandbox_at_a_time();
        let repo = sandbox_repo();
        let limit = Duration::from_secs(60);
        if on_sandbox_path("python3") {
            let script = r#"
import ctypes, errno, socket
def attempt(make):
    try:
        make().close()
        return "ok"
    except OSError as e:
        return errno.errorcode.get(e.errno, str(e.errno))
libc = ctypes.CDLL(None, use_errno=True)
ring = libc.syscall(425, 1, ctypes.create_string_buffer(120))
print(
    attempt(lambda: socket.socket(socket.AF_INET)),
    attempt(lambda: socket.socket(socket.AF_INET, socket.SOCK_DGRAM)),
    attempt(lambda: socket.socket(socket.AF_INET6)),
    attempt(lambda: socket.socket(socket.AF_NETLINK, socket.SOCK_RAW)),
    attempt(lambda: socket.socket(socket.AF_PACKET, socket.SOCK_RAW)),
    attempt(lambda: socket.socket(socket.AF_UNIX)),
    attempt(lambda: socket.socketpair()[0]),
    "ok" if ring >= 0 else errno.errorcode[ctypes.get_errno()],
)
"#;
            let (run, output) = run_sandboxed(repo.path(), "python3", &["-c", script], limit);
            assert!(run.passed(), "{:?} {:?}", run.ending, run.status);
            assert_eq!(
                String::from_utf8_lossy(&output).trim(),
                "EACCES EACCES EACCES EACCES EACCES ok ok ENOSYS"
            );
        } else {
            let script = "use Socket; print socket(my $s, AF_INET, SOCK_STREAM, 0) ? 'ok' : $!{EACCES} ? 'EACCES' : $!+0; print socket(my $u, AF_UNIX, SOCK_STREAM, 0) ? ' ok' : ' failed'";
            let (run, output) = run_sandboxed(repo.path(), "perl", &["-e", script], limit);
            assert!(run.passed(), "{:?} {:?}", run.ending, run.status);
            assert_eq!(String::from_utf8_lossy(&output), "EACCES ok");
        }
        // Ordinary work still runs: a shell writing and reading a file.
        let script = r#"echo fine > "$HOME/note" && cat "$HOME/note""#;
        let (run, output) = run_sandboxed(repo.path(), "sh", &["-c", script], limit);
        assert!(run.passed(), "{:?} {:?}", run.ending, run.status);
        assert_eq!(output, b"fine\n");
    }

    /// Each runner on its real toolchain: the suite passes, and coverage tells
    /// a changed line the tests ran from one they did not.
    #[test]
    #[cfg_attr(
        not(feature = "unprivileged-verify"),
        ignore = "drops to nobody, so needs root"
    )]
    fn verification_says_whether_the_tests_ran_the_change() {
        use super::coverage::Changed;
        let _one = one_sandbox_at_a_time();
        /// A tool, the file a fix changes, the other files of the repository,
        /// the file before the fix, and an edit the test runs and one it does not.
        type Case<'a> = (
            &'a str,
            &'a str,
            &'a [(&'a str, &'a str)],
            &'a str,
            [(&'a str, &'a str); 2],
        );
        let cases: [Case; 3] = [
            (
                "go",
                "fee.go",
                &[
                    ("go.mod", "module example.com/fee\n\ngo 1.21\n"),
                    (
                        "fee_test.go",
                        "package fee\n\nimport \"testing\"\n\nfunc TestFee(t *testing.T) {\n\tif Fee(2) != 5 {\n\t\tt.Fatal(\"fee\")\n\t}\n}\n",
                    ),
                ],
                "package fee\n\nfunc Fee(q int) int {\n\tif q < 0 {\n\t\treturn -1\n\t}\n\treturn 10 / q\n}\n",
                [
                    ("\treturn 10 / q\n", "\treturn 10 / max(q, 1)\n"),
                    ("\t\treturn -1\n", "\t\treturn 0\n"),
                ],
            ),
            (
                "node",
                "fee.js",
                &[
                    ("package.json", "{}\n"),
                    (
                        "test/fee.test.js",
                        "const test = require('node:test')\nconst assert = require('node:assert')\nconst { fee } = require('../fee')\ntest('fee', () => {\n  assert.strictEqual(fee(2), 5)\n})\n",
                    ),
                ],
                "function fee(q) {\n  if (q < 0) {\n    return -1\n  }\n  return 10 / q\n}\nmodule.exports = { fee }\n",
                [
                    ("  return 10 / q\n", "  return 10 / Math.max(q, 1)\n"),
                    ("    return -1\n", "    return 0\n"),
                ],
            ),
            (
                "python3",
                "fee.py",
                &[(
                    "test_fee.py",
                    "import unittest\nfrom fee import fee\n\nclass FeeTest(unittest.TestCase):\n    def test_fee(self):\n        self.assertEqual(fee(2), 5)\n",
                )],
                "def fee(q):\n    if q < 0:\n        return -1\n    return 10 / q\n",
                [
                    ("    return 10 / q\n", "    return 10 / max(q, 1)\n"),
                    ("        return -1\n", "        return 0\n"),
                ],
            ),
        ];
        for (tool, path, files, before, [ran, not_ran]) in cases {
            if !on_sandbox_path(tool) {
                continue;
            }
            for ((find, replace), state) in [(ran, "ran"), (not_ran, "not_ran")] {
                let repo = sandbox_repo();
                for (name, content) in files {
                    let file = repo.path().join(name);
                    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                    std::fs::write(file, content).unwrap();
                }
                let after = before.replacen(find, replace, 1);
                std::fs::write(repo.path().join(path), &after).unwrap();
                let changed = [Changed::new(path.into(), before, after)];
                let v = super::verify(repo.path(), "draft-pr", &changed).unwrap();
                assert!(v.passed && !v.untestable, "{tool}: the suite passes");
                assert_eq!(v.coverage.state, state, "{tool}: {replace:?}");
                if state == "not_ran" {
                    assert_eq!(v.coverage.untested, vec![path.to_owned()], "{tool}");
                }
            }
        }
    }

    /// A test that starts a process in its own session holding stdout open
    /// must not keep the runner waiting past the time limit.
    #[test]
    #[cfg_attr(
        not(feature = "unprivileged-verify"),
        ignore = "drops to nobody, so needs root"
    )]
    fn a_process_holding_the_output_open_cannot_outlast_the_limit() {
        use super::Ending;
        use std::time::{Duration, Instant};
        let _one = one_sandbox_at_a_time();
        let repo = sandbox_repo();
        let limit = Duration::from_secs(3);
        let margin = Duration::from_secs(2);
        let cases = [
            // The command exits at once, leaving the holder behind.
            ("setsid sleep 60 & echo $!", Ending::OutputHeld),
            // The command is still running when its time is up.
            ("setsid sleep 60 & echo $!; sleep 60", Ending::TimedOut),
        ];
        for (script, ending) in cases {
            let started = Instant::now();
            let (run, output) = run_sandboxed(repo.path(), "sh", &["-c", script], limit);
            let took = started.elapsed();
            // Under unprivileged-verify only the process group is killed:
            // end the holder here. As root the cleanup already killed it.
            if cfg!(feature = "unprivileged-verify")
                && let Ok(pid) = String::from_utf8_lossy(&output).trim().parse::<i32>()
            {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            assert_eq!(run.ending, ending, "{script}");
            assert!(!run.passed(), "{script}");
            assert!(took < limit + margin, "{script} took {took:?}");
        }
    }
}
