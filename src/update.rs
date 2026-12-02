//! Auto update. Three times a day the supervisor asks GitHub for the latest
//! release of this agent. A newer one is downloaded, checked against the
//! sha256 the release publishes, proven to run on this machine, and put in
//! place of the running binary. The supervisor then restarts onto it once
//! the worker has no job running. See `supervisor::supervise`.
//!
//! It is on by default and turned off with `runtime.auto_update: false`.

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use semver::Version;
use tokio::sync::mpsc;
use tracing::{info, warn};

pub const REPO: &str = "tracewayapp/traceway-ai-sre-agent";
const BIN: &str = "traceway-sre-agent";

/// Three checks a day.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(8 * 60 * 60);
/// A check that failed is tried again sooner than the next regular one.
const RETRY_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// The first check waits for the worker to settle after a start.
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(60);

const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_ARCHIVE_BYTES: u64 = 200 * 1024 * 1024;
const MAX_TEXT_BYTES: u64 = 1024 * 1024;

/// Replaces GitHub with one base URL that answers both
/// `<url>/releases/latest` and `<url>/releases/download/<tag>/<file>`.
/// For tests and for a mirror.
const URL_ENV: &str = "TRACEWAY_SRE_UPDATE_URL";
/// Seconds before the first check, in place of one minute. For tests.
const FIRST_CHECK_ENV: &str = "TRACEWAY_SRE_UPDATE_FIRST_CHECK_SECONDS";

/// Where releases come from.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    /// `GET <api>/releases/latest` answers a JSON object with `tag_name`.
    api: String,
    /// Holds `<downloads>/releases/download/<tag>/<file>`.
    downloads: String,
}

impl Source {
    pub fn github() -> Source {
        Source {
            api: format!("https://api.github.com/repos/{REPO}"),
            downloads: format!("https://github.com/{REPO}"),
        }
    }

    fn at(base: &str) -> Source {
        let base = base.trim_end_matches('/').to_string();
        Source {
            api: base.clone(),
            downloads: base,
        }
    }
}

/// When and from where the supervisor updates.
#[derive(Debug, Clone)]
pub struct Plan {
    pub source: Source,
    pub first_check: Duration,
    pub interval: Duration,
}

impl Plan {
    pub fn from_env() -> Plan {
        let source = match std::env::var(URL_ENV) {
            Ok(url) if !url.trim().is_empty() => Source::at(url.trim()),
            _ => Source::github(),
        };
        let first_check = std::env::var(FIRST_CHECK_ENV)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .map(Duration::from_secs)
            .unwrap_or(FIRST_CHECK_AFTER);
        Plan {
            source,
            first_check,
            interval: CHECK_INTERVAL,
        }
    }
}

/// The release archive built for this machine, as `scripts/install.sh`
/// picks it. None where no prebuilt binary exists.
pub fn target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        // Static musl builds, so one binary runs on every distribution.
        ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-musl"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        _ => None,
    }
}

pub fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("the crate version is valid semver")
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Nothing newer than this binary is released.
    UpToDate { latest: Version },
    /// The binary at the given path is now this version.
    Installed { version: Version },
}

/// `v0.0.4` or `0.0.4` as a version. Anything else is refused, because the
/// tag becomes part of a download URL.
fn parse_tag(tag: &str) -> Result<Version> {
    let tag = tag.trim();
    Version::parse(tag.strip_prefix('v').unwrap_or(tag))
        .with_context(|| format!("the latest release has an unexpected tag: {tag:?}"))
}

fn client() -> Result<reqwest::blocking::Client> {
    // reqwest is built without a TLS provider of its own.
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::blocking::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent(concat!("traceway-sre-agent/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("cannot build an HTTP client")
}

fn get(client: &reqwest::blocking::Client, url: &str, max_bytes: u64) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .header("Accept", "application/vnd.github+json, */*")
        .send()
        .map_err(|err| anyhow::anyhow!("cannot reach {url}: {}", err.without_url()))?;
    let status = response.status();
    if !status.is_success() {
        bail!("{url} answered {}", status.as_u16());
    }
    let mut body = Vec::new();
    response
        .take(max_bytes + 1)
        .read_to_end(&mut body)
        .with_context(|| format!("the download of {url} was cut off"))?;
    if body.len() as u64 > max_bytes {
        bail!("{url} is larger than {max_bytes} bytes");
    }
    Ok(body)
}

fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The sha256 that `checksums.txt` (the output of `sha256sum`) lists for a file.
fn expected_checksum(checksums: &str, file: &str) -> Option<String> {
    checksums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let sum = parts.next()?;
        let name = parts.next()?;
        (name == file || name.strip_prefix('*') == Some(file)).then(|| sum.to_ascii_lowercase())
    })
}

