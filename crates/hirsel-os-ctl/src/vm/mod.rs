//! Operator CLI subcommands (`hirsel-os-ctl vm ...`) for managing persistent
//! Tier 2 Linux MicroVMs, declarative VM specs, networking, logs, and SSH access.

mod commands;
use commands::{cmd_vm_console, cmd_vm_exec, cmd_vm_logs, cmd_vm_ls, cmd_vm_ssh, cmd_vm_start};

use crate::{Transport, ensure_uploaded};
use hirsel_proto::{
    PortForward, Request, Response, RunTarget, VmNetSpec, VmSpec, VmStatus, VmSummary,
};
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

fn parse_ipv4(s: &str) -> Result<[u8; 4], String> {
    let parts: Vec<&str> = s.trim().split('.').collect();
    if parts.len() != 4 {
        return Err(format!("invalid IPv4 address `{s}`"));
    }
    let mut out = [0u8; 4];
    for (i, p) in parts.iter().enumerate() {
        out[i] = p
            .parse::<u8>()
            .map_err(|_| format!("invalid IPv4 octet `{p}` in `{s}`"))?;
    }
    Ok(out)
}

fn parse_cidr(s: &str) -> Result<([u8; 4], u8), String> {
    if let Some((ip_s, pfx_s)) = s.split_once('/') {
        let ip = parse_ipv4(ip_s)?;
        let pfx = pfx_s
            .parse::<u8>()
            .map_err(|_| format!("invalid prefix `{pfx_s}` in `{s}`"))?;
        Ok((ip, pfx))
    } else {
        Ok((parse_ipv4(s)?, 24))
    }
}

fn parse_port_forward(s: &str) -> Result<PortForward, String> {
    let (h, g) = s
        .split_once(':')
        .ok_or_else(|| format!("expected HOST_PORT:GUEST_PORT, got `{s}`"))?;
    let host_port = h
        .trim()
        .parse::<u16>()
        .map_err(|_| format!("invalid host port `{h}`"))?;
    let guest_port = g
        .trim()
        .parse::<u16>()
        .map_err(|_| format!("invalid guest port `{g}`"))?;
    Ok(PortForward {
        host_port,
        guest_port,
    })
}

fn parse_mac(s: &str) -> Result<[u8; 6], String> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    if parts.len() != 6 {
        return Err(format!("invalid MAC address `{s}`"));
    }
    let mut out = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        out[i] = u8::from_str_radix(p, 16)
            .map_err(|_| format!("invalid MAC byte `{p}` in `{s}`"))?;
    }
    Ok(out)
}

#[derive(Default)]
struct FileVmSpec {
    name: Option<String>,
    kernel: Option<String>,
    initrd: Option<String>,
    ram_mib: Option<u32>,
    vcpus: Option<u8>,
    disk: Option<String>,
    image: Option<String>,
    autostart: bool,
    cmdline: Option<String>,
    guest_ip: Option<String>,
    gateway_ip: Option<String>,
    mac: Option<String>,
    ssh_port: Option<u16>,
    ports: Vec<PortForward>,
    no_net: bool,
}

fn parse_spec_file(path: &Path) -> Result<FileVmSpec, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("failed to read VM spec {}: {e}", path.display()))?;
    let mut spec = FileVmSpec::default();
    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        let Some((k, v_raw)) = line.split_once('=') else {
            return Err(format!(
                "{}:{}: expected `key = value`",
                path.display(),
                lineno + 1
            ));
        };
        let key = k.trim();
        let val = v_raw.trim().trim_matches('"').trim_matches('\'').to_owned();
        match key {
            "name" => spec.name = Some(val),
            "kernel" => spec.kernel = Some(val),
            "initrd" => spec.initrd = Some(val),
            "ram_mib" => {
                spec.ram_mib = Some(
                    val.parse::<u32>()
                        .map_err(|_| format!("invalid ram_mib `{val}`"))?,
                )
            }
            "vcpus" => {
                spec.vcpus = Some(
                    val.parse::<u8>()
                        .map_err(|_| format!("invalid vcpus `{val}`"))?,
                )
            }
            "disk" => spec.disk = Some(val),
            "image" => spec.image = Some(val),
            "autostart" => spec.autostart = val == "true" || val == "1",
            "cmdline" => spec.cmdline = Some(val),
            "guest_ip" => spec.guest_ip = Some(val),
            "gateway_ip" => spec.gateway_ip = Some(val),
            "mac" => spec.mac = Some(val),
            "ssh_port" => {
                spec.ssh_port = Some(
                    val.parse::<u16>()
                        .map_err(|_| format!("invalid ssh_port `{val}`"))?,
                )
            }
            "port" => spec.ports.push(parse_port_forward(&val)?),
            "ports" => {
                for item in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    spec.ports.push(parse_port_forward(item)?);
                }
            }
            "no_net" => spec.no_net = val == "true" || val == "1",
            other => {
                return Err(format!(
                    "{}:{}: unknown VM spec field `{other}`",
                    path.display(),
                    lineno + 1
                ));
            }
        }
    }
    Ok(spec)
}

