use super::*;

pub(super) fn cmd_vm_start(tx: &mut Transport, args: Vec<String>) -> Result<(), String> {
    let mut spec_file: Option<PathBuf> = None;
    let mut name: Option<String> = None;
    let mut kernel_path: Option<String> = None;
    let mut initrd_path: Option<String> = None;
    let mut ram_mib: Option<u32> = None;
    let mut vcpus: Option<u8> = None;
    let mut disk: Option<String> = None;
    let mut image: Option<String> = None;
    let mut autostart = false;
    let mut cmdline: Option<String> = None;
    let mut guest_ip_str: Option<String> = None;
    let mut gateway_ip_str: Option<String> = None;
    let mut mac_str: Option<String> = None;
    let mut ssh_port: Option<u16> = None;
    let mut extra_ports: Vec<PortForward> = Vec::new();
    let mut no_net = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--spec" if i + 1 < args.len() => {
                spec_file = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--name" if i + 1 < args.len() => {
                name = Some(args[i + 1].clone());
                i += 2;
            }
            "--kernel" if i + 1 < args.len() => {
                kernel_path = Some(args[i + 1].clone());
                i += 2;
            }
            "--initrd" if i + 1 < args.len() => {
                initrd_path = Some(args[i + 1].clone());
                i += 2;
            }
            "--ram-mib" if i + 1 < args.len() => {
                ram_mib = Some(
                    args[i + 1]
                        .parse::<u32>()
                        .map_err(|_| format!("invalid --ram-mib `{}`", args[i + 1]))?,
                );
                i += 2;
            }
            "--vcpus" if i + 1 < args.len() => {
                vcpus = Some(
                    args[i + 1]
                        .parse::<u8>()
                        .map_err(|_| format!("invalid --vcpus `{}`", args[i + 1]))?,
                );
                i += 2;
            }
            "--disk" if i + 1 < args.len() => {
                disk = Some(args[i + 1].clone());
                i += 2;
            }
            "--image" if i + 1 < args.len() => {
                image = Some(args[i + 1].clone());
                i += 2;
            }
            "--autostart" => {
                autostart = true;
                i += 1;
            }
            "--cmdline" if i + 1 < args.len() => {
                cmdline = Some(args[i + 1].clone());
                i += 2;
            }
            "--guest-ip" if i + 1 < args.len() => {
                guest_ip_str = Some(args[i + 1].clone());
                i += 2;
            }
            "--gateway-ip" | "--gw-ip" if i + 1 < args.len() => {
                gateway_ip_str = Some(args[i + 1].clone());
                i += 2;
            }
            "--mac" if i + 1 < args.len() => {
                mac_str = Some(args[i + 1].clone());
                i += 2;
            }
            "--ssh-port" if i + 1 < args.len() => {
                ssh_port = Some(
                    args[i + 1]
                        .parse::<u16>()
                        .map_err(|_| format!("invalid --ssh-port `{}`", args[i + 1]))?,
                );
                i += 2;
            }
            "--port" if i + 1 < args.len() => {
                extra_ports.push(parse_port_forward(&args[i + 1])?);
                i += 2;
            }
            "--no-net" => {
                no_net = true;
                i += 1;
            }
            other => return Err(format!("unknown option `{other}` for `vm start`")),
        }
    }

    let file_spec = match spec_file {
        Some(ref p) => parse_spec_file(p)?,
        None => FileVmSpec::default(),
    };

    let eff_name = name.or(file_spec.name).unwrap_or_default();
    let eff_kernel = kernel_path
        .or(file_spec.kernel)
        .ok_or("missing --kernel PATH (or `kernel = ...` in --spec)")?;
    let eff_initrd = initrd_path.or(file_spec.initrd);
    let eff_ram = ram_mib.or(file_spec.ram_mib).unwrap_or(128);
    let eff_vcpus = vcpus.or(file_spec.vcpus).unwrap_or(1).clamp(1, 8);
    let eff_autostart = autostart || file_spec.autostart;
    let eff_cmdline = cmdline.or(file_spec.cmdline).unwrap_or_default();
    let eff_no_net = no_net || file_spec.no_net;

    // Optional OCI image -> ext4 volume creation.
    let mut eff_disk = disk.or(file_spec.disk);
    if let Some(oci_ref) = image.or(file_spec.image) {
        let vol_name = eff_disk.clone().unwrap_or_else(|| {
            if eff_name.is_empty() {
                "oci-rootfs".into()
            } else {
                format!("{eff_name}-root")
            }
        });
        let ext4_bytes = build_ext4_from_oci(&oci_ref, 32)?;
        let digest = ensure_uploaded(tx, &format!("oci-{vol_name}"), &ext4_bytes)?;
        match tx.call(&Request::VolumeCreate {
            name: vol_name.clone(),
            size_mib: 32,
            initial_image: Some(RunTarget::Digest(digest)),
        })? {
            Response::VolumeInfo(v) => {
                eprintln!(
                    "[hirsel-os-ctl] created OCI volume `{}` ({} MiB)",
                    v.name, v.size_mib
                );
            }
            Response::Error { message } if message.contains("already exists") => {
                eprintln!("[hirsel-os-ctl] reusing existing persistent volume `{vol_name}`");
            }
            Response::Error { message } => return Err(message),
            other => return Err(format!("unexpected VolumeCreate response: {other:?}")),
        }
        eff_disk = Some(vol_name);
    }

    let net = if eff_no_net {
        None
    } else {
        let (guest_ip, prefix_len) = match guest_ip_str.or(file_spec.guest_ip) {
            Some(s) => parse_cidr(&s)?,
            None => ([10, 0, 3, 2], 24),
        };
        let gateway_ip = match gateway_ip_str.or(file_spec.gateway_ip) {
            Some(s) => parse_ipv4(&s)?,
            None => [guest_ip[0], guest_ip[1], guest_ip[2], 1],
        };
        let mac = match mac_str.or(file_spec.mac) {
            Some(s) => parse_mac(&s)?,
            None => [0u8; 6],
        };
        let mut ports = file_spec.ports;
        ports.extend(extra_ports);
        let eff_ssh = ssh_port.or(file_spec.ssh_port).unwrap_or(2222);
        if eff_ssh != 0 && !ports.iter().any(|p| p.host_port == eff_ssh) {
            ports.insert(
                0,
                PortForward {
                    host_port: eff_ssh,
                    guest_port: 22,
                },
            );
        }
        Some(VmNetSpec {
            guest_ip,
            gateway_ip,
            prefix_len,
            mac,
            ports,
        })
    };

    // Upload kernel & optional initrd (content-addressed, 0-byte cache HIT if already on node).
    let kp = Path::new(&eff_kernel);
    let kname = kp
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("vmlinux")
        .to_owned();
    let kbytes = fs::read(kp).map_err(|e| format!("failed to read kernel {}: {e}", kp.display()))?;
    let kdigest = ensure_uploaded(tx, &kname, &kbytes)?;

    let initrd_target = match eff_initrd {
        Some(rd_path) => {
            let rp = Path::new(&rd_path);
            let rname = rp
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("initramfs.cpio")
                .to_owned();
            let rbytes =
                fs::read(rp).map_err(|e| format!("failed to read initrd {}: {e}", rp.display()))?;
            let rdigest = ensure_uploaded(tx, &rname, &rbytes)?;
            Some(RunTarget::Digest(rdigest))
        }
        None => None,
    };

    let spec = VmSpec {
        name: eff_name,
        kernel: RunTarget::Digest(kdigest),
        initrd: initrd_target,
        ram_mib: eff_ram,
        vcpus: eff_vcpus,
        cmdline: eff_cmdline,
        net,
        disk: eff_disk,
        autostart: eff_autostart,
    };

    match tx.call(&Request::VmStart(spec))? {
        Response::VmInfo(s) => {
            print_summary_detail(&s);
            Ok(())
        }
        Response::Error { message } => Err(message),
        other => Err(format!("unexpected VmStart response: {other:?}")),
    }
}

