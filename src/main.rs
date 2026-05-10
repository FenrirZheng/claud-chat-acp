use std::path::PathBuf;
use std::str::FromStr;

use agent_client_protocol as acp;
use acp::schema::{
    ContentBlock, ContentChunk, InitializeRequest, ModelId, ProtocolVersion,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SessionNotification, SessionUpdate, SetSessionModelRequest, StopReason,
};
use acp::util::MatchDispatch;
use acp::SessionMessage;
use agent_client_protocol_tokio::{AcpAgent, LineDirection};
use anyhow::{Context, Result};
use clap::Parser;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

#[derive(Parser, Debug)]
#[command(
    name = "claud-chat",
    about = "Talk to Claude Code over ACP. Direct, REPL, daemon, or daemon-client modes."
)]
struct Cli {
    /// Run as an interactive REPL instead of single-shot
    #[arg(long, conflicts_with_all = &["daemon", "connect"])]
    repl: bool,

    /// Override the agent command (default: built-in zed_claude_code()).
    /// Example: --agent-cmd "npx -y @zed-industries/claude-code-acp"
    #[arg(long)]
    agent_cmd: Option<String>,

    /// Model id. With zed-claude-code wrapper: "default" (latest Opus, default if omitted),
    /// "sonnet", or "haiku". Sent via ACP session/set_model after start_session.
    #[arg(long)]
    model: Option<String>,

    /// Echo raw JSON-RPC traffic over stdio (debug)
    #[arg(long)]
    trace: bool,

    /// Suppress REPL chrome (banner / prompts / "bye"). stdout = pure replies.
    #[arg(long, short)]
    quiet: bool,

    /// One JSON line per reply: {"reply": "...", "stop_reason": "..."}
    #[arg(long)]
    json: bool,

    /// Run as a daemon: hold an ACP session open and accept prompts via Unix socket.
    #[arg(long, conflicts_with = "connect")]
    daemon: bool,

    /// Client mode: send the prompt to a running daemon over the Unix socket.
    #[arg(long)]
    connect: bool,

    /// Unix socket path. Default: /tmp/claud-chat-$USER.sock
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Send {"shutdown": true} to the daemon (use with --connect).
    #[arg(long, requires = "connect")]
    shutdown: bool,

    /// Prompt text. If `-` or absent (when stdin is piped), reads stdin.
    /// Required for one-shot, --connect (unless --shutdown), and forbidden in --daemon / --repl.
    prompt: Vec<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let socket = cli
        .socket
        .clone()
        .unwrap_or_else(default_socket_path);

    if cli.connect {
        return run_connect(&socket, &cli).await;
    }

    let mut agent = match cli.agent_cmd.as_deref() {
        Some(cmd) => AcpAgent::from_str(cmd).context("parsing --agent-cmd")?,
        None => AcpAgent::zed_claude_code(),
    };
    if cli.trace {
        agent = agent.with_debug(|line, dir| match dir {
            LineDirection::Stdin => eprintln!("→ {line}"),
            LineDirection::Stdout => eprintln!("← {line}"),
            LineDirection::Stderr => eprintln!("! {line}"),
        });
    }

    let oneshot_prompt = if cli.repl || cli.daemon {
        String::new()
    } else {
        resolve_oneshot_prompt(&cli.prompt).await?
    };
    let repl = cli.repl;
    let quiet = cli.quiet;
    let json_out = cli.json;
    let daemon_mode = cli.daemon;
    let socket_for_daemon = socket.clone();
    let model_override = cli.model.clone();

    acp::Client
        .builder()
        .name("claud-chat")
        .on_receive_request(
            async move |_: RequestPermissionRequest, responder, _cx| {
                responder.respond(RequestPermissionResponse::new(
                    RequestPermissionOutcome::Cancelled,
                ))
            },
            acp::on_receive_request!(),
        )
        .connect_with(agent, async move |cx| {
            cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;

            let mut session = cx
                .build_session_cwd()?
                .block_task()
                .start_session()
                .await?;

            if let Some(model) = model_override.as_deref() {
                cx.send_request(SetSessionModelRequest::new(
                    session.session_id().clone(),
                    ModelId::from(model.to_string()),
                ))
                .block_task()
                .await?;
            }

            if daemon_mode {
                run_daemon(&mut session, &socket_for_daemon).await?;
            } else if repl {
                run_repl(&mut session, quiet, json_out).await?;
            } else {
                let turn = prompt_and_collect(&mut session, &oneshot_prompt).await?;
                emit_reply(&turn, json_out)?;
            }
            Ok(())
        })
        .await?;

