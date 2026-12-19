//! Request/response types shared between the GUI and the in-process device
//! manager. Historically these travelled over a named pipe; since v0.3.0 the
//! GUI calls [`crate::manager::DeviceManager::dispatch`] directly and the types
//! are just the command envelope.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    #[serde(default)]
    pub id: u64,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    #[serde(default)]
    pub id: u64,
    pub ok: bool,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub data: Option<Value>,
}

impl Response {
    pub fn ok(id: u64, message: impl Into<String>, data: Option<Value>) -> Self {
        Self { id, ok: true, message: message.into(), data }
    }

    pub fn err(id: u64, message: impl Into<String>) -> Self {
        Self { id, ok: false, message: message.into(), data: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trip_json() {
        let req = Request { id: 7, command: "anc".into(), args: vec!["anc".into()] };
        let line = serde_json::to_string(&req).unwrap();
        assert_eq!(line, r#"{"id":7,"command":"anc","args":["anc"]}"#);
        let back: Request = serde_json::from_str(&line).unwrap();
        assert_eq!(back.command, "anc");
        let resp = Response::ok(7, "done", Some(serde_json::json!({"a": 1})));
        let s = serde_json::to_string(&resp).unwrap();
        let back: Response = serde_json::from_str(&s).unwrap();
        assert!(back.ok);
        assert_eq!(back.data.unwrap()["a"], 1);
    }
}
