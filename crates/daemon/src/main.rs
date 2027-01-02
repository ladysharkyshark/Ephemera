mod encoding;
mod kick;
mod playback;
mod storage;
mod subscriptions;
mod transport;

use std::env;
use std::future::IntoFuture;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use axum::{Json, routing::get};
use ephemera_api::Health;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::oneshot;
use tokio::time::timeout;

const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(3);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default = "default_listen")]
    listen: SocketAddr,
    archive_dir: PathBuf,
    #[serde(default)]
    storage: storage::Policy,
    #[serde(default)]
    encoding: encoding::Policy,
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 8787))
}

impl Config {
    fn load(path: &Path) -> io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let mut config: Self =
            toml::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if config.archive_dir.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "archive_dir cannot be empty",
            ));
        }
        if let Some(parent) = path.parent() {
            config.archive_dir = parent.join(config.archive_dir);
        }
        Ok(config)
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let result = match args.as_slice() {
        [command, url, options @ ..] if command == "--probe-kick" => {
            kick::probe(url, options).await
        }
        [path] if path != "--probe-kick" => run(Path::new(path)).await,
        _ => Err(
            "usage: ephemerad <config.toml> | --probe-kick <channel-url> [--cookie-stdin] [--verify-hd]"
                .into(),
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("ephemerad: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn run(path: &Path) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = Config::load(path).map_err(|e| format!("config {}: {e}", path.display()))?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let listener = TcpListener::bind(config.listen)
        .await
        .map_err(|e| format!("bind {}: {e}", config.listen))?;
    let _archive = storage::prepare(&config.archive_dir)
        .map_err(|e| format!("archive_dir {}: {e}", config.archive_dir.display()))?;

    let address = listener.local_addr()?;
    if !address.ip().is_loopback() {
        eprintln!(
            "Warning: unauthenticated HTTP on {address}. Restrict access to trusted clients."
        );
    }
    let (stop, stopped) = oneshot::channel();
    let storage = storage::Storage::new(config.archive_dir, config.storage)?;
    let encoding = encoding::Encoding::new(storage.clone(), config.encoding)?;
    let (app, manage) =
        subscriptions::open_with_encoding(storage, encoding, kick::client()?, stopped)?;
    let app = app.route(
        "/health",
        get(async || {
            Json(Health {
                status: "ok".into(),
            })
        }),
    );
    println!("Listening on http://{address}");
    let (shutdown, shutdown_requested) = oneshot::channel();
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown_requested.await;
        })
        .into_future();
    tokio::pin!(server, manage);
    tokio::select! {
        result = &mut server => return Ok(result?),
        () = &mut manage => return Err("subscription manager stopped".into()),
        _ = terminate.recv() => {},
        _ = interrupt.recv() => {},
    }
    let _ = shutdown.send(());
    let _ = stop.send(());
    match timeout(SHUTDOWN_GRACE_PERIOD, async {
        tokio::join!(server, manage)
    })
    .await
    {
        Ok((result, ())) => result?,
        Err(_) => eprintln!("ephemerad: shutdown deadline reached, closing remaining connections"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_config_listens_only_on_loopback() {
        let config: Config = toml::from_str(r#"archive_dir = "recordings""#).unwrap();
        assert_eq!(config.listen.to_string(), "127.0.0.1:8787");
    }

    #[test]
    fn example_keeps_the_safe_default() {
        let config: Config =
            toml::from_str(include_str!("../../../ephemera.example.toml")).unwrap();
        assert_eq!(config.listen, default_listen());
        assert_eq!(config.archive_dir, Path::new("recordings"));
        assert_eq!(
            config.encoding.default_profile,
            ephemera_api::encoding::ArchivalProfile::Balanced
        );
        assert_eq!(config.encoding.max_workers, 1);
        assert_eq!(config.encoding.target_job_seconds, 120);
        assert_eq!(config.encoding.nice, 10);
        assert!(!config.encoding.paused);
    }
}
