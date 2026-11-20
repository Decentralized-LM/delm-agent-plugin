//! Native Claude plugin transport. The plugin observes native identities; the
//! MCP sidecar executes board calls only after Claude's own tool permission path.
mod controller;
mod view;

use crate::evidence::NativeHost;
use crate::mode::Mode;
use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
};

const LIMIT: usize = 2 * 1024 * 1024;
/// Every run's control socket ends with this name in the private socket root.
const SOCKET_SUFFIX: &str = "-claude.sock";

#[derive(Subcommand)]
pub enum Command {
    /// Internal passive display observer. Never sends a host control request.
    #[command(hide = true)]
    View(view::Arguments),
    /// Internal native plugin bridge. Its startup request is supplied on stdin.
    #[command(hide = true)]
    Serve,
    /// Internal host control request; credentials are supplied on stdin.
    #[command(hide = true)]
    Request {
        #[arg(long)]
        socket: PathBuf,
    },
    /// Official Claude plugin MCP sidecar; loading it starts no workers.
    #[command(hide = true)]
    Mcp,
    /// Recover a native session's stopped workers after a plugin reload.
    #[command(hide = true)]
    Recover {
        #[arg(long)]
        run_id: String,
    },
}

#[derive(Deserialize)]
struct Start {
    project: PathBuf,
    session_id: String,
    task: String,
    host_version: Option<String>,
    package_root: Option<PathBuf>,
}

async fn line(input: &mut (impl AsyncBufRead + Unpin)) -> Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    let n = input
        .take((LIMIT + 1) as u64)
        .read_until(b'\n', &mut bytes)
        .await?;
    ensure!(n <= LIMIT, "Claude bridge message exceeds 2 MiB");
    Ok((n > 0).then_some(bytes))
}

async fn print(value: &Value) -> Result<()> {
    let mut output = tokio::io::stdout();
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    output.write_all(&bytes).await?;
    output.flush().await?;
    Ok(())
}

pub async fn execute(command: Command) -> Result<()> {
    execute_for(NativeHost::Claude, command).await
}

/// The same native transport serves Claude Code and Pi; the host tag selects
/// evidence handling and user-facing wording.
pub async fn execute_for(host: NativeHost, command: Command) -> Result<()> {
    match command {
        Command::View(arguments) => view::execute(arguments).await,
        Command::Serve => serve(host).await,
        Command::Mcp => mcp(host).await,
        Command::Recover { run_id } => {
            let bytes = line(&mut BufReader::new(tokio::io::stdin()))
                .await?
                .context("Missing recovery request")?;
            let request: Value = serde_json::from_slice(&bytes)?;
            print(&controller::recover(&run_id, &request)?).await
        }
        Command::Request { socket } => {
            let bytes = line(&mut BufReader::new(tokio::io::stdin()))
                .await?
                .context("Missing bridge request")?;
            let value: Value = serde_json::from_slice(&bytes)?;
            print(&request(&socket, &value).await?).await
        }
    }
}

fn socket_root() -> Result<PathBuf> {
    let root = Path::new("/tmp")
        .canonicalize()?
        .join(format!("delm-{}", unsafe { libc::getuid() }));
    match fs::DirBuilder::new().mode(0o700).create(&root) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    let meta = fs::symlink_metadata(&root)?;
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::getuid() } && meta.mode() & 0o077 == 0,
        "Claude bridge storage must be a private owned directory"
    );
    Ok(root)
}

struct Endpoint {
    path: PathBuf,
    device: u64,
    inode: u64,
}
impl Drop for Endpoint {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|m| {
            m.file_type().is_socket() && m.dev() == self.device && m.ino() == self.inode
        }) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

