//! What a verification run says beyond its exit status: whether a real test
//! passed (read from the output as it streams), and whether the tests ran the
//! lines the fix changes (read from each language's own coverage data).
//!
//! The test process writes the coverage data, so it is untrusted: it decides
//! only what the pull request says about coverage, never whether it opens.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// The test runners verification uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Runner {
    Go,
    Node,
    Python,
}

impl Runner {
    pub fn profile(self) -> &'static str {
        match self {
            Runner::Go => "go-test",
            Runner::Node => "node-test",
            Runner::Python => "python-unittest",
        }
    }

    fn of(path: &str) -> Option<Runner> {
        match Path::new(path).extension()?.to_str()? {
            "go" => Some(Runner::Go),
            "js" | "mjs" | "cjs" => Some(Runner::Node),
            "py" => Some(Runner::Python),
            _ => None,
        }
    }

    /// The files that mark a package of this language.
    fn markers(self) -> &'static [&'static str] {
        match self {
            Runner::Go => &["go.mod"],
            Runner::Node => &["package.json"],
            Runner::Python => &["pyproject.toml", "setup.py", "setup.cfg"],
        }
    }
}

/// The runner for the edited files, and the directory it runs in. Every
/// edited file must be in the one language the runner tests, and they are
/// tested from the nearest directory above them holding that language's
/// project file (the repository root when Node or Python has none): in a
/// monorepo a fix is tested by its own package's tests, never by another
/// language's. `profile` is `draft-pr`, or a runner the project asked for.
pub fn runner(root: &Path, profile: &str, paths: &[&str]) -> Option<(Runner, PathBuf)> {
    let runner = Runner::of(paths.first()?)?;
    if paths.iter().any(|p| Runner::of(p) != Some(runner))
        || (profile != "draft-pr" && profile != runner.profile())
    {
        return None;
    }
    let mut dir: Option<PathBuf> = None;
    for path in paths {
        let found = nearest(root, path, runner.markers()).or_else(|| match runner {
            // Go cannot test a file outside a module.
            Runner::Go => None,
            Runner::Node | Runner::Python => Some(root.to_path_buf()),
        })?;
        match &dir {
            Some(d) if *d != found => return None,
            _ => dir = Some(found),
        }
    }
    Some((runner, dir?))
}

fn nearest(root: &Path, path: &str, markers: &[&str]) -> Option<PathBuf> {
    let mut dir = root.join(path);
    while dir.pop() && dir.starts_with(root) {
        if markers.iter().any(|m| dir.join(m).is_file()) {
            return Some(dir);
        }
    }
    None
}

/// An edited file and the lines of its new content the edit changed
/// (1-based, inclusive). A pure deletion is the line now where it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    pub path: String,
    pub content: String,
    pub lines: Vec<(usize, usize)>,
}

impl Changed {
    pub fn new(path: String, before: &str, content: String) -> Changed {
        let lines = changed_lines(before, &content);
        Changed {
            path,
            content,
            lines,
        }
    }

    fn contains(&self, line: usize) -> bool {
        self.lines.iter().any(|&(a, b)| a <= line && line <= b)
    }

    /// Changed lines with code on them: blank and comment-only lines run in
    /// no language, so they say nothing about coverage.
    fn code_lines(&self, comment: &str) -> Vec<usize> {
        let text: Vec<&str> = self.content.lines().collect();
        self.lines
            .iter()
            .flat_map(|&(a, b)| a..=b)
            .filter(|&n| {
                text.get(n - 1).is_some_and(|l| {
                    let l = l.trim();
                    !l.is_empty() && !l.starts_with(comment)
                })
            })
            .collect()
    }
}

/// Above this many cells the line diff gives up on precision: the lines
/// between the first and last change all count as changed.
const DIFF_CELLS: usize = 4_000_000;

