//! `swage gateway status` — check whether the gateway is running and healthy.
//!
//! Combines runtime metadata inspection with a live health check to report
//! the full gateway state: PID, address, uptime, and health status.

use chrono::Utc;
use swage_client::{
    error::ClientError,
    http::{GatewayClient, PresenceSnapshotResponse},
    runtime::RuntimeMetadata,
};

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Run the `swage gateway status` command.
///
/// Exit semantics:
/// - `Ok(())` (exit 0): gateway is healthy, or no running gateway was found
///   when runtime metadata is absent
/// - `Err(_)` (exit non-zero): stale metadata, an unresponsive process, or a
///   metadata/configuration read failure
pub async fn run() -> Result<(), ClientError> {
    #[cfg(target_os = "linux")]
    if let Some(installation) = super::installed::select(None, None).await? {
        return super::installed::status(&installation).await;
    }
    #[cfg(target_os = "linux")]
    if let Some(gateway) = super::isolated::select().await? {
        return gateway.status();
    }
    let installed = super::install::load_install_config()?;
    let meta = match RuntimeMetadata::load() {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            match super::recovery::recover_configured_gateway_metadata(
                installed.as_ref().and_then(|config| config.host.as_deref()),
                installed.as_ref().and_then(|config| config.port),
            )
            .await
            {
                Some(metadata) => metadata,
                None => {
                    eprintln!("Gateway is not running");
                    return Ok(());
                }
            }
        }
        Err(e) => return Err(ClientError::MetadataIo { source: e }),
    };

    // Metadata file exists — check if the PID is still alive.
    if meta.is_stale() {
        eprintln!("Gateway is not running (stale PID file removed)");
        // Clean up the stale file so subsequent commands don't see it.
        let _ = RuntimeMetadata::remove();
        return Err(ClientError::GatewayNotRunning {
            reason: format!("PID {} is no longer running", meta.pid),
        });
    }

    // PID is alive — run a live health check.
    let client = GatewayClient::new(&meta.address);
    match client.health().await {
        Ok(()) => {
            let uptime = format_uptime(Utc::now() - meta.started_at);
            let presence = client.presence().await.ok();
            println!("Gateway is running (PID {})", meta.pid);
            println!("  Address: {}", meta.address);
            println!("  Uptime:  {uptime}");
            if let Some(presence) = presence {
                println!("  Health:  {}", classify_presence(&presence));
                println!("  Presence: {}", format_presence_summary(&presence));
            }
            if let Some(notice) = client
                .host_sandbox()
                .await
                .ok()
                .as_ref()
                .and_then(crate::host_sandbox::notice)
            {
                eprintln!("{notice}");
            }
            Ok(())
        }
        Err(_) => {
            eprintln!(
                "Gateway process is running (PID {}) but not responding to health checks",
                meta.pid
            );
            Err(ClientError::GatewayNotRunning {
                reason: format!("PID {} is alive but health check failed", meta.pid),
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Uptime formatting
// ---------------------------------------------------------------------------

/// Format a duration as a human-readable uptime string.
///
/// - < 1 minute → `"Xs"` (seconds only)
/// - 1–59 minutes → `"Xm Ys"` (minutes and remaining seconds)
/// - ≥ 1 hour → `"Xh Ym"` (hours and remaining minutes; seconds omitted)
///
/// Negative durations (clock drift) are treated as zero to avoid confusing output.
pub(crate) fn format_uptime(duration: chrono::Duration) -> String {
    // Clamp to zero — negative durations should not produce confusing output.
    let total_secs = duration.num_seconds().max(0);

    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;

    if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

pub(crate) fn format_presence_summary(presence: &PresenceSnapshotResponse) -> String {
    format!(
        "{} client(s), {} device(s), {} active turn(s)",
        presence.gateway.active_connection_count,
        presence.devices.len(),
        presence.gateway.active_turn_count
    )
}

pub(crate) fn classify_presence(presence: &PresenceSnapshotResponse) -> &'static str {
    if presence.gateway.shutdown_requested {
        "degraded: shutting down"
    } else if presence
        .devices
        .iter()
        .any(|device| device.state != "connected")
    {
        "degraded: disconnected device"
    } else if presence.gateway.active_turn_count > 0 {
        "healthy: busy"
    } else {
        "healthy: idle"
    }
}

// ---------------------------------------------------------------------------
// Tests — written first; they fail until format_uptime and run() are defined
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};
    use swage_client::http::{
        ClientPresenceResponse, DevicePresenceResponse, PresenceGatewayResponse,
        PresenceSnapshotResponse,
    };
    use uuid::Uuid;

    // Sub-minute durations render as seconds only.
    #[test]
    fn format_uptime_seconds_only() {
        assert_eq!(format_uptime(Duration::seconds(0)), "0s");
        assert_eq!(format_uptime(Duration::seconds(1)), "1s");
        assert_eq!(format_uptime(Duration::seconds(45)), "45s");
        assert_eq!(format_uptime(Duration::seconds(59)), "59s");
    }

    // 1–59 minutes renders as "Xm Ys".
    #[test]
    fn format_uptime_minutes_and_seconds() {
        assert_eq!(format_uptime(Duration::seconds(60)), "1m 0s");
        assert_eq!(format_uptime(Duration::seconds(90)), "1m 30s");
        assert_eq!(format_uptime(Duration::seconds(5 * 60 + 3)), "5m 3s");
        assert_eq!(format_uptime(Duration::seconds(59 * 60 + 59)), "59m 59s");
    }

    // >= 1 hour renders as "Xh Ym" (minutes, no seconds).
    #[test]
    fn format_uptime_hours_and_minutes() {
        assert_eq!(format_uptime(Duration::seconds(3600)), "1h 0m");
        assert_eq!(format_uptime(Duration::seconds(3600 + 5 * 60)), "1h 5m");
        assert_eq!(
            format_uptime(Duration::seconds(2 * 3600 + 34 * 60 + 17)),
            "2h 34m"
        );
        assert_eq!(
            format_uptime(Duration::seconds(12 * 3600 + 3 * 60)),
            "12h 3m"
        );
    }

    // Negative or very small durations should not panic.
    #[test]
    fn format_uptime_handles_near_zero() {
        // Negative could theoretically appear if clocks drift — should not panic.
        let result = std::panic::catch_unwind(|| format_uptime(Duration::seconds(-5)));
        assert!(
            result.is_ok(),
            "format_uptime should not panic on negative input"
        );
    }

    #[test]
    fn format_presence_summary_reports_operator_counts() {
        let presence = PresenceSnapshotResponse {
            gateway: PresenceGatewayResponse {
                status: "running".to_string(),
                shutdown_requested: false,
                seconds_since_activity: 4,
                active_turn_count: 3,
                active_connection_count: 2,
            },
            clients: vec![ClientPresenceResponse {
                session_id: Uuid::new_v4(),
                state: "connected".to_string(),
                connected_at: None,
                last_seen_at: None,
                disconnected_at: None,
            }],
            devices: vec![DevicePresenceResponse {
                device_id: "device-a".to_string(),
                label: Some("Device A".to_string()),
                state: "connected".to_string(),
                registered_at: Utc::now(),
                last_seen_at: Utc::now(),
                disconnected_at: None,
                stale_after_secs: 30,
            }],
        };

        assert_eq!(
            format_presence_summary(&presence),
            "2 client(s), 1 device(s), 3 active turn(s)"
        );
    }

    #[test]
    fn classify_presence_reports_disconnected_nodes_as_degraded() {
        let presence = PresenceSnapshotResponse {
            gateway: PresenceGatewayResponse {
                status: "running".to_string(),
                shutdown_requested: false,
                seconds_since_activity: 4,
                active_turn_count: 0,
                active_connection_count: 0,
            },
            clients: vec![],
            devices: vec![DevicePresenceResponse {
                device_id: "device-a".to_string(),
                label: Some("Device A".to_string()),
                state: "stale".to_string(),
                registered_at: Utc::now(),
                last_seen_at: Utc::now(),
                disconnected_at: None,
                stale_after_secs: 30,
            }],
        };

        assert_eq!(
            classify_presence(&presence),
            "degraded: disconnected device"
        );
    }
}
