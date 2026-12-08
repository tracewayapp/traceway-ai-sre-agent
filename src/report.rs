//! Markdown for pull requests and issues. Both read top down in the same
//! order: the impact, a quick rundown of the cause, then the fix. Whatever
//! backs that up (the reasoning, what Traceway recorded, the evidence, the
//! run) follows in collapsed blocks. Detection facts come straight from
//! Traceway, the analysis comes from the coding tool, and anything untrusted
//! is kept inside code fences or code spans.

use chrono::{DateTime, Duration, SecondsFormat, Timelike, Utc};

use crate::agent::AgentReport;
use crate::config::{EvidenceMode, SourceKind};
use crate::exec::head;
use crate::forge::title_marker;
use crate::redact::Scrubber;
use crate::state::Firing;
use crate::traceway::models::{ExceptionGroup, Occurrence, PageDetail, RelatedEntity, TrendPoint};
use crate::traceway::sources::Notification;

const FIELD_LIMIT: usize = 12_000;
const STACK_LIMIT: usize = 5_000;
const EVIDENCE_FILE_LIMIT: usize = 8_000;
/// Room kept free for the line that names the evidence files left out. A
/// job hands over at most 20 files, each named with up to 80 characters.
const LEFT_OUT_NOTE_ROOM: usize = 2_000;
/// Room for the block that folds all the evidence away.
const EVIDENCE_WRAP_ROOM: usize = 200;

/// What the daemon read from Traceway about a notification before the
/// coding tool ran.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub page: Option<PageDetail>,
    pub group: Option<ExceptionGroup>,
    pub last_occurrence: Option<Occurrence>,
    pub related: Option<RelatedEntity>,
    pub trend: Vec<TrendPoint>,
    /// The trend was rebuilt from a sample of recent occurrences.
    pub trend_is_sample: bool,
    /// Lookups that failed. Shown so a thin report explains itself.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    PullRequest,
    Issue,
}

