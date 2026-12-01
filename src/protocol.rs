use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

pub const MAX_FRAME: usize = 1024 * 1024;

/// Cancellation safe: accumulated bytes live outside this future.
pub async fn read_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    pending: &mut Vec<u8>,
) -> Result<Option<Vec<u8>>> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            ensure!(pending.is_empty(), "unterminated JSON-RPC frame");
            return Ok(None);
        }
        let newline = available.iter().position(|b| *b == b'\n');
        let count = newline.map_or(available.len(), |n| n + 1);
        ensure!(
            pending.len() + count <= MAX_FRAME,
            "frame exceeds 1 MiB limit"
        );
        pending.extend_from_slice(&available[..count]);
        reader.consume(count);
        if newline.is_some() {
            return Ok(Some(std::mem::take(pending)));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Id {
    String(String),
    Number(String),
}

pub fn id(message: &Value) -> Result<Option<Id>> {
    match message.get("id") {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(Id::String(s.clone()))),
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => Ok(Some(Id::Number(n.to_string()))),
        _ => bail!("request IDs must be strings or integers"),
    }
}

pub fn parse(bytes: &[u8]) -> Result<Value> {
    // Do not include parser snippets: they could contain credentials.
    let message = crate::strict_json::parse(bytes)
        .map_err(|_| anyhow::anyhow!("invalid JSON-RPC JSON (malformed or ambiguous)"))?;
    validate(&message)?;
    Ok(message)
}

pub fn validate(message: &Value) -> Result<()> {
    ensure!(message.is_object(), "JSON-RPC batches are unsupported");
    ensure!(
        message.get("jsonrpc") == Some(&json!("2.0")),
        "expected JSON-RPC 2.0"
    );
    let request_id = id(message)?;
    if let Some(method) = message.get("method") {
        ensure!(method.is_string(), "method must be a string");
        ensure!(
            message.get("result").is_none() && message.get("error").is_none(),
            "mixed JSON-RPC message"
        );
        if let Some(params) = message.get("params") {
            ensure!(
                params.is_object() || params.is_array(),
                "params must be structured"
            );
        }
    } else {
        ensure!(request_id.is_some(), "response has no ID");
        ensure!(
            message.get("result").is_some() ^ message.get("error").is_some(),
            "response must have result or error"
        );
        if let Some(error) = message.get("error") {
            ensure!(
                error.get("code").is_some_and(Value::is_i64)
                    && error.get("message").is_some_and(Value::is_string),
                "invalid JSON-RPC error"
            );
        }
    }
    Ok(())
}

/// serde_json's default Map uses sorted keys recursively; arrays retain order.
/// Missing params and an empty object remain distinct. No float coercion.
pub fn signature(message: &Value) -> Value {
    let mut signature = message.clone();
    if let Some(object) = signature.as_object_mut() {
        object.remove("id");
    }
    signature
}

pub async fn write_message<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}
