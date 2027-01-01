//! Out-of-process `DriverRpc v1` child process lifecycle and bounded NDJSON transport.

use std::collections::{HashMap, VecDeque};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use open_audioctl_contract::{
    ContractError, ContractErrorCode, DeviceBinding, DiscoveredDevice, EmptyParams, HelloResult,
    ProbeParams, RPC_VERSION_V1, RpcCall, RpcEvent, RpcMethod, RpcRequest, RpcResponse, RpcResult,
    SCHEMA_VERSION_V1, validate,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::time::timeout;

use crate::proxy::OPEN_AUDIOCTL_PROXY_ENV;

/// Timeout for initial `hello` and `probe` calls.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Timeout for normal device RPC calls (`get_overview`, `read_metrics`, `read_section`,
/// `set_control`, `invoke_action`, `get_asset`, `close_session`).
pub const NORMAL_RPC_TIMEOUT: Duration = Duration::from_secs(30);

/// Timeout for graceful `shutdown`.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum NDJSON line size accepted from a driver process (4 MiB).
pub const MAX_RPC_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Maximum in-flight requests per driver process.
const WRITER_CHANNEL_CAPACITY: usize = 64;

/// Maximum timed-out request IDs retained to discard late responses cleanly.
const MAX_EXPIRED_IDS: usize = 64;

/// Unsolicited notifications emitted by a driver child process back to the supervisor.
#[derive(Debug, Clone)]
pub enum ProcessNotification {
    /// Unsolicited `DriverRpc v1` event (without `id`).
    Event {
        /// Owning driver identifier.
        driver_id: String,
        /// Process generation to discard stale events from replaced children.
        generation: u64,
        /// Decoded contract event.
        event: RpcEvent,
    },
    /// Child process exited, hit EOF, or suffered a fatal protocol error.
    Exited {
        /// Owning driver identifier.
        driver_id: String,
        /// Process generation.
        generation: u64,
        /// Concise diagnostic reason.
        reason: String,
    },
}

struct PendingEntry {
    method: RpcMethod,
    reply: oneshot::Sender<Result<RpcResult, ContractError>>,
}

#[derive(Default)]
struct PendingState {
    in_flight: HashMap<NonZeroU64, PendingEntry>,
    expired_ids: VecDeque<NonZeroU64>,
}

enum ResponseLookup {
    Pending(PendingEntry),
    Expired,
    Unexpected,
}

/// Running out-of-process driver instance speaking NDJSON `DriverRpc v1` over stdio.
pub struct DriverProcess {
    driver_id: String,
    generation: u64,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    tx_write: mpsc::Sender<String>,
    pending: Arc<Mutex<PendingState>>,
    child: Arc<Mutex<Option<Child>>>,
}

impl DriverProcess {
    /// Spawn a validated driver binary directly (no shell, no sudo) and complete the `hello`
    /// handshake verifying `driverId`, `contractVersion == "1.0"`, and `rpcVersion == "1.0"`.
    ///
    /// # Errors
    ///
    /// Returns [`ContractError`] if spawning fails, `hello` times out, or versions/driverId mismatch.
    #[expect(
        clippy::too_many_lines,
        reason = "spawns child process, wires stdin writer + stdout reader tasks, and runs mandatory hello handshake"
    )]
    pub async fn spawn_and_hello(
        driver_id: &str,
        generation: u64,
        exec: &Path,
        args: &[String],
        fixture_dir: Option<&Path>,
        proxy: Option<&str>,
        notify_tx: mpsc::Sender<ProcessNotification>,
    ) -> Result<Arc<Self>, ContractError> {
        let mut effective_args: Vec<String> = args.to_vec();
        if let Some(dir) = fixture_dir {
            let already_fixture = effective_args.iter().any(|a| {
                a == "--fixture" || a == "--fixture-dir" || a.starts_with("--fixture-dir=")
            });
            if !already_fixture {
                effective_args.push("--fixture-dir".to_owned());
                effective_args.push(dir.to_string_lossy().into_owned());
            }
        }

        let mut cmd = Command::new(exec);
        cmd.args(&effective_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        match proxy {
            Some(url) => {
                cmd.env(OPEN_AUDIOCTL_PROXY_ENV, url);
            }
            None => {
                cmd.env_remove(OPEN_AUDIOCTL_PROXY_ENV);
            }
        }

        // The manifest watcher can observe a new package while pacman still
        // holds its executable open for writing. Only ETXTBSY merits a retry.
        let spawn = match cmd.spawn() {
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                cmd.spawn()
            }
            result => result,
        };
        let mut child = spawn.map_err(|err| {
            let code = if err.kind() == std::io::ErrorKind::PermissionDenied {
                ContractErrorCode::ReadOnly
            } else {
                ContractErrorCode::TransportError
            };
            ContractError::new(code, format!("failed to spawn driver {driver_id}: {err}"))
        })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            ContractError::new(
                ContractErrorCode::TransportError,
                format!("driver {driver_id} stdin unavailable"),
            )
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            ContractError::new(
                ContractErrorCode::TransportError,
                format!("driver {driver_id} stdout unavailable"),
            )
        })?;

        let (tx_write, mut rx_write) = mpsc::channel::<String>(WRITER_CHANNEL_CAPACITY);
        let pending: Arc<Mutex<PendingState>> = Arc::new(Mutex::new(PendingState::default()));
        let alive = Arc::new(AtomicBool::new(true));
        let child_arc = Arc::new(Mutex::new(Some(child)));

        // Single writer task with flush per NDJSON frame.
        let alive_w = Arc::clone(&alive);
        let pending_w = Arc::clone(&pending);
        tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(line) = rx_write.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err()
                    || stdin.write_all(b"\n").await.is_err()
                    || stdin.flush().await.is_err()
                {
                    alive_w.store(false, Ordering::Release);
                    fail_all_pending(
                        &pending_w,
                        ContractErrorCode::TransportError,
                        "driver stdin write failed",
                    )
                    .await;
                    break;
                }
            }
        });

        // Single bounded reader task parsing RpcResponse and RpcEvent frames.
        let driver_id_r = driver_id.to_owned();
        let alive_r = Arc::clone(&alive);
        let pending_r = Arc::clone(&pending);
        let notify_r = notify_tx;
        tokio::spawn(async move {
            let reason =
                run_stdout_reader(stdout, &driver_id_r, generation, &pending_r, &notify_r).await;
            alive_r.store(false, Ordering::Release);
            fail_all_pending(&pending_r, ContractErrorCode::TransportError, &reason).await;
            if notify_r
                .send(ProcessNotification::Exited {
                    driver_id: driver_id_r,
                    generation,
                    reason,
                })
                .await
                .is_err()
            {
                // Supervisor already shutting down.
            }
        });

        let proc = Arc::new(Self {
            driver_id: driver_id.to_owned(),
            generation,
            next_id: AtomicU64::new(1),
            alive,
            tx_write,
            pending,
            child: child_arc,
        });

        // Mandatory hello handshake before any probe or session call.
        match proc
            .call(&RpcCall::Hello(EmptyParams {}), HANDSHAKE_TIMEOUT)
            .await
        {
            Ok(RpcResult::Hello(hello)) => {
                validate_hello(driver_id, &hello)?;
                Ok(proc)
            }
            Ok(_) => {
                proc.kill_now().await;
                Err(ContractError::new(
                    ContractErrorCode::ProtocolError,
                    "unexpected hello response type",
                ))
            }
            Err(err) => {
                proc.kill_now().await;
                Err(err)
            }
        }
    }

    /// Driver identifier of this process.
    #[must_use]
    pub fn driver_id(&self) -> &str {
        &self.driver_id
    }

    /// Monotonic generation of this child process.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Return `true` while the stdio channel is still alive.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Send a `probe` request with candidates matched for this driver and validate every binding.
    ///
    /// # Errors
    ///
    /// Returns [`ContractError`] on RPC error, timeout, or invalid binding.
    pub async fn probe(
        &self,
        candidates: Vec<DiscoveredDevice>,
    ) -> Result<Vec<DeviceBinding>, ContractError> {
        let res = self
            .call(
                &RpcCall::Probe(ProbeParams { candidates }),
                HANDSHAKE_TIMEOUT,
            )
            .await?;
        let RpcResult::Probe(probe_res) = res else {
            return Err(ContractError::new(
                ContractErrorCode::ProtocolError,
                "unexpected probe response payload",
            ));
        };
        for binding in &probe_res.devices {
            if binding.descriptor.driver_id != self.driver_id {
                return Err(ContractError::new(
                    ContractErrorCode::ProtocolError,
                    format!(
                        "driver {} returned binding with mismatched driverId {:?}",
                        self.driver_id, binding.descriptor.driver_id
                    ),
                ));
            }
            if let Err(violations) = validate::validate_device_binding(binding) {
                return Err(ContractError::new(
                    ContractErrorCode::ProtocolError,
                    format!("invalid device binding: {}", violations.join("; ")),
                ));
            }
        }
        Ok(probe_res.devices)
    }

    /// Send one `DriverRpc v1` request and await the correlated response within `wait`.
    ///
    /// # Errors
    ///
    /// Returns [`ContractError`] on transport disconnect, timeout, queue saturation, or RPC error.
    pub async fn call(&self, call: &RpcCall, wait: Duration) -> Result<RpcResult, ContractError> {
        if !self.is_alive() {
            return Err(ContractError::new(
                ContractErrorCode::TransportError,
                format!("driver {} process is not running", self.driver_id),
            ));
        }
        let raw_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let Some(id) = NonZeroU64::new(raw_id) else {
            return Err(ContractError::new(
                ContractErrorCode::InternalError,
                "rpc request id counter wrapped",
            ));
        };

        let request = RpcRequest::from_call(id, call).map_err(|err| {
            ContractError::new(
                ContractErrorCode::InternalError,
                format!("failed encoding rpc request: {err}"),
            )
        })?;
        let encoded = serde_json::to_string(&request).map_err(|err| {
            ContractError::new(
                ContractErrorCode::InternalError,
                format!("failed serializing rpc request: {err}"),
            )
        })?;

        let (tx_reply, rx_reply) = oneshot::channel();
        {
            let mut guard = self.pending.lock().await;
            if guard.in_flight.len() >= WRITER_CHANNEL_CAPACITY {
                return Err(ContractError::new(
                    ContractErrorCode::Busy,
                    format!("driver {} in-flight queue is full", self.driver_id),
                ));
            }
            guard.in_flight.insert(
                id,
                PendingEntry {
                    method: call.method(),
                    reply: tx_reply,
                },
            );
        }

        if self.tx_write.try_send(encoded).is_err() {
            self.pending.lock().await.in_flight.remove(&id);
            return Err(ContractError::new(
                ContractErrorCode::Busy,
                format!("driver {} write queue is full or closed", self.driver_id),
            ));
        }

        match timeout(wait, rx_reply).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(ContractError::new(
                ContractErrorCode::TransportError,
                format!("driver {} closed before replying", self.driver_id),
            )),
            Err(_) => {
                let mut guard = self.pending.lock().await;
                if guard.in_flight.remove(&id).is_some() {
                    if guard.expired_ids.len() >= MAX_EXPIRED_IDS {
                        guard.expired_ids.pop_front();
                    }
                    guard.expired_ids.push_back(id);
                }
                Err(ContractError::new(
                    ContractErrorCode::Timeout,
                    format!("driver {} timed out on {:?}", self.driver_id, call.method()),
                ))
            }
        }
    }

    /// Request graceful `shutdown({})`, waiting up to [`SHUTDOWN_TIMEOUT`] before killing.
    pub async fn shutdown(&self) {
        if self.is_alive() {
            let _ = self
                .call(&RpcCall::Shutdown(EmptyParams {}), SHUTDOWN_TIMEOUT)
                .await;
        }
        self.alive.store(false, Ordering::Release);
        let mut child_guard = self.child.lock().await;
        if let Some(mut child) = child_guard.take()
            && timeout(Duration::from_secs(2), child.wait()).await.is_err()
        {
            if let Err(err) = child.kill().await {
                eprintln!(
                    "open-audioctld: failed killing driver {} during shutdown: {err}",
                    self.driver_id
                );
            }
            let _ = child.wait().await;
        }
    }

    /// Immediately terminate the child process (used on handshake failure or protocol fault).
    pub async fn kill_now(&self) {
        self.alive.store(false, Ordering::Release);
        let mut child_guard = self.child.lock().await;
        if let Some(mut child) = child_guard.take() {
            if let Err(err) = child.kill().await {
                eprintln!(
                    "open-audioctld: failed killing driver {}: {err}",
                    self.driver_id
                );
            }
            let _ = child.wait().await;
        }
    }
}