async fn serve(host: NativeHost) -> Result<()> {
    let bytes = line(&mut BufReader::new(tokio::io::stdin()))
        .await?
        .context("Missing Claude launch request")?;
    let start: Start = serde_json::from_slice(&bytes)?;
    ensure!(start.project.is_absolute(), "Project path must be absolute");
    let native_host =
        crate::supervisor::ProcessIdentity::capture(unsafe { libc::getppid() } as u32)?;
    let executable = crate::package::retained_executable()?;
    let token = uuid::Uuid::new_v4().to_string();
    let socket = socket_root()?.join(format!("{}{SOCKET_SUFFIX}", uuid::Uuid::new_v4()));
    let listener = UnixListener::bind(&socket)?;
    let meta = fs::symlink_metadata(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    let _endpoint = Endpoint {
        path: socket.clone(),
        device: meta.dev(),
        inode: meta.ino(),
    };
    let mut termination =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let (mode, task) = mode_and_task(host, &start.task);
    let mut controller = controller::Controller::new(
        host,
        mode,
        &start.project,
        start.session_id,
        task.to_owned(),
        native_host,
    )?;
    if let Err(error) = controller.handle(
        json!({"op":"transport","token_digest":format!("{:x}",Sha256::digest(token.as_bytes())),"host_version":start.host_version,"package_root":start.package_root}),
    ) {
        controller.abort_before_handoff("Could not establish native control ownership")?;
        return Err(error);
    }
    let mut ready = controller.ready();
    ready["type"] = json!("ready");
    ready["socket"] = json!(socket);
    ready["token"] = json!(token);
    ready["executable"] = json!(executable);
    if let Err(error) = print(&ready).await {
        // The reader may have received the launch contract before its stream
        // closed. Preserve until native stop can be established by recovery.
        let _ = controller.handle(
            json!({"op":"cancel","reason":"Native launch output closed before acknowledgment"}),
        );
        return Err(error);
    }
    let mut heartbeat = tokio::time::interval(Duration::from_secs(2));
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs(crate::config::DEFAULT_RUN_SECONDS);
    let mut deadline_sent = false;
    loop {
        tokio::select! {
            _ = termination.recv() => {
                let _ = controller.handle(json!({"op":"interrupt","reason":"Claude unloaded its DeLM bridge; native worker shutdown is unconfirmed"}));
                break;
            }
            _ = heartbeat.tick() => {
                if !native_host.is_running()? {
                    let _ = controller.handle(json!({"op":"interrupt","reason":"The native Claude host exited"}));
                    break;
                }
                if !deadline_sent && tokio::time::Instant::now() >= deadline {
                    deadline_sent = true;
                    // An execution deadline ends unfinished work. A selected
                    // result is already finishing, so retain its delivery intent
                    // while native shutdown is reconciled.
                    let result = controller.handle(json!({"op":"interrupt","reason":"DeLM's execution allowance expired"}))?;
                    let _ = print(&json!({"type":"action","result":result})).await;
                }
            }
            connection = listener.accept() => {
                let (mut stream, _) = connection?;
                // Local clients are short-lived, bounded requests. State transitions
                // stay serialized so claims, revisions and one-use tickets are atomic.
                let result = tokio::time::timeout(Duration::from_secs(3), async {
                    let bytes = line(&mut BufReader::new(&mut stream)).await?.context("Missing control message")?;
                    let mut req:Value = serde_json::from_slice(&bytes)?;
                    let consume = req["op"] == "consume";
                    ensure!(consume || req["token"].as_str() == Some(&token), "Unbound Claude control request");
                    if let Some(object) = req.as_object_mut() { object.remove("token"); }
                    controller.handle(req)
                }).await;
                let reply = match result {
                    Ok(Ok(value)) => json!({"ok":true,"result":value}),
                    Ok(Err(error)) => json!({"ok":false,"error":format!("{error:#}")}),
                    Err(_) => json!({"ok":false,"error":"Bridge request timed out"}),
                };
                let mut bytes = serde_json::to_vec(&reply)?;
                bytes.push(b'\n');
                let _ = tokio::time::timeout(Duration::from_secs(3), stream.write_all(&bytes)).await;
                if reply["result"]["actions"].as_array().is_some_and(|actions| !actions.is_empty()) {
                    let _ = print(&json!({"type":"action","result":reply["result"]})).await;
                }
                if controller.finished() { break; }
            }
        }
    }
    Ok(())
}

async fn request(socket: &Path, request: &Value) -> Result<Value> {
    let root = socket_root()?;
    ensure!(
        socket.parent() == Some(root.as_path()),
        "Unrecognized Claude bridge endpoint"
    );
    let meta = fs::symlink_metadata(socket).context("DeLM is no longer running")?;
    ensure!(
        meta.file_type().is_socket()
            && meta.uid() == unsafe { libc::getuid() }
            && meta.mode() & 0o077 == 0,
        "Untrusted Claude bridge endpoint"
    );
    tokio::time::timeout(Duration::from_secs(120), async {
        let mut stream = UnixStream::connect(socket).await?;
        let mut bytes = serde_json::to_vec(request)?;
        ensure!(bytes.len() < LIMIT, "Claude request is too large");
        bytes.push(b'\n');
        stream.write_all(&bytes).await?;
        let bytes = line(&mut BufReader::new(stream))
            .await?
            .context("Claude bridge closed without a result")?;
        Ok(serde_json::from_slice(&bytes)?)
    })
    .await
    .context("Claude bridge did not respond")?
}

/// Request metadata in which Claude Code names the tool call it is making.
const TOOL_USE_ID: &str = "claudecode/toolUseId";
const UNBOUND_CLAUDE_CALL: &str =
    "Use /delm:run in Claude Code; this tool has no native worker binding";

/// Claude Code refuses a tool input that a hook changed after its permission
/// review. The plugin module therefore reserves each coordination call under
/// its native identity and leaves the input alone, and the host sends that
/// identity with the request. The run that reserved the call serves it.
async fn consume_reserved_call(call: &Value, tool: &str, arguments: &Value) -> Result<Value> {
    let call = call.as_str().context(UNBOUND_CLAUDE_CALL)?;
    let consume = json!({"op":"consume","call_id":call,"tool":tool,"arguments":arguments});
    for socket in run_sockets()? {
        // The socket of a run that has ended refuses the connection.
        let Ok(response) = request(&socket, &consume).await else {
            continue;
        };
        if response["result"]["reserved"] != false {
            return Ok(response);
        }
    }
    bail!(UNBOUND_CLAUDE_CALL)
}

/// The control sockets of this user's runs.
fn run_sockets() -> Result<Vec<PathBuf>> {
    let mut sockets = Vec::new();
    for entry in fs::read_dir(socket_root()?)? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(SOCKET_SUFFIX))
        {
            sockets.push(path);
        }
    }
    Ok(sockets)
}

