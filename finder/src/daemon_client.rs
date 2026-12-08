//! 通过 `daemon.sock`（SEQPACKET）与 `mozart-daemon` 通信的轻量控制面客户端。

use crate::error::ApiError;
use mozart_core::ctl::{
    self,
    schema::{
        DaemonFinderConfigSetData, DaemonFinderConfigSetRequest, ModelEntry,
        ModelImportBatchSubmitData, ModelImportBatchSubmitRequest, ModelImportHistoryData,
        ModelImportHistoryRequest, ModelImportStatus, ModelImportSubmitData,
        ModelImportSubmitRequest, Response as ControlResponse,
    },
    Seqpacket,
};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static REQ_ID: AtomicU32 = AtomicU32::new(1);

#[derive(Debug, Clone)]
pub struct DaemonClient {
    socket_path: PathBuf,
    rpc_timeout_ms: u64,
}

impl DaemonClient {
    pub fn new(socket_path: PathBuf, rpc_timeout_ms: u64) -> Self {
        Self {
            socket_path,
            rpc_timeout_ms,
        }
    }

    pub async fn get_status(&self) -> Result<Value, ApiError> {
        self.call_data(ctl::DAEMON_GET_STATUS, json!({})).await
    }

    pub async fn list_models(&self) -> Result<Vec<ModelEntry>, ApiError> {
        let data = self.call_data(ctl::DAEMON_MODEL_LIST, json!({})).await?;
        let models_val = data
            .get("models")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        serde_json::from_value(models_val)
            .map_err(|e| ApiError::code("BadGateway", format!("invalid daemon model list: {e}")))
    }

    pub async fn model_import_status(&self) -> Result<ModelImportStatus, ApiError> {
        let data = self
            .call_data(ctl::DAEMON_MODEL_IMPORT_STATUS, json!({}))
            .await?;
        serde_json::from_value(data)
            .map_err(|e| ApiError::code("BadGateway", format!("invalid import status: {e}")))
    }

    pub async fn model_import_submit(
        &self,
        request: ModelImportSubmitRequest,
    ) -> Result<ModelImportSubmitData, ApiError> {
        let body = serde_json::to_value(&request)
            .map_err(|e| ApiError::internal(format!("serialize submit request: {e}")))?;
        let data = self
            .call_data(ctl::DAEMON_MODEL_IMPORT_SUBMIT, body)
            .await?;
        serde_json::from_value(data)
            .map_err(|e| ApiError::code("BadGateway", format!("invalid submit response: {e}")))
    }

    pub async fn model_import_batch_submit(
        &self,
        request: ModelImportBatchSubmitRequest,
    ) -> Result<ModelImportBatchSubmitData, ApiError> {
        let body = serde_json::to_value(&request)
            .map_err(|e| ApiError::internal(format!("serialize batch submit request: {e}")))?;
        let data = self
            .call_data(ctl::DAEMON_MODEL_IMPORT_BATCH_SUBMIT, body)
            .await?;
        serde_json::from_value(data)
            .map_err(|e| ApiError::code("BadGateway", format!("invalid batch submit response: {e}")))
    }

    pub async fn model_import_history(
        &self,
        limit: Option<u32>,
    ) -> Result<ModelImportHistoryData, ApiError> {
        let body = serde_json::to_value(&ModelImportHistoryRequest { limit })
            .map_err(|e| ApiError::internal(format!("serialize import history request: {e}")))?;
        let data = self
            .call_data(ctl::DAEMON_MODEL_IMPORT_HISTORY, body)
            .await?;
        serde_json::from_value(data)
            .map_err(|e| ApiError::code("BadGateway", format!("invalid import history: {e}")))
    }

    pub async fn finder_config_set(
        &self,
        request: DaemonFinderConfigSetRequest,
    ) -> Result<DaemonFinderConfigSetData, ApiError> {
        let body = serde_json::to_value(&request)
            .map_err(|e| ApiError::internal(format!("serialize finder config request: {e}")))?;
        let data = self
            .call_data(ctl::DAEMON_FINDER_CONFIG_SET, body)
            .await?;
        serde_json::from_value(data).map_err(|e| {
            ApiError::code(
                "BadGateway",
                format!("invalid finder config set response: {e}"),
            )
        })
    }

    async fn call_data(&self, command: u16, body: Value) -> Result<Value, ApiError> {
        let socket_path = self.socket_path.clone();
        let rpc_timeout_ms = self.rpc_timeout_ms;
        let response = tokio::task::spawn_blocking(move || {
            call_blocking(&socket_path, rpc_timeout_ms, command, &body)
        })
        .await
        .map_err(|e| ApiError::internal(format!("daemon RPC task failed: {e}")))??;

        if response.status == "error" {
            Err(ApiError::code(&response.code, response.reason))
        } else {
            Ok(response.data)
        }
    }
}

fn call_blocking(
    socket_path: &std::path::Path,
    rpc_timeout_ms: u64,
    command: u16,
    body: &Value,
) -> Result<ControlResponse, ApiError> {
    let budget = Duration::from_millis(ctl::request_timeout_ms(rpc_timeout_ms, command));
    let deadline = Instant::now()
        .checked_add(budget)
        .ok_or_else(|| ApiError::invalid("RPC timeout overflow"))?;

    let rem = || {
        let d = deadline.saturating_duration_since(Instant::now());
        if d.is_zero() {
            Err(ApiError::code(
                "GatewayTimeout",
                "daemon control request timed out",
            ))
        } else {
            Ok(d)
        }
    };

    let conn = Seqpacket::connect_timeout(socket_path, Some(rem()?)).map_err(|e| {
        if e.kind() == std::io::ErrorKind::TimedOut {
            ApiError::code("GatewayTimeout", "connecting to daemon timed out")
        } else {
            ApiError::code(
                "UpstreamUnavailable",
                format!("daemon is unavailable: {e}"),
            )
        }
    })?;

    let id = REQ_ID.fetch_add(1, Ordering::Relaxed);
    let payload = serde_json::to_vec(body)
        .map_err(|e| ApiError::internal(format!("encode control body: {e}")))?;

    conn.send_timeout(command, id, &payload, Some(rem()?))
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::TimedOut {
                ApiError::code("GatewayTimeout", "sending control request timed out")
            } else {
                ApiError::code("BadGateway", format!("failed to send control request: {e}"))
            }
        })?;

    let msg = conn.recv(Some(rem()?)).map_err(|e| {
        if e.kind() == std::io::ErrorKind::TimedOut {
            ApiError::code("GatewayTimeout", "waiting for daemon reply timed out")
        } else {
            ApiError::code("BadGateway", format!("failed to receive daemon reply: {e}"))
        }
    })?;

    if msg.header.type_ != command || msg.header.request_id != id {
        return Err(ApiError::code(
            "BadGateway",
            "daemon reply header mismatch",
        ));
    }

    let value: Value = serde_json::from_slice(&msg.body)
        .map_err(|_| ApiError::code("BadGateway", "invalid JSON envelope from daemon"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| ApiError::code("BadGateway", "daemon envelope is not an object"))?;
    if obj.len() != 4
        || !["status", "code", "reason", "data"]
            .iter()
            .all(|k| obj.contains_key(*k))
    {
        return Err(ApiError::code("BadGateway", "malformed daemon envelope"));
    }

    serde_json::from_value(value)
        .map_err(|_| ApiError::code("BadGateway", "failed to decode daemon response"))
}
