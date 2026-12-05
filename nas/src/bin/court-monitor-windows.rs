#![cfg_attr(not(windows), allow(dead_code))]

#[cfg(windows)]
#[path = "../api.rs"]
mod api;
#[cfg(windows)]
#[path = "../auth.rs"]
mod auth;
#[cfg(windows)]
#[path = "../config.rs"]
mod config;
#[cfg(windows)]
#[path = "../court.rs"]
mod court;
#[cfg(windows)]
#[path = "../diagnostics.rs"]
mod diagnostics;
#[cfg(windows)]
#[path = "../domain.rs"]
mod domain;
#[cfg(windows)]
#[path = "../google.rs"]
mod google;
#[cfg(windows)]
#[path = "../ocr.rs"]
mod ocr;
#[cfg(windows)]
#[path = "../store.rs"]
mod store;
#[cfg(windows)]
#[path = "../web.rs"]
mod web;
#[cfg(windows)]
#[path = "../windows_secrets.rs"]
mod windows_secrets;
#[cfg(windows)]
#[path = "../windows_update.rs"]
mod windows_update;
#[cfg(windows)]
#[path = "../worker.rs"]
mod worker;

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("Court Monitor PC: {error}");
        // Do not wait for the blocking stdin watcher if a task ends unexpectedly.
        std::process::exit(1);
    }
}

#[cfg(windows)]
async fn run() -> anyhow::Result<()> {
    use anyhow::{bail, Context};
    use std::{env, io::Read, net::Ipv4Addr, path::PathBuf};
    use tokio::{net::TcpListener, task::spawn_blocking};

    let mut args = env::args_os().skip(1);
    let mode = args
        .next()
        .and_then(|value| value.into_string().ok())
        .unwrap_or_default();
    match mode.as_str() {
        "--ocr-worker" | "--ocr-smoke" => {
            let image = std::fs::read(args.next().context("missing OCR image")?)?;
            let result = if mode == "--ocr-worker" {
                ocr::Ocr::default().recognize(&image)?
            } else {
                ocr::recognize_in_worker(image).await?
            };
            println!("{result}");
        }
        "--serve" => {
            let runtime = PathBuf::from(args.next().context("missing runtime directory")?);
            let port: u16 = args
                .next()
                .and_then(|value| value.into_string().ok())
                .context("missing listener port")?
                .parse()?;
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
            // Tests use an ephemeral port. The installed launcher uses a stable OAuth callback port.
            tokio::fs::write(runtime.join("address"), listener.local_addr()?.to_string()).await?;
            let journal = diagnostics::Journal::from_env()?;
            if web::run_listener(&runtime, listener, &journal, async {
                let _ = spawn_blocking(|| std::io::stdin().read(&mut [0])).await;
            })
            .await?
            {
                std::process::exit(windows_update::RESTART);
            }
        }
        _ => bail!("run CourtMonitorPC.exe to open the Windows application"),
    }
    Ok(())
}
