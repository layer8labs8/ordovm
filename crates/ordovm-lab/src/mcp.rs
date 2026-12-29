//! One MCP server for all devices of the lab.
//!
//! Offers the tools of a single device (see `ordovm_ai::mcp`), each with an optional
//! `device` argument, and tools to list, start and stop devices.

use crate::{DeviceStatus, DeviceView, LabClient, LabError};
use ordovm_ai::mcp::handle_mcp_request;
use ordovm_ai::{AgentRuntime, DeferredRuntime};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::time::Duration;

const START_TIMEOUT: Duration = Duration::from_secs(170);

/// Handles MCP requests, connecting to the lab when a tool first needs it.
pub struct LabMcp<F> {
    connect: F,
    client: Option<LabClient>,
}

impl<F: FnMut() -> Result<LabClient, LabError>> LabMcp<F> {
    pub fn new(connect: F) -> Self {
        Self { connect, client: None }
    }

    fn client(&mut self) -> Result<LabClient, LabError> {
        // The lab may have been restarted since the last call.
        if let Some(client) = self.client.take().filter(|c| c.view().is_ok()) {
            self.client = Some(client);
        } else {
            self.client = Some((self.connect)()?);
        }
        Ok(self.client.clone().expect("set above"))
    }

    pub fn handle(&mut self, request: &Value) -> Option<Value> {
        let method = request["method"].as_str().unwrap_or("");
        if method != "tools/call" {
            // Nothing but tool calls needs a device.
            let mut none = DeferredRuntime::<Box<dyn AgentRuntime>>::spawn(|| Err("no device".into()));
            let mut answer = handle_mcp_request(request, &mut none)?;
            if method == "tools/list" {
                if let Some(tools) = answer["result"]["tools"].as_array_mut() {
                    add_lab_tools(tools);
                }
            }
            return Some(answer);
        }
        let id = request.get("id")?.clone();
        let result = match self.call(request) {
            Ok(Answer::Text(text)) => json!({ "content": [{ "type": "text", "text": text }] }),
            Ok(Answer::Response(response)) => return response,
            Err(e) => json!({ "content": [{ "type": "text", "text": e.to_string() }], "isError": true }),
        };
        Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    fn call(&mut self, request: &Value) -> Result<Answer, LabError> {
        let client = self.client()?;
        let device = request["params"]["arguments"]["device"].as_str();
        let named = || device.ok_or_else(|| LabError::Device("missing `device`".into()));
        match request["params"]["name"].as_str().unwrap_or("") {
            "lab_devices" => {
                let view = client.view()?;
                Ok(Answer::Text(serde_json::to_string_pretty(&view).unwrap_or_default()))
            }
            "lab_start" => {
                let name = &listed(&client, named()?, true)?;
                client.start(name)?;
                let device = client.wait_running(name, START_TIMEOUT)?;
                Ok(Answer::Text(format!("`{name}` runs (started in {} ms)", device.boot_ms.unwrap_or(0))))
            }
            "lab_stop" => {
                let name = &listed(&client, named()?, true)?;
                client.stop(name)?;
                Ok(Answer::Text(format!("`{name}` stopped")))
            }
            _ => {
                let name = match device {
                    Some(name) => listed(&client, name, false)?,
                    None => only_running(&client)?,
                };
                Ok(Answer::Response(handle_mcp_request(request, &mut client.runtime(&name)?)))
            }
        }
    }

    /// Serve line-delimited JSON-RPC until `reader` ends.
    pub fn serve(&mut self, reader: &mut impl BufRead, writer: &mut impl Write) -> io::Result<()> {
        let mut line = String::new();
        while reader.read_line(&mut line)? != 0 {
            if let Ok(request) = serde_json::from_str::<Value>(line.trim()) {
                if let Some(answer) = self.handle(&request) {
                    writeln!(writer, "{answer}")?;
                    writer.flush()?;
                }
            }
            line.clear();
        }
        Ok(())
    }
}

enum Answer {
    Text(String),
    Response(Option<Value>),
}

/// The device that a program asks for, if the lab has it. The tools for a running one are those
/// of Android; Linux machines (`with_vms`) are only started and stopped.
fn listed(client: &LabClient, name: &str, with_vms: bool) -> Result<String, LabError> {
    let view = client.view()?;
    let has = |list: &[DeviceView]| list.iter().any(|d| d.name == name);
    if has(&view.devices) || with_vms && has(&view.vms) {
        return Ok(name.into());
    }
    let shown = name.escape_debug();
    Err(LabError::Device(match has(&view.vms) {
        true => format!("`{shown}` is a Linux machine; this tool is for Android devices"),
        false => format!("no device named `{shown}`; `lab_devices` lists them"),
    }))
}

fn only_running(client: &LabClient) -> Result<String, LabError> {
    let devices = client.view()?.devices;
    let names = |running: bool| -> Vec<&str> {
        let wanted = devices.iter().filter(|d| !running || d.status == DeviceStatus::Running);
        wanted.map(|d| d.name.as_str()).collect()
    };
    match names(true).as_slice() {
        [only] => Ok(only.to_string()),
        [] => Err(LabError::Device(format!(
            "no device is running; start one with `lab_start` (devices: {})",
            names(false).join(", ")
        ))),
        several => Err(LabError::Device(format!("name a `device`: {} are running", several.join(", ")))),
    }
}

fn add_lab_tools(tools: &mut Vec<Value>) {
    for tool in tools.iter_mut() {
        tool["inputSchema"]["properties"]["device"] = json!({
            "type": "string",
            "description": "Device name from `lab_devices`; optional while only one device runs."
        });
    }
    let with_device = json!({
        "type": "object",
        "properties": { "device": { "type": "string" } },
        "required": ["device"]
    });
    tools.extend([
        json!({
            "name": "lab_devices",
            "description": "List all Android devices of this computer with their state, and the free host memory.",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "lab_start",
            "description": "Start an Android device and wait until it is ready. Several devices can run at once.",
            "inputSchema": with_device
        }),
        json!({
            "name": "lab_stop",
            "description": "Shut an Android device down and free its memory.",
            "inputSchema": with_device
        }),
    ]);
}