/// Write the agent binary held in a release archive to `to`.
fn unpack_binary(archive: &[u8], to: &Path) -> Result<()> {
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in tar.entries().context("the archive is not a tar.gz")? {
        let mut entry = entry.context("the archive is damaged")?;
        // Layout: traceway-sre-agent-<target>/traceway-sre-agent
        let is_binary = entry.header().entry_type().is_file()
            && entry.path()?.file_name().is_some_and(|name| name == BIN);
        if !is_binary {
            continue;
        }
        let mut file =
            std::fs::File::create(to).with_context(|| format!("cannot write {}", to.display()))?;
        std::io::copy(&mut entry, &mut file)
            .with_context(|| format!("cannot write {}", to.display()))?;
        file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
        return Ok(());
    }
    bail!("the archive holds no {BIN} binary")
}

/// Run `<binary> --version` and read the version it reports.
fn reported_version(binary: &Path) -> Result<Version> {
    let out = std::process::Command::new(binary)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .with_context(|| format!("{} does not run on this machine", binary.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let version = text.trim().strip_prefix(BIN).unwrap_or_default().trim();
    if !out.status.success() || version.is_empty() {
        bail!("the downloaded binary does not answer --version");
    }
    Version::parse(version)
        .with_context(|| format!("the downloaded binary reports version {version:?}"))
}

/// Ask for the latest release. When it is newer than `current`, download
/// it, verify it and put it at `exe`. Blocking: call it off the runtime.
pub fn check_and_install(source: &Source, exe: &Path, current: &Version) -> Result<Outcome> {
    let client = client()?;
    let latest_url = format!("{}/releases/latest", source.api);
    let release: serde_json::Value =
        serde_json::from_slice(&get(&client, &latest_url, MAX_TEXT_BYTES)?)
            .with_context(|| format!("{latest_url} did not answer JSON"))?;
    let tag = release["tag_name"]
        .as_str()
        .with_context(|| format!("{latest_url} names no tag"))?
        .trim()
        .to_string();
    let latest = parse_tag(&tag)?;
    // Never a downgrade, and never the same build twice.
    if latest <= *current {
        return Ok(Outcome::UpToDate { latest });
    }

    let target = target().context("there is no prebuilt binary for this machine")?;
    let archive_name = format!("{BIN}-{target}.tar.gz");
    let base = format!("{}/releases/download/{tag}", source.downloads);
    let checksums = get(&client, &format!("{base}/checksums.txt"), MAX_TEXT_BYTES)
        .with_context(|| format!("release {tag} has no checksums yet"))?;
    let expected = expected_checksum(&String::from_utf8_lossy(&checksums), &archive_name)
        .with_context(|| format!("release {tag} lists no checksum for {archive_name}"))?;
    let archive = get(
        &client,
        &format!("{base}/{archive_name}"),
        MAX_ARCHIVE_BYTES,
    )?;
    let actual = sha256_hex(&archive);
    if actual != expected {
        bail!("checksum mismatch for {archive_name}: expected {expected}, got {actual}");
    }

    // Unpacked next to the binary, so the last step is a rename on one
    // file system. A running process keeps its old file until it restarts.
    let dir = exe.parent().context("the binary has no folder")?;
    let staged = dir.join(format!(".{BIN}.update-{}", std::process::id()));
    let install = || -> Result<()> {
        unpack_binary(&archive, &staged).with_context(|| {
            format!(
                "cannot install the update in {}. Update by hand, or set runtime.auto_update \
                 to false",
                dir.display()
            )
        })?;
        let reported = reported_version(&staged)?;
        if reported != latest {
            bail!("release {tag} holds a binary that reports version {reported}");
        }
        std::fs::rename(&staged, exe).with_context(|| format!("cannot replace {}", exe.display()))
    };
    if let Err(err) = install() {
        let _ = std::fs::remove_file(&staged);
        return Err(err);
    }
    Ok(Outcome::Installed { version: latest })
}

/// Check on the plan's schedule until an update is installed. The version
/// is then sent once and the task ends: the supervisor restarts onto it.
pub fn spawn(plan: Plan, exe: PathBuf) -> mpsc::Receiver<Version> {
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
        let current = current_version();
        if target().is_none() {
            info!("auto update is off: there is no prebuilt binary for this machine");
            return;
        }
        tokio::time::sleep(plan.first_check).await;
        loop {
            let (source, path, running) = (plan.source.clone(), exe.clone(), current.clone());
            let result =
                tokio::task::spawn_blocking(move || check_and_install(&source, &path, &running))
                    .await
                    .unwrap_or_else(|err| Err(anyhow::anyhow!("the update check crashed: {err}")));
            let wait = match result {
                Ok(Outcome::Installed { version }) => {
                    info!("auto update: installed {version} over {current}");
                    let _ = tx.send(version).await;
                    return;
                }
                Ok(Outcome::UpToDate { latest }) => {
                    info!("auto update: {current} is up to date (latest release: {latest})");
                    plan.interval
                }
                Err(err) => {
                    warn!(
                        "auto update: the check failed, trying again in {} minutes: {err:#}",
                        RETRY_INTERVAL.as_secs() / 60
                    );
                    RETRY_INTERVAL.min(plan.interval)
                }
            };
            tokio::time::sleep(wait).await;
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// A release server on localhost. Answers the files it was given, 404
    /// for anything else, and remembers what was asked for.
    struct Releases {
        source: Source,
        asked: Arc<Mutex<Vec<String>>>,
    }

    fn serve(files: HashMap<String, Vec<u8>>) -> Releases {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let source = Source::at(&format!("http://{}", listener.local_addr().unwrap()));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let log = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = Vec::new();
                let mut byte = [0u8; 1];
                while !request.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut byte) {
                        Ok(1) => request.push(byte[0]),
                        _ => break,
                    }
                }
                let request = String::from_utf8_lossy(&request).to_string();
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                log.lock().unwrap().push(path.clone());
                let (status, body) = match files.get(&path) {
                    Some(body) => ("200 OK", body.clone()),
                    None => ("404 Not Found", b"not found".to_vec()),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        Releases { source, asked }
    }

    /// A release archive whose "binary" is a script that reports `version`.
    fn archive(version: &str) -> Vec<u8> {
        let script = format!("#!/bin/sh\necho \"{BIN} {version}\"\n");
        let mut header = tar::Header::new_gnu();
        header.set_size(script.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        let name = format!("{BIN}-{}/{BIN}", target().unwrap());
        tar.append_data(&mut header, name, script.as_bytes())
            .unwrap();
        tar.into_inner().unwrap().finish().unwrap()
    }

    /// The files of one release, with `tag` as the latest.
    fn release(tag: &str, archive: &[u8], checksum_of: &[u8]) -> HashMap<String, Vec<u8>> {
        let name = format!("{BIN}-{}.tar.gz", target().unwrap());
        let base = format!("/releases/download/{tag}");
        HashMap::from([
            (
                "/releases/latest".to_string(),
                format!(r#"{{"tag_name":"{tag}","name":"{tag}"}}"#).into_bytes(),
            ),
            (
                format!("{base}/checksums.txt"),
                format!("{}  {name}\n", sha256_hex(checksum_of)).into_bytes(),
            ),
            (format!("{base}/{name}"), archive.to_vec()),
        ])
    }

    /// A folder with an "installed" binary in it.
    fn installed() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join(BIN);
        std::fs::write(&exe, "the old binary").unwrap();
        (dir, exe)
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_newer_release_replaces_the_binary() {
        let new = archive("9.9.9");
        let releases = serve(release("v9.9.9", &new, &new));
        let (dir, exe) = installed();

        let outcome = check_and_install(&releases.source, &exe, &Version::new(0, 0, 4)).unwrap();
        assert_eq!(
            outcome,
            Outcome::Installed {
                version: Version::new(9, 9, 9)
            }
        );
        assert_eq!(reported_version(&exe).unwrap(), Version::new(9, 9, 9));
        // Nothing but the binary is left in its folder.
        assert_eq!(files_in(dir.path()), [BIN]);
    }

    #[test]
    fn the_same_or_an_older_release_is_left_alone() {
        let new = archive("0.0.4");
        let releases = serve(release("v0.0.4", &new, &new));
        let (_dir, exe) = installed();

        for current in [Version::new(0, 0, 4), Version::new(0, 1, 0)] {
            let outcome = check_and_install(&releases.source, &exe, &current).unwrap();
            assert_eq!(
                outcome,
                Outcome::UpToDate {
                    latest: Version::new(0, 0, 4)
                }
            );
        }
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "the old binary");
        // Only the version was asked for. Nothing was downloaded.
        assert_eq!(
            *releases.asked.lock().unwrap(),
            ["/releases/latest", "/releases/latest"]
        );
    }

    #[test]
    fn a_download_that_fails_its_checksum_is_not_installed() {
        let new = archive("9.9.9");
        let releases = serve(release("v9.9.9", &new, b"some other file"));
        let (dir, exe) = installed();

        let err = check_and_install(&releases.source, &exe, &Version::new(0, 0, 4)).unwrap_err();
        assert!(format!("{err:#}").contains("checksum mismatch"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "the old binary");
        assert_eq!(files_in(dir.path()), [BIN]);
    }

    #[test]
    fn a_binary_that_reports_another_version_is_not_installed() {
        let new = archive("9.9.8");
        let releases = serve(release("v9.9.9", &new, &new));
        let (dir, exe) = installed();

        let err = check_and_install(&releases.source, &exe, &Version::new(0, 0, 4)).unwrap_err();
        assert!(
            format!("{err:#}").contains("reports version 9.9.8"),
            "{err:#}"
        );
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "the old binary");
        assert_eq!(files_in(dir.path()), [BIN]);
    }

    #[test]
    fn a_release_without_a_build_for_this_machine_is_an_error() {
        let new = archive("9.9.9");
        let mut files = release("v9.9.9", &new, &new);
        files.retain(|path, _| path == "/releases/latest");
        let releases = serve(files);
        let (_dir, exe) = installed();

        let err = check_and_install(&releases.source, &exe, &Version::new(0, 0, 4)).unwrap_err();
        assert!(format!("{err:#}").contains("no checksums yet"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "the old binary");
    }

    #[test]
    fn tags_and_checksum_lines_are_read_like_the_installer_reads_them() {
        assert_eq!(parse_tag("v0.0.4").unwrap(), Version::new(0, 0, 4));
        assert_eq!(parse_tag("1.2.3").unwrap(), Version::new(1, 2, 3));
        assert!(parse_tag("latest").is_err());
        assert!(parse_tag("v1.2.3/../../x").is_err());

        let sums = "AAA111  traceway-sre-agent-a.tar.gz\nbbb222 *traceway-sre-agent-b.tar.gz\n";
        assert_eq!(
            expected_checksum(sums, "traceway-sre-agent-a.tar.gz").as_deref(),
            Some("aaa111")
        );
        assert_eq!(
            expected_checksum(sums, "traceway-sre-agent-b.tar.gz").as_deref(),
            Some("bbb222")
        );
        assert_eq!(expected_checksum(sums, "traceway-sre-agent-c.tar.gz"), None);
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// The whole path against the real releases: GitHub's API, its
    /// redirects, the checksum file and the archive layout.
    #[test]
    #[ignore = "needs network access to GitHub"]
    fn the_latest_github_release_installs() {
        let (dir, exe) = installed();
        let outcome = check_and_install(&Source::github(), &exe, &Version::new(0, 0, 0)).unwrap();
        let Outcome::Installed { version } = outcome else {
            panic!("nothing was installed: {outcome:?}");
        };
        assert!(version >= Version::new(0, 0, 3), "{version}");
        assert_eq!(reported_version(&exe).unwrap(), version);
        assert_eq!(files_in(dir.path()), [BIN]);
    }

    #[test]
    fn the_default_plan_checks_github_three_times_a_day() {
        assert_eq!(CHECK_INTERVAL.as_secs() * 3, 24 * 60 * 60);
        let source = Source::github();
        assert_eq!(
            source.api,
            "https://api.github.com/repos/tracewayapp/traceway-ai-sre-agent"
        );
        assert_eq!(
            source.downloads,
            "https://github.com/tracewayapp/traceway-ai-sre-agent"
        );
    }
}