pub(super) fn cmd_vm_ls(tx: &mut Transport) -> Result<(), String> {
    match tx.call(&Request::VmList)? {
        Response::VmList(list) => {
            if list.is_empty() {
                println!("(no managed VMs)");
                return Ok(());
            }
            println!(
                "{:<14} {:<8} {:>4} {:>5} {:<10} {:<15} {:<11} {:>7}",
                "ID", "STATE", "CPU", "RAM", "DISK", "GUEST_IP", "PORTS", "UPTIME"
            );
            for vm in list {
                let (ip, ports) = match vm.net.as_ref() {
                    Some(n) => (
                        format!("{}/{}", fmt_ip(n.guest_ip), n.prefix_len),
                        n.ports
                            .iter()
                            .map(|p| format!("{}:{}", p.host_port, p.guest_port))
                            .collect::<Vec<_>>()
                            .join(","),
                    ),
                    None => ("-".into(), "-".into()),
                };
                println!(
                    "{:<14} {:<8} {:>4} {:>4}M {:<10} {:<15} {:<11} {:>5}ms",
                    vm.id,
                    vm.status.as_str(),
                    vm.vcpus,
                    vm.ram_mib,
                    if vm.disk.is_empty() { "-" } else { &vm.disk },
                    ip,
                    ports,
                    vm.uptime_ms,
                );
            }
            Ok(())
        }
        Response::Error { message } => Err(message),
        other => Err(format!("unexpected VmList response: {other:?}")),
    }
}

