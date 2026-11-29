// Live Fuchsia Hardware & Device Tree Introspection (`devices`, `lspci`, `lsusb`, `hw dump`).
//
// Queries `fuchsia.driver.development.Manager::GetNodeInfo` to enumerate every PCI, USB,
// ACPI, and platform node in the live Zircon driver topology — including exact PCI VID:DID,
// class/subclass, bound driver URL, running/quarantined state, and unbound hardware nodes.

use anyhow::{Context, Result};
use fidl::endpoints::create_proxy;
use fidl_fuchsia_driver_development as fdd;
use fidl_fuchsia_driver_framework as fdf;
use fuchsia_component::client::connect_to_protocol;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::io::Write as _;

pub const HW_REPORT_PATH: &str = "/data/hw-report.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeviceNode {
    pub moniker: String,
    pub bus: String,
    pub slot: String,
    pub vid_did: String,
    pub vendor: String,
    pub class_desc: String,
    pub driver: String,
    pub driver_url: String,
    pub running: bool,
    pub quarantined: bool,
    pub props: Map<String, Value>,
}

fn vendor_name(vid: u32) -> &'static str {
    match vid {
        0x8086 => "Intel",
        0x10ec => "Realtek",
        0x14e4 => "Broadcom",
        0x168c => "Atheros/Qualcomm",
        0x10de => "NVIDIA",
        0x1002 | 0x1022 => "AMD",
        0x1af4 => "Virtio",
        0x1234 => "QEMU",
        0x1b36 => "RedHat/QEMU",
        0x17aa => "Lenovo",
        0x1912 => "Renesas",
        0x14c3 => "MediaTek",
        _ => "Unknown",
    }
}

fn pci_class_desc(class: u32, subclass: u32, iface: Option<u32>) -> String {
    match (class, subclass, iface) {
        (0x01, 0x06, _) => "Storage/SATA-AHCI".to_string(),
        (0x01, 0x08, _) => "Storage/NVMe".to_string(),
        (0x01, _, _) => format!("Storage/{subclass:02x}"),
        (0x02, 0x00, _) => "Network/Ethernet".to_string(),
        (0x02, 0x80, _) => "Network/Wi-Fi".to_string(),
        (0x02, _, _) => format!("Network/{subclass:02x}"),
        (0x03, 0x00, _) => "Display/VGA".to_string(),
        (0x03, 0x02, _) => "Display/3D".to_string(),
        (0x03, _, _) => format!("Display/{subclass:02x}"),
        (0x04, 0x03, _) => "Audio/Intel-HDA".to_string(),
        (0x04, _, _) => format!("Multimedia/{subclass:02x}"),
        (0x06, 0x00, _) => "Bridge/Host".to_string(),
        (0x06, 0x01, _) => "Bridge/ISA-LPC".to_string(),
        (0x06, 0x04, _) => "Bridge/PCI-PCI".to_string(),
        (0x06, _, _) => format!("Bridge/{subclass:02x}"),
        (0x07, 0x80, _) => "Comm/Intel-MEI".to_string(),
        (0x08, 0x05, _) => "System/SDHCI".to_string(),
        (0x08, _, _) => format!("System/{subclass:02x}"),
        (0x0c, 0x03, Some(0x20)) => "USB/EHCI-2.0".to_string(),
        (0x0c, 0x03, Some(0x30)) => "USB/xHCI-3.0".to_string(),
        (0x0c, 0x03, _) => "USB/Controller".to_string(),
        (0x0c, 0x05, _) => "Serial/SMBus".to_string(),
        (0x0c, _, _) => format!("Serial/{subclass:02x}"),
        (0xff, _, _) => "Vendor-Specific".to_string(),
        _ => format!("{class:02x}:{subclass:02x}"),
    }
}