#[derive(Debug, Clone)]
pub enum Evidence {
    Text {
        caption: String,
        name: String,
        content: String,
    },
    Image {
        caption: String,
        name: String,
        url: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct RunDetails {
    pub tool_label: String,
    pub tool_version: String,
    pub model: String,
    pub effort: String,
    pub restricted: bool,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub cost_usd: Option<f64>,
    pub turns: Option<u64>,
    pub attempt: u32,
    /// What happens to the on-call page, in words.
    pub ack_note: String,
    /// What redaction hid, in words, such as "6 IP addresses".
    pub redacted: Option<String>,
    pub notes: Vec<String>,
}

pub struct ReportInput<'a> {
    pub kind: Kind,
    pub notification: &'a Notification,
    pub project_name: &'a str,
    pub server_url: &'a str,
    pub facts: &'a Facts,
    pub report: &'a AgentReport,
    pub run: &'a RunDetails,
    pub evidence: &'a [Evidence],
    pub diff_stat: &'a str,
    pub limit: usize,
    /// Every alert of the job, `notification` among them.
    pub alerts: &'a [Notification],
    /// The incident a pull request fixes, when it is one the agent already
    /// reported.
    pub incident: Option<&'a str>,
    pub evidence_mode: EvidenceMode,
    /// Where the evidence files were kept on this machine, for `Summary`.
    pub evidence_kept_at: &'a str,
}

/// Redact everything in a report's inputs that came from production or from
/// the coding tool: the tool's fields, the evidence, the alerts and what
/// Traceway recorded. Text the daemon writes itself is left as it is.
pub fn scrub_inputs(
    scrubber: &mut Scrubber,
    report: &mut AgentReport,
    evidence: &mut [Evidence],
    alerts: &mut [Notification],
    facts: &mut Facts,
) {
    for field in [
        &mut report.title,
        &mut report.impact,
        &mut report.root_cause,
        &mut report.reasoning,
        &mut report.fix_summary,
        &mut report.verification,
        &mut report.why_not_fixed,
        &mut report.next_steps,
        &mut report.update,
    ] {
        *field = scrubber.scrub(field);
    }
    for item in &mut report.evidence {
        item.caption = scrubber.scrub(&item.caption);
    }
    for item in evidence.iter_mut() {
        match item {
            Evidence::Text {
                caption, content, ..
            } => {
                *caption = scrubber.scrub(caption);
                *content = scrubber.scrub(content);
            }
            Evidence::Image { caption, .. } => *caption = scrubber.scrub(caption),
        }
    }
    for n in alerts.iter_mut() {
        n.subject = scrubber.scrub(&n.subject);
        n.rule_name = scrubber.scrub(&n.rule_name);
        n.body = scrubber.scrub(&n.body);
    }
    if let Some(group) = &mut facts.group {
        group.stack_trace = scrubber.scrub(&group.stack_trace);
    }
    if let Some(occ) = &mut facts.last_occurrence {
        occ.stack_trace = scrubber.scrub(&occ.stack_trace);
    }
    if let Some(rel) = &mut facts.related {
        rel.name = scrubber.scrub(&rel.name);
    }
    if let Some(page) = &mut facts.page {
        page.page.subject = scrubber.scrub(&page.page.subject);
        page.page.body = scrubber.scrub(&page.page.body);
    }
    for note in facts.notes.iter_mut() {
        *note = scrubber.scrub(note);
    }
}

// ---------- small text helpers ----------

fn fmt_time(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

pub fn fmt_duration(d: Duration) -> String {
    let secs = d.num_seconds().max(0);
    if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// Collapse to one line and cap the length.
pub fn one_line(text: &str, max: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= max {
        joined
    } else {
        let cut: String = joined.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    }
}

/// Untrusted text as an inline code span that is safe inside a table cell.
fn code_cell(text: &str) -> String {
    let cleaned = one_line(text, 160).replace('`', "'").replace('|', "\\|");
    if cleaned.is_empty() {
        "n/a".to_string()
    } else {
        format!("`{cleaned}`")
    }
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// A code fence that the content cannot break out of.
fn fence(text: &str, lang: &str) -> String {
    let mut longest = 0;
    let mut current = 0;
    for c in text.chars() {
        if c == '`' {
            current += 1;
            longest = longest.max(current);
        } else {
            current = 0;
        }
    }
    let ticks = "`".repeat(longest.max(2) + 1);
    format!("{ticks}{lang}\n{}\n{ticks}", text.trim_end_matches('\n'))
}

fn details(summary: &str, body: &str) -> String {
    details_block(summary, body, false)
}

/// A block the reader can fold. It starts folded unless `open` is set.
fn details_block(summary: &str, body: &str, open: bool) -> String {
    format!(
        "<details{}>\n<summary>{}</summary>\n\n{body}\n\n</details>",
        if open { " open" } else { "" },
        html_escape(&one_line(summary, 160))
    )
}

/// The first paragraph of a Markdown field.
fn first_paragraph(text: &str) -> &str {
    text.trim().split("\n\n").next().unwrap_or_default()
}

/// Close what a cut through the middle of `text` left open, so the footer
/// that follows is neither a code block nor folded away.
fn close_open_blocks(text: &str) -> String {
    let mut out = text.trim_end().to_string();
    if let Some(fence) = open_fence(&out) {
        out.push_str(&format!("\n{fence}"));
    }
    let open = out.matches("<details").count();
    let closed = out.matches("</details>").count();
    for _ in closed..open {
        out.push_str("\n\n</details>");
    }
    out
}

/// Strip leading whitespace from every line, as in `git show --stat` output.
fn unindent(text: &str) -> String {
    text.lines()
        .map(str::trim_start)
        .collect::<Vec<_>>()
        .join("\n")
}

fn truncated(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.len() <= max {
        text.to_string()
    } else {
        format!("{}\n\n[... truncated to fit ...]", head(text, max))
    }
}

/// The closing line for a code fence that `text` opens and never closes.
fn open_fence(text: &str) -> Option<String> {
    let mut open: Option<(char, usize, &str)> = None;
    for full in text.lines() {
        let line = full.trim_start();
        let Some(marker) = line.chars().next().filter(|c| matches!(c, '`' | '~')) else {
            continue;
        };
        let len = line.chars().take_while(|c| *c == marker).count();
        if len < 3 {
            continue;
        }
        let rest = &line[len..];
        match open {
            // "```code```" on one line is a code span, not a fence.
            None if marker == '`' && rest.contains('`') => {}
            None => open = Some((marker, len, &full[..full.len() - line.len()])),
            // Only a bare fence of the same kind, at least as long, closes it.
            Some((m, l, _)) if m == marker && len >= l && rest.trim().is_empty() => open = None,
            Some(_) => {}
        }
    }
    // Indented like its opening line, so a fence inside a list item is
    // closed inside that item.
    open.map(|(marker, len, indent)| format!("{indent}{}", marker.to_string().repeat(len)))
}

/// A Markdown field written by the coding tool, or a placeholder.
fn field(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return "_Not provided._".to_string();
    }
    // A fence that is cut off by the limit, or that the tool never closed,
    // would turn every section after this one into a code block.
    let cut = head(text, FIELD_LIMIT).trim_end();
    let mut out = cut.to_string();
    if let Some(fence) = open_fence(cut) {
        out.push_str(&format!("\n{fence}"));
    }
    if cut.len() < text.len() {
        out.push_str("\n\n[... truncated to fit ...]");
    }
    out
}

fn link_ok(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && !url
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '<' | '>' | '(' | ')' | '"'))
}

// ---------- links ----------

pub struct Links {
    pub items: Vec<(String, String)>,
}

pub fn links(n: &Notification, facts: &Facts, server_url: &str) -> Links {
    let mut items = Vec::new();
    let project = &n.project_id;
    if let Some(hash) = &n.issue_hash {
        items.push((
            "Issue in Traceway".to_string(),
            format!("{server_url}/issues/{hash}?projectId={project}"),
        ));
        if let Some(occ) = &facts.last_occurrence
            && let Some(at) = occ.recorded_at
        {
            items.push((
                "Latest occurrence".to_string(),
                format!(
                    "{server_url}/issues/{hash}/{}?t={}&projectId={project}",
                    occ.id,
                    iso(at)
                ),
            ));
        }
    }
    if let Some(occ) = &facts.last_occurrence
        && !occ.trace_id.is_empty()
        && let Some(at) = occ.recorded_at
    {
        items.push((
            "Trace of the latest occurrence".to_string(),
            format!(
                "{server_url}/spans/{}?at={}&projectId={project}",
                occ.trace_id,
                iso(at)
            ),
        ));
    }
    if let Some(page) = n.page_id {
        items.push((
            "On-call page".to_string(),
            format!("{server_url}/on-call?tab=pages&page={page}&projectId={project}"),
        ));
    }
    if n.issue_hash.is_none() && !n.url.is_empty() {
        let target = if n.url.starts_with('/') {
            format!("{server_url}{}", n.url)
        } else {
            n.url.clone()
        };
        items.push(("Alert target in Traceway".to_string(), target));
    }
    items.retain(|(_, url)| link_ok(url));
    Links { items }
}

// ---------- chart ----------

/// Rebuild hourly counts from occurrence timestamps, with empty hours filled in.
pub fn bucket_hourly(times: &[DateTime<Utc>]) -> Vec<TrendPoint> {
    let floor = |t: &DateTime<Utc>| {
        t.with_minute(0)
            .and_then(|t| t.with_second(0))
            .and_then(|t| t.with_nanosecond(0))
            .unwrap_or(*t)
    };
    let hours: Vec<DateTime<Utc>> = times.iter().map(floor).collect();
    let (Some(first), Some(last)) = (hours.iter().min(), hours.iter().max()) else {
        return Vec::new();
    };
    // Keep the newest two days when the sample spans longer than that.
    let start = (*first).max(*last - Duration::hours(47));
    let mut points = Vec::new();
    let mut cursor = start;
    while cursor <= *last {
        let count = hours.iter().filter(|h| **h == cursor).count() as u64;
        points.push(TrendPoint {
            timestamp: Some(cursor),
            count,
        });
        cursor += Duration::hours(1);
    }
    points
}

/// Mermaid bar chart of occurrences per hour. GitHub renders it inline.
pub fn trend_chart(points: &[TrendPoint], sampled: bool) -> Option<String> {
    let mut points: Vec<(DateTime<Utc>, u64)> = points
        .iter()
        .filter_map(|p| p.timestamp.map(|t| (t, p.count)))
        .collect();
    points.sort_by_key(|(t, _)| *t);
    if points.len() > 24 {
        points.drain(..points.len() - 24);
    }
    let max = points.iter().map(|(_, c)| *c).max().unwrap_or(0);
    if points.len() < 2 || max == 0 {
        return None;
    }
    let one_day = points
        .first()
        .zip(points.last())
        .is_some_and(|(a, b)| a.0.date_naive() == b.0.date_naive());
    let labels: Vec<String> = points
        .iter()
        .map(|(t, _)| {
            if one_day {
                format!("\"{}\"", t.format("%H:00"))
            } else {
                format!("\"{}\"", t.format("%d %Hh"))
            }
        })
        .collect();
    let values: Vec<String> = points.iter().map(|(_, c)| c.to_string()).collect();
    let title = if sampled {
        "Occurrences per hour, UTC (recent sample)"
    } else {
        "Occurrences per hour, UTC"
    };
    Some(format!(
        "```mermaid\nxychart-beta\n    title \"{title}\"\n    x-axis [{}]\n    y-axis \"Occurrences\" 0 --> {max}\n    bar [{}]\n```",
        labels.join(", "),
        values.join(", ")
    ))
}

// ---------- sections ----------

fn trigger_phrase(n: &Notification) -> String {
    match (n.source, n.page_id) {
        (SourceKind::Pages, Some(id)) => format!("on-call page #{id}"),
        (SourceKind::Pages, None) => "an on-call page".to_string(),
        (SourceKind::AlertHistory, _) => "an alert rule notification".to_string(),
        (SourceKind::Manual, _) => "a manual trigger".to_string(),
    }
}

fn detection_table(input: &ReportInput) -> String {
    let n = input.notification;
    let facts = input.facts;
    let mut rows: Vec<(String, String)> = Vec::new();

    rows.push(("Trigger".into(), trigger_phrase(n)));
    if !n.rule_name.is_empty() || !n.rule_type.is_empty() {
        let kind = if n.rule_type.is_empty() {
            String::new()
        } else {
            format!(" (type `{}`)", n.rule_type)
        };
        rows.push((
            "Alert rule".into(),
            format!("{}{kind}", code_cell(&n.rule_name)),
        ));
    }
    if !n.severity.is_empty() {
        rows.push(("Severity".into(), n.severity.clone()));
    }
    if !n.subject.is_empty() {
        rows.push(("Alert subject".into(), code_cell(&n.subject)));
    }
    rows.push(("Traceway project".into(), code_cell(input.project_name)));
    if let Some(hash) = &n.issue_hash {
        rows.push(("Issue hash".into(), format!("`{hash}`")));
    }
    if let Some(group) = &facts.group {
        if let Some(t) = group.first_seen {
            rows.push(("First seen".into(), fmt_time(t)));
        }
        if let Some(t) = group.last_seen {
            rows.push(("Last seen".into(), fmt_time(t)));
        }
        rows.push(("Occurrences".into(), group.count.to_string()));
    }
    if let Some(page) = &facts.page
        && page.page.event_count > 1
    {
        rows.push((
            "Alert events on this page".into(),
            page.page.event_count.to_string(),
        ));
    }
    if let Some(rel) = &facts.related {
        let mut what = format!(
            "{} {}",
            rel.trace_type.replace('_', " "),
            code_cell(&rel.name)
        );
        if rel.status_code > 0 {
            what.push_str(&format!(", status {}", rel.status_code));
        }
        if rel.duration > 0 {
            let ms = rel.duration as f64 / 1_000_000.0;
            if ms >= 1_000.0 {
                what.push_str(&format!(", {:.1} s", ms / 1_000.0));
            } else {
                what.push_str(&format!(", {ms:.1} ms"));
            }
        }
        rows.push(("Where it happened".into(), what.trim().to_string()));
    }
    if let Some(occ) = &facts.last_occurrence {
        if !occ.server_name.is_empty() {
            rows.push(("Server".into(), code_cell(&occ.server_name)));
        }
        if !occ.app_version.is_empty() {
            rows.push(("App version".into(), code_cell(&occ.app_version)));
        }
    }

    let mut out = String::from("| | |\n|---|---|\n");
    for (name, value) in rows {
        out.push_str(&format!("| **{name}** | {value} |\n"));
    }
    out
}

fn timeline(input: &ReportInput) -> String {
    let n = input.notification;
    let facts = input.facts;
    let mut events: Vec<(DateTime<Utc>, String)> = Vec::new();

    if let Some(group) = &facts.group {
        if let Some(t) = group.first_seen {
            events.push((t, "Traceway recorded the first occurrence".into()));
        }
        if let (Some(first), Some(last)) = (group.first_seen, group.last_seen)
            && last != first
        {
            events.push((last, "Most recent occurrence".into()));
        }
    }
    if let Some(t) = n.occurred_at {
        events.push((t, "Occurrence that triggered the alert".into()));
    }
    if let Some(t) = n.created_at {
        let rule = code_cell(&n.rule_name);
        events.push((
            t,
            match (n.source, n.page_id) {
                (SourceKind::Pages, Some(id)) => {
                    format!("Alert rule {rule} fired and opened on-call page #{id}")
                }
                (SourceKind::Manual, _) => {
                    "Someone started the SRE agent by hand for this issue".to_string()
                }
                _ => format!("Alert rule {rule} fired and notified a channel"),
            },
        ));
    }
    if let Some(page) = &facts.page {
        for delivery in page.notifications.iter().take(12) {
            let Some(t) = delivery.sent_at.or(delivery.created_at) else {
                continue;
            };
            events.push((
                t,
                format!(
                    "Escalation level {}: {} to {} ({})",
                    delivery.level,
                    code_cell(&delivery.method_type),
                    code_cell(&delivery.target_desc),
                    one_line(&delivery.status, 20).replace('|', "")
                ),
            ));
        }
    }
    events.push((
        input.run.started_at,
        format!(
            "SRE agent picked it up and started {}",
            input.run.tool_label
        ),
    ));
    events.push((
        input.run.finished_at,
        match input.kind {
            Kind::PullRequest => "SRE agent finished with a fix".to_string(),
            Kind::Issue => "SRE agent finished without a fix".to_string(),
        },
    ));
    events.sort_by_key(|(t, _)| *t);

    let mut out = String::from("| Time (UTC) | Event |\n|---|---|\n");
    for (t, what) in events {
        out.push_str(&format!("| {} | {what} |\n", t.format("%Y-%m-%d %H:%M:%S")));
    }
    out
}

/// What the daemon read from Traceway itself: the alert, the timeline, the
/// trend and the stack trace. None of it was written by the coding tool.
fn detection(input: &ReportInput) -> String {
    let mut out = detection_table(input);
    if input.alerts.len() > 1 {
        out.push_str(&format!(
            "\n**Alerts in this incident**\n\n{} alerts fired close together and were \
             investigated as one incident.\n\n",
            input.alerts.len()
        ));
        out.push_str(&alerts_table(input.alerts));
    }
    out.push_str("\n**Timeline**\n\n");
    out.push_str(&timeline(input));
    if let Some(chart) = trend_chart(&input.facts.trend, input.facts.trend_is_sample) {
        out.push_str("\n**Occurrence trend**\n\n");
        out.push_str(&chart);
        out.push('\n');
    }
    if let Some(trace) = stack_trace(input) {
        out.push('\n');
        out.push_str(&trace);
        out.push('\n');
    }
    if !input.facts.notes.is_empty() {
        out.push_str("\nSome Traceway lookups failed while collecting these details:\n");
        for note in &input.facts.notes {
            out.push_str(&format!("- {}\n", one_line(note, 300)));
        }
    }
    out.trim_end().to_string()
}

/// One row per alert: when it fired, the rule, and the subject.
fn alerts_table(alerts: &[Notification]) -> String {
    let mut sorted: Vec<&Notification> = alerts.iter().collect();
    sorted.sort_by_key(|n| n.created_at);
    let mut out = String::from("| Fired (UTC) | Alert rule | Subject |\n|---|---|---|\n");
    for n in sorted.iter().take(20) {
        let at = n
            .created_at
            .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_else(|| "unknown".into());
        let rule = if n.rule_name.is_empty() {
            match &n.issue_hash {
                Some(hash) => format!("issue `{hash}`"),
                None => "n/a".into(),
            }
        } else {
            code_cell(&n.rule_name)
        };
        out.push_str(&format!("| {at} | {rule} | {} |\n", code_cell(&n.subject)));
    }
    if sorted.len() > 20 {
        out.push_str(&format!("\nAnd {} more.\n", sorted.len() - 20));
    }
    out
}

fn stack_trace(input: &ReportInput) -> Option<String> {
    let trace = input
        .facts
        .last_occurrence
        .as_ref()
        .map(|o| o.stack_trace.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            input
                .facts
                .group
                .as_ref()
                .map(|g| g.stack_trace.as_str())
                .filter(|s| !s.trim().is_empty())
        })?;
    Some(details(
        "Stack trace of the latest occurrence",
        &fence(&truncated(trace, STACK_LIMIT), "text"),
    ))
}