pub(super) fn cmd_vm_exec(tx: &mut Transport, args: Vec<String>) -> Result<(), String> {
    let mut id: Option<String> = None;
    let mut timeout_ms: u64 = 15_000;
    let mut cmd_parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--timeout-ms" if i + 1 < args.len() => {
                timeout_ms = args[i + 1].parse().unwrap_or(15_000);
                i += 2;
            }
            "--" => {
                cmd_parts.extend_from_slice(&args[i + 1..]);
                break;
            }
            s if id.is_none() => {
                id = Some(s.to_owned());
                i += 1;
            }
            s => {
                cmd_parts.push(s.to_owned());
                i += 1;
            }
        }
    }
    let id = id.ok_or("usage: vm exec <id> [--timeout-ms MS] -- <command...>")?;
    if cmd_parts.is_empty() {
        return Err("missing command for `vm exec`".into());
    }
    let command = cmd_parts.join(" ");
    match tx.call(&Request::VmExec {
        id,
        command,
        timeout_ms,
    })? {
        Response::ExecResult { exit_code, stdout } => {
            let _ = io::stdout().write_all(&stdout);
            let _ = io::stdout().flush();
            if exit_code != 0 {
                process::exit(exit_code);
            }
            Ok(())
        }
        Response::Error { message } => Err(message),
        other => Err(format!("unexpected VmExec response: {other:?}")),
    }
}

struct SttyGuard(Option<String>);

impl SttyGuard {
    fn enter_raw() -> Self {
        let saved = Command::new("stty")
            .arg("-g")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
        if saved.is_some() {
            let _ = Command::new("stty").args(["raw", "-echo"]).status();
        }
        Self(saved)
    }
}

impl Drop for SttyGuard {
    fn drop(&mut self) {
        if let Some(ref state) = self.0 {
            let _ = Command::new("stty").arg(state).status();
        }
    }
}

pub(super) fn cmd_vm_console(
    tx: &mut Transport,
    node_addr: &str,
    unix: Option<&str>,
    key: &str,
    args: Vec<String>,
) -> Result<(), String> {
    let id = args
        .first()
        .ok_or("usage: vm console <id>")?
        .clone();

    // Verify VM exists and fetch current console tail offset.
    let start_offset = match tx.call(&Request::VmLogs {
        id: id.clone(),
        offset: 0,
        max_bytes: 64 * 1024,
    })? {
        Response::VmLogs {
            data,
            next_offset,
            status,
        } => {
            if !data.is_empty() {
                let _ = io::stdout().write_all(&data);
                let _ = io::stdout().flush();
            }
            if status != VmStatus::Running {
                return Err(format!("VM `{id}` is not running (status={})", status.as_str()));
            }
            next_offset
        }
        Response::Error { message } => return Err(message),
        other => return Err(format!("unexpected VmLogs response: {other:?}")),
    };

    eprintln!("\r\n[hirsel-os-ctl] attached to VM `{id}` console (press Ctrl-] to detach)\r\n");
    let _raw = SttyGuard::enter_raw();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_r = Arc::clone(&stop);

    // Background log follower on a dedicated authenticated PFS transport.
    let addr_c = node_addr.to_owned();
    let unix_c = unix.map(str::to_owned);
    let key_c = key.to_owned();
    let id_c = id.clone();
    let reader_thread = thread::spawn(move || {
        let Ok(mut rtx) = Transport::connect_and_auth(&addr_c, unix_c.as_deref(), &key_c) else {
            return;
        };
        let mut offset = start_offset;
        while !stop_r.load(Ordering::Acquire) {
            match rtx.call(&Request::VmLogs {
                id: id_c.clone(),
                offset,
                max_bytes: 16 * 1024,
            }) {
                Ok(Response::VmLogs {
                    data,
                    next_offset,
                    status,
                }) => {
                    if !data.is_empty() {
                        let _ = io::stdout().write_all(&data);
                        let _ = io::stdout().flush();
                        offset = next_offset;
                        continue;
                    }
                    if status != VmStatus::Running {
                        stop_r.store(true, Ordering::Release);
                        break;
                    }
                }
                _ => break,
            }
            thread::sleep(Duration::from_millis(25));
        }
    });

    // Forward stdin bytes to VM COM1 until Ctrl-] (0x1D) or EOF.
    let mut stdin = io::stdin().lock();
    let mut byte = [0u8; 1];
    while !stop.load(Ordering::Acquire) {
        match stdin.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == 0x1D {
                    break;
                }
                let _ = tx.call(&Request::VmConsoleWrite {
                    id: id.clone(),
                    data: vec![byte[0]],
                });
            }
            Err(_) => break,
        }
    }

    stop.store(true, Ordering::Release);
    let _ = reader_thread.join();
    drop(_raw);
    eprintln!("\n[hirsel-os-ctl] detached from VM `{id}` console");
    Ok(())
}

