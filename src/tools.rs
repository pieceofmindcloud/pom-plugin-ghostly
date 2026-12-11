//! This plugin's MCP tools (`tools` in `release/manifest.json`), which the node
//! offers as `ghostly.<name>` to the POM Chat, the coding agents and the other
//! plugins: they reach the operator's paired phone and the network's group.
//!
//! The node calls them as `rpc.tools.call` and gives each 10 s; every Ghostly
//! command here is given 8 s.

use crate::chat::Chat;
use crate::phone::Phone;
use serde_json::{json, Value};
use std::time::Duration;

const MAX_TEXT: usize = 15_000;

/// The MCP result: one text block, `is_error` on a failure.
fn answer(result: Result<Value, String>) -> Value {
    match result {
        Ok(value) => json!({"content": [{"type": "text", "text": value.to_string()}]}),
        Err(error) => json!({"content": [{"type": "text", "text": error}], "is_error": true}),
    }
}

fn text_argument(arguments: &Value) -> Result<&str, String> {
    let text = arguments["text"]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or("text is required")?;
    if text.len() > MAX_TEXT {
        return Err(format!("text is longer than {MAX_TEXT} bytes: send less"));
    }
    Ok(text)
}

pub fn call(phone: &Phone, chat: &Chat, name: &str, arguments: &Value) -> Value {
    answer(match name {
        "send_to_phone" => text_argument(arguments).and_then(|text| phone.send_from_tool(text)),
        "phone_status" => {
            let state = phone.state(false);
            Ok(json!({
                "status": state["status"],
                "name": state["name"],
                "live": state["live"],
            }))
        }
        "send_group_message" => text_argument(arguments).and_then(|text| {
            let group = chat
                .group_id()
                .ok_or("this node is not in the network's Ghostly group yet")?;
            let sent = chat.cli_within(
                &["group", "send", &group, "--stdin"],
                Some(text),
                Duration::from_secs(8),
            )?;
            Ok(json!({"status": "sent", "message": sent["messageId"]}))
        }),
        _ => Err(format!("unknown tool {name}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_tools_have_a_route() {
        let manifest: Value =
            serde_json::from_str(include_str!("../release/manifest.json")).unwrap();
        let names: Vec<&str> = manifest["tools"]["list"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            ["send_to_phone", "phone_status", "send_group_message"]
        );
    }

    #[test]
    fn text_is_required_and_bounded() {
        assert!(text_argument(&json!({"text": "  "})).is_err());
        assert!(text_argument(&json!({})).is_err());
        assert_eq!(text_argument(&json!({"text": " hi "})).unwrap(), "hi");
        assert!(text_argument(&json!({"text": "x".repeat(MAX_TEXT + 1)})).is_err());
        assert_eq!(answer(Err("no".into()))["is_error"], true);
    }
}
