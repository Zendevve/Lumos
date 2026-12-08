//! Async Windows Named Pipe JSON-RPC 2.0 server and client (`\\.\pipe\lumos-ipc-v1`).

use std::time::Duration;

use lumos_core::ipc::{
    DaemonEvent, JsonRpcRequest, JsonRpcResponse, LumosCommand, RPC_PARSE_ERROR, RpcError, RpcId,
};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::Win32Error;

const MAX_IPC_LINE_BYTES: usize = 1024 * 1024;
const PIPE_BUSY_ERR_CODE: i32 = 231;

/// Incoming decoded JSON-RPC command forwarded from a pipe client to the daemon coordinator.
#[derive(Debug)]
pub struct IncomingRpc {
    pub command: LumosCommand,
    pub reply: oneshot::Sender<Result<Value, RpcError>>,
}

/// Message received by an async [`PipeClient`] after subscribing to daemon events.
#[derive(Debug, Clone, PartialEq)]
pub enum PipeMessage {
    Response(JsonRpcResponse),
    Event(DaemonEvent),
}

/// Outcome of streaming daemon events via [`stream_events_sync`].
#[derive(Debug, Clone, PartialEq)]
pub enum EventStreamOutcome {
    /// Stopped via [`PipeStopHandle::stop`] or callback returning `Ok(false)`.
    Stopped,
    /// Daemon closed the Named Pipe cleanly (`EOF` or `BrokenPipe`).
    Disconnected,
    /// Daemon rejected `subscribe_events` with a JSON-RPC error.
    SubscribeRejected(RpcError),
}

/// Thread-safe handle used to cancel an active [`stream_events_sync`] loop (for example from `Ctrl+C`).
#[derive(Debug, Clone)]
pub struct PipeStopHandle {
    tx: watch::Sender<bool>,
}

impl PipeStopHandle {
    /// Signals the paired [`PipeStopSignal`] to exit promptly.
    pub fn stop(&self) {
        let _ = self.tx.send(true);
    }
}

/// Receiver paired with [`PipeStopHandle`] for [`stream_events_sync`].
#[derive(Debug)]
pub struct PipeStopSignal {
    rx: watch::Receiver<bool>,
}

/// Creates a paired stop handle and signal for [`stream_events_sync`].
#[must_use]
pub fn event_stream_stop_pair() -> (PipeStopHandle, PipeStopSignal) {
    let (tx, rx) = watch::channel(false);
    (PipeStopHandle { tx }, PipeStopSignal { rx })
}

#[cfg(windows)]
pub use win::{PipeClient, PipeServer, SyncPipeClient, send_command_sync, stream_events_sync};

#[cfg(not(windows))]
pub struct SyncPipeClient;

#[cfg(not(windows))]
impl SyncPipeClient {
    pub fn connect(_pipe_name: &str, _timeout: Duration) -> Result<Self, Win32Error> {
        Err(Win32Error::Ipc(
            "Windows Named Pipes are only supported on Windows".to_string(),
        ))
    }

    pub fn call(&mut self, _cmd: LumosCommand) -> Result<JsonRpcResponse, Win32Error> {
        Err(Win32Error::Ipc(
            "Windows Named Pipes are only supported on Windows".to_string(),
        ))
    }
}

#[cfg(not(windows))]
pub fn stream_events_sync<F>(
    _pipe_name: &str,
    _connect_timeout: Duration,
    _stop: PipeStopSignal,
    _on_event: F,
) -> Result<EventStreamOutcome, Win32Error>
where
    F: FnMut(DaemonEvent) -> Result<bool, Win32Error>,
{
    Err(Win32Error::Ipc(
        "Windows Named Pipes are only supported on Windows".to_string(),
    ))
}

#[cfg(not(windows))]
pub struct PipeServer;

#[cfg(not(windows))]
impl PipeServer {
    pub fn bind(_pipe_name: impl Into<String>) -> Result<Self, Win32Error> {
        Err(Win32Error::Ipc(
            "Windows Named Pipes are only supported on Windows".to_string(),
        ))
    }