fn run_table(input: &ReportInput) -> String {
    run_rows(input.run, input.report)
}

fn run_rows(run: &RunDetails, report: &AgentReport) -> String {
    let mut rows: Vec<(&str, String)> = vec![
        (
            "Coding tool",
            format!("{} {}", run.tool_label, run.tool_version)
                .trim()
                .to_string(),
        ),
        (
            "Model",
            if run.model.is_empty() {
                "tool default".into()
            } else {
                format!("`{}`", run.model)
            },
        ),
        (
            "Effort",
            if run.effort.is_empty() {
                "tool default".into()
            } else {
                format!("`{}`", run.effort)
            },
        ),
        (
            "Permissions",
            if run.restricted {
                "restricted allowlist. The daemon did the commit, push and publishing".into()
            } else {
                "bypass. The coding tool could run any command".into()
            },
        ),
        ("Duration", fmt_duration(run.finished_at - run.started_at)),
    ];
    if let Some(cost) = run.cost_usd {
        rows.push(("Cost", format!("${cost:.2}")));
    }
    if let Some(turns) = run.turns {
        rows.push(("Turns", turns.to_string()));
    }
    if run.attempt > 1 {
        rows.push(("Attempt", run.attempt.to_string()));
    }
    if !report.confidence.trim().is_empty() {
        rows.push((
            "Agent confidence in the root cause",
            one_line(&report.confidence, 12),
        ));
    }
    if !run.ack_note.is_empty() {
        rows.push(("On-call page", run.ack_note.clone()));
    }
    rows.push((
        "Redacted",
        match &run.redacted {
            Some(what) => format!("{what}, before publishing"),
            None => "nothing needed hiding".into(),
        },
    ));
    let mut out = String::from("| | |\n|---|---|\n");
    for (name, value) in rows {
        out.push_str(&format!("| **{name}** | {value} |\n"));
    }
    for note in &run.notes {
        out.push_str(&format!("\n- {note}"));
    }
    out
}

/// The evidence as a list, without the files' contents. Production data
/// stays on this machine, and the Traceway links lead to the rest.
fn evidence_summary(evidence: &[Evidence], kept_at: &str) -> String {
    let mut out = String::new();
    for item in evidence {
        let (caption, name, url) = match item {
            Evidence::Text { caption, name, .. } => (caption, name, None),
            Evidence::Image { caption, name, url } => (caption, name, url.as_deref()),
        };
        let name = one_line(name, 80).replace('`', "'");
        let caption = one_line(caption, 200);
        let line = if caption.is_empty() {
            format!("- `{name}`")
        } else {
            format!("- {} (`{name}`)", html_escape(&caption))
        };
        out.push_str(&line);
        if let Some(url) = url.filter(|u| link_ok(u)) {
            out.push_str(&format!(
                "\n\n  <img src=\"{url}\" alt=\"{}\" width=\"800\">",
                html_escape(&name)
            ));
        }
        out.push('\n');
    }
    if !kept_at.is_empty() {
        out.push_str(&format!(
            "\nThe files hold production data, so they are not published. They are kept on the \
             machine that runs the agent, in `{}`.",
            one_line(kept_at, 200).replace('`', "'")
        ));
    }
    out.trim_end().to_string()
}

