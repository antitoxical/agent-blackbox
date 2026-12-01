use std::{
    ffi::OsString,
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};

use crate::{
    protocol,
    recording::{Direction, Recorder},
};

const SHUTDOWN: Duration = Duration::from_secs(3);

pub async fn record(path: &Path, command: &[OsString]) -> Result<()> {
    ensure!(!command.is_empty(), "missing server command");
    let recorder = Arc::new(Mutex::new(Recorder::create(path)?));
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Drain without logging: arbitrary child diagnostics may contain secrets.
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| anyhow::anyhow!("cannot start child MCP server"))?;
    let mut child_input = child.stdin.take().context("missing child stdin")?;
    let child_output = child.stdout.take().context("missing child stdout")?;
    let stderr = child.stderr.take().context("missing child stderr")?;
    let drain = tokio::spawn(async move {
        let mut stderr = stderr;
        tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await
    });
    let client_recorder = Arc::clone(&recorder);
    // Independent pumps prevent pipe-buffer deadlocks: writing a large client
    // frame must never stop us from draining concurrent server responses.
    let mut client_task = tokio::spawn(async move {
        let mut client = BufReader::new(tokio::io::stdin());
        let mut buffer = Vec::new();
        while let Some(bytes) = protocol::read_frame(&mut client, &mut buffer).await? {
            let message = protocol::parse(&bytes)?;
            client_recorder
                .lock()
                .map_err(|_| anyhow::anyhow!("recorder lock failed"))?
                .append(Direction::ClientToServer, &message)?;
            child_input.write_all(&bytes).await?;
            child_input.flush().await?;
        }
        Ok::<(), anyhow::Error>(())
    });
    let server_recorder = Arc::clone(&recorder);
    let mut server_task = tokio::spawn(async move {
        let mut server = BufReader::new(child_output);
        let mut output = tokio::io::stdout();
        let mut buffer = Vec::new();
        while let Some(bytes) = protocol::read_frame(&mut server, &mut buffer).await? {
            let message = protocol::parse(&bytes)?;
            server_recorder
                .lock()
                .map_err(|_| anyhow::anyhow!("recorder lock failed"))?
                .append(Direction::ServerToClient, &message)?;
            output.write_all(&bytes).await?;
            output.flush().await?;
        }
        Ok::<(), anyhow::Error>(())
    });
    let result: Result<()> = async {
        tokio::select! {
            result = &mut client_task => {
                result??;
                timeout(SHUTDOWN, &mut server_task).await.context("child shutdown timed out")???;
            }
            result = &mut server_task => { result??; }
            signal = tokio::signal::ctrl_c() => {
                signal?;
                anyhow::bail!("recording interrupted");
            }
        }
        Ok(())
    }
    .await;
    client_task.abort();
    server_task.abort();
    // Await cancellation to drop the child's stdin before waiting for its exit.
    if !client_task.is_finished() {
        let _ = client_task.await;
    }
    if !server_task.is_finished() {
        let _ = server_task.await;
    }
    let status = if result.is_err() {
        child.kill().await.ok();
        child.wait().await
    } else {
        match timeout(SHUTDOWN, child.wait()).await {
            Ok(status) => status,
            Err(_) => {
                child.kill().await.ok();
                child.wait().await.ok();
                drain.abort();
                anyhow::bail!("child did not exit after closing stdin");
            }
        }
    };
    drain.abort();
    result?;
    ensure!(status?.success(), "child server exited unsuccessfully");
    recorder
        .lock()
        .map_err(|_| anyhow::anyhow!("recorder lock failed"))?
        .finish()
}