pub fn changed_lines(before: &str, after: &str) -> Vec<(usize, usize)> {
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let room = a.len().min(b.len()) - prefix;
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take(room)
        .take_while(|(x, y)| x == y)
        .count();
    let (old, new) = (&a[prefix..a.len() - suffix], &b[prefix..b.len() - suffix]);
    if old.is_empty() && new.is_empty() {
        return Vec::new();
    }
    // Indexes into `new` of inserted lines, and where lines were deleted.
    let mut touched: BTreeSet<usize> = BTreeSet::new();
    if new.is_empty() || old.is_empty() || old.len() * new.len() > DIFF_CELLS {
        touched.extend(0..new.len().max(1));
    } else {
        let (n, m) = (old.len(), new.len());
        let w = m + 1;
        let mut lcs = vec![0u32; (n + 1) * w];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                lcs[i * w + j] = if old[i] == new[j] {
                    lcs[(i + 1) * w + j + 1] + 1
                } else {
                    lcs[(i + 1) * w + j].max(lcs[i * w + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        let mut deleted = Vec::new();
        while i < n || j < m {
            if i < n && j < m && old[i] == new[j] {
                i += 1;
                j += 1;
            } else if j < m && (i == n || lcs[i * w + j + 1] >= lcs[(i + 1) * w + j]) {
                touched.insert(j);
                j += 1;
            } else {
                deleted.push(j);
                i += 1;
            }
        }
        // A deletion next to an insertion is part of a replaced line.
        for d in deleted {
            if !touched.contains(&d) && !(d > 0 && touched.contains(&(d - 1))) {
                touched.insert(d);
            }
        }
    }
    let last = b.len().max(1);
    let mut out: Vec<(usize, usize)> = Vec::new();
    for j in touched {
        let line = (prefix + j + 1).min(last);
        match out.last_mut() {
            Some((_, end)) if *end + 1 >= line => *end = (*end).max(line),
            _ => out.push((line, line)),
        }
    }
    out
}

/// What the pull request says about coverage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Coverage {
    /// `ran`: the tests ran changed lines of every edited file; `not_ran`: of
    /// at least one they ran none (`untested`); `unknown`: not measured.
    pub state: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub untested: Vec<String>,
}

impl Coverage {
    pub fn unknown() -> Coverage {
        Coverage {
            state: "unknown",
            untested: Vec::new(),
        }
    }

    fn of(results: Vec<(String, Option<bool>)>) -> Coverage {
        let untested: Vec<String> = results
            .iter()
            .filter(|(_, ran)| *ran == Some(false))
            .map(|(path, _)| path.clone())
            .collect();
        let state = if !untested.is_empty() {
            "not_ran"
        } else if !results.is_empty() && results.iter().all(|(_, ran)| *ran == Some(true)) {
            "ran"
        } else {
            "unknown"
        };
        Coverage { state, untested }
    }
}

/// Where the runner writes coverage, under the sandbox's home.
pub const GO_PROFILE: &str = "go-coverage.out";
pub const NODE_DIR: &str = "v8-coverage";
pub const PYTHON_HITS: &str = "python-coverage.json";

/// Reads the coverage the run left in `home` for the changed files.
pub fn measure(
    runner: Runner,
    root: &Path,
    dir: &Path,
    home: &Path,
    changed: &[Changed],
) -> Coverage {
    let results = match runner {
        Runner::Go => {
            let module = module_path(dir);
            let profile = read_untrusted(&home.join(GO_PROFILE), 64 << 20);
            let prefix = dir
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .unwrap_or("")
                .to_owned();
            changed
                .iter()
                .map(|c| {
                    let ran = match (&module, &profile) {
                        (Some(m), Some(p)) => {
                            go_reached(&String::from_utf8_lossy(p), m, &prefix, c)
                        }
                        _ => None,
                    };
                    (c.path.clone(), ran)
                })
                .collect()
        }
        Runner::Node => {
            let scripts = node_scripts(&home.join(NODE_DIR), root, changed);
            changed
                .iter()
                .map(|c| {
                    let ran = scripts.as_ref().and_then(|(found, complete)| {
                        node_reached(
                            found.get(&c.path).map_or(&[][..], Vec::as_slice),
                            *complete,
                            c,
                        )
                    });
                    (c.path.clone(), ran)
                })
                .collect()
        }
        Runner::Python => {
            let hits = read_untrusted(&home.join(PYTHON_HITS), 16 << 20)
                .and_then(|b| serde_json::from_slice::<BTreeMap<String, Vec<usize>>>(&b).ok());
            changed
                .iter()
                .map(|c| {
                    let path = real_path(root, &c.path);
                    let ran = hits.as_ref().and_then(|h| python_reached(h, &path, c));
                    (c.path.clone(), ran)
                })
                .collect()
        }
    };
    Coverage::of(results)
}

/// The path a runtime names the file by once it has resolved symbolic links.
pub fn real_path(root: &Path, path: &str) -> String {
    let full = root.join(path);
    fs::canonicalize(&full)
        .unwrap_or(full)
        .to_string_lossy()
        .into_owned()
}

/// Reads a file the tests could have replaced: never through a symbolic link,
/// never from a FIFO or a device, and never more than `limit` bytes.
fn read_untrusted(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let mut out = Vec::new();
    file.take(limit).read_to_end(&mut out).ok()?;
    Some(out)
}

/// The module path of the `go.mod` in `dir`.
fn module_path(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join("go.mod")).ok()?;
    text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("module")?;
        let name = rest.split("//").next()?.trim().trim_matches('"');
        (!name.is_empty() && rest.starts_with([' ', '\t'])).then(|| name.to_owned())
    })
}

