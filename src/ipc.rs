//! Named-pipe IPC between the `resonate` CLI and the background daemon.
//!
//! Replaces the upstream D-Bus service (`org.headbridge.Manager`). The wire
//! protocol is newline-delimited JSON over `\\.\pipe\resonate`:
//!
//! Request:  `{"id":1,"command":"anc","args":["anc"]}`
//! Response: `{"id":1,"ok":true,"message":"...","data":{...}}`
//!
//! Every method of the D-Bus interface maps 1:1 to a command name.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PIPE_NAME: &str = r"\\.\pipe\resonate";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    #[serde(default)]
    pub id: u64,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    #[serde(default)]
    pub id: u64,
    pub ok: bool,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub data: Option<Value>,
}

impl Response {
    pub fn ok(id: u64, message: impl Into<String>, data: Option<Value>) -> Self {
        Self { id, ok: true, message: message.into(), data }
    }

    pub fn err(id: u64, message: impl Into<String>) -> Self {
        Self { id, ok: false, message: message.into(), data: None }
    }
}

#[cfg(windows)]
mod windows_ipc {
    use super::*;
    use std::io;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};

    /// Sends one request to the daemon and waits for the response line.
    pub async fn request(req: &Request) -> io::Result<Response> {
        let mut line = serde_json::to_string(req).map_err(io::Error::other)?;
        line.push('\n');
        let result = tokio::time::timeout(Duration::from_secs(120), async {
            let mut client = ClientOptions::new().open(PIPE_NAME)?;
            client.write_all(line.as_bytes()).await?;
            client.flush().await?;
            let mut reader = BufReader::new(client);
            let mut resp_line = String::new();
            reader.read_line(&mut resp_line).await?;
            if resp_line.trim().is_empty() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "daemon closed the pipe"));
            }
            serde_json::from_str::<Response>(resp_line.trim())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        })
        .await;
        match result {
            Ok(r) => r,
            Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "daemon request timed out")),
        }
    }

    /// True when the daemon answers a `ping`.
    pub async fn daemon_alive() -> bool {
        let req = Request { id: 0, command: "ping".into(), args: Vec::new() };
        matches!(request(&req).await, Ok(r) if r.ok)
    }

    async fn serve_connection<S>(
        pipe: S,
        handler: std::sync::Arc<dyn Fn(Request) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> + Send + Sync>,
    ) -> io::Result<()>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let (read_half, mut write_half) = tokio::io::split(pipe);
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).await?;
            if n == 0 {
                return Ok(());
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let req_res: Result<Request, _> = serde_json::from_str(trimmed);
            let (req_id, mut resp) = match req_res {
                Ok(r) => (r.id, handler(r).await),
                Err(e) => (0, Response::err(0, format!("invalid request JSON: {e}"))),
            };
            resp.id = req_id;
            let mut out = serde_json::to_string(&resp).unwrap_or_else(|_| {
                "{\"id\":0,\"ok\":false,\"message\":\"serialization failure\"}".to_string()
            });
            out.push('\n');
            write_half.write_all(out.as_bytes()).await?;
            write_half.flush().await?;
        }
    }

    /// Runs the named-pipe server until `shutdown` resolves.
    pub async fn run_server<F, Fut>(
        handler: F,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> io::Result<()>
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Response> + Send + 'static,
    {
        let handler = std::sync::Arc::new(move |req: Request| {
            let fut = handler(req);
            Box::pin(fut) as std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>>
        });
        let mut first = true;
        loop {
            if *shutdown.borrow() {
                return Ok(());
            }
            let mut opts = ServerOptions::new();
            opts.first_pipe_instance(first);
            let server: NamedPipeServer = opts.create(PIPE_NAME)?;
            first = false;

            // Wait for a client or shutdown; on shutdown drop the instance and exit.
            let connected = tokio::select! {
                res = server.connect() => res.map(|_| server),
                _ = shutdown.changed() => {
                    if *shutdown.borrow() { return Ok(()); }
                    continue;
                }
            };
            match connected {
                Ok(pipe) => {
                    let handler = handler.clone();
                    tokio::spawn(async move {
                        if let Err(e) = serve_connection(pipe, handler).await {
                            eprintln!("[ipc] connection error: {e}");
                        }
                    });
                }
                Err(e) => {
                    eprintln!("[ipc] accept error: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    /// Blocks until the pipe is free, then starts a permanent server instance.
    /// Used by `daemon start` to detect an already running daemon.
    pub fn pipe_exists() -> bool {
        ClientOptions::new().open(PIPE_NAME).is_ok()
    }
}

#[cfg(windows)]
pub use windows_ipc::{daemon_alive, pipe_exists, request, run_server};

#[cfg(not(windows))]
mod stub {
    use super::*;
    use std::io;

    pub async fn request(_req: &Request) -> io::Result<Response> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "named-pipe IPC is Windows-only"))
    }
    pub async fn daemon_alive() -> bool { false }
    pub fn pipe_exists() -> bool { false }
    pub async fn run_server<F, Fut>(
        _handler: F,
        _shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> io::Result<()>
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Response> + Send + 'static,
    {
        Ok(())
    }
}

#[cfg(not(windows))]
pub use stub::{daemon_alive, pipe_exists, request, run_server};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trip_json() {
        let req = Request { id: 7, command: "anc".into(), args: vec!["anc".into()] };
        let line = serde_json::to_string(&req).unwrap();
        assert_eq!(line, r#"{"id":7,"command":"anc","args":["anc"]}"#);
        let back: Request = serde_json::from_str(&line).unwrap();
        assert_eq!(back.command, "anc");
        let resp = Response::ok(7, "done", Some(serde_json::json!({"a": 1})));
        let s = serde_json::to_string(&resp).unwrap();
        let back: Response = serde_json::from_str(&s).unwrap();
        assert!(back.ok);
        assert_eq!(back.data.unwrap()["a"], 1);
    }
}