fn fmt_ip(ip: [u8; 4]) -> String {
    format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3])
}

fn fmt_mac(m: [u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        m[0], m[1], m[2], m[3], m[4], m[5]
    )
}

fn print_summary_detail(s: &VmSummary) {
    println!("VM `{}` ({}):", s.id, s.status.as_str());
    println!("  vcpus:      {}", s.vcpus);
    println!("  ram_mib:    {} MiB", s.ram_mib);
    println!(
        "  disk:       {} (blk reads={} writes={})",
        if s.disk.is_empty() { "none" } else { &s.disk },
        s.blk_reads,
        s.blk_writes
    );
    println!("  autostart:  {}", s.autostart);
    println!("  uptime_ms:  {} ms", s.uptime_ms);
    println!("  exit_code:  {}", s.exit_code);
    if !s.error.is_empty() {
        println!("  error:      {}", s.error);
    }
    println!("  vm_exits:   io={} mmio={}", s.io_exits, s.mmio_exits);
    if let Some(ref n) = s.net {
        let ports: Vec<String> = n
            .ports
            .iter()
            .map(|p| format!("{}:{}", p.host_port, p.guest_port))
            .collect();
        println!(
            "  network:    guest={}/{} gw={} mac={} ports=[{}]",
            fmt_ip(n.guest_ip),
            n.prefix_len,
            fmt_ip(n.gateway_ip),
            fmt_mac(n.mac),
            ports.join(", ")
        );
        println!(
            "  net_pkts:   rx={} tx={}",
            s.net_rx_packets, s.net_tx_packets
        );
    } else {
        println!("  network:    disabled");
    }
}

pub fn vm_usage() {
    eprintln!(
        "Usage: hirsel-os-ctl [global-opts] vm <subcommand>\n\
         \n\
         Subcommands:\n\
           vm start [options]              Start a persistent managed Linux MicroVM\n\
             --spec FILE                   Load declarative VM spec file (key = value)\n\
             --name ID                     VM name/ID (default: auto-assigned)\n\
             --kernel PATH                 Linux x86-64 vmlinux/bzImage path\n\
             --initrd PATH                 cpio initramfs path\n\
             --ram-mib N                   Guest RAM in MiB (default: 128)\n\
             --vcpus N                     Number of vCPUs 1..8 (default: 1)\n\
             --disk VOLUME                 Attach persistent named volume as /dev/vda\n\
             --image OCI_IMAGE             Build ext4 from Docker/OCI image & attach as /dev/vda\n\
             --autostart                   Persist spec in HRSLFS01 & auto-start on cold boot\n\
             --cmdline STRING              Kernel command line\n\
             --guest-ip IP[/PFX]           Guest eth0 IPv4/CIDR (default: 10.0.3.2/24)\n\
             --gateway-ip IP               Virtual gateway IPv4 (default: 10.0.3.1)\n\
             --mac AA:BB:CC:DD:EE:FF       Guest eth0 MAC address\n\
             --ssh-port PORT               Forward node TCP PORT -> guest :22 (default: 2222, 0=off)\n\
             --port HOST:GUEST             Add extra TCP port forward (repeatable)\n\
             --no-net                      Disable Virtio-Net networking\n\
           vm ls                           List managed VMs\n\
           vm inspect <id>                 Show VM spec, network, disk & live counters\n\
           vm logs <id> [--offset N] [-f]  Read or follow live COM1 serial console logs\n\
           vm console <id>                 Interactive raw-TTY serial console (Ctrl-] to detach)\n\
           vm exec <id> [--timeout-ms MS] -- <cmd...>\n\
                                           Execute command via virtio-console /dev/hvc0 (works without network!)\n\
           vm send <id> <text>             Send text + newline to VM serial console\n\
           vm ssh <id> [-i KEY] [-- CMD]   Open an SSH session directly into the running VM\n\
           vm stop <id>                    Stop a running VM and free its resources/ports\n\
           vm rm <id>                      Remove a stopped VM record & persisted autostart spec"
    );
}

