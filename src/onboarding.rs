//! Privacy-safe onboarding funnel metrics (`TC-T-ONBOARDING-FUNNEL`).
//!
//! All four counters are monotonic `u64` OTLP counters emitted through `emcp`'s configured
//! OpenTelemetry meter with **zero attributes/labels** (no PII, user IDs, emails, or subjects).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// New account created via BFF web sign-in (`/auth/callback`).
pub const METRIC_SIGNUP_NEW: &str = "theorycraft.onboarding.signup_new";

/// Returning / pre-existing account completing BFF web sign-in (`/auth/callback`).
pub const METRIC_SIGNIN_RETURNING: &str = "theorycraft.onboarding.signin_returning";

/// First successful authenticated MCP `tools/list` or `tools/call` for any account (deduped once per account).
pub const METRIC_FIRST_MCP_SUCCESS: &str = "theorycraft.onboarding.first_mcp_success";

/// First successful authenticated MCP `tools/list` or `tools/call` for a `created_via_web` account (deduped once per account).
pub const METRIC_NEW_ACCOUNT_ACTIVATED: &str = "theorycraft.onboarding.new_account_activated";

/// Point-in-time snapshot of the process-local onboarding funnel counter values (primarily for tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OnboardingMetricsSnapshot {
    pub signup_new: u64,
    pub signin_returning: u64,
    pub first_mcp_success: u64,
    pub new_account_activated: u64,
}

/// Process-scoped onboarding funnel metrics recorder wired to `emcp::Metrics` on startup.
#[derive(Default)]
pub struct OnboardingMetrics {
    otlp: OnceLock<emcp::Metrics>,
    signup_new: AtomicU64,
    signin_returning: AtomicU64,
    first_mcp_success: AtomicU64,
    new_account_activated: AtomicU64,
}

impl OnboardingMetrics {
    /// Attaches the framework's OTLP-backed `Metrics` facade during `AppLifecycle::start`.
    pub fn attach_metrics(&self, metrics: emcp::Metrics) {
        let _ = self.otlp.set(metrics);
    }

    pub fn record_signup_new(&self) {
        self.signup_new.fetch_add(1, Ordering::Relaxed);
        if let Some(m) = self.otlp.get() {
            m.add_counter(METRIC_SIGNUP_NEW, 1);
        }
    }

    pub fn record_signin_returning(&self) {
        self.signin_returning.fetch_add(1, Ordering::Relaxed);
        if let Some(m) = self.otlp.get() {
            m.add_counter(METRIC_SIGNIN_RETURNING, 1);
        }
    }

    pub fn record_first_mcp_success(&self) {
        self.first_mcp_success.fetch_add(1, Ordering::Relaxed);
        if let Some(m) = self.otlp.get() {
            m.add_counter(METRIC_FIRST_MCP_SUCCESS, 1);
        }
    }

    pub fn record_new_account_activated(&self) {
        self.new_account_activated.fetch_add(1, Ordering::Relaxed);
        if let Some(m) = self.otlp.get() {
            m.add_counter(METRIC_NEW_ACCOUNT_ACTIVATED, 1);
        }
    }

    pub fn snapshot(&self) -> OnboardingMetricsSnapshot {
        OnboardingMetricsSnapshot {
            signup_new: self.signup_new.load(Ordering::Relaxed),
            signin_returning: self.signin_returning.load(Ordering::Relaxed),
            first_mcp_success: self.first_mcp_success.load(Ordering::Relaxed),
            new_account_activated: self.new_account_activated.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::db::LedgerDb;

    #[test]
    fn db_web_signin_distinguishes_new_vs_returning_and_preexisting() {
        let db = LedgerDb::open_in_memory().unwrap();

        // 1. Brand-new user via web sign-in.
        let r1 = db
            .record_web_signin(
                "alice",
                Some("Alice"),
                Some("oidc-alice"),
                Some("alice@example.org"),
                Some(true),
                "2026-12-17T10:00:00Z",
            )
            .unwrap();
        assert!(r1.is_new_user);
        assert!(r1.created_via_web);
        assert_eq!(r1.first_web_signin_at, "2026-12-17T10:00:00Z");
        assert!(r1.first_mcp_connected_at.is_none());

        // 2. Returning web sign-in preserves created_via_web and first_web_signin_at.
        let r2 = db
            .record_web_signin(
                "alice",
                None,
                None,
                None,
                None,
                "2026-12-17T11:00:00Z",
            )
            .unwrap();
        assert!(!r2.is_new_user);
        assert!(r2.created_via_web);
        assert_eq!(r2.first_web_signin_at, "2026-12-17T10:00:00Z");

        // 3. Pre-existing user (created before web sign-in) -> NOT new, created_via_web stays false.
        db.record_user_name("bob", "Bob").unwrap();
        let b1 = db
            .record_web_signin(
                "bob",
                Some("Bob Updated"),
                Some("oidc-bob"),
                Some("bob@example.org"),
                Some(true),
                "2026-12-17T12:00:00Z",
            )
            .unwrap();
        assert!(!b1.is_new_user);
        assert!(!b1.created_via_web);
        assert_eq!(b1.first_web_signin_at, "2026-12-17T12:00:00Z");

        // 4. First MCP connection is deduplicated once per account.
        let a_mcp1 = db.record_first_mcp_connected("alice").unwrap().expect("first activation");
        assert!(a_mcp1.created_via_web);
        assert!(db.record_first_mcp_connected("alice").unwrap().is_none(), "second activation deduped");

        let b_mcp1 = db.record_first_mcp_connected("bob").unwrap().expect("first activation");
        assert!(!b_mcp1.created_via_web);
        assert!(db.record_first_mcp_connected("bob").unwrap().is_none());

        // 5. MCP-first user (no prior row) inserts with created_via_web = false.
        let c_mcp1 = db.record_first_mcp_connected("carol").unwrap().expect("first activation");
        assert!(!c_mcp1.created_via_web);
        assert!(db.record_first_mcp_connected("carol").unwrap().is_none());
        let c_web = db
            .record_web_signin("carol", None, None, None, None, "2026-12-17T13:00:00Z")
            .unwrap();
        assert!(!c_web.is_new_user);
        assert!(!c_web.created_via_web);
    }
}