fn validate_hello(expected_driver_id: &str, hello: &HelloResult) -> Result<(), ContractError> {
    if hello.driver_id != expected_driver_id {
        return Err(ContractError::new(
            ContractErrorCode::ProtocolError,
            format!(
                "hello driverId {:?} does not match manifest {:?}",
                hello.driver_id, expected_driver_id
            ),
        ));
    }
    if hello.contract_version != SCHEMA_VERSION_V1 {
        return Err(ContractError::new(
            ContractErrorCode::ProtocolError,
            format!(
                "unsupported driver contractVersion {:?}, expected {SCHEMA_VERSION_V1:?}",
                hello.contract_version
            ),
        ));
    }
    if hello.rpc_version != RPC_VERSION_V1 {
        return Err(ContractError::new(
            ContractErrorCode::ProtocolError,
            format!(
                "unsupported driver rpcVersion {:?}, expected {RPC_VERSION_V1:?}",
                hello.rpc_version
            ),
        ));
    }
    Ok(())
}

async fn run_stdout_reader(
    stdout: tokio::process::ChildStdout,
    driver_id: &str,
    generation: u64,
    pending: &Mutex<PendingState>,
    notify_tx: &mpsc::Sender<ProcessNotification>,
) -> String {
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::with_capacity(4096);

    loop {
        buf.clear();
        match read_bounded_line(&mut reader, &mut buf, MAX_RPC_LINE_BYTES).await {
            Ok(0) => return format!("driver {driver_id} stdout reached EOF"),
            Ok(_) => {}
            Err(err) => return format!("driver {driver_id} stdout read error: {err}"),
        }

        while matches!(buf.last(), Some(b'\n' | b'\r')) {
            buf.pop();
        }
        if buf.is_empty() {
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            return format!("driver {driver_id} emitted non-UTF-8 frame");
        };

        let Ok(raw_val) = serde_json::from_str::<serde_json::Value>(line) else {
            return format!("driver {driver_id} emitted invalid JSON frame");
        };

        if raw_val.get("id").is_some() {
            let Ok(response) = serde_json::from_value::<RpcResponse>(raw_val) else {
                return format!("driver {driver_id} emitted malformed RpcResponse envelope");
            };
            let lookup = {
                let mut guard = pending.lock().await;
                if let Some(entry) = guard.in_flight.remove(&response.id) {
                    ResponseLookup::Pending(entry)
                } else if let Some(pos) = guard
                    .expired_ids
                    .iter()
                    .position(|&expired| expired == response.id)
                {
                    guard.expired_ids.remove(pos);
                    ResponseLookup::Expired
                } else {
                    ResponseLookup::Unexpected
                }
            };
            let entry = match lookup {
                ResponseLookup::Pending(entry) => entry,
                ResponseLookup::Expired => {
                    eprintln!(
                        "open-audioctld: ignoring late response from driver {driver_id} for timed-out id {}",
                        response.id
                    );
                    continue;
                }
                ResponseLookup::Unexpected => {
                    return format!(
                        "driver {driver_id} sent unexpected or duplicate response id {}",
                        response.id
                    );
                }
            };
            let response_id = response.id;
            let decoded = response.into_result_for(entry.method);
            if entry.reply.send(decoded).is_err() {
                eprintln!(
                    "open-audioctld: caller dropped before receiving reply for driver {driver_id} id {response_id}"
                );
            }
        } else if raw_val.get("event").is_some() {
            let Ok(event) = serde_json::from_value::<RpcEvent>(raw_val) else {
                return format!("driver {driver_id} emitted malformed RpcEvent frame");
            };
            if event.rpc_version() != RPC_VERSION_V1 {
                return format!(
                    "driver {driver_id} emitted event with unsupported rpcVersion {:?}",
                    event.rpc_version()
                );
            }
            if notify_tx
                .send(ProcessNotification::Event {
                    driver_id: driver_id.to_owned(),
                    generation,
                    event,
                })
                .await
                .is_err()
            {
                return format!("supervisor event channel closed for {driver_id}");
            }
        } else {
            return format!("driver {driver_id} emitted frame without id or event");
        }
    }
}

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0_usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        let newline_pos = available.iter().position(|&b| b == b'\n');
        let take = newline_pos.map_or(available.len(), |pos| pos + 1);
        if total.saturating_add(take) > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "RPC frame exceeds 4 MiB limit",
            ));
        }
        buf.extend_from_slice(&available[..take]);
        reader.consume(take);
        total += take;
        if newline_pos.is_some() {
            return Ok(total);
        }
    }
}

