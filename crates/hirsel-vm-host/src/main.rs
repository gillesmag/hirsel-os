//! Tier-2 Linux MicroVM host daemon for Hirsel-OS Desktop (`vm-dev` & ACP provider MicroVMs
//! `vm-codex`, `vm-claude`, `vm-antigravity` on both `x86_64-unknown-fuchsia` and
//! `aarch64-unknown-fuchsia`).
//!
//! Spawned by `hirsel_shell` or `hirsel_acp` with:
//!   - PA_USER0[0]: fuchsia.kernel.HypervisorResource handle
//!   - PA_USER0[1]: fuchsia.kernel.VmexResource handle
//!   - /pkg: read-only package dir containing Linux kernel & initramfs
//!   - /data: persistent Fxfs storage dir for `/data/<vm-name>.img` -> `/mnt/data`
//!   - stdin/stdout: framed host <-> VM control protocol:
//!       • `EXEC`, `STDIN`, `STOP` / `LOG`, `READY`, `EXEC_RES`
//!       • `ACP_START <provider>`, `ACP_TX <b64>` / `ACP_RX <b64>` (native ACP over `/dev/hvc0`)
//!       • `EGRESS_REQ`/`EGRESS_RES` + `TUNNEL_OPEN`/`TUNNEL_OK`/`TUNNEL_TX`/`TUNNEL_RX`/`TUNNEL_CLOSE`
//!         (zero-`/svc` capability-gated `10.0.3.1:7781` HTTP + HTTPS CONNECT proxy -> FIDL `egress_gw.cm`)