/// Claude Code sends the text after /delm:run as typed, so the mode is read
/// from it. Pi runs classic DeLM and its task text is passed through untouched.
fn mode_and_task(host: NativeHost, arguments: &str) -> (Mode, &str) {
    match host {
        NativeHost::Pi => (Mode::Classic, arguments),
        _ => Mode::split(arguments),
    }
}

/// The tool list is served before any run exists, so it cannot follow a run's
/// mode. Claude Code lists the SpecLM definitions and a classic run accepts
/// the same calls. Pi runs classic DeLM only.
fn definitions(host: NativeHost) -> Vec<Value> {
    let mode = match host {
        NativeHost::Pi => Mode::Classic,
        _ => Mode::SpecLm,
    };
    crate::board::tool_definitions(mode).into_iter().chain(crate::services::tool_definitions()).map(|mut tool| {
        tool.as_object_mut().unwrap().remove("type");
        tool.as_object_mut().unwrap().remove("deferLoading");
        // Pi's worker extension binds a call by adding this field to its input.
        // Claude Code calls are bound by their native identity instead.
        if host == NativeHost::Pi {
            tool["inputSchema"]["properties"]["_delm"] = json!({"type":"object","description":"Reserved native transport binding. Do not supply this field.",
                "properties":{"socket":{"type":"string"},"ticket":{"type":"string"}},"required":["socket","ticket"],"additionalProperties":false});
        }
        tool
    }).collect()
}

async fn mcp(host: NativeHost) -> Result<()> {
    let mut input = BufReader::new(tokio::io::stdin());
    while let Some(bytes) = line(&mut input).await? {
        let message: Value = serde_json::from_slice(&bytes)?;
        let Some(id) = message.get("id") else {
            continue;
        };
        let result = match message["method"].as_str() {
            Some("initialize") => {
                json!({"protocolVersion":protocol_version(&message["params"]["protocolVersion"]),
                "capabilities":{"tools":{}},"serverInfo":{"name":"delm","version":env!("CARGO_PKG_VERSION")}})
            }
            Some("ping") => json!({}),
            Some("tools/list") => json!({"tools":definitions(host)}),
            Some("tools/call") => {
                let result = mcp_call(host, &message["params"]).await;
                match result {
                    Ok(value) => {
                        json!({"content":[{"type":"text","text":serde_json::to_string(&value)?}],"isError":value.get("error").is_some()})
                    }
                    Err(error) => {
                        json!({"content":[{"type":"text","text":format!("{error:#}")}],"isError":true})
                    }
                }
            }
            _ => {
                print(&json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}})).await?;
                continue;
            }
        };
        print(&json!({"jsonrpc":"2.0","id":id,"result":result})).await?;
    }
    Ok(())
}