/// Whether a Go cover profile shows a run of the changed lines. Each profile
/// line is `importpath/file.go:startLine.col,endLine.col statements count`.
pub fn go_reached(profile: &str, module: &str, module_dir: &str, c: &Changed) -> Option<bool> {
    let rel = if module_dir.is_empty() {
        c.path.as_str()
    } else {
        c.path.strip_prefix(module_dir)?.strip_prefix('/')?
    };
    let name = format!("{module}/{rel}");
    let code = c.code_lines("//");
    let mut measured = false;
    for line in profile.lines() {
        let Some((file, block)) = line.rsplit_once(':') else {
            continue;
        };
        if file != name {
            continue;
        }
        let mut parts = block.split(' ');
        let (Some(span), Some(_), Some(count)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let Some((start, end)) = span.split_once(',') else {
            continue;
        };
        let line_of = |pos: &str| pos.split('.').next()?.parse::<usize>().ok();
        let (Some(start), Some(end)) = (line_of(start), line_of(end)) else {
            continue;
        };
        if !code.iter().any(|&n| start <= n && n <= end) {
            continue;
        }
        measured = true;
        if count.trim().parse::<u64>().is_ok_and(|n| n > 0) {
            return Some(true);
        }
    }
    measured.then_some(false)
}

#[derive(Deserialize)]
struct V8File {
    result: Vec<V8Script>,
}
#[derive(Deserialize)]
pub struct V8Script {
    url: String,
    functions: Vec<V8Function>,
}
#[derive(Deserialize)]
struct V8Function {
    ranges: Vec<V8Range>,
}
#[derive(Deserialize)]
struct V8Range {
    #[serde(rename = "startOffset")]
    start: usize,
    #[serde(rename = "endOffset")]
    end: usize,
    count: u64,
}

/// The V8 coverage of the changed files, by repository path, from every
/// process the tests started (NODE_V8_COVERAGE writes a file per process),
/// and whether every coverage file could be read. None when there is no
/// coverage at all.
fn node_scripts(
    dir: &Path,
    root: &Path,
    changed: &[Changed],
) -> Option<(BTreeMap<String, Vec<V8Script>>, bool)> {
    let meta = fs::symlink_metadata(dir).ok()?;
    if !meta.is_dir() {
        return None;
    }
    let urls: BTreeMap<String, String> = changed
        .iter()
        .map(|c| (real_path(root, &c.path), c.path.clone()))
        .collect();
    let mut found: BTreeMap<String, Vec<V8Script>> = BTreeMap::new();
    let (mut any, mut complete, mut total) = (false, true, 0u64);
    for entry in fs::read_dir(dir).ok()?.flatten().take(10_000) {
        let Some(bytes) = read_untrusted(&entry.path(), 32 << 20) else {
            complete = false;
            continue;
        };
        total += bytes.len() as u64;
        if total > 256 << 20 {
            complete = false;
            break;
        }
        let Ok(file) = serde_json::from_slice::<V8File>(&bytes) else {
            complete = false;
            continue;
        };
        any = true;
        for script in file.result {
            let Some(path) = file_url_path(&script.url) else {
                continue;
            };
            if let Some(repo_path) = urls.get(&path) {
                found.entry(repo_path.clone()).or_default().push(script);
            }
        }
    }
    any.then_some((found, complete))
}

/// The path of a `file://` URL, percent-decoded.
fn file_url_path(url: &str) -> Option<String> {
    let rest = url.strip_prefix("file://")?.as_bytes();
    let mut out = Vec::with_capacity(rest.len());
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == b'%'
            && let Some(hex) = rest.get(i + 1..i + 3)
            && let Ok(b) = u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(rest[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// Whether V8 block coverage shows a run of the changed lines: the innermost
/// range around a line's first character counts its runs. A file no process
/// loaded was not run, when all coverage could be read.
pub fn node_reached(scripts: &[V8Script], complete: bool, c: &Changed) -> Option<bool> {
    let code = c.code_lines("//");
    if code.is_empty() {
        return None;
    }
    if scripts.is_empty() {
        return complete.then_some(false);
    }
    // V8 offsets count UTF-16 code units.
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in c.content.split_inclusive('\n') {
        let indent: usize = line
            .chars()
            .take_while(|ch| ch.is_whitespace())
            .map(char::len_utf16)
            .sum();
        starts.push(offset + indent);
        offset += line.chars().map(char::len_utf16).sum::<usize>();
    }
    let ran = code.iter().filter_map(|&n| starts.get(n - 1)).any(|&at| {
        scripts.iter().any(|script| {
            script
                .functions
                .iter()
                .flat_map(|f| &f.ranges)
                .filter(|r| r.start <= at && at < r.end)
                .min_by_key(|r| r.end - r.start)
                .is_some_and(|r| r.count > 0)
        })
    });
    Some(ran)
}

/// Whether the Python trace (lines run, by resolved file path) shows a run of
/// the changed lines. A file the tests never imported was not run.
pub fn python_reached(
    hits: &BTreeMap<String, Vec<usize>>,
    path: &str,
    c: &Changed,
) -> Option<bool> {
    if c.code_lines("#").is_empty() {
        return None;
    }
    Some(
        hits.get(path)
            .is_some_and(|lines| lines.iter().any(|&n| c.contains(n))),
    )
}

/// The Python runner: unittest discovery from the working directory, with a
/// trace of the lines run in the changed files, written to
/// `TRACEWAY_COVER_OUT` at the end. It fails when no test ran.
pub const PYTHON_RUNNER: &str = r#"
import json, os, sys, threading, unittest
want = set(json.loads(os.environ.get("TRACEWAY_COVER_FILES", "[]")))
hits, seen = {}, {}
def lines(frame, event, arg):
    if event == "line":
        hits[seen[frame.f_code.co_filename]].add(frame.f_lineno)
    return lines
def calls(frame, event, arg):
    name = frame.f_code.co_filename
    path = seen.get(name, False)
    if path is False:
        real = os.path.realpath(name)
        path = seen[name] = real if real in want else None
    if path is None:
        return None
    hits.setdefault(path, set()).add(frame.f_lineno)
    return lines
if want:
    sys.settrace(calls)
    threading.settrace(calls)
result = unittest.TextTestRunner().run(unittest.defaultTestLoader.discover("."))
sys.settrace(None)
try:
    with open(os.environ["TRACEWAY_COVER_OUT"], "w") as out:
        json.dump({k: sorted(v) for k, v in hits.items()}, out)
except (KeyError, OSError):
    pass
sys.exit(0 if result.wasSuccessful() and result.testsRun > len(result.skipped) else 1)
"#;

/// The longest output line kept whole; the rest of a longer one is dropped.
const MAX_LINE: usize = 64 << 10;

/// Reads the test output as it streams and keeps only what the verdict needs,
/// so a large suite is verified like a small one.
pub struct Tally {
    runner: Runner,
    line: Vec<u8>,
    skipping: bool,
    /// Go: a named test passed. Node: passing leaf tests.
    passing: usize,
    /// Node: the indentation of the previous test point.
    previous: Option<usize>,
}

impl Tally {
    pub fn new(runner: Runner) -> Tally {
        Tally {
            runner,
            line: Vec::new(),
            skipping: false,
            passing: 0,
            previous: None,
        }
    }

    pub fn feed(&mut self, mut chunk: &[u8]) {
        while let Some(at) = chunk.iter().position(|&b| b == b'\n') {
            self.push(&chunk[..at]);
            let line = std::mem::take(&mut self.line);
            if !self.skipping {
                self.read(&String::from_utf8_lossy(&line));
            }
            self.skipping = false;
            chunk = &chunk[at + 1..];
        }
        self.push(chunk);
    }

    fn push(&mut self, part: &[u8]) {
        if self.skipping {
            return;
        }
        if self.line.len() + part.len() > MAX_LINE {
            self.line.clear();
            self.skipping = true;
            return;
        }
        self.line.extend_from_slice(part);
    }

    /// Whether a real test passed. Python's runner checks that itself.
    pub fn passed(&mut self) -> bool {
        if !self.line.is_empty() && !self.skipping {
            let line = std::mem::take(&mut self.line);
            self.read(&String::from_utf8_lossy(&line));
        }
        match self.runner {
            Runner::Python => true,
            Runner::Go | Runner::Node => self.passing > 0,
        }
    }

    fn read(&mut self, line: &str) {
        match self.runner {
            Runner::Python => {}
            // Output a test prints is itself wrapped in an "output" event.
            Runner::Go => {
                if let Ok(event) = serde_json::from_str::<Value>(line)
                    && event["Action"] == "pass"
                    && event["Test"].as_str().is_some_and(|s| !s.is_empty())
                {
                    self.passing += 1;
                }
            }
            Runner::Node => self.tap(line),
        }
    }

    /// Counts passing leaf tests in node's TAP output. A subtest's point comes
    /// before its parent's, so a point after a deeper one is a parent (a
    /// suite, or the test file itself) and not a test. Node 18 and 20 also
    /// report every file they run as a test named by its path, which passes
    /// for a file without tests. Output a test prints comes as `#` comments.
    fn tap(&mut self, line: &str) {
        let indent = line.len() - line.trim_start_matches(' ').len();
        let rest = &line[indent..];
        let (ok, rest) = if let Some(r) = rest.strip_prefix("ok ") {
            (true, r)
        } else if let Some(r) = rest.strip_prefix("not ok ") {
            (false, r)
        } else {
            return;
        };
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        if digits == 0 {
            return;
        }
        let rest = &rest[digits..];
        let (name, directive) = match rest.split_once(" # ") {
            Some((n, d)) => (n, d.trim()),
            None => (rest, ""),
        };
        let name = name.trim_start().strip_prefix("- ").unwrap_or(name).trim();
        let leaf = self.previous.is_none_or(|p| p <= indent);
        self.previous = Some(indent);
        let skipped = ["skip", "todo"]
            .iter()
            .any(|d| directive.to_ascii_lowercase().starts_with(d));
        let file = indent == 0
            && name.contains('/')
            && [".js", ".mjs", ".cjs"].iter().any(|e| name.ends_with(e));
        if ok && leaf && !skipped && !file {
            self.passing += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(path: &str, before: &str, after: &str) -> Changed {
        Changed::new(path.into(), before, after.into())
    }

    #[test]
    fn changed_lines_are_the_inserted_and_replaced_ones() {
        let before = "a\nb\nc\nd\ne\n";
        assert_eq!(changed_lines(before, "a\nB\nc\nd\ne\n"), vec![(2, 2)]);
        assert_eq!(changed_lines(before, "a\nb\nx\ny\nc\nd\ne\n"), vec![(3, 4)]);
        // Two edits far apart are two ranges, not everything in between.
        assert_eq!(
            changed_lines(before, "A\nb\nc\nd\nE\n"),
            vec![(1, 1), (5, 5)]
        );
        // A deletion is the line now where the deleted one was.
        assert_eq!(changed_lines(before, "a\nb\nd\ne\n"), vec![(3, 3)]);
        assert_eq!(changed_lines(before, "a\nb\nc\nd\n"), vec![(4, 4)]);
        assert_eq!(changed_lines(before, before), vec![]);
        // Windows line endings are lines too.
        assert_eq!(changed_lines("a\r\nb\r\n", "a\r\nB\r\n"), vec![(2, 2)]);
    }

    #[test]
    fn a_fix_is_tested_by_its_own_package() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for f in [
            "go.mod",
            "web/package.json",
            "web/src/x.js",
            "svc/pyproject.toml",
            "svc/app/y.py",
            "cmd/z.go",
        ] {
            fs::create_dir_all(root.join(f).parent().unwrap()).unwrap();
            fs::write(root.join(f), "").unwrap();
        }
        assert_eq!(
            runner(root, "draft-pr", &["web/src/x.js"]),
            Some((Runner::Node, root.join("web")))
        );
        assert_eq!(
            runner(root, "draft-pr", &["svc/app/y.py"]),
            Some((Runner::Python, root.join("svc")))
        );
        assert_eq!(
            runner(root, "draft-pr", &["cmd/z.go"]),
            Some((Runner::Go, root.to_path_buf()))
        );
        // The root go.mod does not make Go test a JavaScript fix.
        assert_eq!(runner(root, "go-test", &["web/src/x.js"]), None);
        // One fix, one language, one package.
        assert_eq!(
            runner(root, "draft-pr", &["web/src/x.js", "cmd/z.go"]),
            None
        );
        // TypeScript has no runner in the sandbox.
        assert_eq!(runner(root, "draft-pr", &["web/src/x.ts"]), None);
        // Python without a project file runs from the repository root.
        assert_eq!(
            runner(root, "draft-pr", &["tools/w.py"]),
            Some((Runner::Python, root.to_path_buf()))
        );
    }

    #[test]
    fn go_coverage_names_files_by_import_path() {
        let c = changed(
            "svc/pricing/fee.go",
            "package p\nfunc a() {}\nfunc b() {}\n",
            "package p\nfunc a() {}\nfunc b() { x() }\n",
        );
        let profile = "mode: set\nexample.com/svc/pricing/fee.go:2.10,2.12 0 1\nexample.com/svc/pricing/fee.go:3.10,3.18 1 0\n";
        assert_eq!(
            go_reached(profile, "example.com/svc", "svc", &c),
            Some(false)
        );
        let profile = profile.replace("3.18 1 0", "3.18 1 2");
        assert_eq!(
            go_reached(&profile, "example.com/svc", "svc", &c),
            Some(true)
        );
        // No block on the changed line: nothing to say.
        assert_eq!(
            go_reached("mode: set\n", "example.com/svc", "svc", &c),
            None
        );
    }

    #[test]
    fn node_coverage_uses_the_innermost_block() {
        let before = "function f(n) {\n  if (n) {\n    return 1\n  }\n  return 0\n}\n";
        let after = "function f(n) {\n  if (n) {\n    return 2\n  }\n  return 0\n}\n";
        let c = changed("lib/f.js", before, after);
        let offset = after.find("return 2").unwrap();
        let block = |count| V8Script {
            url: "file:///r/lib/f.js".into(),
            functions: vec![V8Function {
                ranges: vec![
                    V8Range {
                        start: 0,
                        end: after.len(),
                        count: 1,
                    },
                    V8Range {
                        start: offset - 6,
                        end: offset + 12,
                        count,
                    },
                ],
            }],
        };
        assert_eq!(node_reached(&[block(0)], true, &c), Some(false));
        assert_eq!(node_reached(&[block(0), block(3)], true, &c), Some(true));
        // Never loaded: not run, unless some coverage could not be read.
        assert_eq!(node_reached(&[], true, &c), Some(false));
        assert_eq!(node_reached(&[], false, &c), None);
        assert_eq!(
            file_url_path("file:///a%20b/c.js").as_deref(),
            Some("/a b/c.js")
        );
    }

    #[test]
    fn python_coverage_is_the_lines_run() {
        let c = changed(
            "app/fee.py",
            "def f():\n    return 1\n",
            "def f():\n    return 2\n",
        );
        let hits = BTreeMap::from([("/r/app/fee.py".to_owned(), vec![1])]);
        assert_eq!(python_reached(&hits, "/r/app/fee.py", &c), Some(false));
        let hits = BTreeMap::from([("/r/app/fee.py".to_owned(), vec![1, 2])]);
        assert_eq!(python_reached(&hits, "/r/app/fee.py", &c), Some(true));
        assert_eq!(
            python_reached(&BTreeMap::new(), "/r/app/fee.py", &c),
            Some(false)
        );
        let comment = changed("app/fee.py", "# a\nx = 1\n", "# b\nx = 1\n");
        assert_eq!(python_reached(&hits, "/r/app/fee.py", &comment), None);
    }

    #[test]
    fn coverage_is_what_every_file_says() {
        let of = |r: Vec<(&str, Option<bool>)>| {
            Coverage::of(r.into_iter().map(|(p, v)| (p.to_owned(), v)).collect())
        };
        assert_eq!(of(vec![("a", Some(true)), ("b", Some(true))]).state, "ran");
        let c = of(vec![("a", Some(true)), ("b", Some(false)), ("c", None)]);
        assert_eq!((c.state, c.untested), ("not_ran", vec!["b".to_owned()]));
        assert_eq!(of(vec![("a", Some(true)), ("c", None)]).state, "unknown");
        assert_eq!(of(vec![]).state, "unknown");
    }

    #[test]
    fn untrusted_coverage_is_never_read_through_a_link_or_a_fifo() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("real"), "data").unwrap();
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("link")).unwrap();
        let fifo = std::ffi::CString::new(dir.path().join("fifo").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(
            read_untrusted(&dir.path().join("real"), 10).as_deref(),
            Some(&b"data"[..])
        );
        assert_eq!(read_untrusted(&dir.path().join("real"), 3), None);
        assert_eq!(read_untrusted(&dir.path().join("link"), 10), None);
        assert_eq!(read_untrusted(&dir.path().join("fifo"), 10), None);
    }

    #[test]
    fn go_counts_named_tests_from_a_stream_of_any_size() {
        let mut t = Tally::new(Runner::Go);
        // Chunk boundaries fall anywhere, and an output event never counts.
        let noise = r#"{"Action":"output","Output":"{\"Action\":\"pass\",\"Test\":\"Fake\"}\n"}"#;
        for _ in 0..20_000 {
            t.feed(noise.as_bytes());
            t.feed(b"\n");
        }
        assert!(!t.passed());
        let pass = br#"{"Action":"pass","Package":"p","Test":"TestFee"}"#;
        t.feed(&pass[..10]);
        t.feed(&pass[10..]);
        assert!(t.passed());
        let mut package_only = Tally::new(Runner::Go);
        package_only.feed(b"{\"Action\":\"pass\",\"Package\":\"p\"}\n");
        assert!(!package_only.passed());
    }

    #[test]
    fn node_counts_leaf_tests_not_files_or_suites() {
        let tally = |out: &str| {
            let mut t = Tally::new(Runner::Node);
            t.feed(out.as_bytes());
            t.passing
        };
        // Node 18: every file is a test; a file of fixtures passes with no test in it.
        let node18 = "TAP version 13\n# Subtest: /r/test/a.test.js\n    # Subtest: adds\n    ok 1 - adds\n      ---\n      duration_ms: 1\n      ...\n    1..1\nok 1 - /r/test/a.test.js\n  ---\n  duration_ms: 40\n  ...\n# Subtest: /r/test/fixtures/data.js\nok 2 - /r/test/fixtures/data.js\n1..2\n# tests 2\n# pass 2\n";
        assert_eq!(tally(node18), 1);
        assert_eq!(
            tally("ok 1 - /r/test/fixtures/data.js\n# tests 1\n# pass 1\n"),
            0
        );
        // Node 22: tests at the top, suites as parents, skips do not count.
        let node22 = "TAP version 13\n# Subtest: fees\n    ok 1 - zero\n    ok 2 - one # SKIP\n    1..2\nok 1 - fees\nok 2 - total\nnot ok 3 - broken\n# pass 2\n";
        assert_eq!(tally(node22), 2);
        // What a test prints arrives as a comment, and fakes nothing.
        assert_eq!(tally("# ok 1 - printed\n# pass 9\n"), 0);
    }
}
