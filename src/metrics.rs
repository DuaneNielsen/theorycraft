//! Privacy-safe upstream dependency error metrics (`TC-T-DASHBOARD-METRICS`).
//!
//! Exports `theorycraft.upstream.errors` as a monotonic `u64` OTLP counter via
//! `emcp::Metrics::add_counter_with_attrs` with strictly bounded, low-cardinality
//! attributes (`service` and `reason`) and zero PII.

use std::sync::OnceLock;

/// Monotonic counter of upstream dependency errors across Forgejo, Keycloak, and Jev.
pub const METRIC_UPSTREAM_ERRORS: &str = "theorycraft.upstream.errors";

/// Allowed `service` label values for [`METRIC_UPSTREAM_ERRORS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UpstreamService {
    Forgejo,
    Keycloak,
    Jev,
}

impl UpstreamService {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Forgejo => "forgejo",
            Self::Keycloak => "keycloak",
            Self::Jev => "jev",
        }
    }
}

/// Allowed `reason` label values for [`METRIC_UPSTREAM_ERRORS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UpstreamErrorReason {
    Timeout,
    Network,
    Http4xx,
    Http5xx,
    RefreshFailed,
    InvalidResponse,
}

impl UpstreamErrorReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::Http4xx => "http_4xx",
            Self::Http5xx => "http_5xx",
            Self::RefreshFailed => "refresh_failed",
            Self::InvalidResponse => "invalid_response",
        }
    }
}

static OTLP_METRICS: OnceLock<emcp::Metrics> = OnceLock::new();

/// Attaches the framework's OTLP-backed `Metrics` facade during `AppLifecycle::start`.
pub fn attach_metrics(metrics: emcp::Metrics) {
    let _ = OTLP_METRICS.set(metrics);
}

/// Classifies an HTTP status code into a low-cardinality [`UpstreamErrorReason`].
pub const fn classify_http_status(status: u16) -> UpstreamErrorReason {
    match status {
        400..=499 => UpstreamErrorReason::Http4xx,
        500..=599 => UpstreamErrorReason::Http5xx,
        _ => UpstreamErrorReason::InvalidResponse,
    }
}

/// Classifies a `reqwest::Error` into a low-cardinality [`UpstreamErrorReason`].
pub fn classify_reqwest_error(err: &reqwest::Error) -> UpstreamErrorReason {
    if err.is_timeout() {
        UpstreamErrorReason::Timeout
    } else if err.is_decode() {
        UpstreamErrorReason::InvalidResponse
    } else if let Some(status) = err.status() {
        classify_http_status(status.as_u16())
    } else {
        UpstreamErrorReason::Network
    }
}

/// Records one upstream error on the process-scoped `emcp::Metrics` facade (no-op if unattached).
pub fn record_upstream_error(service: UpstreamService, reason: UpstreamErrorReason) {
    if let Some(m) = OTLP_METRICS.get() {
        record_upstream_error_on(m, service, reason);
    }
}

/// Records one upstream error directly onto a supplied `emcp::Metrics` facade.
pub fn record_upstream_error_on(
    metrics: &emcp::Metrics,
    service: UpstreamService,
    reason: UpstreamErrorReason,
) {
    metrics.add_counter_with_attrs(
        METRIC_UPSTREAM_ERRORS,
        1,
        &[("service", service.as_str()), ("reason", reason.as_str())],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn allowed_label_values_match_contract() {
        assert_eq!(METRIC_UPSTREAM_ERRORS, "theorycraft.upstream.errors");

        let services = [
            UpstreamService::Forgejo.as_str(),
            UpstreamService::Keycloak.as_str(),
            UpstreamService::Jev.as_str(),
        ];
        assert_eq!(services, ["forgejo", "keycloak", "jev"]);

        let reasons = [
            UpstreamErrorReason::Timeout.as_str(),
            UpstreamErrorReason::Network.as_str(),
            UpstreamErrorReason::Http4xx.as_str(),
            UpstreamErrorReason::Http5xx.as_str(),
            UpstreamErrorReason::RefreshFailed.as_str(),
            UpstreamErrorReason::InvalidResponse.as_str(),
        ];
        assert_eq!(
            reasons,
            [
                "timeout",
                "network",
                "http_4xx",
                "http_5xx",
                "refresh_failed",
                "invalid_response",
            ]
        );
    }

    #[test]
    fn classify_http_status_maps_ranges_cleanly() {
        assert_eq!(classify_http_status(400), UpstreamErrorReason::Http4xx);
        assert_eq!(classify_http_status(401), UpstreamErrorReason::Http4xx);
        assert_eq!(classify_http_status(429), UpstreamErrorReason::Http4xx);
        assert_eq!(classify_http_status(499), UpstreamErrorReason::Http4xx);
        assert_eq!(classify_http_status(500), UpstreamErrorReason::Http5xx);
        assert_eq!(classify_http_status(502), UpstreamErrorReason::Http5xx);
        assert_eq!(classify_http_status(529), UpstreamErrorReason::Http5xx);
        assert_eq!(classify_http_status(599), UpstreamErrorReason::Http5xx);
        assert_eq!(classify_http_status(200), UpstreamErrorReason::InvalidResponse);
        assert_eq!(classify_http_status(302), UpstreamErrorReason::InvalidResponse);
    }

    #[tokio::test]
    async fn classify_reqwest_error_distinguishes_timeout_and_network() {
        // Bind a listener that accepts TCP connections but never writes a response -> timeout.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _hold = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(50))
            .build()
            .unwrap();
        let timeout_err = client
            .get(format!("http://{addr}/slow"))
            .send()
            .await
            .unwrap_err();
        assert_eq!(classify_reqwest_error(&timeout_err), UpstreamErrorReason::Timeout);

        // Closed port -> connection refused (network error).
        let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let net_err = client
            .get(format!("http://{closed_addr}/dead"))
            .send()
            .await
            .unwrap_err();
        assert_eq!(classify_reqwest_error(&net_err), UpstreamErrorReason::Network);
    }

    #[test]
    fn record_upstream_error_never_panics_when_unattached() {
        record_upstream_error(UpstreamService::Forgejo, UpstreamErrorReason::Http5xx);
        record_upstream_error(UpstreamService::Keycloak, UpstreamErrorReason::RefreshFailed);
        record_upstream_error(UpstreamService::Jev, UpstreamErrorReason::Timeout);
    }
}