fn protocol_version(requested: &Value) -> &str {
    match requested.as_str() {
        Some(version @ ("2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25")) => version,
        _ => "2025-11-25",
    }
}

async fn mcp_call(host: NativeHost, params: &Value) -> Result<Value> {
    let name = params["name"].as_str().context("Missing tool name")?;
    ensure!(
        definitions(host).iter().any(|t| t["name"] == name),
        "Unknown DeLM tool"
    );
    let mut arguments = params["arguments"].clone();
    let binding = arguments
        .as_object_mut()
        .context("Tool arguments must be an object")?
        .remove("_delm");
    let response = match (binding, host) {
        (Some(binding), _) => {
            let socket = Path::new(
                binding["socket"]
                    .as_str()
                    .context("Missing native endpoint")?,
            );
            let ticket = binding["ticket"]
                .as_str()
                .context("Missing native invocation ticket")?;
            request(
                socket,
                &json!({"op":"consume","ticket":ticket,"tool":name,"arguments":arguments}),
            )
            .await?
        }
        (None, NativeHost::Claude) => {
            consume_reserved_call(&params["_meta"][TOOL_USE_ID], name, &arguments).await?
        }
        (None, _) => bail!("Use /delm:run in Pi; this tool has no native worker binding"),
    };
    ensure!(
        response["ok"] == true,
        "{}",
        response["error"]
            .as_str()
            .unwrap_or("DeLM refused the native tool call")
    );
    Ok(response["result"].clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mcp_schema_is_shared_and_binding_is_not_model_authority() {
        for host in [NativeHost::Claude, NativeHost::Pi] {
            let tools = definitions(host);
            assert!(tools.iter().any(|tool| tool["name"] == "delm_complete"));
            assert!(tools.iter().any(|tool| tool["name"] == "delm_service"));
            assert!(tools.iter().all(|tool| tool.get("deferLoading").is_none()));
        }
        // Pi binds a call through a reserved input field. Claude Code calls
        // are bound by their native identity and expose no such field.
        assert!(definitions(NativeHost::Pi).iter().all(
            |tool| tool["inputSchema"]["properties"]["_delm"]["additionalProperties"] == false
        ));
        assert!(
            definitions(NativeHost::Claude)
                .iter()
                .all(|tool| tool["inputSchema"]["properties"].get("_delm").is_none())
        );
    }
    #[test]
    fn claude_reads_the_mode_from_its_arguments_and_pi_always_runs_classic() {
        assert_eq!(
            mode_and_task(NativeHost::Claude, "Build a parser"),
            (Mode::SpecLm, "Build a parser")
        );
        assert_eq!(
            mode_and_task(NativeHost::Claude, "--classic Build a parser"),
            (Mode::Classic, "Build a parser")
        );
        assert_eq!(
            mode_and_task(NativeHost::Pi, "Build a parser"),
            (Mode::Classic, "Build a parser")
        );
        assert_eq!(
            mode_and_task(NativeHost::Pi, "--classic Build a parser"),
            (Mode::Classic, "--classic Build a parser")
        );
        let failure = |host| {
            definitions(host)
                .into_iter()
                .find(|tool| tool["name"] == "delm_publish")
                .unwrap()["inputSchema"]["properties"]
                .get("failure")
                .is_some()
        };
        assert!(failure(NativeHost::Claude));
        assert!(!failure(NativeHost::Pi));
    }

    #[test]
    fn protocol_negotiation_does_not_claim_unknown_future_versions() {
        assert_eq!(protocol_version(&json!("2025-03-26")), "2025-03-26");
        assert_eq!(protocol_version(&json!("future-version")), "2025-11-25");
    }
    #[tokio::test]
    async fn direct_unbound_mcp_call_cannot_reach_the_board() {
        assert!(
            mcp_call(
                NativeHost::Claude,
                &json!({"name":"delm_status","arguments":{}})
            )
            .await
            .is_err()
        );
        // Pi binds through its input field only, never through request metadata.
        assert!(
            mcp_call(
                NativeHost::Pi,
                &json!({"name":"delm_status","arguments":{},
                    "_meta":{"claudecode/toolUseId":"call"}})
            )
            .await
            .is_err()
        );
        assert!(
            mcp_call(
                NativeHost::Claude,
                &json!({"name":"arbitrary","arguments":{}})
            )
            .await
            .is_err()
        );
    }
}
