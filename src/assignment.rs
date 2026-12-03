//! The one-assignment runner. A broker supplies the immutable source snapshot,
//! model and result sink. Each verification happens in a fresh task.
use crate::agent::AgentReport;
use anyhow::{Context, Result, bail, ensure};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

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
#[derive(Deserialize)]
pub struct Assignment {
    pub version: u32,
    pub phase: String,
    pub profile: String,
    pub proposal: Option<Proposal>,
}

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
        // Links and special files would change the meaning of the verified tree.
        ensure!(
            e.header().entry_type().is_file(),
            "repository contains unsupported links or special files"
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
        if let Some(name) = rel.to_str() {
            if code_path(name) && e.size() <= 96 << 10 {
                files.insert(name.to_owned(), dest);
            }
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

pub fn run(broker: &dyn JobBroker) -> Result<()> {
    let spec = broker.assignment()?;
    ensure!(spec.version == 1, "unsupported assignment version");
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("repo");
    fs::create_dir(&root)?;
    let files = unpack(&root, broker.archive()?)?;
    match spec.phase.as_str() {
        "investigate" => {
            let mut listing = String::new();
            for name in files.keys() {
                if listing.len() + name.len() > 90000 {
                    break;
                }
                listing.push_str(name);
                listing.push('\n')
            }
            let selected = broker.consult("select", &listing)?;
            let paths = selected
                .get("paths")
                .and_then(Value::as_array)
                .context("invalid selected paths")?;
            let mut context = Vec::new();
            let mut total = 0;
            for v in paths.iter().take(6) {
                let Some(name) = v.as_str() else { continue };
                let Some(path) = files.get(name) else {
                    continue;
                };
                let bytes = fs::read(path)?;
                total += bytes.len();
                if total > 145000 {
                    break;
                }
                if let Ok(s) = std::str::from_utf8(&bytes) {
                    context.push(json!({"path":name,"original":blob(&bytes),"content":s}))
                }
            }
            let text = serde_json::to_string(&context)?;
            let mut p: Proposal = serde_json::from_value(broker.consult("diagnose", &text)?)?;
            ensure!(
                !p.report.title.trim().is_empty() && !p.summary.trim().is_empty(),
                "invalid report"
            );
            if spec.profile == "issue-only" || !p.report.is_fixed() {
                p.report.status = "not_fixed".into();
                p.edits.clear()
            }
            broker.finish(json!({"proposal":p}))
        }
        "verify" => {
            let p = spec.proposal.context("missing proposal")?;
            ensure!(
                p.report.is_fixed() && !p.edits.is_empty() && p.edits.len() <= 8,
                "invalid patch"
            );
            for e in p.edits {
                let path = files.get(&e.path).context("unsupported file")?;
                ensure!(blob(&fs::read(path)?) == e.original, "base blob mismatch");
                ensure!(e.content.len() <= 96 << 10, "change too large");
                fs::write(path, e.content)?;
            }
            fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755))?;
            let ok = verify(&root, &spec.profile)?;
            broker.finish(json!({"verified":ok}))
        }
        _ => bail!("unsupported job phase"),
    }
}

fn verify(root: &Path, profile: &str) -> Result<bool> {
    let (program, args): (&str, &[&str]) = match profile {
        "python-unittest" => (
            "python3",
            &[
                "-c",
                "import sys, unittest; result = unittest.TextTestRunner().run(unittest.defaultTestLoader.discover('.')); sys.exit(0 if result.wasSuccessful() and result.testsRun > len(result.skipped) else 1)",
            ],
        ),
        "go-test" => ("go", &["test", "-count=1", "-json", "./..."]),
        "node-test" => ("node", &["--test", "--test-reporter=tap"]),
        _ => bail!("unsupported test profile"),
    };
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "verification requires a task supervisor able to drop privileges"
    );
    let scratch = tempfile::tempdir()?;
    let owner = scratch.path().join("home");
    fs::create_dir(&owner)?;
    fs::set_permissions(scratch.path(), fs::Permissions::from_mode(0o755))?;
    let owner_c =
        std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(owner.as_os_str()))?;
    ensure!(
        unsafe { libc::chown(owner_c.as_ptr(), 65534, 65534) } == 0,
        "cannot create verifier home"
    );
    let mut cmd = Command::new("timeout");
    cmd.args(["--kill-after=5", "300", program])
        .args(args)
        .current_dir(root)
        .env_clear()
        .env("PATH", "/usr/local/go/bin:/usr/local/bin:/usr/bin:/bin")
        .env("HOME", &owner)
        .env("TMPDIR", &owner)
        .env("GOTOOLCHAIN", "local")
        .env("GOPROXY", "off")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setgroups(0, std::ptr::null()) != 0
                || libc::setgid(65534) != 0
                || libc::setuid(65534) != 0
            {
                return Err(io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    let mut output = Vec::new();
    const LIMIT: u64 = 4 << 20;
    child
        .stdout
        .take()
        .context("missing verifier output")?
        .take(LIMIT + 1)
        .read_to_end(&mut output)?;
    if output.len() as u64 > LIMIT {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(false);
    }
    Ok(child.wait()?.success() && has_passing_test(profile, &output))
}

fn has_passing_test(profile: &str, output: &[u8]) -> bool {
    let text = String::from_utf8_lossy(output);
    match profile {
        // The Python runner checks the unittest result before exiting.
        "python-unittest" => true,
        "go-test" => text.lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|event| {
                event["Action"] == "pass" && event["Test"].as_str().is_some_and(|s| !s.is_empty())
            })
        }),
        "node-test" => text.lines().any(|line| {
            line.strip_prefix("# pass ")
                .and_then(|n| n.trim().parse::<usize>().ok())
                .is_some_and(|n| n > 0)
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{Proposal, has_passing_test};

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

    #[test]
    fn empty_successful_suites_cannot_verify_a_fix() {
        assert!(!has_passing_test(
            "go-test",
            br#"{"Action":"pass","Package":"example"}"#
        ));
        assert!(has_passing_test(
            "go-test",
            br#"{"Action":"pass","Test":"TestFee"}"#
        ));
        assert!(!has_passing_test("node-test", b"# tests 0\n# pass 0\n"));
        assert!(has_passing_test("node-test", b"# tests 1\n# pass 1\n"));
    }
}
