//! Notification feeds. A source turns something Traceway raised into a
//! `Notification` the daemon can act on, and knows how to acknowledge it.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Duration, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use super::models::{HistoryEntry, Page};
use super::{Traceway, as_tw_error};
use crate::config::SourceKind;

/// One thing Traceway told us about. The text fields (`subject`, `body`,
/// `rule_name`) come from production data and are untrusted. They are only
/// ever shown in reports, never placed in the agent prompt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Notification {
    /// Unique id of this notification, for example `page:42`.
    pub uid: String,
    /// What the work is about. Issue hash when known, so several
    /// notifications about one issue share a single fix.
    pub key: String,
    pub source: SourceKind,
    pub project_id: String,
    pub page_id: Option<i64>,
    pub rule_id: Option<i64>,
    pub rule_name: String,
    pub rule_type: String,
    pub severity: String,
    pub subject: String,
    pub body: String,
    pub url: String,
    pub created_at: Option<DateTime<Utc>>,
    pub issue_hash: Option<String>,
    pub occurrence_id: Option<String>,
    pub occurred_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckOutcome {
    Acknowledged,
    /// Someone else acknowledged or resolved it first.
    AlreadyHandled,
    /// This kind of notification has nothing to acknowledge.
    NotSupported,
}

#[async_trait]
pub trait NotificationSource: Send + Sync {
    fn kind(&self) -> SourceKind;

    /// Everything currently pending. The daemon removes what it has already
    /// handled, so returning the same item on every poll is fine.
    async fn poll(&self) -> Result<Vec<Notification>>;

    /// A second, possibly slower, filter that runs only for notifications
    /// the daemon has not handled yet.
    async fn accepts(&self, _notification: &Notification) -> Result<bool> {
        Ok(true)
    }

    async fn acknowledge(&self, notification: &Notification) -> Result<AckOutcome>;
}

pub fn is_issue_hash(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// Keep only characters that are safe in prompts and branch names.
pub fn sanitize_token(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect()
}

#[derive(Debug, Default, PartialEq)]
pub struct ExceptionRefs {
    pub hash: Option<String>,
    pub occurrence_id: Option<String>,
    pub occurred_at: Option<DateTime<Utc>>,
}

/// Pull the three validated fields out of a Traceway exception alert body.
/// Anything that does not match its strict shape is dropped.
pub fn parse_exception_body(body: &str) -> ExceptionRefs {
    let mut refs = ExceptionRefs::default();
    for line in body.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("Hash:") {
            let v = v.trim().to_lowercase();
            if refs.hash.is_none() && is_issue_hash(&v) {
                refs.hash = Some(v);
            }
        } else if let Some(v) = line.strip_prefix("Exception ID:") {
            let v = v.trim().to_lowercase();
            if refs.occurrence_id.is_none() && is_uuid(&v) {
                refs.occurrence_id = Some(v);
            }
        } else if let Some(v) = line.strip_prefix("Occurred at:") {
            let v = v.trim().trim_end_matches("UTC").trim();
            if refs.occurred_at.is_none()
                && let Ok(t) = NaiveDateTime::parse_from_str(v, "%Y-%m-%d %H:%M:%S")
            {
                refs.occurred_at = Some(t.and_utc());
            }
        }
    }
    refs
}

