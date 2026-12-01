//! Deterministic local test server. No network or external services.
use std::{sync::Arc, time::Duration};

use agent_blackbox::protocol;
use anyhow::Result;
use serde_json::{Value, json};
use tokio::{
    io::{BufReader, Stdout},
    sync::Mutex,
    task::JoinSet,
};

async fn send(output: &Mutex<Stdout>, message: &Value) -> Result<()> {
    protocol::write_message(&mut *output.lock().await, message).await
}

#[tokio::main]
async fn main() -> Result<()> {
    let arguments: Vec<String> = std::env::args().collect();
    if let Some(index) = arguments.iter().position(|a| a == "--launch-marker") {
        std::fs::write(&arguments[index + 1], "fixture launched")?;
    }
    if std::env::args().any(|a| a == "--exit-immediately") {
        return Ok(());
    }
    if std::env::args().any(|a| a == "--hang") {
        std::future::pending::<()>().await;
    }
    eprintln!("fixture stderr: secret diagnostic must never enter recording or protocol");
    let output = Arc::new(Mutex::new(tokio::io::stdout()));
    if arguments.iter().any(|a| a == "--server-request") {
        send(
            &output,
            &json!({"jsonrpc":"2.0","id":"server-1","method":"ping"}),
        )
        .await?;
    }
    let mut input = BufReader::new(tokio::io::stdin());
    let mut buffer = Vec::new();
    let mut calls = JoinSet::new();
    while let Some(bytes) = protocol::read_frame(&mut input, &mut buffer).await? {
        let message = protocol::parse(&bytes)?;
        if message.get("method").is_none() {
            continue;
        }
        if message.get("id").is_none() {
            if message["method"] == "notifications/initialized" {
                send(&output, &json!({"jsonrpc":"2.0","method":"notifications/fixture/ready","params":{"count":1}})).await?;
            }
            continue;
        }
        let output = Arc::clone(&output);
        calls.spawn(async move {
            let result = match message["method"].as_str() {
                Some("initialize") => json!({"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"blackbox-fixture","version":"0.1.0"}}),
                Some("ping") => json!({}),
                Some("tools/list") => json!({"tools":[
                    {"name":"add","inputSchema":{"type":"object","properties":{"a":{"type":"number"},"b":{"type":"number"},"delay_ms":{"type":"integer"}},"required":["a","b"]}},
                    {"name":"echo","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}
                ]}),
                Some("tools/call") => {
                    let args = &message["params"]["arguments"];
                    let delay = args["delay_ms"].as_u64().unwrap_or(0).min(1000);
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    match message["params"]["name"].as_str() {
                        Some("add") => json!({"content":[],"structuredContent":{"sum":args["a"].as_f64().unwrap_or(0.0) + args["b"].as_f64().unwrap_or(0.0)},"isError":false}),
                        Some("echo") => json!({"content":[{"type":"text","text":args["text"]}],"isError":false}),
                        _ => {
                            send(&output, &json!({"jsonrpc":"2.0","id":message["id"],"error":{"code":-32602,"message":"Unknown fixture tool"}})).await?;
                            return Ok::<(), anyhow::Error>(());
                        }
                    }
                }
                _ => {
                    send(&output, &json!({"jsonrpc":"2.0","id":message["id"],"error":{"code":-32601,"message":"Method not found"}})).await?;
                    return Ok(());
                }
            };
            send(&output, &json!({"jsonrpc":"2.0","id":message["id"],"result":result})).await
        });
    }
    while let Some(result) = calls.join_next().await {
        result??;
    }
    Ok(())
}
