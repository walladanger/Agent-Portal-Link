//! Shared pairing state for the local admin pipe.
//!
//! The remote v1 listener opens its own `PairingService` (see [`crate::remote`]);
//! this module opens a second connection over the same SQLite state database so
//! the tray's admin pipe can issue codes and revoke devices. WAL mode makes the
//! two connections safe to share one file.

use std::path::Path;
use std::sync::{Arc, Mutex};

use agentlink_core::{AdminApi, Config};
use agentlink_opencode::{build_link, normalize_public, render_qr_svg, LinkParts};
use agentlink_pairing::{
    DevicePairing, FileAudit, FileLog, PairingBuilder, PairingConfig, PairingError, PairingNotice,
    PairingService,
};
use agentlink_protocol::ipc::methods;
use agentlink_protocol::{
    JsonRpcError, LinkMode, PairAddressKind, PairProgress, PairStage, PairStartResult,
    RevokeResult, TrayCall, TrayEvent,
};
use serde_json::Value;

/// Open the pairing service over the hub state database.
pub fn open(db: &Path, log_dir: &Path, config: &Config) -> Result<PairingService, PairingError> {
    let mut pairing_config = PairingConfig {
        hub_id: Some(config.hub.id.clone()),
        ..PairingConfig::default()
    };
    if !config.hub.pc_name.trim().is_empty() {
        pairing_config.pc_name = config.hub.pc_name.clone();
    }
    PairingBuilder::sqlite(db)
        .audit(Arc::new(FileAudit::in_dir(log_dir)))
        .log(Arc::new(FileLog::in_dir(log_dir)))
        .config(pairing_config)
        .build()
}

/// Register the tray methods this package owns: `pair.start`, `pair.cancel`,
/// and `devices.revoke`.
pub fn register(api: &Arc<AdminApi>, service: PairingService, origin: Option<String>) {
    let mut notices = service.subscribe();
    let progress = Arc::downgrade(api);
    tokio::spawn(async move {
        loop {
            match notices.recv().await {
                Ok(PairingNotice::Redeemed {
                    pairing_id,
                    device_name,
                    ..
                }) => {
                    let Some(api) = progress.upgrade() else { break };
                    api.emit(&TrayEvent::PairProgress(PairProgress {
                        pairing_id,
                        stage: PairStage::Done,
                        device_name: Some(device_name),
                        reason: None,
                    }));
                }
                Ok(PairingNotice::Revoked { .. })
                | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    let pending = Arc::new(Mutex::new(None::<String>));
    let origin = origin
        .and_then(|raw| normalize_public(&raw).ok())
        .filter(|origin| origin.starts_with("https://"));

    let pairing = service.clone();
    let starting = pending.clone();
    api.register(
        methods::PAIR_START,
        Arc::new(move |_, call| {
            let TrayCall::PairStart(params) = call else {
                return Err(JsonRpcError::invalid_params("expected pair.start"));
            };
            if params.link_mode == LinkMode::Opencode
                || (params.link_mode == LinkMode::Combined && params.include_open_code)
                || (!params.addresses.is_empty()
                    && !params.addresses.contains(&PairAddressKind::Tunnel))
            {
                return Err(JsonRpcError::invalid_params(
                    "hub-only pairing requires a tunnel address",
                ));
            }
            let origin = origin.as_ref().ok_or_else(|| {
                JsonRpcError::invalid_params(
                    "set AGENTLINK_PAIRING_ORIGIN to the hub's public HTTPS tunnel origin",
                )
            })?;
            let mut pending = starting.lock().map_err(|_| internal())?;
            cancel(&pairing, &mut pending)?;
            let issued = pairing.issue_code().map_err(|_| internal())?;
            // Track the code before rendering so a failed render can cancel it.
            *pending = Some(issued.pairing_id.clone());
            let result = build_link(&LinkParts {
                mode: agentlink_opencode::protocol_shim::LinkMode::Hub,
                opencode_url: None,
                opencode_code: None,
                hub_urls: std::slice::from_ref(origin),
                hcode: Some(&issued.code),
                hub_id: &issued.hub_id,
                pc_name: &pairing.pc_name(),
                exp: issued.expires_at_ms / 1_000,
            })
            .and_then(|link| Ok(render_qr_svg(&link)?));
            let qr_svg = match result {
                Ok(svg) => svg,
                Err(_) => {
                    cancel(&pairing, &mut pending)?;
                    return Err(internal());
                }
            };
            serde_json::to_value(PairStartResult {
                pairing_id: issued.pairing_id,
                qr_svg,
                expires_at: issued.expires_at,
            })
            .map_err(|_| internal())
        }),
    );

    let pairing = service.clone();
    api.register(
        methods::PAIR_CANCEL,
        Arc::new(move |_, _| {
            let mut pending = pending.lock().map_err(|_| internal())?;
            cancel(&pairing, &mut pending)?;
            Ok(Value::Null)
        }),
    );

    api.register(
        methods::DEVICES_REVOKE,
        Arc::new(move |_, call| {
            let TrayCall::DevicesRevoke(params) = call else {
                return Err(JsonRpcError::invalid_params("expected devices.revoke"));
            };
            service
                .revoke(&params.device_id, "tray")
                .map_err(|error| match error {
                    PairingError::NotFound(_) => JsonRpcError::invalid_params("unknown device"),
                    _ => internal(),
                })?;
            serde_json::to_value(RevokeResult {
                device_id: params.device_id.clone(),
                revoked: true,
            })
            .map_err(|_| internal())
        }),
    );
}

fn cancel(service: &PairingService, pending: &mut Option<String>) -> Result<(), JsonRpcError> {
    if let Some(id) = pending.as_deref() {
        service.cancel_code(id).map_err(|_| internal())?;
        *pending = None;
    }
    Ok(())
}

fn internal() -> JsonRpcError {
    JsonRpcError::internal("device pairing operation failed")
}