    pub async fn run(
        self,
        _rpc_tx: mpsc::Sender<IncomingRpc>,
        _events_tx: broadcast::Sender<DaemonEvent>,
        _shutdown_rx: watch::Receiver<bool>,
    ) -> Result<(), Win32Error> {
        Err(Win32Error::Ipc(
            "Windows Named Pipes are only supported on Windows".to_string(),
        ))
    }
}

#[cfg(not(windows))]
pub struct PipeClient;

#[cfg(not(windows))]
impl PipeClient {
    pub async fn connect(_pipe_name: &str) -> Result<Self, Win32Error> {
        Err(Win32Error::Ipc(
            "Windows Named Pipes are only supported on Windows".to_string(),
        ))
    }

    pub async fn call(&mut self, _cmd: LumosCommand) -> Result<JsonRpcResponse, Win32Error> {
        Err(Win32Error::Ipc(
            "Windows Named Pipes are only supported on Windows".to_string(),
        ))
    }

    pub async fn read_message(&mut self) -> Result<Option<PipeMessage>, Win32Error> {
        Err(Win32Error::Ipc(
            "Windows Named Pipes are only supported on Windows".to_string(),
        ))
    }
}

#[cfg(not(windows))]
pub fn send_command_sync(
    _pipe_name: &str,
    _cmd: LumosCommand,
    _timeout: Duration,
) -> Result<JsonRpcResponse, Win32Error> {
    Err(Win32Error::Ipc(
        "Windows Named Pipes are only supported on Windows".to_string(),
    ))
}

#[cfg(windows)]
mod win {
    use std::io;

    use tokio::io::{
        AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, WriteHalf,
    };
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use tokio::task::JoinSet;
    use tokio::time::Instant;
    use tracing::{debug, warn};

    use super::*;

    /// Bound Windows Named Pipe JSON-RPC 2.0 server ready to accept clients.
    pub struct PipeServer {
        pipe_name: String,
        first_instance: NamedPipeServer,
    }

    impl PipeServer {
        /// Creates the first named pipe instance (`first_pipe_instance(true)`).
        /// Must be called from inside a Tokio runtime with I/O enabled.
        pub fn bind(pipe_name: impl Into<String>) -> Result<Self, Win32Error> {
            let pipe_name = pipe_name.into();
            let first_instance = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&pipe_name)
                .map_err(|e| {
                    Win32Error::Ipc(format!("failed to bind named pipe '{pipe_name}': {e}"))
                })?;

            Ok(Self {
                pipe_name,
                first_instance,
            })
        }

