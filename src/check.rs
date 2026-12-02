//! `--check`: verify that this machine is set up to run the agent. Every
//! step is read-only, apart from one tiny request to the coding tool.

use std::path::Path;
use std::sync::Arc;

use crate::agent::{self, skills};
use crate::config::{Config, PermissionMode, SourceKind};
use crate::daemon::resolve_projects;
use crate::exec::Cmd;
use crate::forge;
use crate::git;
use crate::state::InstanceLock;
use crate::traceway::{MIN_ALERTING_VERSION, Traceway, version_at_least};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Pass,
    Warn,
    Fail,
    Note,
}

#[derive(Default)]
struct Report {
    passed: usize,
    warned: usize,
    failed: usize,
}

impl Report {
    fn add(&mut self, status: Status, name: &str, detail: impl AsRef<str>) {
        let tag = match status {
            Status::Pass => {
                self.passed += 1;
                "PASS"
            }
            Status::Warn => {
                self.warned += 1;
                "WARN"
            }
            Status::Fail => {
                self.failed += 1;
                "FAIL"
            }
            Status::Note => "NOTE",
        };
        let detail = detail.as_ref();
        let mut lines = detail.lines();
        println!("  {tag}  {name}: {}", lines.next().unwrap_or_default());
        for line in lines {
            println!("        {line}");
        }
    }

    fn section(&self, title: &str) {
        println!("\n{title}");
    }
}

/// What `--check` says about `runtime.auto_update`.
fn auto_update_note(cfg: &Config) -> String {
    if !cfg.runtime.auto_update {
        return "off (runtime.auto_update is false). Update by hand with the install script".into();
    }
    if crate::update::target().is_none() {
        return "on, but there is no prebuilt binary for this machine, so nothing is installed. \
                Update by hand with the install script"
            .into();
    }
    format!(
        "on. The service looks for a newer release every {} hours and restarts onto it when no \
         job is running. Turn it off with runtime.auto_update: false",
        crate::update::CHECK_INTERVAL.as_secs() / 3600
    )
}

fn same_url(a: &str, b: &str) -> bool {
    a.trim()
        .trim_end_matches('/')
        .eq_ignore_ascii_case(b.trim().trim_end_matches('/'))
}