    Ok(())
}

fn default_socket_path() -> PathBuf {
    let user = std::env::var("USER").unwrap_or_else(|_| "anon".into());
    PathBuf::from(format!("/tmp/claud-chat-{user}.sock"))
}

async fn resolve_oneshot_prompt(args: &[String]) -> Result<String> {
    if args.is_empty() || (args.len() == 1 && args[0] == "-") {
        let mut buf = String::new();
        tokio::io::stdin()
            .read_to_string(&mut buf)
            .await
            .context("reading prompt from stdin")?;
        let trimmed = buf.trim_end_matches(['\n', '\r']).to_string();
        if trimmed.is_empty() {
            anyhow::bail!("empty prompt (stdin was empty); pass a prompt arg or --repl");
        }
        Ok(trimmed)
    } else {
        Ok(args.join(" "))
    }
}

struct Turn {
    reply: String,
    stop_reason: StopReason,
}

async fn prompt_and_collect<L>(
    session: &mut acp::ActiveSession<'_, L>,
    prompt: &str,
) -> acp::Result<Turn>
where
    L: acp::role::HasPeer<acp::Agent>,
{
    session.send_prompt(prompt)?;
    let mut reply = String::new();
    let stop_reason;
    loop {
        match session.read_update().await? {
            SessionMessage::SessionMessage(dispatch) => {
                let reply_ref = &mut reply;
                MatchDispatch::new(dispatch)
                    .if_notification(async |n: SessionNotification| {
                        if let SessionUpdate::AgentMessageChunk(ContentChunk {
                            content: ContentBlock::Text(text),
                            ..
                        }) = n.update
                        {
                            reply_ref.push_str(&text.text);
                        }
                        Ok(())
                    })
                    .await
                    .otherwise_ignore()?;
            }
            SessionMessage::StopReason(sr) => {
                stop_reason = sr;
                break;
            }
            _ => {}
        }
    }
    Ok(Turn { reply, stop_reason })
}

fn emit_reply(turn: &Turn, json_out: bool) -> Result<()> {
    if json_out {
        let line = json!({
            "reply": turn.reply,
            "stop_reason": format!("{:?}", turn.stop_reason),
        });
        println!("{line}");
    } else {
        println!("{}", turn.reply);
    }
    Ok(())
}

async fn run_repl<L>(
    session: &mut acp::ActiveSession<'_, L>,
    quiet: bool,
    json_out: bool,
) -> acp::Result<()>
where
    L: acp::role::HasPeer<acp::Agent>,
{
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let mut stderr = tokio::io::stderr();

    if !quiet {
        eprintln!("claud-chat REPL  (Ctrl-D or empty line to quit)");
    }

    loop {
        if !quiet {
            stderr
                .write_all(b"\nyou> ")
                .await
                .map_err(anyhow::Error::from)?;
            stderr.flush().await.map_err(anyhow::Error::from)?;
        }

        let line = match stdin.next_line().await.map_err(anyhow::Error::from)? {
            Some(l) => l,
            None => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }

        let turn = prompt_and_collect(session, trimmed).await?;
        if json_out {
            let l = json!({
                "reply": turn.reply,
                "stop_reason": format!("{:?}", turn.stop_reason),
            });
            println!("{l}");
        } else if quiet {
            println!("{}", turn.reply);
        } else {
            println!("\nclaude> {}", turn.reply);
        }
    }
    if !quiet {
        eprintln!("\nbye");
    }
    Ok(())
}