/// Exports a Docker/OCI container image into a standalone ext4 filesystem image using `mkfs.ext4 -d`.
fn build_ext4_from_oci(image: &str, size_mib: u32) -> Result<Vec<u8>, String> {
    let tmp = env::temp_dir().join(format!("hirsel-oci-{}", process::id()));
    let rootfs = tmp.join("rootfs");
    let img_path = tmp.join("rootfs.ext4");
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&rootfs).map_err(|e| format!("mkdir {}: {e}", rootfs.display()))?;

    eprintln!("[hirsel-os-ctl] exporting OCI image `{image}` into {size_mib} MiB ext4...");
    let create_out = Command::new("docker")
        .args(["create", image])
        .output()
        .map_err(|e| format!("failed to run docker create: {e}"))?;
    if !create_out.status.success() {
        let _ = fs::remove_dir_all(&tmp);
        return Err(format!(
            "docker create `{image}` failed: {}",
            String::from_utf8_lossy(&create_out.stderr)
        ));
    }
    let cid = String::from_utf8_lossy(&create_out.stdout).trim().to_owned();
    let tar_path = tmp.join("rootfs.tar");
    let export_status = Command::new("docker")
        .args(["export", "-o", tar_path.to_str().unwrap(), &cid])
        .status()
        .map_err(|e| format!("docker export failed: {e}"))?;
    let _ = Command::new("docker").args(["rm", "-f", &cid]).output();
    if !export_status.success() {
        let _ = fs::remove_dir_all(&tmp);
        return Err(format!("docker export failed with {export_status}"));
    }

    let untar = Command::new("tar")
        .args(["-xf", tar_path.to_str().unwrap(), "-C", rootfs.to_str().unwrap()])
        .status()
        .map_err(|e| format!("tar extract failed: {e}"))?;
    if !untar.success() {
        let _ = fs::remove_dir_all(&tmp);
        return Err(format!("tar extract failed with {untar}"));
    }

    let mkfs_bin = if Path::new("/usr/sbin/mkfs.ext4").is_file() {
        "/usr/sbin/mkfs.ext4"
    } else {
        "mkfs.ext4"
    };
    let mkfs = Command::new(mkfs_bin)
        .args([
            "-q",
            "-F",
            "-d",
            rootfs.to_str().unwrap(),
            img_path.to_str().unwrap(),
            &format!("{size_mib}M"),
        ])
        .status()
        .map_err(|e| format!("mkfs.ext4 failed: {e}"))?;
    if !mkfs.success() {
        let _ = fs::remove_dir_all(&tmp);
        return Err(format!("mkfs.ext4 exited with {mkfs}"));
    }

    let bytes = fs::read(&img_path).map_err(|e| format!("read ext4 image: {e}"))?;
    let _ = fs::remove_dir_all(&tmp);
    Ok(bytes)
}