/// Run every check and print the results. Returns true when nothing failed.
pub async fn run(config_path: &Path, offline: bool) -> bool {
    let mut r = Report::default();
    println!("Checking the setup for traceway-sre-agent");

    r.section("Configuration");
    let cfg = match Config::load(config_path) {
        Ok(cfg) => {
            r.add(
                Status::Pass,
                "config file",
                config_path.display().to_string(),
            );
            cfg
        }
        Err(err) => {
            r.add(Status::Fail, "config file", format!("{err:#}"));
            println!("\nResult: the config file must load before anything else can be checked.");
            return false;
        }
    };
    let ack = cfg.traceway.ack_enabled();
    let restricted = cfg.agent.permission_mode == PermissionMode::Restricted;
    if !restricted {
        r.add(
            Status::Warn,
            "permission mode",
            "bypass. The coding tool can run any command on this machine while it reads \
             production data",
        );
    }

    r.section("Tools");
    match Cmd::new("git").arg("--version").run_ok().await {
        Ok(out) => r.add(Status::Pass, "git", out.stdout.trim()),
        Err(err) => r.add(Status::Fail, "git", format!("{err:#}")),
    }
    let coding_agent = agent::build(&cfg.agent);
    let tool = cfg.agent.tool.label();
    let tool_ok = match coding_agent.version().await {
        Ok(version) => {
            r.add(Status::Pass, tool, version);
            true
        }
        Err(err) => {
            r.add(
                Status::Fail,
                tool,
                format!("`{}` could not be run: {err:#}", cfg.agent.binary()),
            );
            false
        }
    };
    let forge = forge::build(&cfg.forge);
    let forge_ok = match forge.check().await {
        Ok(detail) => {
            r.add(Status::Pass, forge.name(), detail);
            true
        }
        Err(err) => {
            r.add(Status::Fail, forge.name(), format!("{err:#}"));
            false
        }
    };

    let tw = Arc::new(Traceway::new(&cfg.traceway));
    let read_version = match tw.version().await {
        Ok(version) => {
            r.add(Status::Pass, "traceway CLI", &version);
            Some(version)
        }
        Err(err) => {
            r.add(
                Status::Fail,
                "traceway CLI",
                format!(
                    "{err:#}\nInstall it with: curl -fsSL https://cli.tracewayapp.com/install.sh | sh"
                ),
            );
            None
        }
    };
    let alerting_ok = read_version
        .as_deref()
        .is_some_and(|v| version_at_least(v, MIN_ALERTING_VERSION));
    if let Some(version) = &read_version
        && !alerting_ok
    {
        let needs_it = cfg.traceway.sources.contains(&SourceKind::AlertHistory);
        r.add(
                if needs_it { Status::Fail } else { Status::Warn },
                "traceway CLI version",
                format!(
                    "{version} is older than {MIN_ALERTING_VERSION}. {}\nUpgrade with: curl -fsSL https://cli.tracewayapp.com/install.sh | sh",
                    if needs_it {
                        "The alert_history source needs the newer `notification-history` command."
                    } else {
                        "On-call lookups by email and the alert_history source need the newer release."
                    }
                ),
            );
    }
    let write_version = if ack {
        match tw.write_version().await {
            Ok(version) => {
                r.add(Status::Pass, "traceway-write CLI", &version);
                Some(version)
            }
            Err(err) => {
                r.add(
                    Status::Fail,
                    "traceway-write CLI",
                    format!(
                        "{err:#}\nNeeded to acknowledge pages. Install it with: curl -fsSL \
                         https://cli.tracewayapp.com/install.sh | sh -s -- --write\nOr set \
                         traceway.acknowledge: never"
                    ),
                );
                None
            }
        }
    } else {
        r.add(
            Status::Note,
            "traceway-write CLI",
            "not needed. Nothing is configured to be acknowledged",
        );
        None
    };

    r.section("Traceway");
    let mut projects = Vec::new();
    if read_version.is_some() {
        let login_hint = format!(
            "Run: traceway login --url {} --profile {}",
            cfg.traceway.server_url(),
            cfg.traceway.profile
        );
        let mut profile_ok = false;
        match tw.profiles().await {
            Ok(list) => match list.data.iter().find(|p| p.name == cfg.traceway.profile) {
                Some(profile) if same_url(&profile.url, &cfg.traceway.server_url) => {
                    profile_ok = true;
                    r.add(
                        Status::Pass,
                        "profile",
                        format!(
                            "'{}' at {} as {}",
                            profile.name,
                            profile.url,
                            if profile.username.is_empty() {
                                "a token"
                            } else {
                                &profile.username
                            }
                        ),
                    );
                }
                Some(profile) => r.add(
                    Status::Fail,
                    "profile",
                    format!(
                        "'{}' points at {} but traceway.server_url is {}",
                        profile.name,
                        profile.url,
                        cfg.traceway.server_url()
                    ),
                ),
                None => r.add(
                    Status::Fail,
                    "profile",
                    format!("'{}' does not exist. {login_hint}", cfg.traceway.profile),
                ),
            },
            Err(err) => r.add(Status::Fail, "profile", format!("{err:#}")),
        }

        if profile_ok {
            match resolve_projects(&cfg, &tw).await {
                Ok(resolved) => {
                    for p in &resolved {
                        r.add(
                            Status::Pass,
                            "project",
                            format!("{} ({}) -> {} repo(s)", p.name, p.id, p.repos.len()),
                        );
                    }
                    projects = resolved;
                }
                Err(err) => r.add(
                    Status::Fail,
                    "projects",
                    format!("{err:#}\nIf the login expired: {login_hint}"),
                ),
            }
        }

        for project in &projects {
            if cfg.traceway.sources.contains(&SourceKind::Pages) {
                match tw.pages_list(&project.id, "open").await {
                    Ok(pages) => r.add(
                        Status::Pass,
                        "on-call pages",
                        format!("{}: {} open right now", project.name, pages.len()),
                    ),
                    Err(err) => r.add(Status::Fail, "on-call pages", format!("{err:#}")),
                }
            }
            if cfg.traceway.sources.contains(&SourceKind::AlertHistory) && alerting_ok {
                let from = chrono::Utc::now()
                    - chrono::Duration::minutes(cfg.traceway.alert_history_lookback_minutes as i64);
                match tw.alert_history(&project.id, from).await {
                    Ok(entries) => r.add(
                        Status::Pass,
                        "alert history",
                        format!(
                            "{}: {} notification(s) in the last {} minutes",
                            project.name,
                            entries.len(),
                            cfg.traceway.alert_history_lookback_minutes
                        ),
                    ),
                    Err(err) => r.add(Status::Fail, "alert history", format!("{err:#}")),
                }
            }
        }

        if let Some(user) = &cfg.traceway.only_paged_user
            && user.contains('@')
            && !alerting_ok
        {
            r.add(
                Status::Warn,
                "only_paged_user",
                format!(
                    "matching by email needs traceway CLI {MIN_ALERTING_VERSION} or newer. \
                         Use the member's display name or numeric user id, or upgrade"
                ),
            );
        }
    }

    if write_version.is_some() {
        let wanted = cfg.traceway.write_profile.clone();
        let login_hint = format!(
            "Run: traceway-write login --url {}{}",
            cfg.traceway.server_url(),
            wanted
                .as_ref()
                .map(|p| format!(" --profile {p}"))
                .unwrap_or_default()
        );
        match tw.write_profiles().await {
            Ok(list) => {
                let name = wanted.clone().unwrap_or_else(|| {
                    if list.current.is_empty() {
                        "default".to_string()
                    } else {
                        list.current.clone()
                    }
                });
                match list.data.iter().find(|p| p.name == name) {
                    Some(profile) if same_url(&profile.url, &cfg.traceway.server_url) => {
                        match tw.write_projects().await {
                            Ok(_) => r.add(
                                Status::Pass,
                                "write profile",
                                format!("'{name}' at {} is logged in", profile.url),
                            ),
                            Err(err) => r.add(
                                Status::Fail,
                                "write profile",
                                format!("'{name}' cannot reach the server: {err:#}\n{login_hint}"),
                            ),
                        }
                        r.add(
                            Status::Note,
                            "agent writes",
                            "an organization admin must turn on Settings > Agent Access > Allow \
                             agent writes.\nThis cannot be tested without changing something, so \
                             the first acknowledgement will tell",
                        );
                    }
                    Some(profile) => r.add(
                        Status::Fail,
                        "write profile",
                        format!(
                            "'{name}' points at {} but traceway.server_url is {}",
                            profile.url,
                            cfg.traceway.server_url()
                        ),
                    ),
                    None => r.add(
                        Status::Fail,
                        "write profile",
                        format!("'{name}' does not exist. {login_hint}"),
                    ),
                }
            }
            Err(err) => r.add(Status::Fail, "write profile", format!("{err:#}")),
        }
    }

    r.section("Repositories");
    for project in &cfg.projects {
        for repo in &project.repos {
            let name = repo.name();
            if !git::is_repo(&repo.path).await {
                r.add(
                    Status::Fail,
                    &name,
                    format!("{} is not a git repository", repo.path.display()),
                );
                continue;
            }
            let mut problems: Vec<String> = Vec::new();
            let mut details: Vec<String> = Vec::new();
            match git::remote_url(&repo.path, &repo.remote).await {
                Ok(url) => details.push(format!("remote {} = {url}", repo.remote)),
                Err(_) => problems.push(format!("remote '{}' is not configured", repo.remote)),
            }
            if problems.is_empty() {
                match git::remote_branch_exists(&repo.path, &repo.remote, &repo.base_branch).await {
                    Ok(true) => details.push(format!("base branch {}", repo.base_branch)),
                    Ok(false) => problems.push(format!(
                        "base branch '{}' does not exist on {}",
                        repo.base_branch, repo.remote
                    )),
                    Err(err) => problems.push(format!("cannot reach the remote: {err:#}")),
                }
            }
            for key in ["user.name", "user.email"] {
                let set = git::run(&repo.path, &["config", "--get", key])
                    .await
                    .is_ok_and(|o| !o.stdout.trim().is_empty());
                if !set {
                    problems.push(format!("git {key} is not set, so commits would fail"));
                }
            }
            if forge_ok {
                match forge.check_repo(&repo.path).await {
                    Ok(detail) => details.push(format!("{} {detail}", forge.name())),
                    Err(err) => problems.push(format!("{err:#}")),
                }
            }
            if problems.is_empty() {
                r.add(Status::Pass, &name, details.join(", "));
            } else {
                r.add(Status::Fail, &name, problems.join("\n"));
            }
            if restricted && repo.allowed_commands.is_empty() {
                r.add(
                    Status::Warn,
                    &name,
                    "no allowed_commands. The coding tool cannot run tests or builds here, so \
                     fixes will be unverified",
                );
            }
        }
    }

    r.section("Runtime");
    let work_dir = &cfg.runtime.work_dir;
    let probe = work_dir.join(".write-test");
    match std::fs::create_dir_all(work_dir).and_then(|_| std::fs::write(&probe, b"ok")) {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            r.add(Status::Pass, "work dir", work_dir.display().to_string());
        }
        Err(err) => r.add(
            Status::Fail,
            "work dir",
            format!("{} is not writable: {err}", work_dir.display()),
        ),
    }
    match InstanceLock::acquire(&cfg.runtime.state_file) {
        Ok(_) => r.add(
            Status::Pass,
            "state file",
            cfg.runtime.state_file.display().to_string(),
        ),
        Err(_) => r.add(
            Status::Note,
            "state file",
            format!(
                "{} is in use, so a daemon is already running with this config",
                cfg.runtime.state_file.display()
            ),
        ),
    }
    r.add(Status::Note, "auto update", auto_update_note(&cfg));
    match skills::find_traceway_skill(cfg.traceway.skills_dir.as_deref()) {
        Some(dir) => r.add(Status::Pass, "Traceway skill", dir.display().to_string()),
        None => r.add(
            Status::Warn,
            "Traceway skill",
            "not found. Jobs still run, with `traceway --help` as the only reference.\nInstall \
             it with: npx skills add tracewayapp/skills --skill traceway\nOr point \
             traceway.skills_dir at the folder that holds its SKILL.md",
        ),
    }
    r.add(
        Status::Pass,
        "fix skill",
        format!(
            "built in ({} bytes), loaded as traceway-sre:fix",
            skills::FIX_SKILL.len()
        ),
    );
    r.add(
        Status::Pass,
        "report skill",
        format!(
            "built in ({} bytes), loaded as traceway-sre:report",
            skills::REPORT_SKILL.len()
        ),
    );

    r.section("Telemetry");
    match &cfg.telemetry {
        None => r.add(
            Status::Note,
            "telemetry",
            "off. Add a `telemetry` section to see every job, its logs and the coding tool's \
             conversation in Traceway",
        ),
        Some(telemetry) => {
            match crate::telemetry::probe(telemetry).await {
                Ok(detail) => r.add(Status::Pass, "telemetry", detail),
                Err(err) => r.add(Status::Fail, "telemetry", format!("{err:#}")),
            }
            r.add(
                Status::Note,
                "telemetry project",
                format!(
                    "the token must belong to a project created with framework \"OpenTelemetry\". \
                     An ingest token cannot read that back, so check it in the dashboard.\n\
                     Sending as service `{}`, environment `{}`, prompts and tool output {}",
                    telemetry.service_name,
                    telemetry.environment,
                    if telemetry.capture_content {
                        "included"
                    } else {
                        "left out"
                    }
                ),
            );
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(config_path)
                && meta.permissions().mode() & 0o077 != 0
            {
                r.add(
                    Status::Warn,
                    "config file mode",
                    format!(
                        "{} holds the telemetry token and is readable by other users. Run: \
                         chmod 600 {}",
                        config_path.display(),
                        config_path.display()
                    ),
                );
            }
        }
    }

    r.section("Coding tool");
    if !tool_ok {
        r.add(
            Status::Fail,
            "live test",
            "skipped, the tool is not installed",
        );
    } else if offline {
        r.add(Status::Note, "live test", "skipped because of --offline");
    } else {
        println!(
            "  ....  asking {tool} for one word with model {} and effort {}",
            cfg.agent.model.as_deref().unwrap_or("default"),
            cfg.agent.effort.as_deref().unwrap_or("default")
        );
        match coding_agent.smoke_test().await {
            Ok(detail) => r.add(Status::Pass, "live test", detail),
            Err(err) => r.add(
                Status::Fail,
                "live test",
                format!("{err:#}\nCheck that the tool is logged in and that the model and effort names are valid"),
            ),
        }
    }

    println!(
        "\nResult: {} passed, {} warning(s), {} failed.",
        r.passed, r.warned, r.failed
    );
    if r.failed == 0 {
        println!(
            "This machine is ready. Start with: traceway-sre-agent --config {} supervise",
            config_path.display()
        );
    } else {
        println!("Fix the FAIL lines above, then run --check again.");
    }
    r.failed == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_compare_loosely() {
        assert!(same_url(
            "https://Cloud.tracewayapp.com/",
            "https://cloud.tracewayapp.com"
        ));
        assert!(!same_url("https://a.example", "https://b.example"));
    }
}
