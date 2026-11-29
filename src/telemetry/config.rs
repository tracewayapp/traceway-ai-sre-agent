//! The `telemetry:` section of the config file.

use std::fmt;

use anyhow::{Result, bail};
use serde::Deserialize;

/// Where the agent sends its own traces and logs. Telemetry is off when the
/// section is absent.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelemetryConfig {
    /// Traceway instance base URL. `/api/otel/v1/...` is appended.
    pub url: String,
    /// Token of a Traceway project created with framework "OpenTelemetry".
    pub token: String,
    #[serde(default = "default_service_name")]
    pub service_name: String,
    #[serde(default = "default_environment")]
    pub environment: String,
    /// Send prompts, completions, tool arguments and tool results.
    #[serde(default = "default_capture_content")]
    pub capture_content: bool,
}

fn default_service_name() -> String {
    "traceway-sre-agent".into()
}
fn default_environment() -> String {
    "production".into()
}
fn default_capture_content() -> bool {
    true
}

/// The token never reaches a log line, not even through `{:?}`.
impl fmt::Debug for TelemetryConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelemetryConfig")
            .field("url", &self.url)
            .field("token", &"[redacted]")
            .field("service_name", &self.service_name)
            .field("environment", &self.environment)
            .field("capture_content", &self.capture_content)
            .finish()
    }
}

impl TelemetryConfig {
    /// The instance URL without a trailing slash. A pasted OTLP base
    /// (`.../api/otel`) is accepted too.
    pub fn base_url(&self) -> &str {
        let url = self.url.trim().trim_end_matches('/');
        url.strip_suffix("/api/otel").unwrap_or(url)
    }

    pub fn traces_url(&self) -> String {
        format!("{}/api/otel/v1/traces", self.base_url())
    }

    pub fn logs_url(&self) -> String {
        format!("{}/api/otel/v1/logs", self.base_url())
    }

    pub fn validate(&self) -> Result<()> {
        let url = self.url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            bail!("telemetry.url must start with http:// or https://");
        }
        let token = self.token.trim();
        if token.is_empty() {
            bail!("telemetry.token must not be empty. Remove the telemetry section to turn it off");
        }
        if token.chars().any(char::is_whitespace) || !token.is_ascii() {
            bail!("telemetry.token must be a single ASCII word");
        }
        if self.service_name.trim().is_empty() {
            bail!("telemetry.service_name must not be empty");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(url: &str) -> TelemetryConfig {
        TelemetryConfig {
            url: url.into(),
            token: "secret-token-1234567890".into(),
            service_name: default_service_name(),
            environment: default_environment(),
            capture_content: true,
        }
    }

    #[test]
    fn builds_the_otlp_urls() {
        for url in [
            "https://cloud.tracewayapp.com",
            "https://cloud.tracewayapp.com/",
            "https://cloud.tracewayapp.com/api/otel",
            "https://cloud.tracewayapp.com/api/otel/",
        ] {
            let c = cfg(url);
            assert_eq!(
                c.traces_url(),
                "https://cloud.tracewayapp.com/api/otel/v1/traces"
            );
            assert_eq!(
                c.logs_url(),
                "https://cloud.tracewayapp.com/api/otel/v1/logs"
            );
        }
    }

    #[test]
    fn debug_output_hides_the_token() {
        let text = format!("{:?}", cfg("https://t.example"));
        assert!(!text.contains("secret-token"), "{text}");
        assert!(text.contains("[redacted]"));
    }

    #[test]
    fn rejects_bad_values() {
        assert!(cfg("cloud.tracewayapp.com").validate().is_err());
        let mut c = cfg("https://t.example");
        c.token = " ".into();
        assert!(c.validate().is_err());
        c.token = "two words".into();
        assert!(c.validate().is_err());
        assert!(cfg("http://localhost:8082").validate().is_ok());
    }
}