/// How a pull request names the issue it fixes, so the host closes the
/// issue when the pull request is merged: `owner/repo#12`.
fn closing_reference(url: &str) -> String {
    let parts: Vec<&str> = url.trim_end_matches('/').rsplit('/').take(4).collect();
    match parts.as_slice() {
        [number, "issues", repo, owner]
            if number.bytes().all(|b| b.is_ascii_digit()) && !number.is_empty() =>
        {
            format!("Fixes {owner}/{repo}#{number}")
        }
        _ => format!("[the incident]({url})"),
    }
}

fn evidence_block(item: &Evidence) -> String {
    match item {
        Evidence::Text {
            caption,
            name,
            content,
        } => {
            let label = if caption.trim().is_empty() {
                name.clone()
            } else {
                format!("{} ({name})", caption.trim())
            };
            details(
                &label,
                &fence(&truncated(content, EVIDENCE_FILE_LIMIT), "text"),
            )
        }
        Evidence::Image { caption, name, url } => {
            let caption = one_line(
                if caption.trim().is_empty() {
                    name
                } else {
                    caption
                },
                160,
            );
            match url {
                Some(url) if link_ok(url) => format!(
                    "**{}**\n\n<img src=\"{url}\" alt=\"{}\" width=\"800\">",
                    html_escape(&caption),
                    html_escape(&one_line(name, 80))
                ),
                _ => format!(
                    "- {} (image `{}`, not uploaded)",
                    html_escape(&caption),
                    one_line(name, 80).replace('`', "'")
                ),
            }
        }
    }
}

// ---------- public rendering ----------

/// Title for the PR or issue. Always ends with the marker that later
/// lookups use to find it again.
pub fn title(kind: Kind, report: &AgentReport, n: &Notification) -> String {
    let mut subject = one_line(&report.title, 90);
    if subject.is_empty() {
        subject = one_line(&n.subject, 90);
    }
    if subject.is_empty() {
        subject = format!(
            "{} alert",
            if n.rule_type.is_empty() {
                "Traceway"
            } else {
                &n.rule_type
            }
        );
    }
    let subject = subject.trim_end_matches('.').to_string();
    match kind {
        Kind::PullRequest => format!("fix: {subject} {}", title_marker(&n.key)),
        Kind::Issue => format!(
            "Traceway alert not auto-fixed: {subject} {}",
            title_marker(&n.key)
        ),
    }
}

pub fn commit_message(report: &AgentReport, n: &Notification) -> String {
    let mut subject = one_line(&report.title, 68);
    if subject.is_empty() {
        subject = format!("Traceway issue {}", n.key);
    }
    let subject = subject.trim_end_matches('.');
    let mut message = format!("fix: {subject}\n\n");
    // What broke and for whom, then what the change does.
    for paragraph in [report.impact.as_str(), first_paragraph(&report.fix_summary)] {
        let paragraph = one_line(paragraph, 400);
        if !paragraph.is_empty() {
            message.push_str(&paragraph);
            message.push_str("\n\n");
        }
    }
    message.push_str(&format!(
        "Traceway-Issue: {}\nPrepared by the Traceway SRE agent.\n",
        n.key
    ));
    message
}

pub fn render(input: &ReportInput) -> String {
    let n = input.notification;
    let report = input.report;
    let run = input.run;
    let mut head_part = String::new();

    match input.kind {
        Kind::PullRequest => head_part.push_str(&format!(
            "> Opened by the Traceway SRE agent in response to {}. The analysis and the change \
             were produced by {} with nobody watching. Review it like any other pull request \
             before merging.",
            trigger_phrase(n),
            run.tool_label
        )),
        Kind::Issue => head_part.push_str(&format!(
            "> Opened by the Traceway SRE agent in response to {}. {} investigated and did not \
             produce a fix, so a person has to take it from here.",
            trigger_phrase(n),
            run.tool_label
        )),
    }
    // Whether the page still escalates is the first thing a person on call
    // needs to know, so it is not left to the folded run details.
    if !run.ack_note.is_empty() {
        head_part.push_str(&format!(" On-call page: {}.", run.ack_note));
    }
    if let Some(url) = input.incident.filter(|u| link_ok(u)) {
        head_part.push_str(&format!(
            " This fixes an incident the agent reported earlier: {}.",
            closing_reference(url)
        ));
    }
    head_part.push_str("\n\n");

    // The three sections every reader gets, in the order they ask: how bad
    // is it, what happened, and what is done about it.
    head_part.push_str(&format!("## Impact\n\n{}\n\n", field(&report.impact)));
    let has_cause = !report.root_cause.trim().is_empty();
    // A run that failed has no cause to show. An empty heading would only
    // push the reason further down.
    if has_cause || input.kind == Kind::PullRequest {
        head_part.push_str(&format!(
            "## What went wrong\n\n{}\n\n",
            field(&report.root_cause)
        ));
    }

    match input.kind {
        Kind::PullRequest => {
            head_part.push_str(&format!("## The fix\n\n{}\n\n", field(&report.fix_summary)));
            if !input.diff_stat.trim().is_empty() {
                head_part.push_str(&details(
                    "Files changed",
                    &fence(&truncated(&unindent(input.diff_stat), 3_000), "text"),
                ));
                head_part.push_str("\n\n");
            }
            head_part.push_str(&format!(
                "### Verification\n\n{}\n\n",
                field(&report.verification)
            ));
            if !report.next_steps.trim().is_empty() {
                head_part.push_str(&format!(
                    "### After merging\n\n{}\n\n",
                    field(&report.next_steps)
                ));
            }
        }
        Kind::Issue => {
            if report.fix_summary.trim().is_empty() {
                head_part.push_str(&format!(
                    "## Why it was not fixed\n\n{}\n\n",
                    field(&report.why_not_fixed)
                ));
            } else {
                head_part.push_str(&format!(
                    "## Proposed fix\n\n{}\n\n### Why the agent did not make this change\n\n{}\n\n",
                    field(&report.fix_summary),
                    field(&report.why_not_fixed)
                ));
            }
            if !report.next_steps.trim().is_empty() {
                head_part.push_str(&format!(
                    "### Next steps\n\n{}\n\n",
                    field(&report.next_steps)
                ));
            }
        }
    }

    // Everything below backs up the sections above. It is folded, so the
    // page stays short for a reader who already has what they need.
    head_part.push_str("---\n\n## Investigation details\n\n");
    let mut reasoning = String::new();
    if !report.reasoning.trim().is_empty() {
        reasoning.push_str(&field(&report.reasoning));
    }
    if input.kind == Kind::Issue && !report.verification.trim().is_empty() {
        if !reasoning.is_empty() {
            reasoning.push_str("\n\n");
        }
        reasoning.push_str(&format!(
            "**What was checked**\n\n{}",
            field(&report.verification)
        ));
    }
    if !reasoning.is_empty() {
        head_part.push_str(&details(
            "Reasoning: what was checked and what was ruled out",
            &reasoning,
        ));
        head_part.push_str("\n\n");
    }
    // With no analysis from the coding tool, what Traceway recorded is all
    // there is, so it is shown unfolded.
    head_part.push_str(&details_block(
        "How Traceway detected it: the alert and its timeline",
        &detection(input),
        !has_cause,
    ));
    head_part.push_str("\n\n");

    let mut tail_part = String::new();
    let mut run_summary = format!(
        "Run details: {}, {}",
        run.tool_label,
        fmt_duration(run.finished_at - run.started_at)
    );
    if let Some(cost) = run.cost_usd {
        run_summary.push_str(&format!(", ${cost:.2}"));
    }
    tail_part.push_str(&details(&run_summary, run_table(input).trim_end()));
    tail_part.push_str("\n\n");
    let links = links(n, input.facts, input.server_url);
    if !links.items.is_empty() {
        let items: Vec<String> = links
            .items
            .iter()
            .map(|(label, url)| format!("[{label}]({url})"))
            .collect();
        tail_part.push_str(&format!("{}\n\n", items.join(" · ")));
    }
    tail_part.push_str(&format!("<!-- traceway-sre-agent key={} -->\n", n.key));

    // Evidence fills whatever room is left under the host's size limit.
    let mut evidence_part = String::new();
    if !input.evidence.is_empty() && input.evidence_mode == EvidenceMode::Summary {
        evidence_part.push_str(&details(
            &format!(
                "Evidence: {} {} captured during the investigation",
                input.evidence.len(),
                if input.evidence.len() == 1 {
                    "file"
                } else {
                    "files"
                }
            ),
            &evidence_summary(input.evidence, input.evidence_kept_at),
        ));
        evidence_part.push_str("\n\n");
    } else if !input.evidence.is_empty() {
        const INTRO: &str = "Captured by the coding tool during the investigation. Expand an \
                             entry to see the exact command and output.\n\n";
        let mut blocks = String::new();
        let mut shown = 0;
        let mut left_out = Vec::new();
        for item in input.evidence {
            let block = evidence_block(item);
            let used = head_part.len()
                + INTRO.len()
                + blocks.len()
                + tail_part.len()
                + block.len()
                + EVIDENCE_WRAP_ROOM
                + LEFT_OUT_NOTE_ROOM;
            if used > input.limit {
                left_out.push(match item {
                    Evidence::Text { name, .. } | Evidence::Image { name, .. } => {
                        format!("`{}`", one_line(name, 80).replace('`', "'"))
                    }
                });
                continue;
            }
            blocks.push_str(&block);
            blocks.push_str("\n\n");
            shown += 1;
        }
        if !left_out.is_empty() {
            blocks.push_str(&format!(
                "Left out to stay under the size limit: {}.\n\n",
                left_out.join(", ")
            ));
        }
        let summary = format!(
            "Evidence: {shown} {} captured during the investigation",
            if shown == 1 { "file" } else { "files" }
        );
        evidence_part.push_str(&details(&summary, format!("{INTRO}{blocks}").trim_end()));
        evidence_part.push_str("\n\n");
    }

    let body = format!("{head_part}{evidence_part}{tail_part}");
    if body.len() > input.limit {
        // The analysis alone is over the limit. Keep the start and the footer.
        let room = input.limit.saturating_sub(tail_part.len() + 400);
        return format!(
            "{}\n\n[... the report was cut to fit the size limit ...]\n\n{tail_part}",
            close_open_blocks(head(&head_part, room))
        );
    }
    body
}