fn prop_u32(props: &Map<String, Value>, keys: &[&str]) -> Option<u32> {
    for k in keys {
        if let Some(v) = props.get(*k) {
            if let Some(n) = v.as_u64() {
                return Some(n as u32);
            }
            if let Some(s) = v.as_str() {
                if let Some(hex) = s.strip_prefix("0x")
                    && let Ok(n) = u32::from_str_radix(hex, 16)
                {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn prop_str<'a>(props: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(s) = props.get(*k).and_then(|v| v.as_str()) {
            return Some(s);
        }
    }
    None
}

fn short_driver_name(url: &str) -> String {
    if url.is_empty() {
        return "unbound".to_string();
    }
    if let Some((_, frag)) = url.rsplit_once('/') {
        frag.trim_end_matches(".cm").to_string()
    } else if let Some((_, frag)) = url.rsplit_once('#') {
        frag.trim_end_matches(".cm").to_string()
    } else {
        url.to_string()
    }
}

fn extract_pci_slot(moniker: &str) -> String {
    for seg in moniker.split('.').rev() {
        if seg.len() >= 7 && seg.chars().all(|c| c.is_ascii_hexdigit() || c == '_') && seg.contains('_') {
            return seg.replace('_', ":");
        }
    }
    String::new()
}

pub async fn collect_device_tree() -> Result<Vec<DeviceNode>> {
    let mgr = connect_to_protocol::<fdd::ManagerMarker>()
        .context("connect fuchsia.driver.development.Manager")?;
    let (iter, server_end) = create_proxy::<fdd::NodeInfoIteratorMarker>();
    mgr.get_node_info(&[], server_end, false)
        .context("Manager.GetNodeInfo")?;

    let mut nodes: Vec<DeviceNode> = Vec::new();
    loop {
        let batch = iter.get_next().await.context("NodeInfoIterator.GetNext")?;
        if batch.is_empty() {
            break;
        }
        for info in batch {
            let moniker = info
                .moniker
                .or(info.topological_path)
                .unwrap_or_else(|| format!("node#{}", info.id.unwrap_or(0)));
            let driver_url = info.bound_driver_url.unwrap_or_default();
            let driver = short_driver_name(&driver_url);
            let running = info.is_running.unwrap_or(!driver_url.is_empty());
            let quarantined = info.quarantined.unwrap_or(false);

            let mut props = Map::new();
            if let Some(plist) = info.node_property_list {
                for p in plist {
                    let val = match p.value {
                        fdf::NodePropertyValue::IntValue(n) => json!(n),
                        fdf::NodePropertyValue::StringValue(s) => json!(s),
                        fdf::NodePropertyValue::BoolValue(b) => json!(b),
                        fdf::NodePropertyValue::EnumValue(e) => json!(e),
                        _ => json!(null),
                    };
                    props.insert(p.key, val);
                }
            }

            let pci_vid = prop_u32(&props, &["fuchsia.BIND_PCI_VID", "fuchsia.pci.BIND_PCI_VID"]);
            let pci_did = prop_u32(&props, &["fuchsia.BIND_PCI_DID", "fuchsia.pci.BIND_PCI_DID"]);
            let pci_cls = prop_u32(&props, &["fuchsia.BIND_PCI_CLASS", "fuchsia.pci.BIND_PCI_CLASS"]);
            let pci_sub = prop_u32(&props, &["fuchsia.BIND_PCI_SUBCLASS", "fuchsia.pci.BIND_PCI_SUBCLASS"]);
            let pci_if = prop_u32(&props, &["fuchsia.BIND_PCI_INTERFACE", "fuchsia.pci.BIND_PCI_INTERFACE"]);

            let usb_vid = prop_u32(&props, &["fuchsia.BIND_USB_VID", "fuchsia.usb.BIND_USB_VID"]);
            let usb_pid = prop_u32(&props, &["fuchsia.BIND_USB_PID", "fuchsia.usb.BIND_USB_PID"]);
            let usb_cls = prop_u32(&props, &["fuchsia.BIND_USB_CLASS", "fuchsia.usb.BIND_USB_CLASS"]);

            let acpi_hid = prop_str(&props, &["fuchsia.acpi.hid", "fuchsia.acpi.HID"]);

            let (bus, slot, vid_did, vendor, class_desc) = if let (Some(v), Some(d)) = (pci_vid, pci_did) {
                (
                    "pci".to_string(),
                    extract_pci_slot(&moniker),
                    format!("{v:04x}:{d:04x}"),
                    vendor_name(v).to_string(),
                    pci_class_desc(pci_cls.unwrap_or(0), pci_sub.unwrap_or(0), pci_if),
                )
            } else if let (Some(v), Some(p)) = (usb_vid, usb_pid) {
                (
                    "usb".to_string(),
                    String::new(),
                    format!("{v:04x}:{p:04x}"),
                    vendor_name(v).to_string(),
                    format!("USB class 0x{:02x}", usb_cls.unwrap_or(0)),
                )
            } else if let Some(hid) = acpi_hid {
                (
                    "acpi".to_string(),
                    String::new(),
                    hid.to_string(),
                    "ACPI".to_string(),
                    "ACPI device".to_string(),
                )
            } else {
                (
                    "platform".to_string(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                )
            };

            nodes.push(DeviceNode {
                moniker,
                bus,
                slot,
                vid_did,
                vendor,
                class_desc,
                driver,
                driver_url,
                running,
                quarantined,
                props,
            });
        }
    }
    nodes.sort_by(|a, b| a.moniker.cmp(&b.moniker));
    Ok(nodes)
}

pub fn pci_rows(nodes: &[DeviceNode]) -> Value {
    let mut seen = std::collections::HashSet::new();
    let mut rows = Vec::new();
    for n in nodes {
        if n.bus != "pci" {
            continue;
        }
        // Deduplicate raw PCI node + composite child for the same slot/VID:DID when driver is bound on child
        let key = format!("{}|{}|{}", n.slot, n.vid_did, n.driver);
        if !seen.insert(key) {
            continue;
        }
        rows.push(json!({
            "slot": n.slot,
            "vid_did": n.vid_did,
            "vendor": n.vendor,
            "class": n.class_desc,
            "driver": n.driver,
            "running": n.running,
            "moniker": n.moniker,
        }));
    }
    Value::Array(rows)
}

pub fn usb_rows(nodes: &[DeviceNode]) -> Value {
    let rows: Vec<Value> = nodes
        .iter()
        .filter(|n| n.bus == "usb")
        .map(|n| {
            json!({
                "vid_pid": n.vid_did,
                "vendor": n.vendor,
                "class": n.class_desc,
                "driver": n.driver,
                "running": n.running,
                "moniker": n.moniker,
            })
        })
        .collect();
    Value::Array(rows)
}

pub fn unbound_rows(nodes: &[DeviceNode]) -> Value {
    let rows: Vec<Value> = nodes
        .iter()
        .filter(|n| n.driver == "unbound" && (n.bus == "pci" || n.bus == "usb" || n.bus == "acpi"))
        .map(|n| {
            json!({
                "bus": n.bus,
                "slot": n.slot,
                "id": n.vid_did,
                "vendor": n.vendor,
                "class": n.class_desc,
                "moniker": n.moniker,
            })
        })
        .collect();
    Value::Array(rows)
}

pub fn all_rows(nodes: &[DeviceNode]) -> Value {
    let rows: Vec<Value> = nodes
        .iter()
        .map(|n| {
            json!({
                "bus": n.bus,
                "id": n.vid_did,
                "class": n.class_desc,
                "driver": n.driver,
                "running": n.running,
                "moniker": n.moniker,
            })
        })
        .collect();
    Value::Array(rows)
}

pub fn write_hw_report(nodes: &[DeviceNode]) -> Result<Value> {
    let report = json!({
        "arch": std::env::consts::ARCH,
        "total_nodes": nodes.len(),
        "pci": pci_rows(nodes),
        "usb": usb_rows(nodes),
        "unbound": unbound_rows(nodes),
        "nodes": nodes,
    });
    let bytes = serde_json::to_vec_pretty(&report)?;
    let mut f = std::fs::File::create(HW_REPORT_PATH)
        .with_context(|| format!("create {HW_REPORT_PATH}"))?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    Ok(json!({
        "ok": true,
        "saved": HW_REPORT_PATH,
        "bytes": bytes.len(),
        "total_nodes": nodes.len(),
        "pci_count": report["pci"].as_array().map(|a| a.len()).unwrap_or(0),
        "usb_count": report["usb"].as_array().map(|a| a.len()).unwrap_or(0),
        "unbound_count": report["unbound"].as_array().map(|a| a.len()).unwrap_or(0),
        "hint": "Fetch via `fs cat /data/hw-report.json`, `ssh hirsel@<ip> 'lspci'`, or `curl http://<ip>:7780/_hirsel/devices`",
    }))
}
