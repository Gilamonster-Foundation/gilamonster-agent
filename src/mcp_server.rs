//! A small MCP server over standard input and output: JSON-RPC, one message per
//! line. gila uses it to give its own model tools.

use std::io::{BufRead, Write};

use anyhow::Result;
use serde_json::{json, Value};

/// A named set of tools.
pub trait Tools {
    fn name(&self) -> &'static str;

    /// What `tools/list` answers.
    fn list(&self) -> Value;

    /// Run one tool.
    ///
    /// # Errors
    /// With a message for the model, which it can act on.
    fn call(&mut self, name: &str, arguments: Value) -> Result<Value>;
}

/// Answer requests until the input closes.
///
/// # Errors
/// When reading or writing a message fails.
pub fn serve(tools: &mut impl Tools, input: impl BufRead, mut output: impl Write) -> Result<()> {
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            // A notification has no id and gets no reply.
            Ok(message) => message
                .get("id")
                .cloned()
                .map(|id| match handle(tools, &message) {
                    Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                    Err((code, message)) => json!({
                        "jsonrpc": "2.0", "id": id,
                        "error": {"code": code, "message": message}
                    }),
                }),
            Err(error) => Some(json!({
                "jsonrpc": "2.0", "id": null,
                "error": {"code": -32700, "message": error.to_string()}
            })),
        };
        if let Some(reply) = reply {
            writeln!(output, "{reply}")?;
            output.flush()?;
        }
    }
    Ok(())
}

fn handle(tools: &mut impl Tools, message: &Value) -> Result<Value, (i64, String)> {
    let params = &message["params"];
    match message["method"].as_str().unwrap_or_default() {
        "initialize" => Ok(json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": tools.name(), "version": env!("CARGO_PKG_VERSION")},
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools.list()})),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            let arguments = match &params["arguments"] {
                Value::Null => json!({}),
                arguments => arguments.clone(),
            };
            // A failed tool is an answer the model can act on, not a protocol error.
            let (text, failed) = match tools.call(name, arguments) {
                Ok(Value::String(text)) => (text, false),
                Ok(value) => (
                    serde_json::to_string_pretty(&value).unwrap_or_default(),
                    false,
                ),
                Err(error) => (format!("{error:#}"), true),
            };
            Ok(json!({"content": [{"type": "text", "text": text}], "isError": failed}))
        }
        other => Err((-32601, format!("unknown method {other:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;

    impl Tools for Echo {
        fn name(&self) -> &'static str {
            "echo"
        }

        fn list(&self) -> Value {
            json!([{"name": "echo"}])
        }

        fn call(&mut self, name: &str, arguments: Value) -> Result<Value> {
            anyhow::ensure!(name == "echo", "no tool {name}");
            Ok(arguments)
        }
    }

    fn replies(input: &str) -> Vec<Value> {
        let mut output = Vec::new();
        serve(&mut Echo, input.as_bytes(), &mut output).unwrap();
        String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn it_introduces_itself_and_runs_tools() {
        let replies = replies(concat!(
            r#"{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}"#,
            "\n",
            r#"{"jsonrpc": "2.0", "method": "notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc": "2.0", "id": "two", "method": "tools/list"}"#,
            "\n",
            r#"{"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "echo", "arguments": {"a": 1}}}"#,
            "\n",
            r#"{"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "other"}}"#,
            "\n",
        ));
        assert_eq!(replies.len(), 4, "a notification gets no reply");
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(replies[1]["id"], "two");
        assert_eq!(replies[1]["result"]["tools"][0]["name"], "echo");
        assert_eq!(replies[2]["result"]["isError"], false);
        assert_eq!(replies[3]["result"]["isError"], true);
        assert_eq!(replies[3]["result"]["content"][0]["text"], "no tool other");
    }

    #[test]
    fn a_bad_message_does_not_end_the_server() {
        let replies = replies(concat!(
            "not json\n\n",
            r#"{"jsonrpc": "2.0", "id": 1, "method": "nonsense"}"#,
            "\n",
            r#"{"jsonrpc": "2.0", "id": 2, "method": "ping"}"#,
            "\n",
        ));
        assert_eq!(replies[0]["error"]["code"], -32700);
        assert_eq!(replies[1]["error"]["code"], -32601);
        assert_eq!(replies[2]["id"], 2);
    }
}