        /// Runs the async accept loop until `shutdown_rx` becomes `true`.
        pub async fn run(
            self,
            rpc_tx: mpsc::Sender<IncomingRpc>,
            events_tx: broadcast::Sender<DaemonEvent>,
            mut shutdown_rx: watch::Receiver<bool>,
        ) -> Result<(), Win32Error> {
            let mut server = self.first_instance;
            let pipe_name = self.pipe_name;
            let mut clients: JoinSet<()> = JoinSet::new();

            loop {
                while clients.try_join_next().is_some() {}

                if *shutdown_rx.borrow() {
                    break;
                }

                let connect_res = tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                    res = server.connect() => res,
                };

                if let Err(err) = connect_res {
                    warn!(pipe = %pipe_name, error = %err, "Named pipe connect() failed; resetting listener instance");
                    if server.disconnect().is_err() {
                        match ServerOptions::new().create(&pipe_name) {
                            Ok(next) => server = next,
                            Err(recreate_err) => {
                                return Err(Win32Error::Ipc(format!(
                                    "failed to recover pipe instance '{pipe_name}': {recreate_err}"
                                )));
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }

                let connected = server;
                // Immediately create the replacement listening instance before spawning
                // the client task so concurrent callers never observe `ERROR_FILE_NOT_FOUND`.
                server = match ServerOptions::new().create(&pipe_name) {
                    Ok(next) => next,
                    Err(err) => {
                        warn!(pipe = %pipe_name, error = %err, "Failed to create next pipe instance");
                        return Err(Win32Error::Ipc(format!(
                            "failed to recreate pipe instance '{pipe_name}': {err}"
                        )));
                    }
                };

                let client_rpc_tx = rpc_tx.clone();
                let client_events_tx = events_tx.clone();
                let client_shutdown_rx = shutdown_rx.clone();
                clients.spawn(async move {
                    handle_client(
                        connected,
                        client_rpc_tx,
                        client_events_tx,
                        client_shutdown_rx,
                    )
                    .await;
                });
            }

            // Allow in-flight client handlers (e.g. flushing a `Shutdown` reply) to exit cleanly.
            let _ = tokio::time::timeout(Duration::from_millis(500), async {
                while clients.join_next().await.is_some() {}
            })
            .await;
            clients.abort_all();

            debug!(pipe = %pipe_name, "Named pipe IPC server stopped accepting connections");
            Ok(())
        }
    }

    async fn handle_client(
        pipe: NamedPipeServer,
        rpc_tx: mpsc::Sender<IncomingRpc>,
        events_tx: broadcast::Sender<DaemonEvent>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let (read_half, mut write_half) = tokio::io::split(pipe);
        let mut reader = BufReader::new(read_half);
        let mut events_rx: Option<broadcast::Receiver<DaemonEvent>> = None;
        let mut line = String::new();

        loop {
            line.clear();

            if let Some(rx) = events_rx.as_mut() {
                tokio::select! {
                    read_res = read_bounded_line(&mut reader, &mut line) => {
                        match read_res {
                            Ok(0) => break,
                            Ok(_) => {
                                if handle_request_line(
                                    &line,
                                    &rpc_tx,
                                    &events_tx,
                                    &mut events_rx,
                                    &mut write_half,
                                )
                                .await
                                {
                                    break;
                                }
                            }
                            Err(err) => {
                                debug!(error = %err, "Pipe client read closed");
                                break;
                            }
                        }
                    }
                    evt_res = rx.recv() => {
                        match evt_res {
                            Ok(evt) => {
                                if write_json_line(&mut write_half, &evt).await.is_err() {
                                    break;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                                debug!(skipped, "Subscribed pipe client lagged; dropping stale events");
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            } else {
                tokio::select! {
                    read_res = read_bounded_line(&mut reader, &mut line) => {
                        match read_res {
                            Ok(0) => break,
                            Ok(_) => {
                                if handle_request_line(
                                    &line,
                                    &rpc_tx,
                                    &events_tx,
                                    &mut events_rx,
                                    &mut write_half,
                                )
                                .await
                                {
                                    break;
                                }
                            }
                            Err(err) => {
                                debug!(error = %err, "Pipe client read closed");
                                break;
                            }
                        }
                    }
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        }
    }

    /// Processes a single incoming request line. Returns `true` if connection should close.
    async fn handle_request_line(
        raw_line: &str,
        rpc_tx: &mpsc::Sender<IncomingRpc>,
        events_tx: &broadcast::Sender<DaemonEvent>,
        events_rx: &mut Option<broadcast::Receiver<DaemonEvent>>,
        write_half: &mut WriteHalf<NamedPipeServer>,
    ) -> bool {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            return false;
        }

        let val: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let resp = JsonRpcResponse::failure(
                    None,
                    RPC_PARSE_ERROR,
                    format!("malformed JSON-RPC request: {err}"),
                );
                return write_json_line(write_half, &resp).await.is_err();
            }
        };

        let req: JsonRpcRequest = match serde_json::from_value(val) {
            Ok(r) => r,
            Err(err) => {
                let resp = JsonRpcResponse::failure(
                    None,
                    lumos_core::ipc::RPC_INVALID_REQUEST,
                    format!("invalid JSON-RPC request object: {err}"),
                );
                return write_json_line(write_half, &resp).await.is_err();
            }
        };

        let id = req.id.clone();
        let command = match LumosCommand::from_request(&req) {
            Ok(cmd) => cmd,
            Err(rpc_err) => {
                let resp = JsonRpcResponse::failure(id, rpc_err.code, rpc_err.message);
                return write_json_line(write_half, &resp).await.is_err();
            }
        };

        if matches!(command, LumosCommand::SubscribeEvents) {
            if events_rx.is_none() {
                *events_rx = Some(events_tx.subscribe());
            }
            let resp = JsonRpcResponse::success(id, serde_json::json!({ "subscribed": true }));
            return write_json_line(write_half, &resp).await.is_err();
        }

        let is_shutdown = matches!(command, LumosCommand::Shutdown);
        let (reply_tx, reply_rx) = oneshot::channel();
        if rpc_tx
            .send(IncomingRpc {
                command,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            let resp = JsonRpcResponse::failure(
                id,
                lumos_core::ipc::RPC_INTERNAL_ERROR,
                "daemon coordinator is shutting down",
            );
            let _ = write_json_line(write_half, &resp).await;
            return true;
        }

        let resp = match reply_rx.await {
            Ok(Ok(val)) => JsonRpcResponse::success(id, val),
            Ok(Err(err)) => JsonRpcResponse::failure(id, err.code, err.message),
            Err(_) => JsonRpcResponse::failure(
                id,
                lumos_core::ipc::RPC_INTERNAL_ERROR,
                "daemon dropped RPC reply channel",
            ),
        };

        if write_json_line(write_half, &resp).await.is_err() {
            return true;
        }
        is_shutdown
    }

    fn is_pipe_disconnect(err: &io::Error) -> bool {
        const ERROR_BROKEN_PIPE: i32 = 109;
        const ERROR_PIPE_NOT_CONNECTED: i32 = 233;
        err.kind() == io::ErrorKind::BrokenPipe
            || matches!(
                err.raw_os_error(),
                Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)
            )
    }

    async fn read_bounded_line<R: AsyncBufRead + Unpin>(
        reader: &mut R,
        out: &mut String,
    ) -> io::Result<usize> {
        let mut raw = Vec::new();
        let mut limited = reader.take((MAX_IPC_LINE_BYTES + 1) as u64);
        let n = match limited.read_until(b'\n', &mut raw).await {
            Ok(n) => n,
            Err(err) if raw.is_empty() && is_pipe_disconnect(&err) => return Ok(0),
            Err(err) => return Err(err),
        };
        if n == 0 {
            return Ok(0);
        }
        if raw.len() > MAX_IPC_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "IPC line exceeded maximum 1 MiB limit",
            ));
        }
        let s = String::from_utf8(raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        *out = s;
        Ok(n)
    }

    async fn write_json_line<W: tokio::io::AsyncWrite + Unpin, T: serde::Serialize>(
        writer: &mut W,
        payload: &T,
    ) -> io::Result<()> {
        let mut line = serde_json::to_string(payload)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        line.push('\n');
        writer.write_all(line.as_bytes()).await?;
        writer.flush().await?;
        Ok(())
    }

    /// Async Windows Named Pipe JSON-RPC 2.0 client.
    pub struct PipeClient {
        reader: BufReader<tokio::io::ReadHalf<NamedPipeClient>>,
        writer: WriteHalf<NamedPipeClient>,
        next_id: i64,
    }

    impl PipeClient {
        /// Connects to `pipe_name`, retrying briefly on `ERROR_PIPE_BUSY`.
        pub async fn connect(pipe_name: &str) -> Result<Self, Win32Error> {
            let deadline = Instant::now() + Duration::from_millis(1500);
            loop {
                match ClientOptions::new().open(pipe_name) {
                    Ok(client) => {
                        let (r, w) = tokio::io::split(client);
                        return Ok(Self {
                            reader: BufReader::new(r),
                            writer: w,
                            next_id: 1,
                        });
                    }
                    Err(err) if err.raw_os_error() == Some(PIPE_BUSY_ERR_CODE) => {
                        if Instant::now() >= deadline {
                            return Err(Win32Error::Timeout(format!(
                                "timed out waiting for busy named pipe '{pipe_name}'"
                            )));
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Err(err) => {
                        return Err(Win32Error::Ipc(format!(
                            "failed to connect to named pipe '{pipe_name}': {err}"
                        )));
                    }
                }
            }
        }

        /// Sends a typed [`LumosCommand`] and awaits its JSON-RPC 2.0 response.
        pub async fn call(&mut self, cmd: LumosCommand) -> Result<JsonRpcResponse, Win32Error> {
            let id = self.next_id;
            self.next_id = self.next_id.saturating_add(1);

            let req = cmd
                .into_request(Some(RpcId::Number(id)))
                .map_err(|e| Win32Error::Ipc(format!("failed to encode RPC request: {e}")))?;

            write_json_line(&mut self.writer, &req)
                .await
                .map_err(|e| Win32Error::Ipc(format!("failed to write to pipe: {e}")))?;

            loop {
                match self.read_message().await? {
                    Some(PipeMessage::Response(resp)) => return Ok(resp),
                    Some(PipeMessage::Event(_)) => continue,
                    None => {
                        return Err(Win32Error::Ipc(
                            "daemon closed named pipe before responding".to_string(),
                        ));
                    }
                }
            }
        }

        /// Reads the next newline-delimited JSON-RPC response or [`DaemonEvent`].
        pub async fn read_message(&mut self) -> Result<Option<PipeMessage>, Win32Error> {
            let mut line = String::new();
            loop {
                line.clear();
                let n = read_bounded_line(&mut self.reader, &mut line)
                    .await
                    .map_err(|e| Win32Error::Ipc(format!("failed reading from pipe: {e}")))?;
                if n == 0 {
                    return Ok(None);
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                let val: Value = serde_json::from_str(trimmed)
                    .map_err(|e| Win32Error::Ipc(format!("invalid JSON from pipe: {e}")))?;

                if val.get("jsonrpc").is_some() {
                    let resp: JsonRpcResponse = serde_json::from_value(val).map_err(|e| {
                        Win32Error::Ipc(format!("invalid JSON-RPC response from pipe: {e}"))
                    })?;
                    return Ok(Some(PipeMessage::Response(resp)));
                }
                let evt: DaemonEvent = serde_json::from_value(val)
                    .map_err(|e| Win32Error::Ipc(format!("invalid daemon event from pipe: {e}")))?;
                return Ok(Some(PipeMessage::Event(evt)));
            }
        }
    }

    /// Synchronous Named Pipe JSON-RPC 2.0 session reusing a single connection and
    /// minimal `current_thread` Tokio runtime across one or more sequential RPCs.
    pub struct SyncPipeClient {
        rt: tokio::runtime::Runtime,
        client: PipeClient,
        timeout: Duration,
    }

    impl SyncPipeClient {
        /// Connects to `pipe_name` within `timeout`.
        pub fn connect(pipe_name: &str, timeout: Duration) -> Result<Self, Win32Error> {
            let rt = build_ipc_runtime()?;
            let client = rt.block_on(async {
                tokio::time::timeout(timeout, PipeClient::connect(pipe_name))
                    .await
                    .map_err(|_| timeout_err(pipe_name, timeout))?
            })?;
            Ok(Self {
                rt,
                client,
                timeout,
            })
        }

        /// Executes a single RPC command over the connected session within the configured timeout.
        pub fn call(&mut self, cmd: LumosCommand) -> Result<JsonRpcResponse, Win32Error> {
            let timeout = self.timeout;
            self.rt.block_on(async {
                tokio::time::timeout(timeout, self.client.call(cmd))
                    .await
                    .map_err(|_| {
                        Win32Error::Timeout(format!(
                            "IPC request timed out after {} ms",
                            timeout.as_millis()
                        ))
                    })?
            })
        }
    }

    /// Sends a single JSON-RPC command synchronously using a minimal `current_thread` Tokio runtime
    /// (designed for sub-5 ms `lumos cli` invocations).
    pub fn send_command_sync(
        pipe_name: &str,
        cmd: LumosCommand,
        timeout: Duration,
    ) -> Result<JsonRpcResponse, Win32Error> {
        let mut session = SyncPipeClient::connect(pipe_name, timeout)?;
        session.call(cmd)
    }

    /// Subscribes to `subscribe_events` and delivers live [`DaemonEvent`]s until `stop` triggers,
    /// `on_event` returns `Ok(false)`, or the daemon pipe disconnects cleanly.
    pub fn stream_events_sync<F>(
        pipe_name: &str,
        connect_timeout: Duration,
        mut stop: PipeStopSignal,
        mut on_event: F,
    ) -> Result<EventStreamOutcome, Win32Error>
    where
        F: FnMut(DaemonEvent) -> Result<bool, Win32Error>,
    {
        let rt = build_ipc_runtime()?;
        rt.block_on(async move {
            if *stop.rx.borrow() {
                return Ok(EventStreamOutcome::Stopped);
            }

            let mut client = tokio::select! {
                biased;
                _ = wait_stop(&mut stop.rx) => return Ok(EventStreamOutcome::Stopped),
                res = tokio::time::timeout(connect_timeout, PipeClient::connect(pipe_name)) => {
                    res.map_err(|_| timeout_err(pipe_name, connect_timeout))??
                }
            };

            let sub_resp = tokio::select! {
                biased;
                _ = wait_stop(&mut stop.rx) => return Ok(EventStreamOutcome::Stopped),
                res = tokio::time::timeout(connect_timeout, client.call(LumosCommand::SubscribeEvents)) => {
                    res.map_err(|_| timeout_err(pipe_name, connect_timeout))??
                }
            };

            if let Some(err) = sub_resp.error {
                return Ok(EventStreamOutcome::SubscribeRejected(err));
            }

            loop {
                if *stop.rx.borrow() {
                    return Ok(EventStreamOutcome::Stopped);
                }
                tokio::select! {
                    biased;
                    _ = wait_stop(&mut stop.rx) => return Ok(EventStreamOutcome::Stopped),
                    msg = client.read_message() => {
                        match msg? {
                            Some(PipeMessage::Event(evt)) => {
                                if !on_event(evt)? {
                                    return Ok(EventStreamOutcome::Stopped);
                                }
                            }
                            Some(PipeMessage::Response(_)) => {}
                            None => return Ok(EventStreamOutcome::Disconnected),
                        }
                    }
                }
            }
        })
    }

    fn build_ipc_runtime() -> Result<tokio::runtime::Runtime, Win32Error> {
        tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .map_err(|e| Win32Error::Ipc(format!("failed to create Tokio IPC runtime: {e}")))
    }

    fn timeout_err(pipe_name: &str, timeout: Duration) -> Win32Error {
        Win32Error::Timeout(format!(
            "IPC call to '{pipe_name}' timed out after {} ms",
            timeout.as_millis()
        ))
    }

    async fn wait_stop(stop_rx: &mut watch::Receiver<bool>) {
        while !*stop_rx.borrow() {
            if stop_rx.changed().await.is_err() {
                break;
            }
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_PIPE_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_pipe_name(tag: &str) -> String {
        let seq = TEST_PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
        format!(
            r"\\.\pipe\lumos_pipe_test_{tag}_{}_{}",
            std::process::id(),
            seq
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pipe_server_handles_rpc_malformed_json_and_event_broadcasts() {
        let pipe_name = unique_pipe_name("rpc_events");
        let server = PipeServer::bind(&pipe_name).expect("bind pipe server");

        let (rpc_tx, mut rpc_rx) = mpsc::channel::<IncomingRpc>(16);
        let (events_tx, _) = broadcast::channel::<DaemonEvent>(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let srv_events = events_tx.clone();
        let srv_handle = tokio::spawn(async move {
            server.run(rpc_tx, srv_events, shutdown_rx).await.unwrap();
        });

        let coord_handle = tokio::spawn(async move {
            while let Some(req) = rpc_rx.recv().await {
                match req.command {
                    LumosCommand::GetStatus => {
                        let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                    }
                    LumosCommand::Shutdown => {
                        let _ = req
                            .reply
                            .send(Ok(serde_json::json!({ "shutting_down": true })));
                        break;
                    }
                    other => {
                        let _ = req.reply.send(Ok(serde_json::json!({
                            "echo": format!("{other:?}")
                        })));
                    }
                }
            }
        });

        let mut client = PipeClient::connect(&pipe_name).await.expect("connect");
        let resp = client
            .call(LumosCommand::GetStatus)
            .await
            .expect("get_status");
        assert_eq!(resp.result, Some(serde_json::json!({ "ok": true })));

        // Subscribe on a second concurrent client and verify broadcast delivery
        let mut sub_client = PipeClient::connect(&pipe_name)
            .await
            .expect("connect subscriber");
        let sub_resp = sub_client
            .call(LumosCommand::SubscribeEvents)
            .await
            .expect("subscribe");
        assert_eq!(
            sub_resp.result,
            Some(serde_json::json!({ "subscribed": true }))
        );

        let evt = DaemonEvent::HdrModeChanged {
            monitor_id: "TEST_MON".to_string(),
            hdr_active: true,
            acm_active: false,
        };
        events_tx.send(evt.clone()).unwrap();

        let msg = tokio::time::timeout(Duration::from_secs(2), sub_client.read_message())
            .await
            .expect("event timeout")
            .expect("read event")
            .expect("event payload");
        assert_eq!(msg, PipeMessage::Event(evt));

        // Send malformed JSON, bad jsonrpc version, and unknown method on raw pipe client
        {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            use tokio::net::windows::named_pipe::ClientOptions;

            let raw = ClientOptions::new()
                .open(&pipe_name)
                .expect("open raw client");
            let (r, mut w) = tokio::io::split(raw);
            let mut reader = BufReader::new(r);

            w.write_all(b"{not-valid-json\n").await.unwrap();
            w.flush().await.unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let parse_err: JsonRpcResponse = serde_json::from_str(&line).unwrap();
            assert_eq!(parse_err.error.unwrap().code, RPC_PARSE_ERROR);

            // Valid JSON that is not a JSON-RPC request object must return -32600 Invalid Request
            w.write_all(b"{}\n").await.unwrap();
            w.flush().await.unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let invalid_obj_err: JsonRpcResponse = serde_json::from_str(&line).unwrap();
            assert_eq!(
                invalid_obj_err.error.unwrap().code,
                lumos_core::ipc::RPC_INVALID_REQUEST
            );

            w.write_all(b"{\"jsonrpc\":\"1.0\",\"id\":7,\"method\":\"get_status\"}\n")
                .await
                .unwrap();
            w.flush().await.unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let ver_err: JsonRpcResponse = serde_json::from_str(&line).unwrap();
            assert_eq!(
                ver_err.error.unwrap().code,
                lumos_core::ipc::RPC_INVALID_REQUEST
            );

            w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"does_not_exist\"}\n")
                .await
                .unwrap();
            w.flush().await.unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let method_err: JsonRpcResponse = serde_json::from_str(&line).unwrap();
            assert_eq!(
                method_err.error.unwrap().code,
                lumos_core::ipc::RPC_METHOD_NOT_FOUND
            );
        }

        // Send shutdown and verify clean response
        let shut_resp = client.call(LumosCommand::Shutdown).await.expect("shutdown");
        assert_eq!(
            shut_resp.result,
            Some(serde_json::json!({ "shutting_down": true }))
        );

        let _ = shutdown_tx.send(true);
        drop(events_tx);
        coord_handle.await.unwrap();
        srv_handle.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pipe_server_recovers_from_immediate_disconnect_and_oversized_payload() {
        let pipe_name = unique_pipe_name("recover");
        let server = PipeServer::bind(&pipe_name).expect("bind pipe server");

        let (rpc_tx, mut rpc_rx) = mpsc::channel::<IncomingRpc>(16);
        let (events_tx, _) = broadcast::channel::<DaemonEvent>(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let srv_handle = tokio::spawn(async move {
            server.run(rpc_tx, events_tx, shutdown_rx).await.unwrap();
        });
        let coord_handle = tokio::spawn(async move {
            while let Some(req) = rpc_rx.recv().await {
                let is_shut = matches!(req.command, LumosCommand::Shutdown);
                let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                if is_shut {
                    break;
                }
            }
        });

        // Open and immediately drop before server polls accept, exercising ERROR_NO_DATA recovery
        {
            use tokio::net::windows::named_pipe::ClientOptions;
            let raw = ClientOptions::new().open(&pipe_name).expect("open raw");
            drop(raw);
        }

        // Send an oversized > 1 MiB payload without newline (retrying briefly if server hasn't
        // finished recreating its listener after the immediate disconnect above)
        {
            use tokio::io::AsyncWriteExt;
            use tokio::net::windows::named_pipe::ClientOptions;
            let mut raw = loop {
                match ClientOptions::new().open(&pipe_name) {
                    Ok(c) => break c,
                    Err(e) if e.raw_os_error() == Some(PIPE_BUSY_ERR_CODE) => {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Err(e) => panic!("open oversized failed: {e}"),
                }
            };
            let junk = vec![b'a'; MAX_IPC_LINE_BYTES + 64];
            let _ = raw.write_all(&junk).await;
            drop(raw);
        }

        // Subsequent normal client must still succeed cleanly
        let mut client = PipeClient::connect(&pipe_name)
            .await
            .expect("connect after churn");
        let resp = client.call(LumosCommand::GetStatus).await.expect("status");
        assert_eq!(resp.result, Some(serde_json::json!({ "ok": true })));

        let shut = client.call(LumosCommand::Shutdown).await.expect("shutdown");
        assert_eq!(shut.result, Some(serde_json::json!({ "ok": true })));

        let _ = shutdown_tx.send(true);
        coord_handle.await.unwrap();
        srv_handle.await.unwrap();
    }

    #[test]
    fn sync_pipe_client_and_event_stream_handle_events_stop_and_disconnect() {
        let pipe_name = unique_pipe_name("stream_sync");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let (events_tx, _) = broadcast::channel::<DaemonEvent>(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (rpc_tx, mut rpc_rx) = mpsc::channel::<IncomingRpc>(16);

        let server = rt.block_on(async { PipeServer::bind(&pipe_name).expect("bind pipe") });
        let srv_events = events_tx.clone();
        let server_thread = std::thread::spawn(move || {
            rt.block_on(async move {
                let coord = tokio::spawn(async move {
                    while let Some(req) = rpc_rx.recv().await {
                        match req.command {
                            LumosCommand::GetStatus => {
                                let _ = req.reply.send(Ok(serde_json::json!({ "step": 1 })));
                            }
                            LumosCommand::GetConfig => {
                                let _ = req.reply.send(Ok(serde_json::json!({ "step": 2 })));
                            }
                            _ => {
                                let _ = req.reply.send(Ok(serde_json::json!({ "ok": true })));
                            }
                        }
                    }
                });
                server.run(rpc_tx, srv_events, shutdown_rx).await.unwrap();
                drop(coord);
            });
        });

        // 1. SyncPipeClient reuses one connection across multiple RPC calls.
        let mut sync_client =
            SyncPipeClient::connect(&pipe_name, Duration::from_secs(2)).expect("sync connect");
        assert_eq!(
            sync_client.call(LumosCommand::GetStatus).unwrap().result,
            Some(serde_json::json!({ "step": 1 }))
        );
        assert_eq!(
            sync_client.call(LumosCommand::GetConfig).unwrap().result,
            Some(serde_json::json!({ "step": 2 }))
        );
        drop(sync_client);

        // 2. stream_events_sync delivers live events and stops promptly on PipeStopHandle::stop().
        let (stop_tx, stop_rx) = event_stream_stop_pair();
        let stop_trigger = stop_tx.clone();
        let events_sender = events_tx.clone();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_cb = std::sync::Arc::clone(&seen);

        let emitter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            let _ = events_sender.send(DaemonEvent::HdrModeChanged {
                monitor_id: "MON_STREAM".to_string(),
                hdr_active: true,
                acm_active: true,
            });
            std::thread::sleep(Duration::from_millis(80));
            stop_trigger.stop();
        });

        let outcome = stream_events_sync(&pipe_name, Duration::from_secs(2), stop_rx, move |evt| {
            seen_cb.lock().unwrap().push(evt);
            Ok(true)
        })
        .expect("stream_events_sync should stop cleanly");
        assert_eq!(outcome, EventStreamOutcome::Stopped);
        emitter.join().unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1);

        // 3. stream_events_sync exits cleanly with Disconnected when server shuts down.
        let (_stop_tx2, stop_rx2) = event_stream_stop_pair();
        let shutdown_trigger = shutdown_tx.clone();
        let events_sender2 = events_tx.clone();
        let disconnect_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            let _ = events_sender2.send(DaemonEvent::TopologyChanged { monitors: vec![] });
            std::thread::sleep(Duration::from_millis(80));
            let _ = shutdown_trigger.send(true);
        });

        let mut seen2 = Vec::new();
        let outcome2 = stream_events_sync(&pipe_name, Duration::from_secs(2), stop_rx2, |evt| {
            seen2.push(evt);
            Ok(true)
        })
        .expect("stream_events_sync should exit cleanly on disconnect");
        assert_eq!(outcome2, EventStreamOutcome::Disconnected);
        assert_eq!(seen2.len(), 1);

        disconnect_thread.join().unwrap();
        drop(events_tx);
        server_thread.join().unwrap();
    }
}