// ---------- comments on an incident ----------

/// What a comment on an existing incident is made of. The alerts and the
/// report must already be redacted.
pub struct CommentInput<'a> {
    pub alerts: &'a [Notification],
    pub report: &'a AgentReport,
    pub run: &'a RunDetails,
    pub facts: &'a Facts,
    pub server_url: &'a str,
    /// Pull requests just opened for the incident. Empty when the alerts
    /// were only tied to it.
    pub pull_requests: &'a [String],
    pub limit: usize,
}

/// The comment the agent leaves on an incident after a job tied new alerts
/// to it: what fired, the coding tool's update, and how it got there.
pub fn render_incident_comment(input: &CommentInput) -> String {
    let count = input.alerts.len();
    let alerts = if count == 1 {
        "1 new alert".to_string()
    } else {
        format!("{count} new alerts")
    };
    let mut out = if input.pull_requests.is_empty() {
        format!(
            "> The Traceway SRE agent investigated {alerts} and found {} this incident. {} did \
             the investigation with nobody watching.\n\n",
            if count == 1 { "it is" } else { "they are" },
            input.run.tool_label
        )
    } else {
        let links: Vec<String> = input
            .pull_requests
            .iter()
            .filter(|u| link_ok(u))
            .cloned()
            .collect();
        format!(
            "> The Traceway SRE agent investigated {alerts} for this incident and proposes a fix: \
             {}. Review it before merging.\n\n",
            links.join(", ")
        )
    };
    out.push_str(&alerts_table(input.alerts));
    out.push('\n');
    let update = if input.report.update.trim().is_empty() {
        &input.report.impact
    } else {
        &input.report.update
    };
    out.push_str(&field(update));
    out.push_str("\n\n");
    if !input.report.reasoning.trim().is_empty() {
        out.push_str(&details(
            "Reasoning: what was checked and what was ruled out",
            &field(&input.report.reasoning),
        ));
        out.push_str("\n\n");
    }
    let mut run = format!(
        "Run details: {}, {}",
        input.run.tool_label,
        fmt_duration(input.run.finished_at - input.run.started_at)
    );
    if let Some(cost) = input.run.cost_usd {
        run.push_str(&format!(", ${cost:.2}"));
    }
    out.push_str(&details(&run, run_rows(input.run, input.report).trim_end()));
    out.push_str("\n\n");
    if let Some(n) = input.alerts.first() {
        let links = links(n, input.facts, input.server_url);
        if !links.items.is_empty() {
            let items: Vec<String> = links
                .items
                .iter()
                .map(|(label, url)| format!("[{label}]({url})"))
                .collect();
            out.push_str(&format!("{}\n\n", items.join(" · ")));
        }
    }
    let mut keys: Vec<&str> = Vec::new();
    for n in input.alerts {
        if !keys.contains(&n.key.as_str()) {
            keys.push(&n.key);
        }
    }
    out.push_str(&format!(
        "<!-- traceway-sre-agent keys={} -->\n",
        keys.join(",")
    ));
    if out.len() > input.limit {
        let room = input.limit.saturating_sub(200);
        return format!(
            "{}\n\n[... the comment was cut to fit the size limit ...]\n",
            close_open_blocks(head(&out, room))
        );
    }
    out
}

