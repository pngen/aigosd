//! Registry of layer decision endpoints.
//!
//! A layer that serves the AGIOS decision interface prints one line on
//! stdout: `AGIOS-ENDPOINT 127.0.0.1:<port>`. AIGOSD records it and writes
//! the current set to `agios-endpoints.json` in its working directory, where
//! the deployment's gate reads it. An entry disappears when that process's
//! stdout closes, so a dead layer is never advertised as reachable.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

pub const ENDPOINTS_FILE: &str = "agios-endpoints.json";
pub const ENDPOINT_PREFIX: &str = "AGIOS-ENDPOINT ";
const REPLACE_ATTEMPTS: u32 = 20;
const REPLACE_RETRY_DELAY: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub pid: u32,
    pub address: SocketAddr,
}

static ENDPOINTS: Mutex<BTreeMap<String, Endpoint>> = Mutex::new(BTreeMap::new());

/// Parses an announcement line. Only IPv4 loopback with a real port is
/// accepted, so a layer can never advertise a non-local address.
pub fn parse_endpoint_line(line: &str) -> Option<SocketAddr> {
    let addr: SocketAddr = line.strip_prefix(ENDPOINT_PREFIX)?.trim().parse().ok()?;
    match addr {
        SocketAddr::V4(v4) if v4.ip().is_loopback() && v4.port() != 0 => Some(addr),
        _ => None,
    }
}

/// Records an announcement from the process with this PID.
pub fn apply_record(map: &mut BTreeMap<String, Endpoint>, process_name: &str, pid: u32, address: SocketAddr) {
    map.insert(process_name.to_string(), Endpoint { pid, address });
}

/// Removes the entry only if it still belongs to this PID, so the closing
/// stdout of an old process cannot erase its restarted successor's entry.
pub fn apply_remove(map: &mut BTreeMap<String, Endpoint>, process_name: &str, pid: u32) -> bool {
    if map.get(process_name).is_some_and(|e| e.pid == pid) {
        map.remove(process_name);
        true
    } else {
        false
    }
}

/// Renders the registry as JSON: process name -> mesh, layer, PID, address.
pub fn render(map: &BTreeMap<String, Endpoint>) -> String {
    let mut endpoints = serde_json::Map::new();
    for (name, endpoint) in map {
        let (mesh, layer) = name
            .strip_prefix("aigosd-")
            .and_then(|rest| rest.split_once('@'))
            .unwrap_or(("", name.as_str()));
        endpoints.insert(
            name.clone(),
            serde_json::json!({
                "mesh": mesh,
                "layer": layer,
                "pid": endpoint.pid,
                "address": endpoint.address.to_string(),
            }),
        );
    }
    let doc = serde_json::json!({ "version": 1, "endpoints": endpoints });
    let mut text = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_string());
    text.push('\n');
    text
}

fn write_file(map: &BTreeMap<String, Endpoint>) -> io::Result<()> {
    let target = Path::new(ENDPOINTS_FILE);
    let temp = Path::new("agios-endpoints.json.tmp");
    fs::write(temp, render(map))?;
    // A gate reading the file can briefly block the replace on Windows.
    let mut last_error = None;
    for _ in 0..REPLACE_ATTEMPTS {
        match fs::rename(temp, target) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                thread::sleep(REPLACE_RETRY_DELAY);
            }
        }
    }
    let _ = fs::remove_file(temp);
    Err(last_error.unwrap_or_else(|| io::Error::other("endpoint file replace failed")))
}

fn update<F: FnOnce(&mut BTreeMap<String, Endpoint>) -> bool>(change: F) -> io::Result<()> {
    let mut map = ENDPOINTS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if change(&mut map) {
        write_file(&map)
    } else {
        Ok(())
    }
}

pub fn record(process_name: &str, pid: u32, address: SocketAddr) -> io::Result<()> {
    update(|map| {
        apply_record(map, process_name, pid, address);
        true
    })
}

pub fn remove(process_name: &str, pid: u32) -> io::Result<()> {
    update(|map| apply_remove(map, process_name, pid))
}

/// Empties the registry and its file (at startup and after shutdown).
pub fn clear() -> io::Result<()> {
    update(|map| {
        map.clear();
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    #[test]
    fn announcements_must_be_ipv4_loopback_with_a_port() {
        assert_eq!(parse_endpoint_line("AGIOS-ENDPOINT 127.0.0.1:5051"), Some(addr(5051)));
        assert_eq!(parse_endpoint_line("AGIOS-ENDPOINT 127.0.0.1:5051  "), Some(addr(5051)));
        for bad in [
            "AGIOS-ENDPOINT 0.0.0.0:5051",
            "AGIOS-ENDPOINT 10.1.2.3:5051",
            "AGIOS-ENDPOINT [::1]:5051",
            "AGIOS-ENDPOINT 127.0.0.1:0",
            "AGIOS-ENDPOINT localhost:5051",
            "agios-endpoint 127.0.0.1:5051",
            "epfc layer running...",
        ] {
            assert_eq!(parse_endpoint_line(bad), None, "accepted {:?}", bad);
        }
    }

    #[test]
    fn a_stale_process_cannot_remove_its_successors_entry() {
        let mut map = BTreeMap::new();
        apply_record(&mut map, "aigosd-mesh1@epfc", 100, addr(5051));
        apply_record(&mut map, "aigosd-mesh1@epfc", 200, addr(6061));
        assert!(!apply_remove(&mut map, "aigosd-mesh1@epfc", 100));
        assert_eq!(map["aigosd-mesh1@epfc"], Endpoint { pid: 200, address: addr(6061) });
        assert!(apply_remove(&mut map, "aigosd-mesh1@epfc", 200));
        assert!(map.is_empty());
    }

    #[test]
    fn render_lists_mesh_layer_pid_and_address() {
        let mut map = BTreeMap::new();
        apply_record(&mut map, "aigosd-mesh1@defg", 42, addr(7071));
        let doc: serde_json::Value = serde_json::from_str(&render(&map)).expect("valid JSON");
        assert_eq!(doc["version"], 1);
        let entry = &doc["endpoints"]["aigosd-mesh1@defg"];
        assert_eq!(entry["mesh"], "mesh1");
        assert_eq!(entry["layer"], "defg");
        assert_eq!(entry["pid"], 42);
        assert_eq!(entry["address"], "127.0.0.1:7071");
        let empty: serde_json::Value = serde_json::from_str(&render(&BTreeMap::new())).unwrap();
        assert_eq!(empty["endpoints"], serde_json::json!({}));
    }
}
