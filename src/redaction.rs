use std::collections::HashSet;

use serde_json::Value;

pub(crate) const MARKER: &str = "[REDACTED]";

fn sensitive_key(key: &str) -> bool {
    let key: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "passwd",
        "authorization",
        "apikey",
        "credential",
        "cookie",
        "privatekey",
        "accesskey",
    ]
    .iter()
    .any(|needle| key.contains(needle))
}

fn identifier(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 128
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./:-".contains(&b))
}

/// A conservative allowlist, not a credential-pattern guessing system.
/// Application string values are always removed. Structural protocol labels
/// (method, tool name, version and schema type/required) are considered public.
#[derive(Default)]
pub struct Redactor {
    known_secrets: Vec<String>,
}

impl Redactor {
    pub fn from_environment() -> Self {
        Self {
            known_secrets: std::env::vars_os()
                .filter_map(|(key, value)| {
                    let value = value.into_string().ok()?;
                    (sensitive_key(&key.to_string_lossy()) && value.len() >= 4).then_some(value)
                })
                .collect(),
        }
    }

    pub fn redact(&self, value: &mut Value) -> usize {
        self.visit(value, &mut Vec::new(), &HashSet::new())
    }

    pub(crate) fn contains_secret(&self, text: &str) -> bool {
        self.known_secrets
            .iter()
            .any(|secret| text.contains(secret))
    }

    /// Only for validated synthetic declarations, after exact message matching.
    /// Sensitive keys and known environment values still always take priority.
    pub(crate) fn redact_declared(&self, value: &mut Value, pointers: &[String]) -> usize {
        let paths = pointers
            .iter()
            .map(|p| {
                p[1..]
                    .split('/')
                    .map(|s| s.replace("~1", "/").replace("~0", "~"))
                    .collect()
            })
            .collect();
        self.visit(value, &mut Vec::new(), &paths)
    }

    fn visit(
        &self,
        value: &mut Value,
        path: &mut Vec<String>,
        declared: &HashSet<Vec<String>>,
    ) -> usize {
        match value {
            Value::Object(object) => object
                .iter_mut()
                .map(|(key, value)| {
                    if sensitive_key(key) {
                        *value = Value::String(MARKER.into());
                        1
                    } else {
                        path.push(key.clone());
                        let count = self.visit(value, path, declared);
                        path.pop();
                        count
                    }
                })
                .sum(),
            Value::Array(values) => values
                .iter_mut()
                .enumerate()
                .map(|(i, value)| {
                    path.push(i.to_string());
                    let count = self.visit(value, path, declared);
                    path.pop();
                    count
                })
                .sum(),
            Value::String(text) => {
                let p: Vec<&str> = path.iter().map(String::as_str).collect();
                let public =
                    matches!(
                        p.as_slice(),
                        ["jsonrpc"]
                            | ["id"]
                            | ["method"]
                            | ["params", "protocolVersion"]
                            | ["params", "clientInfo", "name" | "version"]
                            | ["params", "name"]
                            | ["result", "protocolVersion"]
                            | ["result", "serverInfo", "name" | "version"]
                            | ["result", "tools", _, "name"]
                    ) || (matches!(p.as_slice(), ["result", "tools", _, "inputSchema", ..])
                        && (p.last() == Some(&"type")
                            || p.get(p.len().saturating_sub(2)) == Some(&"required")));
                if (!(public && identifier(text)) && !declared.contains(&*path))
                    || self.contains_secret(text)
                {
                    *value = Value::String(MARKER.into());
                    1
                } else {
                    0
                }
            }
            _ => 0,
        }
    }
}
