//! Skills handed to the coding tool for one job. The fix workflow skill and
//! the report writing skill are compiled into the binary. The Traceway
//! investigation skill is copied from wherever it is installed on this
//! machine.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::home_dir;

pub const PLUGIN_MANIFEST: &str = include_str!("../../plugin/.claude-plugin/plugin.json");
pub const FIX_SKILL: &str = include_str!("../../plugin/skills/fix/SKILL.md");
/// How to write the report that becomes the pull request or the issue.
pub const REPORT_SKILL: &str = include_str!("../../plugin/skills/report/SKILL.md");

/// Name of the plugin, which namespaces its skills in Claude Code.
pub const PLUGIN_NAME: &str = "traceway-sre";

#[derive(Debug, Clone)]
pub struct SkillBundle {
    pub plugin_dir: PathBuf,
    pub fix_skill: PathBuf,
    pub report_skill: PathBuf,
    pub traceway_skill: Option<PathBuf>,
    /// More skills a task was given: name and SKILL.md.
    pub extra: Vec<(String, PathBuf)>,
}

/// Places the Traceway read skill is commonly installed.
fn candidates() -> Vec<PathBuf> {
    let home = home_dir();
    vec![
        home.join(".agents/skills/traceway"),
        home.join(".claude/skills/traceway"),
        home.join(".codex/skills/traceway"),
        home.join(".claude/plugins/marketplaces/traceway/skills/traceway"),
    ]
}

/// Find the folder holding the Traceway skill's SKILL.md. A configured path
/// wins and is never silently replaced by a fallback.
pub fn find_traceway_skill(configured: Option<&str>) -> Option<PathBuf> {
    if let Some(dir) = configured {
        let dir = PathBuf::from(dir);
        return dir.join("SKILL.md").is_file().then_some(dir);
    }
    candidates()
        .into_iter()
        .find(|dir| dir.join("SKILL.md").is_file())
}

/// Build the plugin folder for a job under `job_dir/plugin`.
pub fn install(
    job_dir: &Path,
    traceway_skill: Option<&Path>,
    extra: &[PathBuf],
) -> Result<SkillBundle> {
    let plugin_dir = job_dir.join("plugin");
    let manifest_dir = plugin_dir.join(".claude-plugin");
    let fix_dir = plugin_dir.join("skills").join("fix");
    let report_dir = plugin_dir.join("skills").join("report");
    std::fs::create_dir_all(&manifest_dir)?;
    std::fs::create_dir_all(&fix_dir)?;
    std::fs::create_dir_all(&report_dir)?;
    std::fs::write(manifest_dir.join("plugin.json"), PLUGIN_MANIFEST)?;
    let fix_skill = fix_dir.join("SKILL.md");
    std::fs::write(&fix_skill, FIX_SKILL)?;
    let report_skill = report_dir.join("SKILL.md");
    std::fs::write(&report_skill, REPORT_SKILL)?;

    let traceway = match traceway_skill {
        Some(source) => {
            let target = plugin_dir.join("skills").join("traceway");
            copy_dir(source, &target).with_context(|| {
                format!("cannot copy the Traceway skill from {}", source.display())
            })?;
            Some(target.join("SKILL.md"))
        }
        None => None,
    };

    let mut more = Vec::new();
    for source in extra {
        if !source.join("SKILL.md").is_file() {
            anyhow::bail!("{} holds no SKILL.md", source.display());
        }
        let name = source
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "skill".to_string());
        let target = plugin_dir.join("skills").join(&name);
        copy_dir(source, &target)
            .with_context(|| format!("cannot copy the skill from {}", source.display()))?;
        more.push((name, target.join("SKILL.md")));
    }

    Ok(SkillBundle {
        plugin_dir,
        fix_skill,
        report_skill,
        traceway_skill: traceway,
        extra: more,
    })
}

/// Recursive copy that follows symlinks, since installed skills are often
/// links into a shared folder.
fn copy_dir(source: &Path, target: &Path) -> Result<()> {
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = target.join(entry.file_name());
        let meta = std::fs::metadata(&from)?;
        if meta.is_dir() {
            copy_dir(&from, &to)?;
        } else if meta.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_skills_have_frontmatter_and_contract() {
        assert!(FIX_SKILL.starts_with("---\nname: fix\n"));
        assert!(REPORT_SKILL.starts_with("---\nname: report\n"));
        // The fix skill hands the writing over to the report skill.
        assert!(FIX_SKILL.contains(&format!("`{PLUGIN_NAME}:report`")));
        // Both name every field of the report, so neither can drift from
        // the schema in `agent::report_schema`.
        let schema = crate::agent::report_schema();
        for name in schema["required"].as_array().unwrap() {
            let field = format!("`{}`", name.as_str().unwrap());
            assert!(
                FIX_SKILL.contains(&field),
                "fix skill does not name {field}"
            );
            assert!(
                REPORT_SKILL.contains(&field),
                "report skill does not document {field}"
            );
        }
        let manifest: serde_json::Value = serde_json::from_str(PLUGIN_MANIFEST).unwrap();
        assert_eq!(manifest["name"], PLUGIN_NAME);
    }

    #[test]
    fn installs_bundle_with_copied_skill() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("installed").join("traceway");
        std::fs::create_dir_all(source.join("refs")).unwrap();
        std::fs::write(source.join("SKILL.md"), "---\nname: traceway\n---\n").unwrap();
        std::fs::write(source.join("refs").join("performance.md"), "perf").unwrap();

        let found = find_traceway_skill(Some(source.to_str().unwrap())).unwrap();
        let job = dir.path().join("job");
        let bundle = install(&job, Some(&found), &[]).unwrap();

        assert!(
            bundle
                .plugin_dir
                .join(".claude-plugin/plugin.json")
                .is_file()
        );
        assert!(bundle.fix_skill.is_file());
        assert!(bundle.report_skill.is_file());
        assert!(job.join("plugin/skills/report/SKILL.md").is_file());
        assert!(bundle.traceway_skill.unwrap().is_file());
        assert!(
            job.join("plugin/skills/traceway/refs/performance.md")
                .is_file()
        );
    }

    #[test]
    fn configured_path_without_skill_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        assert!(find_traceway_skill(Some(dir.path().to_str().unwrap())).is_none());
        let bundle = install(&dir.path().join("job"), None, &[]).unwrap();
        assert!(bundle.traceway_skill.is_none());
    }
}