pub fn handle_vol_command(tx: &mut Transport, mut args: Vec<String>) -> Result<(), String> {
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        eprintln!(
            "Usage: hirsel-os-ctl vol <subcommand>\n\
             \n\
             Subcommands:\n\
               vol create <name> <size-mib> [--from-file PATH | --from-oci IMAGE]\n\
               vol ls\n\
               vol rm <name>"
        );
        return Ok(());
    }
    let sub = args.remove(0);
    match sub.as_str() {
        "create" => {
            if args.len() < 2 {
                return Err(
                    "usage: vol create <name> <size-mib> [--from-file PATH | --from-oci IMAGE]"
                        .into(),
                );
            }
            let name = args.remove(0);
            let size_mib = args
                .remove(0)
                .parse::<u32>()
                .map_err(|_| "invalid size-mib".to_string())?;
            let mut from_file: Option<String> = None;
            let mut from_oci: Option<String> = None;
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "--from-file" if i + 1 < args.len() => {
                        from_file = Some(args[i + 1].clone());
                        i += 2;
                    }
                    "--from-oci" if i + 1 < args.len() => {
                        from_oci = Some(args[i + 1].clone());
                        i += 2;
                    }
                    other => return Err(format!("unknown option `{other}` for `vol create`")),
                }
            }
            let initial_image = if let Some(path) = from_file {
                let bytes = fs::read(&path).map_err(|e| format!("read {path}: {e}"))?;
                let d = ensure_uploaded(tx, &format!("vol-{name}"), &bytes)?;
                Some(RunTarget::Digest(d))
            } else if let Some(image) = from_oci {
                let bytes = build_ext4_from_oci(&image, size_mib)?;
                let d = ensure_uploaded(tx, &format!("oci-{name}"), &bytes)?;
                Some(RunTarget::Digest(d))
            } else {
                None
            };
            match tx.call(&Request::VolumeCreate {
                name,
                size_mib,
                initial_image,
            })? {
                Response::VolumeInfo(v) => {
                    println!(
                        "Volume `{}` created: {} MiB ({} sectors @ {})",
                        v.name, v.size_mib, v.sectors, v.start_sector
                    );
                    Ok(())
                }
                Response::Error { message } => Err(message),
                other => Err(format!("unexpected VolumeCreate response: {other:?}")),
            }
        }
        "ls" | "list" => match tx.call(&Request::VolumeList)? {
            Response::VolumeList(list) => {
                if list.is_empty() {
                    println!("(no persistent volumes)");
                } else {
                    println!("{:<24} {:>8} {:>10} {:>12}", "NAME", "SIZE", "SECTORS", "START_SECTOR");
                    for v in list {
                        println!(
                            "{:<24} {:>6}MiB {:>10} {:>12}",
                            v.name, v.size_mib, v.sectors, v.start_sector
                        );
                    }
                }
                Ok(())
            }
            Response::Error { message } => Err(message),
            other => Err(format!("unexpected VolumeList response: {other:?}")),
        },
        "rm" | "remove" => {
            let name = args.first().ok_or("usage: vol rm <name>")?.clone();
            match tx.call(&Request::VolumeRemove { name: name.clone() })? {
                Response::Ok => {
                    println!("Volume `{name}` removed");
                    Ok(())
                }
                Response::Error { message } => Err(message),
                other => Err(format!("unexpected VolumeRemove response: {other:?}")),
            }
        }
        other => Err(format!("unknown vol subcommand `{other}`")),
    }
}

pub fn handle_vm_command(
    tx: &mut Transport,
    node_addr: &str,
    unix: Option<&str>,
    key: &str,
    mut args: Vec<String>,
) -> Result<(), String> {
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        vm_usage();
        return Ok(());
    }
    let sub = args.remove(0);
    match sub.as_str() {
        "start" => cmd_vm_start(tx, args),
        "ls" | "list" => cmd_vm_ls(tx),
        "inspect" => {
            let id = args.first().ok_or("usage: vm inspect <id>")?;
            match tx.call(&Request::VmInspect { id: id.clone() })? {
                Response::VmInfo(s) => {
                    print_summary_detail(&s);
                    Ok(())
                }
                Response::Error { message } => Err(message),
                other => Err(format!("unexpected response: {other:?}")),
            }
        }
        "logs" => cmd_vm_logs(tx, args),
        "console" => cmd_vm_console(tx, node_addr, unix, key, args),
        "exec" => cmd_vm_exec(tx, args),
        "send" => {
            if args.len() < 2 {
                return Err("usage: vm send <id> <text>".into());
            }
            let id = args.remove(0);
            let mut text = args.join(" ");
            text.push('\n');
            match tx.call(&Request::VmConsoleWrite {
                id,
                data: text.into_bytes(),
            })? {
                Response::Ok => Ok(()),
                Response::Error { message } => Err(message),
                other => Err(format!("unexpected response: {other:?}")),
            }
        }
        "ssh" => cmd_vm_ssh(tx, node_addr, args),
        "stop" => {
            let id = args.first().ok_or("usage: vm stop <id>")?;
            match tx.call(&Request::VmStop { id: id.clone() })? {
                Response::VmInfo(s) => {
                    println!(
                        "VM `{}` stopped (status={}, exit_code={}, uptime={} ms)",
                        s.id,
                        s.status.as_str(),
                        s.exit_code,
                        s.uptime_ms
                    );
                    Ok(())
                }
                Response::Error { message } => Err(message),
                other => Err(format!("unexpected response: {other:?}")),
            }
        }
        "rm" | "remove" => {
            let id = args.first().ok_or("usage: vm rm <id>")?;
            match tx.call(&Request::VmRemove { id: id.clone() })? {
                Response::Ok => {
                    println!("VM `{id}` removed");
                    Ok(())
                }
                Response::Error { message } => Err(message),
                other => Err(format!("unexpected response: {other:?}")),
            }
        }
        other => Err(format!("unknown vm subcommand `{other}` (run `vm --help`)")),
    }
}

