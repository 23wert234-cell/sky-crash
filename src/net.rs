//! Shared HTTP settings. Connections stay open between calls.

use std::time::Duration;

pub fn agent(timeout_s: f64) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(3)))
        .timeout_global(Some(Duration::from_secs_f64(timeout_s.max(1.0))))
        .http_status_as_error(false)
        .max_idle_age(Duration::from_secs(50))
        .build()
        .into()
}

/// The server's root, for health checks.
pub fn root(url: &str) -> String {
    let u = url.replacen("ws://", "http://", 1);
    let u = u.trim_end_matches('/');
    u.strip_suffix("/v1").or(u.strip_suffix("/ws")).unwrap_or(u).to_string()
}

pub fn healthy(url: &str) -> bool {
    agent(3.0).get(format!("{}/health", root(url))).call().is_ok_and(|r| r.status().is_success())
}