async fn fail_all_pending(pending: &Mutex<PendingState>, code: ContractErrorCode, message: &str) {
    let drained: Vec<PendingEntry> = {
        let mut guard = pending.lock().await;
        guard.expired_ids.clear();
        guard.in_flight.drain().map(|(_, v)| v).collect()
    };
    for entry in drained {
        if entry
            .reply
            .send(Err(ContractError::new(code, message.to_owned())))
            .is_err()
        {
            // Caller already timed out or dropped its receiver.
        }
    }
}

/// Owned path helper kept for re-export ergonomics.
pub type ExecPath = PathBuf;

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use open_audioctl_contract::DeviceLocaleParams;

    use super::*;

    const SLOW_THEN_FAST_DRIVER: &str = r#"#!/usr/bin/env python3
import json, sys, time

slow_done = False
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    req_id = req["id"]
    method = req["method"]
    if method == "hello":
        res = {"driverId": "slowdrv", "contractVersion": "1.0", "rpcVersion": "1.0"}
    elif method == "read_metrics":
        if not slow_done:
            slow_done = True
            time.sleep(0.18)
        res = {"metrics": []}
    elif method == "shutdown":
        sys.stdout.write(json.dumps({"rpcVersion": "1.0", "id": req_id, "result": {"bye": True}}) + "\n")
        sys.stdout.flush()
        break
    else:
        res = {}
    sys.stdout.write(json.dumps({"rpcVersion": "1.0", "id": req_id, "result": res}) + "\n")
    sys.stdout.flush()