/// The comment that reports alerts added to an open incident without a
/// run of the coding tool.
pub fn render_digest_comment(
    firings: &[Firing],
    scrubber: &mut Scrubber,
    refire_hours: u64,
) -> String {
    let mut sorted: Vec<&Firing> = firings.iter().collect();
    sorted.sort_by_key(|f| f.at);
    let count = sorted.len();
    let since = sorted.first().map(|f| fmt_time(f.at)).unwrap_or_default();
    let mut out = format!(
        "> {} for this incident since {since}. The Traceway SRE agent added {} here without \
         investigating again: the incident is open, and it had alerted less than {refire_hours} \
         hours before.\n\n",
        if count == 1 {
            "1 more alert fired".to_string()
        } else {
            format!("{count} more alerts fired")
        },
        if count == 1 { "it" } else { "them" },
    );
    out.push_str("| Fired (UTC) | Alert rule | Subject |\n|---|---|---|\n");
    for f in sorted.iter().take(20) {
        out.push_str(&format!(
            "| {} | {} | {} |\n",
            f.at.format("%Y-%m-%d %H:%M:%S"),
            code_cell(&scrubber.scrub(&f.rule_name)),
            code_cell(&scrubber.scrub(&f.subject))
        ));
    }
    if count > 20 {
        out.push_str(&format!("\nAnd {} more.\n", count - 20));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::EvidenceRef;
    use crate::traceway::models::{Page, PageNotification};
    use crate::traceway::sources::notification_from_page;

    fn sample() -> (Notification, Facts, AgentReport, RunDetails) {
        let page = Page {
            id: 42,
            rule_id: Some(7),
            rule_name: "New | errors `prod`".into(),
            rule_type: "new_error".into(),
            severity: "critical".into(),
            subject: "New error @everyone".into(),
            issue_hash: "927eb0316311e138".into(),
            event_count: 3,
            created_at: "2026-11-25T21:56:00Z".parse().ok(),
            ..Default::default()
        };
        let n = notification_from_page(&page, "6c26de62-38ad-41bb-8012-74f212d2b7c1");
        let facts = Facts {
            page: Some(PageDetail {
                page,
                notifications: vec![PageNotification {
                    level: 1,
                    method_type: "email".into(),
                    target_desc: "Dusan".into(),
                    status: "sent".into(),
                    sent_at: "2026-11-25T21:56:05Z".parse().ok(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            group: Some(ExceptionGroup {
                exception_hash: "927eb0316311e138".into(),
                stack_trace: "boom".into(),
                first_seen: "2026-11-25T21:55:32Z".parse().ok(),
                last_seen: "2026-11-25T23:10:00Z".parse().ok(),
                count: 9,
                hourly_trend: vec![],
            }),
            last_occurrence: Some(Occurrence {
                id: "0b7e7d0c-1111-2222-3333-444455556666".into(),
                stack_trace: "panic: nil map\n```\nmain.go:10".into(),
                recorded_at: "2026-11-25T23:10:00Z".parse().ok(),
                trace_id: "abc123".into(),
                server_name: "api-1".into(),
                app_version: "1.4.2".into(),
                ..Default::default()
            }),
            related: Some(RelatedEntity {
                trace_type: "endpoint".into(),
                name: "GET /api/x".into(),
                status_code: 500,
                duration: 1_500_000,
                ..Default::default()
            }),
            trend: vec![
                TrendPoint {
                    timestamp: "2026-11-25T21:00:00Z".parse().ok(),
                    count: 2,
                },
                TrendPoint {
                    timestamp: "2026-11-25T22:00:00Z".parse().ok(),
                    count: 0,
                },
                TrendPoint {
                    timestamp: "2026-11-25T23:00:00Z".parse().ok(),
                    count: 7,
                },
            ],
            ..Default::default()
        };
        let report = AgentReport {
            status: "fixed".into(),
            key: "927eb0316311e138".into(),
            title: "Nil map write in rollup repair.".into(),
            impact: "The nightly repair job crashed for every tenant.".into(),
            root_cause: "`repair.go:70` writes before init.".into(),
            reasoning: "Checked the trace and logs.".into(),
            fix_summary: "Initialise the map.\n\n- `repair.go`: one line.".into(),
            verification: "`go test ./...` passes.".into(),
            next_steps: "Watch the issue after deploy.".into(),
            confidence: "high".into(),
            evidence: vec![EvidenceRef {
                caption: "c".into(),
                file: "01.txt".into(),
            }],
            ..Default::default()
        };
        let run = RunDetails {
            tool_label: "Claude Code".into(),
            tool_version: "2.1.332".into(),
            model: "opus".into(),
            effort: "high".into(),
            restricted: true,
            started_at: "2026-11-25T21:56:30Z".parse().unwrap(),
            finished_at: "2026-11-25T22:08:33Z".parse().unwrap(),
            cost_usd: Some(1.234),
            turns: Some(31),
            attempt: 1,
            ack_note: "acknowledged after this pull request was opened".into(),
            redacted: Some("2 IP addresses".into()),
            notes: vec![],
        };
        (n, facts, report, run)
    }

    #[test]
    fn pull_request_body_reads_impact_then_cause_then_fix() {
        let (n, facts, report, run) = sample();
        let evidence = vec![
            Evidence::Text {
                caption: "Failing test before the fix".into(),
                name: "01-before.txt".into(),
                content: "$ go test\nFAIL".into(),
            },
            Evidence::Image {
                caption: "Broken page".into(),
                name: "shot.png".into(),
                url: Some("https://github.com/o/r/blob/a/k/shot.png?raw=true".into()),
            },
        ];
        let body = render(&ReportInput {
            kind: Kind::PullRequest,
            notification: &n,
            project_name: "Traceway BE",
            server_url: "https://cloud.tracewayapp.com",
            facts: &facts,
            report: &report,
            run: &run,
            evidence: &evidence,
            diff_stat: " repair.go | 2 +-\n 1 file changed",
            limit: 60_000,
            alerts: std::slice::from_ref(&n),
            incident: None,
            evidence_mode: EvidenceMode::Inline,
            evidence_kept_at: "",
        });

        // The reader gets the impact, then the cause, then the fix. What
        // backs them up comes after, in this order.
        let order = [
            "> Opened by the Traceway SRE agent in response to on-call page #42.",
            "## Impact\n\nThe nightly repair job crashed for every tenant.",
            "## What went wrong\n\n`repair.go:70` writes before init.",
            "## The fix\n\nInitialise the map.",
            "<summary>Files changed</summary>",
            "### Verification\n\n`go test ./...` passes.",
            "### After merging\n\nWatch the issue after deploy.",
            "---\n\n## Investigation details",
            "<summary>Reasoning: what was checked and what was ruled out</summary>",
            "<details>\n<summary>How Traceway detected it: the alert and its timeline</summary>",
            "**Timeline**",
            "**Occurrence trend**",
            "<summary>Stack trace of the latest occurrence</summary>",
            "<summary>Evidence: 2 files captured during the investigation</summary>",
            "<summary>Run details: Claude Code, 12m 3s, $1.23</summary>",
            "[Issue in Traceway](https://cloud.tracewayapp.com/issues/927eb0316311e138",
            "<!-- traceway-sre-agent key=927eb0316311e138 -->",
        ];
        let mut from = 0;
        for part in order {
            let at = body[from..]
                .find(part)
                .unwrap_or_else(|| panic!("missing or out of order: {part}\n{body}"));
            from += at + part.len();
        }
        // Only the three sections and the fold of details are top level.
        let top_level: Vec<&str> = body.lines().filter(|l| l.starts_with("## ")).collect();
        assert_eq!(
            top_level,
            [
                "## Impact",
                "## What went wrong",
                "## The fix",
                "## Investigation details"
            ]
        );
        assert_eq!(
            body.matches("<details").count(),
            body.matches("</details>").count()
        );
        assert!(body.contains(
            "On-call page: acknowledged after this pull request was opened.\n\n## Impact"
        ));
        assert!(!body.contains("## Why it was not fixed"));
        assert!(!body.contains("## Proposed fix"));
        assert!(body.contains("on-call page #42"));
        assert!(body.contains("| **Occurrences** | 9 |"));
        assert!(body.contains("xychart-beta"));
        assert!(body.contains("bar [2, 0, 7]"));
        assert!(body.contains("x-axis [\"21:00\", \"22:00\", \"23:00\"]"));
        assert!(body.contains("Escalation level 1: `email` to `Dusan` (sent)"));
        assert!(body.contains("12m 3s"));
        assert!(body.contains("$1.23"));
        assert!(body.contains(
            "https://cloud.tracewayapp.com/issues/927eb0316311e138?projectId=6c26de62-38ad-41bb-8012-74f212d2b7c1"
        ));
        assert!(body.contains("/spans/abc123?at=2026-11-25T23:10:00Z"));
        assert!(body.contains("on-call?tab=pages&page=42"));
        assert!(body.contains("<img src=\"https://github.com/o/r/blob/a/k/shot.png?raw=true\""));
        assert!(body.contains("Failing test before the fix (01-before.txt)"));
        assert!(body.contains("<!-- traceway-sre-agent key=927eb0316311e138 -->"));

        // Untrusted text stays inside code spans, and cannot break the table
        // or the fence around the stack trace.
        assert!(body.contains("`New \\| errors 'prod'`"));
        assert!(body.contains("`New error @everyone`"));
        assert!(body.contains("````text\npanic: nil map\n```\nmain.go:10\n````"));
    }

    #[test]
    fn issue_body_follows_the_same_pattern() {
        let (n, facts, mut report, run) = sample();
        report.status = "not_fixed".into();
        report.why_not_fixed = "The timeout is in ClickHouse, not in this repo.".into();
        report.fix_summary = "Raise the ClickHouse query timeout to 30 s.".into();
        report.verification = "Read the slow query log.".into();
        let issue = |report: &AgentReport| {
            render(&ReportInput {
                kind: Kind::Issue,
                notification: &n,
                project_name: "Traceway BE",
                server_url: "https://cloud.tracewayapp.com",
                facts: &facts,
                report,
                run: &run,
                evidence: &[],
                diff_stat: "",
                limit: 60_000,
                alerts: std::slice::from_ref(&n),
                incident: None,
                evidence_mode: EvidenceMode::Inline,
                evidence_kept_at: "",
            })
        };
        let body = issue(&report);
        let top_level: Vec<&str> = body.lines().filter(|l| l.starts_with("## ")).collect();
        assert_eq!(
            top_level,
            [
                "## Impact",
                "## What went wrong",
                "## Proposed fix",
                "## Investigation details"
            ]
        );
        assert!(body.contains(
            "## Proposed fix\n\nRaise the ClickHouse query timeout to 30 s.\n\n\
             ### Why the agent did not make this change\n\nThe timeout is in ClickHouse"
        ));
        assert!(body.contains("### Next steps\n\nWatch the issue after deploy."));
        // What was checked backs up the analysis, so it is folded with it.
        assert!(body.contains("Checked the trace and logs.\n\n**What was checked**\n\nRead the"));
        assert!(!body.contains("## The fix"));
        assert!(!body.contains("### Verification"));
        assert!(!body.contains("<summary>Evidence"));
        assert!(body.contains("finished without a fix"));

        // Nothing to propose: the reason takes the place of the fix.
        report.fix_summary.clear();
        let body = issue(&report);
        assert!(body.contains("## Why it was not fixed\n\nThe timeout is in ClickHouse"));
        assert!(!body.contains("## Proposed fix"));
    }

    #[test]
    fn a_failed_run_shows_what_traceway_recorded() {
        let (n, facts, _, run) = sample();
        let report = AgentReport::agent_failed(&n.key, "New error", "timed out after 45 minutes");
        let body = render(&ReportInput {
            kind: Kind::Issue,
            notification: &n,
            project_name: "Traceway BE",
            server_url: "https://cloud.tracewayapp.com",
            facts: &facts,
            report: &report,
            run: &run,
            evidence: &[],
            diff_stat: "",
            limit: 60_000,
            alerts: std::slice::from_ref(&n),
            incident: None,
            evidence_mode: EvidenceMode::Inline,
            evidence_kept_at: "",
        });
        // No empty headings, and the detection facts are not folded away.
        assert!(!body.contains("## What went wrong"));
        assert!(!body.contains("_Not provided._"));
        assert!(body.contains("## Why it was not fixed\n\nThe coding agent run failed"));
        assert!(body.contains("<details open>\n<summary>How Traceway detected it"));
        assert!(body.contains("| **Occurrences** | 9 |"));
    }

    #[test]
    fn titles_carry_the_marker() {
        let (n, _, report, _) = sample();
        assert_eq!(
            title(Kind::PullRequest, &report, &n),
            "fix: Nil map write in rollup repair [traceway 927eb0316311e138]"
        );
        let empty = AgentReport::default();
        assert_eq!(
            title(Kind::Issue, &empty, &n),
            "Traceway alert not auto-fixed: New error @everyone [traceway 927eb0316311e138]"
        );
        let message = commit_message(&report, &n);
        assert!(message.starts_with(
            "fix: Nil map write in rollup repair\n\n\
             The nightly repair job crashed for every tenant.\n\n\
             Initialise the map.\n\nTraceway-Issue:"
        ));
        assert!(message.contains("Traceway-Issue: 927eb0316311e138"));
    }

    #[test]
    fn evidence_is_dropped_before_the_limit_is_broken() {
        let (n, facts, report, run) = sample();
        let big = "x".repeat(7_000);
        let evidence: Vec<Evidence> = (0..12)
            .map(|i| Evidence::Text {
                caption: format!("item {i}"),
                name: format!("{i:02}.txt"),
                content: big.clone(),
            })
            .collect();
        let body = render(&ReportInput {
            kind: Kind::PullRequest,
            notification: &n,
            project_name: "P",
            server_url: "https://t",
            facts: &facts,
            report: &report,
            run: &run,
            evidence: &evidence,
            diff_stat: "",
            limit: 30_000,
            alerts: std::slice::from_ref(&n),
            incident: None,
            evidence_mode: EvidenceMode::Inline,
            evidence_kept_at: "",
        });
        assert!(body.len() <= 30_000);
        assert!(body.contains("item 0"));
        assert!(body.contains("Left out to stay under the size limit"));
        assert!(body.contains("`11.txt`"));
        assert!(body.contains("<summary>Run details"));
        assert_eq!(
            body.matches("<details").count(),
            body.matches("</details>").count()
        );
    }

    #[test]
    fn the_left_out_note_fits_under_the_limit_too() {
        let (n, facts, report, run) = sample();
        let item = |i: usize, size: usize| Evidence::Text {
            caption: format!("item {i}"),
            name: format!("{i:02}-{}.txt", "n".repeat(70)),
            content: "x".repeat(size),
        };
        let mut evidence = vec![item(0, 3_000)];
        let render_with = |evidence: &[Evidence], limit: usize| {
            render(&ReportInput {
                kind: Kind::PullRequest,
                notification: &n,
                project_name: "P",
                server_url: "https://t",
                facts: &facts,
                report: &report,
                run: &run,
                evidence,
                diff_stat: "",
                limit,
                alerts: std::slice::from_ref(&n),
                incident: None,
                evidence_mode: EvidenceMode::Inline,
                evidence_kept_at: "",
            })
        };
        // Room for the first file and a little more, but not for the list
        // of the nineteen long names that do not fit.
        let limit = render_with(&evidence, 1_000_000).len() + 1_000;
        evidence.extend((1..20).map(|i| item(i, 7_000)));
        let body = render_with(&evidence, limit);
        assert!(body.len() <= limit);
        assert!(body.contains("Left out to stay under the size limit"));
        // Running out of room for evidence must not cut the analysis.
        assert!(!body.contains("the report was cut"), "{body}");
        assert!(body.contains("### Verification"));
    }

    #[test]
    fn a_field_cannot_leave_a_code_fence_open() {
        let (n, facts, mut report, run) = sample();
        // Cut off by the field limit in the middle of a code block.
        report.root_cause = format!("The loop:\n\n```go\n{}```\n", "x := 1\n".repeat(3_000));
        // Never closed by the coding tool.
        report.reasoning = "Checked:\n\n~~~\ngo test ./...".into();
        let body = render(&ReportInput {
            kind: Kind::PullRequest,
            notification: &n,
            project_name: "P",
            server_url: "https://t",
            facts: &facts,
            report: &report,
            run: &run,
            evidence: &[],
            diff_stat: "",
            limit: 60_000,
            alerts: std::slice::from_ref(&n),
            incident: None,
            evidence_mode: EvidenceMode::Inline,
            evidence_kept_at: "",
        });
        let section = |from: &str, to: &str| {
            let start = body.find(from).unwrap();
            let end = body.find(to).unwrap();
            body[start..end].to_string()
        };
        let cause = section("## What went wrong", "## The fix");
        assert_eq!(cause.matches("```").count(), 2, "fence left open");
        assert!(cause.contains("truncated to fit"));
        let reasoning = section("<summary>Reasoning", "<summary>How Traceway detected it");
        assert_eq!(reasoning.matches("~~~").count(), 2, "fence left open");

        assert_eq!(open_fence("a\n```go\nx\n```\nb"), None);
        assert_eq!(open_fence("````md\n```\nx\n```"), Some("````".into()));
        assert_eq!(
            open_fence("1. step\n   ```sh\n   ls"),
            Some("   ```".into())
        );
        assert_eq!(open_fence("```inline``` is a code span"), None);
        assert_eq!(field("done\n\n```\nok\n```"), "done\n\n```\nok\n```");
    }

    #[test]
    fn a_cut_report_keeps_its_footer_readable() {
        let (n, facts, mut report, run) = sample();
        report.reasoning = format!("Checked:\n\n```text\n{}", "line\n".repeat(2_000));
        let limit = 6_000;
        let body = render(&ReportInput {
            kind: Kind::PullRequest,
            notification: &n,
            project_name: "P",
            server_url: "https://t",
            facts: &facts,
            report: &report,
            run: &run,
            evidence: &[],
            diff_stat: "",
            limit,
            alerts: std::slice::from_ref(&n),
            incident: None,
            evidence_mode: EvidenceMode::Inline,
            evidence_kept_at: "",
        });
        assert!(body.len() <= limit);
        let (cut, footer) = body
            .split_once("[... the report was cut to fit the size limit ...]")
            .expect("the report was not cut");
        // The cut went through a code block inside a folded block. Both are
        // closed, so the footer is neither code nor folded into the reasoning.
        assert_eq!(open_fence(cut), None);
        assert_eq!(
            cut.matches("<details").count(),
            cut.matches("</details>").count()
        );
        assert!(footer.contains("<summary>Run details"));
        assert!(footer.contains("<!-- traceway-sre-agent key=927eb0316311e138 -->"));
    }

    #[test]
    fn evidence_is_listed_and_kept_off_the_page_by_default() {
        let (n, facts, report, run) = sample();
        let evidence = vec![
            Evidence::Text {
                caption: "Rows of the burst <b>".into(),
                name: "01-rows.json".into(),
                content: "SECRET-ROW-DATA".into(),
            },
            Evidence::Image {
                caption: "Broken page".into(),
                name: "shot.png".into(),
                url: Some("https://github.com/o/r/blob/a/k/shot.png?raw=true".into()),
            },
        ];
        let body = render(&ReportInput {
            kind: Kind::Issue,
            notification: &n,
            project_name: "P",
            server_url: "https://t",
            facts: &facts,
            report: &report,
            run: &run,
            evidence: &evidence,
            diff_stat: "",
            limit: 60_000,
            alerts: std::slice::from_ref(&n),
            incident: None,
            evidence_mode: EvidenceMode::Summary,
            evidence_kept_at: "/var/log/sre/job-1-evidence",
        });
        assert!(!body.contains("SECRET-ROW-DATA"));
        assert!(
            body.contains("<summary>Evidence: 2 files captured during the investigation</summary>")
        );
        assert!(body.contains("- Rows of the burst &lt;b&gt; (`01-rows.json`)"));
        assert!(body.contains("<img src=\"https://github.com/o/r/blob/a/k/shot.png?raw=true\""));
        assert!(body.contains("in `/var/log/sre/job-1-evidence`"));
        assert!(body.contains("| **Redacted** | 2 IP addresses, before publishing |"));
    }

    #[test]
    fn a_group_lists_its_alerts_and_a_fix_names_its_incident() {
        let (n, facts, report, run) = sample();
        let mut second = n.clone();
        second.uid = "alert:1".into();
        second.key = "rule-9".into();
        second.rule_name = "Slow | uploads".into();
        second.subject = "p95 is 2.1 s".into();
        second.created_at = "2026-11-25T21:55:00Z".parse().ok();
        let alerts = vec![n.clone(), second];
        let body = render(&ReportInput {
            kind: Kind::PullRequest,
            notification: &n,
            project_name: "P",
            server_url: "https://t",
            facts: &facts,
            report: &report,
            run: &run,
            evidence: &[],
            diff_stat: "",
            limit: 60_000,
            alerts: &alerts,
            incident: Some("https://github.com/acme/demo/issues/39"),
            evidence_mode: EvidenceMode::Summary,
            evidence_kept_at: "",
        });
        assert!(
            body.contains("This fixes an incident the agent reported earlier: Fixes acme/demo#39.")
        );
        assert!(body.contains("**Alerts in this incident**\n\n2 alerts fired close together"));
        // In firing order, untrusted text in code spans.
        let table = body
            .split("| Fired (UTC) | Alert rule | Subject |")
            .nth(1)
            .unwrap();
        let first = table.find("`Slow \\| uploads`").unwrap();
        let later = table.find("`New \\| errors 'prod'`").unwrap();
        assert!(first < later, "{table}");
        assert!(table.contains("`p95 is 2.1 s`"));

        assert_eq!(
            closing_reference("https://github.com/acme/demo/issues/39/"),
            "Fixes acme/demo#39"
        );
        assert_eq!(
            closing_reference("https://github.com/acme/demo/pull/3"),
            "[the incident](https://github.com/acme/demo/pull/3)"
        );
    }

    #[test]
    fn comments_on_an_incident() {
        let (n, facts, mut report, run) = sample();
        report.update = "Fired again, same burst, smaller.".into();
        let mut again = n.clone();
        again.uid = "page:43".into();
        let comment = render_incident_comment(&CommentInput {
            alerts: &[n.clone(), again],
            report: &report,
            run: &run,
            facts: &facts,
            server_url: "https://cloud.tracewayapp.com",
            pull_requests: &[],
            limit: 60_000,
        });
        assert!(comment.starts_with(
            "> The Traceway SRE agent investigated 2 new alerts and found they are this incident."
        ));
        assert!(comment.contains("Fired again, same burst, smaller."));
        assert!(comment.contains("<summary>Reasoning"));
        assert!(comment.contains("<summary>Run details: Claude Code, 12m 3s, $1.23</summary>"));
        assert!(comment.contains("[Issue in Traceway](https://cloud.tracewayapp.com/issues/"));
        assert!(comment.contains("<!-- traceway-sre-agent keys=927eb0316311e138 -->"));
        assert_eq!(
            comment.matches("<details").count(),
            comment.matches("</details>").count()
        );

        let with_fix = render_incident_comment(&CommentInput {
            alerts: std::slice::from_ref(&n),
            report: &report,
            run: &run,
            facts: &facts,
            server_url: "https://t",
            pull_requests: &["https://github.com/acme/demo/pull/7".into()],
            limit: 60_000,
        });
        assert!(with_fix.contains("proposes a fix: https://github.com/acme/demo/pull/7"));

        let small = render_incident_comment(&CommentInput {
            alerts: std::slice::from_ref(&n),
            report: &AgentReport {
                update: "x".repeat(20_000),
                ..report.clone()
            },
            run: &run,
            facts: &facts,
            server_url: "https://t",
            pull_requests: &[],
            limit: 5_000,
        });
        assert!(small.len() <= 5_000);
        assert!(small.contains("the comment was cut"));
    }

    #[test]
    fn a_digest_lists_the_repeats() {
        let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let firings: Vec<Firing> = (0..23)
            .map(|i| Firing {
                at: at("2026-12-03T00:00:00Z") + Duration::minutes(i),
                uid: format!("alert:{i}"),
                rule_name: "Insert failures".into(),
                subject: format!("value {i}"),
            })
            .collect();
        let mut scrubber = Scrubber::new(&crate::redact::RedactConfig::default(), &[]).unwrap();
        let one = render_digest_comment(&firings[..1], &mut scrubber, 24);
        assert!(one.starts_with(
            "> 1 more alert fired for this incident since 2026-12-03 00:00:00 UTC. The Traceway \
             SRE agent added it here"
        ));
        assert!(one.contains("less than 24 hours before"));
        assert!(one.contains("| 2026-12-03 00:00:00 | `Insert failures` | `value 0` |"));
        let many = render_digest_comment(&firings, &mut scrubber, 24);
        assert!(many.contains("23 more alerts fired"));
        assert!(many.contains("And 3 more."));
    }

    #[test]
    fn chart_needs_real_data() {
        assert!(trend_chart(&[], false).is_none());
        let flat = vec![
            TrendPoint {
                timestamp: "2026-11-25T21:00:00Z".parse().ok(),
                count: 0,
            },
            TrendPoint {
                timestamp: "2026-11-25T22:00:00Z".parse().ok(),
                count: 0,
            },
        ];
        assert!(trend_chart(&flat, false).is_none());

        let times: Vec<DateTime<Utc>> = [
            "2026-11-25T23:10:00Z",
            "2026-11-25T23:40:00Z",
            "2026-11-26T01:05:00Z",
        ]
        .iter()
        .map(|t| t.parse().unwrap())
        .collect();
        let buckets = bucket_hourly(&times);
        assert_eq!(
            buckets.iter().map(|p| p.count).collect::<Vec<_>>(),
            vec![2, 0, 1]
        );
        let chart = trend_chart(&buckets, true).unwrap();
        assert!(chart.contains("recent sample"));
        assert!(chart.contains("\"25 23h\", \"26 00h\", \"26 01h\""));
    }

    #[test]
    fn helpers_behave() {
        assert_eq!(fmt_duration(Duration::seconds(59)), "59s");
        assert_eq!(fmt_duration(Duration::seconds(3_725)), "1h 2m");
        assert_eq!(one_line("a\n b\t c", 20), "a b c");
        assert_eq!(one_line("abcdefghij", 5), "abcd…");
        assert!(link_ok("https://x/y?z=1"));
        assert!(!link_ok("javascript:alert(1)"));
        assert!(!link_ok("https://x/y) [evil](http://e"));
    }
}
