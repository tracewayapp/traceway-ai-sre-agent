//! Serde models for the JSON the `traceway` CLI prints. Every field is
//! optional or defaulted so a newer server does not break decoding.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

/// Go encodes nil slices and maps as `null`. Treat that as empty.
fn nullable<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub name: String,
    pub url: String,
    pub username: String,
    pub current: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ProfileList {
    pub current: String,
    #[serde(deserialize_with = "nullable")]
    pub data: Vec<Profile>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub role: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, bound(deserialize = "T: Default + Deserialize<'de>"))]
pub struct Paginated<T: Default> {
    #[serde(deserialize_with = "nullable")]
    pub data: Vec<T>,
    pub pagination: Pagination,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Pagination {
    pub page: u32,
    pub page_size: u32,
    pub total: u64,
    pub total_pages: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Page {
    pub id: i64,
    pub organization_id: Option<i64>,
    pub project_id: String,
    pub rule_id: Option<i64>,
    pub rule_name: String,
    pub rule_type: String,
    pub subject: String,
    pub body: String,
    pub url: String,
    pub severity: String,
    pub urgency: String,
    pub status: String,
    pub event_count: i64,
    pub last_event_at: Option<DateTime<Utc>>,
    pub escalation_level: i64,
    pub created_at: Option<DateTime<Utc>>,
    pub issue_hash: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PageNotification {
    pub id: i64,
    pub level: i64,
    pub iteration: i64,
    pub user_id: Option<i64>,
    pub target_desc: String,
    pub method_type: String,
    pub status: String,
    pub error_msg: String,
    pub created_at: Option<DateTime<Utc>>,
    pub sent_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PageDetail {
    pub page: Page,
    #[serde(deserialize_with = "nullable")]
    pub notifications: Vec<PageNotification>,
    /// user id (as a string key) to display name
    #[serde(deserialize_with = "nullable")]
    pub users: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TrendPoint {
    pub timestamp: Option<DateTime<Utc>>,
    pub count: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ExceptionGroup {
    pub exception_hash: String,
    pub stack_trace: String,
    pub first_seen: Option<DateTime<Utc>>,
    pub last_seen: Option<DateTime<Utc>>,
    pub count: u64,
    #[serde(deserialize_with = "nullable")]
    pub hourly_trend: Vec<TrendPoint>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Occurrence {
    pub id: String,
    pub exception_hash: String,
    pub stack_trace: String,
    pub recorded_at: Option<DateTime<Utc>>,
    pub trace_id: String,
    pub span_id: String,
    pub trace_type: String,
    pub server_name: String,
    pub app_version: String,
    #[serde(deserialize_with = "nullable")]
    pub attributes: BTreeMap<String, String>,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RelatedEntity {
    pub trace_type: String,
    pub id: String,
    pub name: String,
    pub status_code: i64,
    /// nanoseconds
    pub duration: i64,
    pub recorded_at: Option<DateTime<Utc>>,
    pub trace_id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ExceptionDetail {
    pub group: Option<ExceptionGroup>,
    #[serde(deserialize_with = "nullable")]
    pub occurrences: Vec<Occurrence>,
    pub related_entity: Option<RelatedEntity>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HistoryEntry {
    pub rule_id: i64,
    pub rule_type: String,
    pub rule_name: String,
    pub channel_type: String,
    pub channel_name: String,
    pub severity: String,
    pub subject: String,
    pub body: String,
    pub status: String,
    pub url: String,
    pub created_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct OncallUser {
    #[serde(rename = "userId")]
    pub user_id: i64,
    pub name: String,
    pub email: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct OncallCurrent {
    #[serde(deserialize_with = "nullable")]
    pub oncall: Vec<OncallUser>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_page_list_with_null_and_extra_fields() {
        let json = r#"{"data":[{"id":42,"organizationId":3,
            "projectId":"6c26de62-38ad-41bb-8012-74f212d2b7c1","policyId":null,
            "policySnapshot":{"steps":[]},"ruleId":7,"ruleName":"New errors",
            "ruleType":"new_error","subject":"New error","body":"x","url":"/issues/abc",
            "severity":"critical","urgency":"high","status":"open","eventCount":2,
            "lastEventAt":"2026-11-25T21:55:32.481073Z","escalationLevel":1,
            "repeatIteration":0,"nextEscalationAt":null,"acknowledgedBy":null,
            "createdAt":"2026-11-25T21:55:00Z","updatedAt":"2026-11-25T21:55:00Z",
            "issueHash":"927eb0316311e138"}],
            "pagination":{"page":1,"pageSize":50,"total":1,"totalPages":1}}"#;
        let list: Paginated<Page> = serde_json::from_str(json).unwrap();
        assert_eq!(list.data.len(), 1);
        let page = &list.data[0];
        assert_eq!(page.id, 42);
        assert_eq!(page.rule_id, Some(7));
        assert_eq!(page.issue_hash, "927eb0316311e138");
        assert!(page.created_at.is_some());

        let empty: Paginated<Page> = serde_json::from_str(r#"{"data":null}"#).unwrap();
        assert!(empty.data.is_empty());
    }

    #[test]
    fn decodes_page_detail() {
        let json = r##"{"page":{"id":5,"status":"open"},
            "notifications":[{"id":1,"pageId":5,"level":1,"iteration":0,"userId":12,
              "targetDesc":"Dusan","methodType":"email","status":"sent","errorMsg":"",
              "scheduledFor":null,"createdAt":"2026-11-25T21:55:01Z","sentAt":"2026-11-25T21:55:02Z"},
              {"id":2,"userId":null,"targetDesc":"#alerts","methodType":"slack","status":"sent"}],
            "users":{"12":"Dusan"}}"##;
        let detail: PageDetail = serde_json::from_str(json).unwrap();
        assert_eq!(detail.notifications.len(), 2);
        assert_eq!(detail.notifications[0].user_id, Some(12));
        assert_eq!(detail.notifications[1].user_id, None);
        assert_eq!(detail.users.get("12").map(String::as_str), Some("Dusan"));
    }

    #[test]
    fn decodes_exception_detail() {
        let json = r#"{"group":{"exceptionHash":"927eb0316311e138","stackTrace":"boom\nmain()",
            "firstSeen":"2026-11-25T21:55:32.481073Z","lastSeen":"2026-11-26T01:00:00Z","count":9},
            "occurrences":[{"id":"0b7e7d0c-1111-2222-3333-444455556666",
              "exceptionHash":"927eb0316311e138","stackTrace":"boom",
              "recordedAt":"2026-11-26T01:00:00Z","traceId":"abc","attributes":{"user":"1"}}],
            "pagination":{"page":1,"pageSize":20,"total":9,"totalPages":1},
            "relatedEntity":{"traceType":"endpoint","id":"0b7e7d0c-1111-2222-3333-444455556667",
              "name":"GET /api/x","statusCode":500,"duration":1200000,
              "recordedAt":"2026-11-26T01:00:00Z","traceId":"abc"}}"#;
        let detail: ExceptionDetail = serde_json::from_str(json).unwrap();
        let group = detail.group.unwrap();
        assert_eq!(group.count, 9);
        assert!(group.hourly_trend.is_empty());
        assert_eq!(detail.occurrences[0].attributes.len(), 1);
        assert_eq!(detail.related_entity.unwrap().status_code, 500);
    }
}