#[cfg(target_os = "fuchsia")]
mod fuchsia_impl {
    use hirsel_vmm::ManagedVmControl;
    use hirsel_vmm::virtio_blk_mmio::{BLK_SECTOR_SIZE, MemBlockBackend, VmBlockBackend};
    use hirsel_vmm::virtio_net_mmio::VirtioNetChannel;
    use smoltcp::iface::{Config as IfaceConfig, Interface, SocketSet};
    use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
    use smoltcp::socket::tcp::{Socket as TcpSocket, SocketBuffer as TcpSocketBuffer};
    use smoltcp::time::Instant as SmolInstant;
    use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address};
    use std::collections::{HashMap, VecDeque};
    use std::fs::{File, OpenOptions};
    use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use zx_sys::*;

    fn http_request_complete(buf: &[u8]) -> bool {
        let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            return false;
        };
        let hdr_end = pos + 4;
        let hdr = String::from_utf8_lossy(&buf[..pos]);
        let content_len = hdr
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        buf.len() >= hdr_end + content_len
    }

    fn parse_connect_target(buf: &[u8]) -> Option<(String, u16)> {
        let pos = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
        let first = String::from_utf8_lossy(&buf[..pos]).lines().next()?.to_string();
        let mut parts = first.split_whitespace();
        if !parts.next()?.eq_ignore_ascii_case("CONNECT") {
            return None;
        }
        let authority = parts.next()?;
        let (host, port_s) = authority.split_once(':')?;
        let port = port_s.parse::<u16>().ok()?;
        Some((host.to_string(), port))
    }

    struct BridgeNetDev {
        ch: Arc<VirtioNetChannel>,
        rx_buf: VecDeque<Vec<u8>>,
    }
    struct BridgeRx(Vec<u8>);
    impl RxToken for BridgeRx {
        fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
            f(&self.0)
        }
    }
    struct BridgeTx(Arc<VirtioNetChannel>);
    impl TxToken for BridgeTx {
        fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
            let mut buf = vec![0u8; len];
            let r = f(&mut buf);
            self.0.host_push_tx(buf);
            r
        }
    }
    impl Device for BridgeNetDev {
        type RxToken<'a> = BridgeRx where Self: 'a;
        type TxToken<'a> = BridgeTx where Self: 'a;
        fn receive(&mut self, _: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
            let frame = self.rx_buf.pop_front()?;
            Some((BridgeRx(frame), BridgeTx(Arc::clone(&self.ch))))
        }
        fn transmit(&mut self, _: SmolInstant) -> Option<Self::TxToken<'_>> {
            Some(BridgeTx(Arc::clone(&self.ch)))
        }
        fn capabilities(&self) -> DeviceCapabilities {
            let mut caps = DeviceCapabilities::default();
            caps.medium = Medium::Ethernet;
            caps.max_transmission_unit = 1514;
            caps.max_burst_size = Some(16);
            caps
        }
    }

    #[derive(Default)]
    struct TunnelInbox {
        ready: bool,
        denied: Option<(u16, String)>,
        rx_chunks: VecDeque<Vec<u8>>,
        closed: bool,
    }

    /// Zero-/svc capability-gated virtio-net gateway (`10.0.3.1:7781`):
    /// Relays guest HTTP requests (`EGRESS_REQ`) AND allowlisted `HTTP CONNECT` tunnels
    /// (`TUNNEL_OPEN`/`TUNNEL_TX`/`TUNNEL_RX`) strictly over stdin/stdout pipe -> FIDL `egress_gw.cm`!
    fn spawn_egress_net_bridge(
        ch: Arc<VirtioNetChannel>,
        ctrl: Arc<ManagedVmControl>,
        out: Arc<Mutex<std::io::Stdout>>,
        egress_replies: Arc<Mutex<HashMap<u64, Vec<u8>>>>,
        tunnel_inboxes: Arc<Mutex<HashMap<u64, TunnelInbox>>>,
    ) {
        thread::spawn(move || {
            let mut dev = BridgeNetDev { ch: Arc::clone(&ch), rx_buf: VecDeque::new() };
            let gw_mac = EthernetAddress([0x52, 0x54, 0x00, 0x48, 0x52, 0x00]);
            let cfg = IfaceConfig::new(HardwareAddress::Ethernet(gw_mac));
            let now_ms = || -> SmolInstant {
                let ns = unsafe { zx_clock_get_monotonic() };
                SmolInstant::from_millis((ns / 1_000_000) as i64)
            };
            let mut iface = Interface::new(cfg, &mut dev, now_ms());
            iface.update_ip_addrs(|addrs| {
                let _ = addrs.push(IpCidr::new(IpAddress::Ipv4(Ipv4Address::new(10, 0, 3, 1)), 24));
            });

            enum SlotMode {
                Http,
                TunnelOpening(u64),
                TunnelActive(u64),
            }

            struct ConnSlot {
                handle: smoltcp::iface::SocketHandle,
                mode: SlotMode,
                in_flight_id: Option<u64>,
                req_buf: Vec<u8>,
                resp_buf: Vec<u8>,
                resp_ready: bool,
            }

            let mut sockets = SocketSet::new(vec![]);
            let mut slots = Vec::with_capacity(6);
            for _ in 0..6 {
                let tcp_rx = TcpSocketBuffer::new(vec![0u8; 32768]);
                let tcp_tx = TcpSocketBuffer::new(vec![0u8; 32768]);
                let mut sock = TcpSocket::new(tcp_rx, tcp_tx);
                let _ = sock.listen(7781);
                let handle = sockets.add(sock);
                slots.push(ConnSlot {
                    handle,
                    mode: SlotMode::Http,
                    in_flight_id: None,
                    req_buf: Vec::new(),
                    resp_buf: Vec::new(),
                    resp_ready: false,
                });
            }

            let mut next_req_id = 1u64;
            let mut tmp = [0u8; 4096];

            while !ctrl.is_stop_requested() {
                let mut did_work = false;
                while let Some(frame) = ch.host_pop_rx() {
                    dev.rx_buf.push_back(frame);
                    did_work = true;
                }
                iface.poll(now_ms(), &mut dev, &mut sockets);

                for slot in &mut slots {
                    let sock = sockets.get_mut::<TcpSocket>(slot.handle);
                    if sock.is_active() {
                        match slot.mode {
                            SlotMode::Http => {
                                if slot.in_flight_id.is_none() && !slot.resp_ready && sock.can_recv()
                                {
                                    if let Ok(n) = sock.recv_slice(&mut tmp) {
                                        if n > 0 {
                                            slot.req_buf.extend_from_slice(&tmp[..n]);
                                            did_work = true;
                                        }
                                    }
                                    if let Some((host, port)) = parse_connect_target(&slot.req_buf) {
                                        let tid = next_req_id;
                                        next_req_id += 1;
                                        slot.req_buf.clear();
                                        if let Ok(mut map) = tunnel_inboxes.lock() {
                                            map.insert(tid, TunnelInbox::default());
                                        }
                                        emit_line(&out, &format!("TUNNEL_OPEN {tid} {host} {port}"));
                                        slot.mode = SlotMode::TunnelOpening(tid);
                                        did_work = true;
                                    } else if http_request_complete(&slot.req_buf) {
                                        let id = next_req_id;
                                        next_req_id += 1;
                                        let b64 = b64_encode(&slot.req_buf);
                                        slot.req_buf.clear();
                                        emit_line(&out, &format!("EGRESS_REQ {id} {b64}"));
                                        slot.in_flight_id = Some(id);
                                        did_work = true;
                                    }
                                }
                                if let Some(id) = slot.in_flight_id {
                                    if let Ok(mut map) = egress_replies.lock() {
                                        if let Some(bytes) = map.remove(&id) {
                                            slot.resp_buf = bytes;
                                            slot.resp_ready = true;
                                            slot.in_flight_id = None;
                                            did_work = true;
                                        }
                                    }
                                }
                                if slot.resp_ready && !slot.resp_buf.is_empty() && sock.can_send() {
                                    if let Ok(n) = sock.send_slice(&slot.resp_buf) {
                                        if n > 0 {
                                            slot.resp_buf.drain(..n);
                                            did_work = true;
                                        }
                                    }
                                }
                                if slot.resp_ready && slot.resp_buf.is_empty() {
                                    sock.close();
                                    slot.resp_ready = false;
                                }
                            }
                            SlotMode::TunnelOpening(tid) => {
                                let (ready, denied) = tunnel_inboxes
                                    .lock()
                                    .ok()
                                    .and_then(|m| {
                                        m.get(&tid).map(|b| (b.ready, b.denied.clone()))
                                    })
                                    .unwrap_or((false, None));
                                if ready {
                                    slot.resp_buf = b"HTTP/1.1 200 Connection Established\r\n\r\n".to_vec();
                                    slot.mode = SlotMode::TunnelActive(tid);
                                    did_work = true;
                                } else if let Some((code, msg)) = denied {
                                    slot.resp_buf = format!(
                                        "HTTP/1.1 {code} Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}",
                                        msg.len()
                                    )
                                    .into_bytes();
                                    slot.resp_ready = true;
                                    slot.mode = SlotMode::Http;
                                    if let Ok(mut m) = tunnel_inboxes.lock() {
                                        m.remove(&tid);
                                    }
                                    did_work = true;
                                }
                            }
                            SlotMode::TunnelActive(tid) => {
                                if sock.can_recv() {
                                    if let Ok(n) = sock.recv_slice(&mut tmp) {
                                        if n > 0 {
                                            emit_line(
                                                &out,
                                                &format!("TUNNEL_TX {tid} {}", b64_encode(&tmp[..n])),
                                            );
                                            did_work = true;
                                        }
                                    }
                                }
                                let mut should_close = false;
                                if let Ok(mut m) = tunnel_inboxes.lock() {
                                    if let Some(box_st) = m.get_mut(&tid) {
                                        while let Some(c) = box_st.rx_chunks.pop_front() {
                                            slot.resp_buf.extend_from_slice(&c);
                                            did_work = true;
                                        }
                                        should_close = box_st.closed;
                                    }
                                }
                                if !slot.resp_buf.is_empty() && sock.can_send() {
                                    if let Ok(n) = sock.send_slice(&slot.resp_buf) {
                                        if n > 0 {
                                            slot.resp_buf.drain(..n);
                                            did_work = true;
                                        }
                                    }
                                }
                                if should_close && slot.resp_buf.is_empty() {
                                    sock.close();
                                }
                            }
                        }
                    } else {
                        if let SlotMode::TunnelOpening(tid) | SlotMode::TunnelActive(tid) = slot.mode
                        {
                            emit_line(&out, &format!("TUNNEL_CLOSE {tid}"));
                            if let Ok(mut m) = tunnel_inboxes.lock() {
                                m.remove(&tid);
                            }
                        }
                        slot.mode = SlotMode::Http;
                        slot.in_flight_id = None;
                        slot.req_buf.clear();
                        slot.resp_buf.clear();
                        slot.resp_ready = false;
                        if !sock.is_listening() {
                            let _ = sock.listen(7781);
                        }
                    }
                }

                iface.poll(now_ms(), &mut dev, &mut sockets);
                if !did_work {
                    let now = unsafe { zx_clock_get_monotonic() };
                    unsafe { zx_nanosleep(now.saturating_add(2_000_000)) };
                }
            }
        });
    }

    struct FileBlockBackend {
        file: File,
        sectors: u64,
    }

    impl FileBlockBackend {
        fn open_or_create(path: &str, size_bytes: u64) -> Result<Self, String> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)
                .map_err(|e| format!("open {path}: {e}"))?;
            let meta = file.metadata().map_err(|e| format!("metadata {path}: {e}"))?;
            if meta.len() < size_bytes {
                file.set_len(size_bytes)
                    .map_err(|e| format!("set_len {path}: {e}"))?;
            }
            let sectors = size_bytes / BLK_SECTOR_SIZE as u64;
            Ok(Self { file, sectors })
        }
    }

    impl VmBlockBackend for FileBlockBackend {
        fn capacity_sectors(&self) -> u64 {
            self.sectors
        }

        fn read_sectors(&mut self, sector: u64, dst: &mut [u8]) -> Result<(), String> {
            let off = sector.saturating_mul(BLK_SECTOR_SIZE as u64);
            self.file.seek(SeekFrom::Start(off)).map_err(|e| format!("seek: {e}"))?;
            self.file.read_exact(dst).map_err(|e| format!("read: {e}"))
        }

        fn write_sectors(&mut self, sector: u64, src: &[u8]) -> Result<(), String> {
            let off = sector.saturating_mul(BLK_SECTOR_SIZE as u64);
            self.file.seek(SeekFrom::Start(off)).map_err(|e| format!("seek: {e}"))?;
            self.file.write_all(src).map_err(|e| format!("write: {e}"))
        }

        fn flush(&mut self) -> Result<(), String> {
            self.file.sync_data().map_err(|e| format!("sync: {e}"))
        }
    }

    fn b64_encode(input: &[u8]) -> String {
        const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = chunk[0];
            let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
            out.push(TBL[(b0 >> 2) as usize] as char);
            out.push(TBL[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
            if chunk.len() > 1 {
                out.push(TBL[(((b1 & 0xf) << 2) | (b2 >> 6)) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TBL[(b2 & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    fn b64_decode(s: &str) -> Vec<u8> {
        fn val(b: u8) -> Option<u8> {
            match b {
                b'A'..=b'Z' => Some(b - b'A'),
                b'a'..=b'z' => Some(b - b'a' + 26),
                b'0'..=b'9' => Some(b - b'0' + 52),
                b'+' => Some(62),
                b'/' => Some(63),
                _ => None,
            }
        }
        let bytes: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
        for chunk in bytes.chunks(4) {
            if chunk.len() < 2 {
                break;
            }
            let Some(v0) = val(chunk[0]) else { break };
            let Some(v1) = val(chunk[1]) else { break };
            out.push((v0 << 2) | (v1 >> 4));
            if chunk.len() > 2 && chunk[2] != b'=' {
                if let Some(v2) = val(chunk[2]) {
                    out.push((v1 << 4) | (v2 >> 2));
                    if chunk.len() > 3 && chunk[3] != b'=' {
                        if let Some(v3) = val(chunk[3]) {
                            out.push((v2 << 6) | v3);
                        }
                    }
                }
            }
        }
        out
    }

    fn emit_line(out: &Arc<Mutex<std::io::Stdout>>, line: &str) {
        if let Ok(mut w) = out.lock() {
            let _ = writeln!(w, "{line}");
            let _ = w.flush();
        }
    }

    pub fn run() -> Result<(), String> {
        let out = Arc::new(Mutex::new(std::io::stdout()));
        let emit_log = |msg: &str| {
            emit_line(&out, &format!("LOG {}", b64_encode(msg.as_bytes())));
        };

        let hyp_res = unsafe { zx_take_startup_handle(pa_hnd(PA_USER0, 0)) };
        let vmex_res = unsafe { zx_take_startup_handle(pa_hnd(PA_USER0, 1)) };
        if hyp_res == ZX_HANDLE_INVALID || vmex_res == ZX_HANDLE_INVALID {
            return Err(format!(
                "missing startup resource handles (hyp={hyp_res}, vmex={vmex_res})"
            ));
        }

        #[cfg(target_arch = "aarch64")]
        let (kernel_path, console_arg) = ("/pkg/data/vm/Image", "console=ttyAMA0");
        #[cfg(not(target_arch = "aarch64"))]
        let (kernel_path, console_arg) = ("/pkg/data/vm/vmlinux.stripped", "console=ttyS0");

        let kernel = std::fs::read(kernel_path)
            .map_err(|e| format!("read {kernel_path} (bundle guest kernel for {}): {e}", std::env::consts::ARCH))?;
        let initrd = std::fs::read("/pkg/data/vm/initramfs-ssh.cpio")
            .map_err(|e| format!("read /pkg/data/vm/initramfs-ssh.cpio: {e}"))?;

        let vm_name = std::env::args()
            .nth(1)
            .filter(|s| {
                !s.is_empty()
                    && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
            .unwrap_or_else(|| "vm-dev".to_string());
        let disk_path = format!("/data/{vm_name}.img");
        let blk_backend: Arc<Mutex<dyn VmBlockBackend>> =
            match FileBlockBackend::open_or_create(&disk_path, 64 * 1024 * 1024) {
                Ok(fb) => {
                    emit_log(&format!(
                        "[hirsel-vm-host] attached persistent 64 MiB Fxfs disk {disk_path} -> /dev/vda"
                    ));
                    Arc::new(Mutex::new(fb))
                }
                Err(e) => {
                    emit_log(&format!(
                        "[hirsel-vm-host] /data unavailable ({e}), using 8 MiB RAM disk"
                    ));
                    Arc::new(Mutex::new(MemBlockBackend::new(vec![0u8; 8 * 1024 * 1024])))
                }
            };

        emit_log(&format!(
            "[hirsel-vm-host] booting Linux ({}, kernel={} KiB, initrd={} KiB, 2 vCPUs, 128 MiB RAM)",
            std::env::consts::ARCH,
            kernel.len() / 1024,
            initrd.len() / 1024,
        ));

        let net_ch = VirtioNetChannel::new();
        let egress_replies: Arc<Mutex<HashMap<u64, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let tunnel_inboxes: Arc<Mutex<HashMap<u64, TunnelInbox>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let ctrl = ManagedVmControl::new(Some(Arc::clone(&net_ch)));
        spawn_egress_net_bridge(
            Arc::clone(&net_ch),
            Arc::clone(&ctrl),
            Arc::clone(&out),
            Arc::clone(&egress_replies),
            Arc::clone(&tunnel_inboxes),
        );
        emit_log("[hirsel-vm-host] attached zero-/svc capability-gated virtio-net eth0 (10.0.3.2 -> pipe -> FIDL egress_gw.cm + CONNECT)");

        // Background thread: stream guest serial console output to parent and detect READY.
        let ctrl_log = Arc::clone(&ctrl);
        let out_log = Arc::clone(&out);
        thread::spawn(move || {
            let mut offset = 0u64;
            let mut partial = Vec::<u8>::new();
            let mut sent_ready = false;
            loop {
                let (chunk, next) = ctrl_log.read_console_logs(offset, 4096);
                if !chunk.is_empty() {
                    offset = next;
                    for b in chunk {
                        if b == b'\n' {
                            let line =
                                String::from_utf8_lossy(&partial).trim_end_matches('\r').to_string();
                            partial.clear();
                            if !line.is_empty() {
                                emit_line(&out_log, &format!("LOG {}", b64_encode(line.as_bytes())));
                                if !sent_ready && line.contains("virtio-console guest agent active") {
                                    sent_ready = true;
                                    emit_line(&out_log, "READY");
                                }
                            }
                        } else if partial.len() < 1024 {
                            partial.push(b);
                        }
                    }
                } else {
                    let now = unsafe { zx_clock_get_monotonic() };
                    unsafe { zx_nanosleep(now.saturating_add(15_000_000)) };
                }
                if ctrl_log.is_stop_requested() {
                    break;
                }
            }
        });

        // Dedicated demux reader on /dev/hvc0: routes both `HRDONE` (for EXEC) and `HRACP_RX` (for ACP)!
        let pending_exec_ids: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let ctrl_hvc = Arc::clone(&ctrl);
        let out_hvc = Arc::clone(&out);
        let exec_q_hvc = Arc::clone(&pending_exec_ids);
        thread::spawn(move || {
            let ch = &ctrl_hvc.console_channel;
            while !ctrl_hvc.is_stop_requested() {
                if let Some(resp) = ch.host_try_read_line() {
                    if let Some(done) = resp.strip_prefix("HRDONE ") {
                        let (rc_s, b64_out) = done.split_once(' ').unwrap_or((done, ""));
                        let id = exec_q_hvc
                            .lock()
                            .ok()
                            .and_then(|mut q| q.pop_front())
                            .unwrap_or_else(|| "0".to_string());
                        emit_line(&out_hvc, &format!("EXEC_RES {id} {} {}", rc_s.trim(), b64_out.trim()));
                    } else if let Some(b64_acp) = resp.strip_prefix("HRACP_RX ") {
                        emit_line(&out_hvc, &format!("ACP_RX {}", b64_acp.trim()));
                    }
                } else {
                    let now = unsafe { zx_clock_get_monotonic() };
                    unsafe { zx_nanosleep(now.saturating_add(3_000_000)) };
                }
            }
        });

        // Background thread: read commands from parent (`hirsel_shell` or `hirsel_acp`) on stdin.
        let ctrl_cmd = Arc::clone(&ctrl);
        let replies_cmd = Arc::clone(&egress_replies);
        let tunnels_cmd = Arc::clone(&tunnel_inboxes);
        let exec_q_cmd = Arc::clone(&pending_exec_ids);
        thread::spawn(move || {
            let stdin = std::io::stdin();
            let reader = BufReader::new(stdin.lock());
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let trimmed = line.trim();
                if trimmed == "STOP" {
                    ctrl_cmd.request_stop();
                    break;
                }
                if let Some(rest) = trimmed.strip_prefix("EGRESS_RES ") {
                    let mut parts = rest.splitn(2, ' ');
                    if let (Some(id_s), Some(b64)) = (parts.next(), parts.next()) {
                        if let Ok(id) = id_s.parse::<u64>() {
                            let bytes = b64_decode(b64);
                            if let Ok(mut map) = replies_cmd.lock() {
                                map.insert(id, bytes);
                            }
                        }
                    }
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("TUNNEL_OK ") {
                    if let Ok(tid) = rest.trim().parse::<u64>() {
                        if let Ok(mut m) = tunnels_cmd.lock() {
                            if let Some(b) = m.get_mut(&tid) {
                                b.ready = true;
                            }
                        }
                    }
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("TUNNEL_ERR ") {
                    let mut parts = rest.splitn(3, ' ');
                    if let (Some(tid_s), Some(code_s), Some(b64)) =
                        (parts.next(), parts.next(), parts.next())
                    {
                        if let (Ok(tid), Ok(code)) = (tid_s.parse::<u64>(), code_s.parse::<u16>()) {
                            let msg = String::from_utf8_lossy(&b64_decode(b64)).to_string();
                            if let Ok(mut m) = tunnels_cmd.lock() {
                                if let Some(b) = m.get_mut(&tid) {
                                    b.denied = Some((code, msg));
                                }
                            }
                        }
                    }
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("TUNNEL_RX ") {
                    let mut parts = rest.splitn(2, ' ');
                    if let (Some(tid_s), Some(b64)) = (parts.next(), parts.next()) {
                        if let Ok(tid) = tid_s.parse::<u64>() {
                            let bytes = b64_decode(b64);
                            if let Ok(mut m) = tunnels_cmd.lock() {
                                if let Some(b) = m.get_mut(&tid) {
                                    b.rx_chunks.push_back(bytes);
                                }
                            }
                        }
                    }
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("TUNNEL_CLOSE ") {
                    if let Ok(tid) = rest.trim().parse::<u64>() {
                        if let Ok(mut m) = tunnels_cmd.lock() {
                            if let Some(b) = m.get_mut(&tid) {
                                b.closed = true;
                            }
                        }
                    }
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("STDIN ") {
                    let bytes = b64_decode(rest);
                    if !bytes.is_empty() {
                        ctrl_cmd.write_console_in(&bytes);
                    }
                    continue;
                }
                if let Some(prov) = trimmed.strip_prefix("ACP_START ") {
                    let req = format!("HRACP_START {}\n", prov.trim());
                    ctrl_cmd.console_channel.host_write(req.as_bytes());
                    continue;
                }
                if let Some(b64) = trimmed.strip_prefix("ACP_TX ") {
                    let req = format!("HRACP_TX {}\n", b64.trim());
                    ctrl_cmd.console_channel.host_write(req.as_bytes());
                    continue;
                }
                if let Some(rest) = trimmed.strip_prefix("EXEC ") {
                    let mut parts = rest.splitn(2, ' ');
                    let id = parts.next().unwrap_or("0").to_string();
                    let b64_cmd = parts.next().unwrap_or("").to_string();
                    if let Ok(mut q) = exec_q_cmd.lock() {
                        q.push_back(id);
                    }
                    let req = format!("HREXEC {b64_cmd}\n");
                    ctrl_cmd.console_channel.host_write(req.as_bytes());
                }
            }
        });

        let cmdline = format!(
            "{console_arg} reboot=k panic=1 pci=off nomodules hirsel.name={vm_name} hirsel.ip=10.0.3.2/24 hirsel.gw=10.0.3.1"
        );
        let report = hirsel_vmm::run_managed_linux_vm(
            hyp_res,
            vmex_res,
            &kernel,
            Some(&initrd),
            &cmdline,
            128 * 1024 * 1024,
            2,
            Some([0x52, 0x54, 0x00, 0x48, 0x52, 0x01]),
            Some(blk_backend),
            ctrl,
        )?;
        emit_log(&format!("[hirsel-vm-host] VM exited cleanly rc={}", report.exit_code));
        Ok(())
    }
}

fn main() {
    #[cfg(target_os = "fuchsia")]
    {
        if let Err(e) = fuchsia_impl::run() {
            println!("ERR {e}");
            std::process::exit(1);
        }
    }
    #[cfg(not(target_os = "fuchsia"))]
    {
        eprintln!("hirsel-vm-host runs on x86_64-unknown-fuchsia and aarch64-unknown-fuchsia");
        std::process::exit(1);
    }
}