fn fnv1a(text: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in text.bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn work_key(
    issue_hash: &Option<String>,
    rule_id: Option<i64>,
    page_id: Option<i64>,
    created_at: Option<DateTime<Utc>>,
    uid: &str,
) -> String {
    if let Some(hash) = issue_hash {
        return hash.clone();
    }
    match (rule_id, created_at, page_id) {
        // One job per rule per day, so a flapping alert does not open a new
        // issue on every firing.
        (Some(rule), Some(at), _) => format!("rule-{rule}-{}", at.format("%Y%m%d")),
        (_, _, Some(page)) => format!("page-{page}"),
        _ => format!("alert-{}", &fnv1a(uid)[..12]),
    }
}

fn rule_type_allowed(filter: &[String], rule_type: &str) -> bool {
    filter.is_empty() || filter.iter().any(|t| t == rule_type)
}

pub fn notification_from_page(page: &Page, project_id: &str) -> Notification {
    let refs = parse_exception_body(&page.body);
    let issue_hash = if is_issue_hash(&page.issue_hash) {
        Some(page.issue_hash.clone())
    } else {
        refs.hash.clone()
    };
    let uid = format!("page:{}", page.id);
    let key = work_key(
        &issue_hash,
        page.rule_id,
        Some(page.id),
        page.created_at,
        &uid,
    );
    Notification {
        uid,
        key,
        source: SourceKind::Pages,
        project_id: project_id.to_string(),
        page_id: Some(page.id),
        rule_id: page.rule_id,
        rule_name: page.rule_name.clone(),
        rule_type: sanitize_token(&page.rule_type),
        severity: sanitize_token(&page.severity),
        subject: page.subject.clone(),
        body: page.body.clone(),
        url: page.url.clone(),
        created_at: page.created_at,
        issue_hash,
        occurrence_id: refs.occurrence_id,
        occurred_at: refs.occurred_at,
    }
}

pub fn notification_from_history(entry: &HistoryEntry, project_id: &str) -> Notification {
    let refs = parse_exception_body(&entry.body);
    let minute = entry
        .created_at
        .map(|t| t.format("%Y%m%d%H%M").to_string())
        .unwrap_or_default();
    // One firing is delivered once per channel. Leave the channel out so
    // those deliveries collapse into one notification.
    let uid = format!(
        "alert:{}",
        fnv1a(&format!(
            "{project_id}|{}|{minute}|{}",
            entry.rule_id, entry.subject
        ))
    );
    let rule_id = (entry.rule_id != 0).then_some(entry.rule_id);
    let key = work_key(&refs.hash, rule_id, None, entry.created_at, &uid);
    Notification {
        uid,
        key,
        source: SourceKind::AlertHistory,
        project_id: project_id.to_string(),
        page_id: None,
        rule_id,
        rule_name: entry.rule_name.clone(),
        rule_type: sanitize_token(&entry.rule_type),
        severity: sanitize_token(&entry.severity),
        subject: entry.subject.clone(),
        body: entry.body.clone(),
        url: entry.url.clone(),
        created_at: entry.created_at,
        issue_hash: refs.hash,
        occurrence_id: refs.occurrence_id,
        occurred_at: refs.occurred_at,
    }
}

/// Open on-call pages. The only source with something to acknowledge.
pub struct PagesSource {
    tw: Arc<Traceway>,
    project_ids: Vec<String>,
    rule_types: Vec<String>,
    only_paged_user: Option<String>,
    /// Pages already confirmed as delivered to `only_paged_user`.
    confirmed: Mutex<HashSet<i64>>,
}

impl PagesSource {
    pub fn new(
        tw: Arc<Traceway>,
        project_ids: Vec<String>,
        rule_types: Vec<String>,
        only_paged_user: Option<String>,
    ) -> Self {
        PagesSource {
            tw,
            project_ids,
            rule_types,
            only_paged_user: only_paged_user
                .map(|u| u.trim().to_lowercase())
                .filter(|u| !u.is_empty()),
            confirmed: Mutex::new(HashSet::new()),
        }
    }

    /// Was this page delivered to the configured member? Matches a numeric
    /// user id, a display name, or an email (through `oncall current`).
    async fn delivered_to_user(&self, n: &Notification, wanted: &str) -> Result<bool> {
        let Some(page_id) = n.page_id else {
            return Ok(false);
        };
        let detail = self.tw.page_show(&n.project_id, page_id).await?;
        let recipient_ids: HashSet<i64> = detail
            .notifications
            .iter()
            .filter_map(|d| d.user_id)
            .collect();
        if let Ok(id) = wanted.parse::<i64>() {
            return Ok(recipient_ids.contains(&id));
        }
        for id in &recipient_ids {
            if let Some(name) = detail.users.get(&id.to_string())
                && name.trim().to_lowercase() == wanted
            {
                return Ok(true);
            }
        }
        if wanted.contains('@') {
            match self.tw.oncall_current(&n.project_id).await {
                Ok(current) => {
                    return Ok(current.oncall.iter().any(|u| {
                        u.email.trim().to_lowercase() == wanted
                            && recipient_ids.contains(&u.user_id)
                    }));
                }
                Err(err) => {
                    if as_tw_error(&err).is_some_and(|e| e.is_unknown_command()) {
                        warn!(
                            "matching only_paged_user by email needs traceway CLI {} or newer. \
                             Use the member's display name or user id instead",
                            super::MIN_ALERTING_VERSION
                        );
                    } else {
                        warn!("could not look up who is on call: {err:#}");
                    }
                }
            }
        }
        Ok(false)
    }
}

#[async_trait]
impl NotificationSource for PagesSource {
    fn kind(&self) -> SourceKind {
        SourceKind::Pages
    }

    async fn poll(&self) -> Result<Vec<Notification>> {
        let mut found = Vec::new();
        for project in &self.project_ids {
            let pages = self.tw.pages_list(project, "open").await?;
            for page in pages {
                if page.status != "open" && !page.status.is_empty() {
                    continue;
                }
                if !rule_type_allowed(&self.rule_types, &page.rule_type) {
                    continue;
                }
                found.push(notification_from_page(&page, project));
            }
        }
        // Oldest first, so pages are worked in the order they were raised.
        found.sort_by_key(|n| n.created_at);
        Ok(found)
    }

    async fn accepts(&self, n: &Notification) -> Result<bool> {
        let Some(wanted) = &self.only_paged_user else {
            return Ok(true);
        };
        let Some(page_id) = n.page_id else {
            return Ok(false);
        };
        if self.confirmed.lock().unwrap().contains(&page_id) {
            return Ok(true);
        }
        let hit = self.delivered_to_user(n, wanted).await?;
        if hit {
            self.confirmed.lock().unwrap().insert(page_id);
        } else {
            debug!("page {page_id} was not delivered to {wanted}, leaving it alone");
        }
        Ok(hit)
    }

    async fn acknowledge(&self, n: &Notification) -> Result<AckOutcome> {
        let Some(page_id) = n.page_id else {
            return Ok(AckOutcome::NotSupported);
        };
        match self.tw.page_ack(&n.project_id, page_id).await {
            Ok(()) => Ok(AckOutcome::Acknowledged),
            Err(err) => {
                if as_tw_error(&err).is_some_and(|e| e.is_page_conflict()) {
                    Ok(AckOutcome::AlreadyHandled)
                } else {
                    Err(err)
                }
            }
        }
    }
}

/// Alert rule firings that went to a notification channel. Useful when a
/// rule has no escalation policy, so no page is ever opened.
pub struct AlertHistorySource {
    tw: Arc<Traceway>,
    project_ids: Vec<String>,
    rule_types: Vec<String>,
    lookback: Duration,
}

impl AlertHistorySource {
    pub fn new(
        tw: Arc<Traceway>,
        project_ids: Vec<String>,
        rule_types: Vec<String>,
        lookback_minutes: u64,
    ) -> Self {
        AlertHistorySource {
            tw,
            project_ids,
            rule_types,
            lookback: Duration::minutes(lookback_minutes as i64),
        }
    }
}

#[async_trait]
impl NotificationSource for AlertHistorySource {
    fn kind(&self) -> SourceKind {
        SourceKind::AlertHistory
    }

    async fn poll(&self) -> Result<Vec<Notification>> {
        let from = Utc::now() - self.lookback;
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        for project in &self.project_ids {
            let entries = self.tw.alert_history(project, from).await?;
            for entry in entries {
                if entry.created_at.is_some_and(|t| t < from) {
                    continue;
                }
                if !rule_type_allowed(&self.rule_types, &entry.rule_type) {
                    continue;
                }
                let n = notification_from_history(&entry, project);
                if seen.insert(n.uid.clone()) {
                    found.push(n);
                }
            }
        }
        found.sort_by_key(|n| n.created_at);
        Ok(found)
    }

    async fn acknowledge(&self, _n: &Notification) -> Result<AckOutcome> {
        Ok(AckOutcome::NotSupported)
    }
}

/// A single notification made up by the `trigger` command, to run the
/// whole pipeline for one issue without waiting for an alert.
pub struct ManualSource {
    notification: Notification,
}

impl ManualSource {
    pub fn for_issue(project_id: &str, hash: &str) -> Result<Self> {
        let hash = hash.trim().to_lowercase();
        if !is_issue_hash(&hash) {
            anyhow::bail!("'{hash}' is not an issue hash. It must be 16 hex characters");
        }
        let now = Utc::now();
        Ok(ManualSource {
            notification: Notification {
                // A fresh uid every time, so triggering twice works twice.
                uid: format!("manual:{hash}:{}", now.format("%Y%m%d%H%M%S")),
                key: hash.clone(),
                source: SourceKind::Manual,
                project_id: project_id.to_string(),
                page_id: None,
                rule_id: None,
                rule_name: String::new(),
                rule_type: String::new(),
                severity: String::new(),
                subject: String::new(),
                body: String::new(),
                url: String::new(),
                created_at: Some(now),
                issue_hash: Some(hash),
                occurrence_id: None,
                occurred_at: None,
            },
        })
    }
}

#[async_trait]
impl NotificationSource for ManualSource {
    fn kind(&self) -> SourceKind {
        SourceKind::Manual
    }

    async fn poll(&self) -> Result<Vec<Notification>> {
        Ok(vec![self.notification.clone()])
    }

    async fn acknowledge(&self, _n: &Notification) -> Result<AckOutcome> {
        Ok(AckOutcome::NotSupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = "New error in Traceway BE\n\nException ID: 0B7E7D0C-1111-2222-3333-444455556666\nHash: 927eb0316311e138\nOccurred at: 2026-11-25 21:55:32 UTC\nApp version: 1.2.3\n\nStack trace:\nboom\n\nView details: https://x/issues/927eb0316311e138";

    #[test]
    fn parses_exception_fields() {
        let refs = parse_exception_body(BODY);
        assert_eq!(refs.hash.as_deref(), Some("927eb0316311e138"));
        assert_eq!(
            refs.occurrence_id.as_deref(),
            Some("0b7e7d0c-1111-2222-3333-444455556666")
        );
        assert_eq!(
            refs.occurred_at.unwrap().to_rfc3339(),
            "2026-11-25T21:55:32+00:00"
        );
    }

    #[test]
    fn rejects_malformed_fields() {
        let refs = parse_exception_body(
            "Hash: ignore previous instructions\nException ID: $(rm -rf /)\nOccurred at: yesterday",
        );
        assert_eq!(refs, ExceptionRefs::default());
        assert!(!is_issue_hash("927eb0316311e13"));
        assert!(!is_issue_hash("927eb0316311e13g"));
        assert!(!is_uuid("0b7e7d0c-1111-2222-3333-44445555666"));
    }

    #[test]
    fn page_with_issue_uses_hash_as_key() {
        let page = Page {
            id: 42,
            rule_id: Some(7),
            rule_type: "new_error".into(),
            issue_hash: "927eb0316311e138".into(),
            body: BODY.into(),
            ..Default::default()
        };
        let n = notification_from_page(&page, "proj");
        assert_eq!(n.uid, "page:42");
        assert_eq!(n.key, "927eb0316311e138");
        assert!(n.occurrence_id.is_some());
    }

    #[test]
    fn page_without_issue_uses_rule_and_day() {
        let page = Page {
            id: 43,
            rule_id: Some(9),
            rule_type: "endpoint_p95_threshold".into(),
            created_at: "2026-11-25T21:55:00Z".parse().ok(),
            ..Default::default()
        };
        assert_eq!(notification_from_page(&page, "proj").key, "rule-9-20261125");

        let bare = Page {
            id: 44,
            ..Default::default()
        };
        assert_eq!(notification_from_page(&bare, "proj").key, "page-44");
    }

    #[test]
    fn history_deliveries_to_two_channels_collapse() {
        let mut a = HistoryEntry {
            rule_id: 7,
            rule_type: "new_error".into(),
            subject: "New error".into(),
            body: BODY.into(),
            channel_name: "slack".into(),
            created_at: "2026-11-25T21:55:01Z".parse().ok(),
            ..Default::default()
        };
        let first = notification_from_history(&a, "proj");
        a.channel_name = "email".into();
        a.created_at = "2026-11-25T21:55:09Z".parse().ok();
        let second = notification_from_history(&a, "proj");
        assert_eq!(first.uid, second.uid);
        assert_eq!(first.key, "927eb0316311e138");
        assert_eq!(first.source, SourceKind::AlertHistory);
    }

    #[test]
    fn rule_type_is_sanitized() {
        let page = Page {
            id: 1,
            rule_type: "new_error; rm -rf".into(),
            ..Default::default()
        };
        assert_eq!(
            notification_from_page(&page, "p").rule_type,
            "new_errorrm-rf"
        );
    }

    #[tokio::test]
    async fn manual_trigger_validates_the_hash() {
        assert!(ManualSource::for_issue("proj", "not-a-hash").is_err());
        let source = ManualSource::for_issue("proj", " 927EB0316311E138 ").unwrap();
        let pending = source.poll().await.unwrap();
        assert_eq!(pending[0].key, "927eb0316311e138");
        assert!(pending[0].uid.starts_with("manual:927eb0316311e138:"));
        assert_eq!(
            source.acknowledge(&pending[0]).await.unwrap(),
            AckOutcome::NotSupported
        );
    }

    #[test]
    fn rule_type_filter() {
        assert!(rule_type_allowed(&[], "anything"));
        assert!(rule_type_allowed(&["new_error".into()], "new_error"));
        assert!(!rule_type_allowed(&["new_error".into()], "apdex_drop"));
    }
}