pub(super) fn cmd_vm_logs(tx: &mut Transport, args: Vec<String>) -> Result<(), String> {
    let mut id: Option<String> = None;
    let mut offset: u64 = 0;
    let mut follow = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--offset" if i + 1 < args.len() => {
                offset = args[i + 1].parse().unwrap_or(0);
                i += 2;
            }
            "-f" | "--follow" => {
                follow = true;
                i += 1;
            }
            s => {
                id = Some(s.to_owned());
                i += 1;
            }
        }
    }
    let id = id.ok_or("usage: vm logs <id> [--offset N] [-f|--follow]")?;

    loop {
        match tx.call(&Request::VmLogs {
            id: id.clone(),
            offset,
            max_bytes: 32 * 1024,
        })? {
            Response::VmLogs {
                data,
                next_offset,
                status,
            } => {
                if !data.is_empty() {
                    let _ = io::stdout().write_all(&data);
                    let _ = io::stdout().flush();
                    offset = next_offset;
                    continue;
                }
                if !follow || status != VmStatus::Running {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            Response::Error { message } => return Err(message),
            other => return Err(format!("unexpected VmLogs response: {other:?}")),
        }
    }
    Ok(())
}

pub(super) fn cmd_vm_ssh(tx: &mut Transport, node_addr: &str, args: Vec<String>) -> Result<(), String> {
    let mut id: Option<String> = None;
    let mut identity: Option<String> = None;
    let mut user = String::from("root");
    let mut remote_cmd: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-i" | "--identity" if i + 1 < args.len() => {
                identity = Some(args[i + 1].clone());
                i += 2;
            }
            "-u" | "--user" if i + 1 < args.len() => {
                user = args[i + 1].clone();
                i += 2;
            }
            "--" => {
                remote_cmd.extend_from_slice(&args[i + 1..]);
                break;
            }
            s if id.is_none() => {
                id = Some(s.to_owned());
                i += 1;
            }
            s => {
                remote_cmd.push(s.to_owned());
                i += 1;
            }
        }
    }
    let id = id.ok_or("usage: vm ssh <id> [-i KEY] [-u USER] [-- <command...>]")?;

    let summary = match tx.call(&Request::VmInspect { id: id.clone() })? {
        Response::VmInfo(s) => s,
        Response::Error { message } => return Err(message),
        other => return Err(format!("unexpected VmInspect response: {other:?}")),
    };
    if summary.status != VmStatus::Running {
        return Err(format!("VM `{id}` is not running (status={})", summary.status.as_str()));
    }
    let ssh_port = summary
        .net
        .as_ref()
        .and_then(|n| n.ports.iter().find(|p| p.guest_port == 22).map(|p| p.host_port))
        .ok_or_else(|| format!("VM `{id}` has no forwarded SSH port (guest :22)"))?;

    let host = node_addr
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or("127.0.0.1");

    let mut cmd = Command::new("ssh");
    cmd.args([
        "-o",
        "StrictHostKeyChecking=no",
        "-o",
        "UserKnownHostsFile=/dev/null",
        "-o",
        "LogLevel=ERROR",
        "-p",
        &ssh_port.to_string(),
    ]);
    if let Some(ref key) = identity {
        cmd.arg("-i").arg(key);
    } else if Path::new("out/linux/id_ed25519").is_file() {
        cmd.arg("-i").arg("out/linux/id_ed25519");
    }
    cmd.arg(format!("{user}@{host}"));
    for arg in remote_cmd {
        cmd.arg(arg);
    }
    let status = cmd
        .status()
        .map_err(|e| format!("failed to launch ssh: {e}"))?;
    if !status.success() {
        return Err(format!("ssh exited with {status}"));
    }
    Ok(())
}