"#;

    #[tokio::test]
    async fn late_response_after_timeout_does_not_kill_driver_process() {
        let dir = std::env::temp_dir().join(format!(
            "open-audioctl-late-reply-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let script = dir.join("slow_driver.py");
        fs::write(&script, SLOW_THEN_FAST_DRIVER).expect("write script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");

        let (tx, mut rx) = mpsc::channel(16);
        let proc = DriverProcess::spawn_and_hello("slowdrv", 1, &script, &[], None, None, tx)
            .await
            .expect("spawn and hello");

        let timed_out = proc
            .call(
                &RpcCall::ReadMetrics(DeviceLocaleParams {
                    device_id: "slowdrv:1".to_owned(),
                    locale: "en".to_owned(),
                }),
                Duration::from_millis(50),
            )
            .await
            .expect_err("first call should time out");
        assert_eq!(timed_out.code, ContractErrorCode::Timeout);

        // Wait for the late response to arrive and be cleanly discarded.
        tokio::time::sleep(Duration::from_millis(220)).await;
        assert!(
            proc.is_alive(),
            "driver process must stay alive after discarding late timed-out response"
        );
        assert!(
            rx.try_recv().is_err(),
            "no Exited notification should be emitted for late response"
        );

        // Subsequent call must succeed on the same process.
        let ok = proc
            .call(
                &RpcCall::ReadMetrics(DeviceLocaleParams {
                    device_id: "slowdrv:1".to_owned(),
                    locale: "en".to_owned(),
                }),
                Duration::from_secs(2),
            )
            .await
            .expect("subsequent call should succeed");
        assert!(matches!(ok, RpcResult::Metrics(_)));
        assert!(proc.is_alive());

        proc.shutdown().await;
        let _ = fs::remove_dir_all(&dir);
    }
}
