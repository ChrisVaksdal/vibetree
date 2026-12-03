//! The daemon's unix socket: one JSON request line per connection, one JSON
//! response line back (see `vibetree_core::protocol`).

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, watch};
use vibetree_core::protocol::{Request, Response};

use crate::daemon::{Daemon, log};

/// How often the supervisor checks config changes and `always` vibes.
const SUPERVISE_INTERVAL: Duration = Duration::from_secs(3);

pub async fn serve(daemon: Daemon) -> Result<()> {
    let socket_path = daemon.socket_path().to_path_buf();
    let listener = bind(&socket_path).await?;
    log(format!(
        "serving {} on {}",
        daemon.info().vibetree,
        socket_path.display()
    ));
    for orphan in daemon.orphans().await.unwrap_or_default() {
        log(format!("tmux session for an unknown vibe: {orphan}"));
    }

    let daemon = Arc::new(Mutex::new(daemon));
    let (shutdown_sender, mut shutdown) = watch::channel(false);

    let supervisor = {
        let daemon = Arc::clone(&daemon);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(SUPERVISE_INTERVAL);
            loop {
                interval.tick().await;
                let mut daemon = daemon.lock().await;
                daemon.reload_if_changed();
                if let Err(error) = daemon.tick().await {
                    log(format!("supervisor: {error:#}"));
                }
            }
        })
    };

    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    // The container socket (DESIGN.md 3.8), once a container vibe needs it.
    let mut container_socket = None;
    let mut check_container_socket = tokio::time::interval(Duration::from_millis(250));
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                spawn_handler(stream, &daemon, &shutdown_sender);
            }
            _ = check_container_socket.tick(), if container_socket.is_none() => {
                // Never wait for a long request here: try again later.
                let Some(path) = daemon
                    .try_lock()
                    .ok()
                    .and_then(|mut daemon| daemon.take_container_socket())
                else {
                    continue;
                };
                match bind(&path).await {
                    Ok(listener) => {
                        log(format!("serving containers on {}", path.display()));
                        let daemon = Arc::clone(&daemon);
                        let shutdown_sender = shutdown_sender.clone();
                        tokio::spawn(async move {
                            while let Ok((stream, _)) = listener.accept().await {
                                spawn_handler(stream, &daemon, &shutdown_sender);
                            }
                        });
                        container_socket = Some(path);
                    }
                    Err(error) => log(format!("containers: {error:#}")),
                }
            }
            _ = shutdown.changed() => break,
            _ = tokio::signal::ctrl_c() => break,
            _ = terminate.recv() => break,
        }
    }

    supervisor.abort();
    let _ = std::fs::remove_file(&socket_path);
    if let Some(path) = container_socket {
        let _ = std::fs::remove_file(path);
    }
    log("stopped; vibe sessions keep running in tmux");
    Ok(())
}

fn spawn_handler(
    stream: UnixStream,
    daemon: &Arc<Mutex<Daemon>>,
    shutdown_sender: &watch::Sender<bool>,
) {
    let daemon = Arc::clone(daemon);
    let shutdown_sender = shutdown_sender.clone();
    tokio::spawn(async move {
        if let Err(error) = handle(stream, daemon, shutdown_sender).await {
            log(format!("connection: {error:#}"));
        }
    });
}

async fn bind(socket_path: &std::path::Path) -> Result<UnixListener> {
    if let Some(directory) = socket_path.parent() {
        std::fs::create_dir_all(directory)
            .with_context(|| format!("cannot create {}", directory.display()))?;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))?;
    }
    if socket_path.exists() {
        if UnixStream::connect(socket_path).await.is_ok() {
            bail!("a daemon is already serving {}", socket_path.display());
        }
        std::fs::remove_file(socket_path)
            .with_context(|| format!("cannot remove stale {}", socket_path.display()))?;
    }
    UnixListener::bind(socket_path)
        .with_context(|| format!("cannot listen on {}", socket_path.display()))
}

async fn handle(
    stream: UnixStream,
    daemon: Arc<Mutex<Daemon>>,
    shutdown: watch::Sender<bool>,
) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut line = String::new();
    BufReader::new(reader).read_line(&mut line).await?;

    let response = match serde_json::from_str::<Request>(&line) {
        Err(error) => Response::Error {
            message: format!("bad request: {error}"),
        },
        Ok(request) => {
            let is_shutdown = request == Request::Shutdown;
            let response = {
                let mut daemon = daemon.lock().await;
                daemon.reload_if_changed();
                dispatch(&mut daemon, request).await
            };
            if is_shutdown {
                let _ = shutdown.send(true);
            }
            response
        }
    };

    let mut text = serde_json::to_string(&response)?;
    text.push('\n');
    writer.write_all(text.as_bytes()).await?;
    writer.shutdown().await?;
    Ok(())
}

pub async fn dispatch(daemon: &mut Daemon, request: Request) -> Response {
    let result = match request {
        Request::Ping => Ok(Response::Pong(daemon.info())),
        Request::List => daemon.list().await.map(|vibes| Response::Tree { vibes }),
        Request::Start { vibe } => daemon.start(&vibe).await.map(Response::Vibe),
        Request::Stop { vibe } => daemon.stop(&vibe).await.map(Response::Vibe),
        Request::Spawn(spawn) => daemon.spawn(spawn).await.map(Response::Vibe),
        Request::Adopt(adopt) => daemon.adopt(adopt).await.map(Response::Vibe),
        Request::Remove { vibe, force } => daemon
            .remove(&vibe, force)
            .await
            .map(|note| Response::Done { note: Some(note) }),
        Request::Event(event) => daemon.event(event).map(|()| Response::Done { note: None }),
        Request::Feedback(report) => daemon
            .feedback(report)
            .map(|note| Response::Done { note: Some(note) }),
        Request::Shutdown => Ok(Response::Done {
            note: Some("daemon stopping; vibe sessions keep running".into()),
        }),
        Request::Send { vibe, text } => daemon.send(&vibe, &text).await.map(Response::Vibe),
        Request::Screen { vibe, lines } => daemon
            .screen(&vibe, lines)
            .await
            .map(|text| Response::Text { text }),
        Request::Briefing => Err(anyhow::anyhow!(
            "a briefing is for an orchestrating vibe; ask through its MCP server"
        )),
        Request::As { caller, request } => {
            if let Err(error) = daemon.authorize(&caller, &request) {
                return Response::Error {
                    message: format!("{error:#}"),
                };
            }
            match *request {
                Request::Briefing => Ok(Response::Text {
                    text: daemon.briefing(&caller),
                }),
                request => return Box::pin(dispatch(daemon, request)).await,
            }
        }
    };
    result.unwrap_or_else(|error| Response::Error {
        message: format!("{error:#}"),
    })
}