async fn run_daemon<L>(
    session: &mut acp::ActiveSession<'_, L>,
    socket_path: &std::path::Path,
) -> acp::Result<()>
where
    L: acp::role::HasPeer<acp::Agent>,
{
    if socket_path.exists() {
        if UnixStream::connect(socket_path).await.is_ok() {
            return Err(acp::Error::from(anyhow::anyhow!(
                "daemon already running at {} (or another process holds the socket)",
                socket_path.display()
            )));
        }
        let _ = std::fs::remove_file(socket_path);
    }

    let listener =
        UnixListener::bind(socket_path).map_err(|e| acp::Error::from(anyhow::Error::from(e)))?;
    eprintln!("claud-chat daemon listening on {}", socket_path.display());

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| acp::Error::from(anyhow::Error::from(e)))?;

    let result = loop {
        let accept = listener.accept();
        let stream = tokio::select! {
            r = accept => match r {
                Ok((stream, _)) => stream,
                Err(e) => break Err(acp::Error::from(anyhow::Error::from(e))),
            },
            _ = tokio::signal::ctrl_c() => {
                eprintln!("\nclaud-chat daemon: SIGINT received, shutting down");
                break Ok(());
            }
            _ = sigterm.recv() => {
                eprintln!("claud-chat daemon: SIGTERM received, shutting down");
                break Ok(());
            }
        };

        match handle_daemon_request(stream, session).await {
            Ok(DaemonAction::Continue) => {}
            Ok(DaemonAction::Shutdown) => {
                eprintln!("claud-chat daemon: client requested shutdown");
                break Ok(());
            }
            Err(e) => eprintln!("claud-chat daemon: request failed: {e:#}"),
        }
    };

    let _ = std::fs::remove_file(socket_path);
    result
}

enum DaemonAction {
    Continue,
    Shutdown,
}

async fn handle_daemon_request<L>(
    stream: UnixStream,
    session: &mut acp::ActiveSession<'_, L>,
) -> Result<DaemonAction>
where
    L: acp::role::HasPeer<acp::Agent>,
{
    let (rx, mut tx) = stream.into_split();
    let mut rx = BufReader::new(rx);
    let mut buf = String::new();
    rx.read_line(&mut buf)
        .await
        .context("reading client request line")?;
    let req: Value = serde_json::from_str(buf.trim()).context("parsing client JSON request")?;

    if req.get("shutdown").and_then(Value::as_bool) == Some(true) {
        let resp = json!({"ok": true});
        tx.write_all(format!("{resp}\n").as_bytes()).await?;
        tx.flush().await?;
        return Ok(DaemonAction::Shutdown);
    }

    let prompt = req
        .get("prompt")
        .and_then(Value::as_str)
        .context("client request missing string field 'prompt'")?
        .to_string();

    let resp = match prompt_and_collect(session, &prompt).await {
        Ok(turn) => json!({
            "reply": turn.reply,
            "stop_reason": format!("{:?}", turn.stop_reason),
        }),
        Err(e) => json!({"error": format!("{e}")}),
    };
    tx.write_all(format!("{resp}\n").as_bytes()).await?;
    tx.flush().await?;
    Ok(DaemonAction::Continue)
}

async fn run_connect(socket_path: &std::path::Path, cli: &Cli) -> Result<()> {
    let req: Value = if cli.shutdown {
        json!({"shutdown": true})
    } else {
        let prompt = resolve_oneshot_prompt(&cli.prompt).await?;
        json!({"prompt": prompt})
    };

    let stream = UnixStream::connect(socket_path).await.with_context(|| {
        format!(
            "connecting to daemon at {} (start one with --daemon)",
            socket_path.display()
        )
    })?;
    let (rx, mut tx) = stream.into_split();
    tx.write_all(format!("{req}\n").as_bytes()).await?;
    tx.flush().await?;
    drop(tx);

    let mut rx = BufReader::new(rx);
    let mut line = String::new();
    rx.read_line(&mut line).await?;
    let resp: Value = serde_json::from_str(line.trim()).context("parsing daemon response")?;

    if cli.shutdown {
        if resp.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(());
        }
        anyhow::bail!("daemon shutdown failed: {resp}");
    }

    if let Some(err) = resp.get("error").and_then(Value::as_str) {
        anyhow::bail!("daemon: {err}");
    }
    if cli.json {
        println!("{resp}");
    } else {
        let reply = resp
            .get("reply")
            .and_then(Value::as_str)
            .context("daemon response missing 'reply'")?;
        println!("{reply}");
    }
    Ok(())
}
