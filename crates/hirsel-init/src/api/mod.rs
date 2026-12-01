//! Talos-style authenticated & AEAD-encrypted multi-transport control plane API
//! server for Hirsel-OS on Zircon.
//!
//! Brings up Ring-3 hardware drivers directly on Zircon capabilities:
//! - **`virtio-blk` + `DiskImageStore`**: Persistent content-addressed image store,
//!   A/B ZBI upgrade slots (`HRSLAB01`), and Tier 1 `Dir` file namespace (`HRSLFS01`).
//! - **`virtio-net` + `smoltcp` TCP/IP**: Encrypted Ethernet/IPv4/TCP API on `10.0.2.15:4444`.
//! - **COM2 16550 UART (`0x2F8`)**: Encrypted serial control plane fallback.

#![cfg(target_os = "fuchsia")]

mod handlers;
mod transport;

use handlers::handle_request;
use transport::{dispatch_session_frame, serve_tcp_control_plane};

use crate::caps::DirBackend;
use crate::runner::{BootContext, Tier1LaunchOpts};
use crate::vm_manager::{ActiveVmGateway, NatVirtioNet, VmManager, exec_over_console};
use core::arch::asm;
use hirsel_proto::crypto::{
    DEFAULT_DEV_KEY_STR, SessionCipher, client_auth_mac_pfs, ct_eq, derive_cluster_key,
    server_auth_mac_pfs,
};
use hirsel_proto::x25519::{x25519, x25519_public_key};
use hirsel_proto::{
    FLAG_ENCRYPTED, FRAME_HEADER_LEN, FRAME_MAGIC, ImageEntry, MAX_FRAME_PAYLOAD, NodeInfo,
    PROTO_VERSION, Request, Response, RunResult, RunTarget, Tier2Mode, UpgradeInfo, VmSpec, crc32,
    hex_encode, read_frame_with_cipher, sha256, write_frame,
};
use hirsel_virtio::DiskImageStore;
use hirsel_virtio::blk::VirtioBlk;
use hirsel_virtio::dma::ZirconIommu;
use hirsel_virtio::net::VirtioNet;
use hirsel_virtio::pci::PciBus;
use hirsel_vmm::nat::NatEngine;
use smoltcp::iface::{Config as IfaceConfig, Interface, SocketSet};
use smoltcp::socket::{dhcpv4, tcp};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpCidr, Ipv4Address, Ipv4Cidr};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;
use zx_sys::*;

const COM2_BASE: u16 = 0x02F8;
const COM2_LEN: u32 = 8;
const API_TCP_PORT: u16 = 4444;
const LINUX_SHIM_BOOTFS_PATH: &str = "bin/hirsel-linux-shim.elf";

#[inline]
unsafe fn inb(port: u16) -> u8 {
    let val: u8;
    unsafe {
        asm!("in al, dx", out("al") val, in("dx") port, options(nomem, nostack, preserves_flags));
    }
    val
}

#[inline]
unsafe fn outb(port: u16, val: u8) {
    unsafe {
        asm!("out dx, al", in("dx") port, in("al") val, options(nomem, nostack, preserves_flags));
    }
}

/// Ring-3 hardware 16550 UART transport on COM2 (`0x2F8..0x300`).
struct Com2Uart {
    base: u16,
    idle_poll: bool,
}

impl Com2Uart {
    fn open(ioport_resource: zx_handle_t) -> Result<Self, String> {
        if ioport_resource == ZX_HANDLE_INVALID {
            return Err("ioport_resource not delivered by userboot".into());
        }
        let st = unsafe { zx_ioports_request(ioport_resource, COM2_BASE, COM2_LEN) };
        if st != ZX_OK {
            return Err(format!("zx_ioports_request(COM2) failed: zx_status={st}"));
        }
        unsafe {
            outb(COM2_BASE + 1, 0x00);
            outb(COM2_BASE + 3, 0x80);
            outb(COM2_BASE + 0, 0x01);
            outb(COM2_BASE + 1, 0x00);
            outb(COM2_BASE + 3, 0x03);
            outb(COM2_BASE + 2, 0xC7);
            outb(COM2_BASE + 4, 0x0B);
            for _ in 0..64 {
                if (inb(COM2_BASE + 5) & 0x01) == 0 {
                    break;
                }
                let _ = inb(COM2_BASE);
            }
        }
        Ok(Self {
            base: COM2_BASE,
            idle_poll: true,
        })
    }

    fn read_byte(&mut self) -> u8 {
        let mut spins: u32 = 0;
        loop {
            if unsafe { (inb(self.base + 5) & 0x01) != 0 } {
                self.idle_poll = false;
                return unsafe { inb(self.base) };
            }
            spins = spins.wrapping_add(1);
            if self.idle_poll || spins > 10_000 {
                let delay = if self.idle_poll { 2_000_000 } else { 50_000 };
                let deadline = unsafe { zx_clock_get_monotonic() }.saturating_add(delay);
                unsafe { zx_nanosleep(deadline) };
                spins = 0;
            } else {
                core::hint::spin_loop();
            }
        }
    }

    fn write_byte(&self, byte: u8) {
        let mut spins: u32 = 0;
        while unsafe { (inb(self.base + 5) & 0x20) == 0 } {
            spins = spins.wrapping_add(1);
            if spins > 10_000 {
                let deadline = unsafe { zx_clock_get_monotonic() }.saturating_add(50_000);
                unsafe { zx_nanosleep(deadline) };
                spins = 0;
            } else {
                core::hint::spin_loop();
            }
        }
        unsafe { outb(self.base, byte) };
    }
}

impl Read for Com2Uart {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        buf[0] = self.read_byte();
        let mut n = 1;
        while n < buf.len() && unsafe { (inb(self.base + 5) & 0x01) != 0 } {
            buf[n] = unsafe { inb(self.base) };
            n += 1;
        }
        Ok(n)
    }
}

impl Write for Com2Uart {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        for &b in buf {
            self.write_byte(b);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct CachedImage {
    name: String,
    bytes: Vec<u8>,
    exec_vmo: zx_handle_t,
    persisted: bool,
}

struct PendingUpload {
    digest: [u8; 32],
    total_size: usize,
    name: String,
    buf: Vec<u8>,
}

struct PendingUpgrade {
    digest: [u8; 32],
    total_size: usize,
    buf: Vec<u8>,
}

enum AuthState {
    Unauthenticated,
    ChallengeSent {
        client_nonce: [u8; 32],
        client_pubkey: [u8; 32],
        server_nonce: [u8; 32],
        server_pubkey: [u8; 32],
        ecdh_shared: [u8; 32],
    },
    Authenticated(SessionCipher),
}

struct SessionState {
    auth: AuthState,
    pending: Option<PendingUpload>,
    pending_upgrade: Option<PendingUpgrade>,
}

impl SessionState {
    fn new() -> Self {
        Self {
            auth: AuthState::Unauthenticated,
            pending: None,
            pending_upgrade: None,
        }
    }

    fn reset(&mut self) {
        self.auth = AuthState::Unauthenticated;
        self.pending = None;
        self.pending_upgrade = None;
    }

    fn cipher_mut(&mut self) -> Option<&mut SessionCipher> {
        match &mut self.auth {
            AuthState::Authenticated(c) => Some(c),
            _ => None,
        }
    }
}

struct NodeState {
    cache: HashMap<[u8; 32], CachedImage>,
    dir_backend: Arc<Mutex<DirBackend>>,
    vm_manager: VmManager,
    auth_key: [u8; 32],
    has_net: bool,
    has_blk: bool,
    dhcp_active: bool,
    ipv4: [u8; 4],
    gateway_ip: [u8; 4],
    dns_ip: [u8; 4],
    disk_mib: u32,
    tier1_runs: u64,
    tier2_runs: u64,
}

/// Initializes Virtio-Blk + Virtio-Net + COM2 and runs the encrypted control-plane servers forever.
pub fn serve_control_plane(ctx: Arc<BootContext>, initial_t1: u64, initial_t2: u64) -> ! {
    let mut disk_store: Option<DiskImageStore<VirtioBlk>> = None;
    let mut net_dev: Option<VirtioNet> = None;
    let mut _iommu: Option<ZirconIommu> = None;

    if ctx.iommu_resource != ZX_HANDLE_INVALID
        && ctx.mmio_resource != ZX_HANDLE_INVALID
        && ctx.ioport_resource != ZX_HANDLE_INVALID
    {
        match PciBus::open(ctx.ioport_resource)
            .and_then(|bus| ZirconIommu::create(ctx.iommu_resource).map(|iommu| (bus, iommu)))
        {
            Ok((bus, iommu)) => {
                match VirtioBlk::probe(&bus, &iommu, ctx.mmio_resource) {
                    Ok(Some(blk)) => match DiskImageStore::open_or_format(blk) {
                        Ok((store, formatted)) => {
                            let up = store.upgrade_info();
                            println!(
                                "[hirsel-stored] virtio-blk ready: {} MiB ({}, {} images, {} dir files, active_slot={}, pending_slot={})",
                                store.capacity_mib(),
                                if formatted { "formatted fresh HRSLBLK1" } else { "mounted existing HRSLBLK1" },
                                store.entry_count(),
                                store.fs_list().len(),
                                slot_label(up.active_slot),
                                slot_label(up.pending_slot),
                            );
                            disk_store = Some(store);
                        }
                        Err(e) => println!("[hirsel-stored] disk store init failed: {e}"),
                    },
                    Ok(None) => println!("[hirsel-stored] no virtio-blk PCI device attached"),
                    Err(e) => println!("[hirsel-stored] virtio-blk probe error: {e}"),
                }

                match VirtioNet::probe(&bus, &iommu, ctx.mmio_resource) {
                    Ok(Some(net)) => {
                        println!(
                            "[hirsel-netd] virtio-net ready: mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, ip=10.0.2.15/24, gw=10.0.2.2",
                            net.mac[0], net.mac[1], net.mac[2], net.mac[3], net.mac[4], net.mac[5],
                        );
                        net_dev = Some(net);
                    }
                    Ok(None) => println!("[hirsel-netd] no virtio-net PCI device attached"),
                    Err(e) => println!("[hirsel-netd] virtio-net probe error: {e}"),
                }

                _iommu = Some(iommu);
            }
            Err(e) => println!("[hirsel-os] PCI/IOMMU init skipped: {e}"),
        }
    }

    // Hydrate persisted images from `virtio-blk` into Zircon's immutable executable VMO cache!
    let mut cache: HashMap<[u8; 32], CachedImage> = HashMap::new();
    let (has_blk, disk_mib) = if let Some(store) = disk_store.as_mut() {
        let metas: Vec<_> = store.entries().to_vec();
        for meta in metas {
            match store.read_image(&meta).and_then(|bytes| {
                ctx.seal_executable_vmo(&meta.name, &bytes)
                    .map(|vmo| (bytes, vmo))
            }) {
                Ok((bytes, exec_vmo)) => {
                    let short = &hex_encode(&meta.digest)[..12];
                    println!(
                        "[hirsel-stored] hydrated `{}` (sha256:{short}, {} bytes) from virtio-blk",
                        meta.name, meta.byte_len
                    );
                    cache.insert(
                        meta.digest,
                        CachedImage {
                            name: meta.name,
                            bytes,
                            exec_vmo,
                            persisted: true,
                        },
                    );
                }
                Err(e) => println!("[hirsel-stored] failed to hydrate `{}`: {e}", meta.name),
            }
        }
        (true, store.capacity_mib())
    } else {
        (false, 0)
    };

    let dir_backend = Arc::new(Mutex::new(DirBackend {
        disk: disk_store,
        mem_files: HashMap::new(),
    }));

    let auth_key = derive_cluster_key(DEFAULT_DEV_KEY_STR);
    let has_net = net_dev.is_some();
    let state = Arc::new(Mutex::new(NodeState {
        cache,
        dir_backend,
        vm_manager: VmManager::new(),
        auth_key,
        has_net,
        has_blk,
        dhcp_active: false,
        ipv4: [10, 0, 2, 15],
        gateway_ip: [10, 0, 2, 2],
        dns_ip: [10, 0, 2, 3],
        disk_mib,
        tier1_runs: initial_t1,
        tier2_runs: initial_t2,
    }));

    // Reconcile declarative autostart VM specs persisted in `HRSLFS01` across cold reboots!
    reconcile_persisted_vms(&ctx, &state);

    // Spawn virtio-net + smoltcp TCP/IP server if NIC is present.
    if let Some(net) = net_dev {
        let ctx_net = Arc::clone(&ctx);
        let state_net = Arc::clone(&state);
        thread::spawn(move || serve_tcp_control_plane(ctx_net, state_net, net));
    }

    // Serve COM2 serial control plane on the main thread (encrypted dual-transport fallback).
    match Com2Uart::open(ctx.ioport_resource) {
        Ok(mut uart) => {
            println!(
                "[hirsel-os] Control Plane API ready on COM2 (0x2F8, X25519 PFS + ChaCha20-Poly1305)"
            );
            let mut session = SessionState::new();
            loop {
                uart.idle_poll = true;
                let frame = match read_frame_with_cipher(&mut uart, session.cipher_mut()) {
                    Ok(f) => f,
                    Err(e) => {
                        let resp = Response::Error {
                            message: format!("frame error: {e}"),
                        };
                        if let Ok(wire) = encode_session_response(&mut session, &resp, false) {
                            let _ = write_frame(&mut uart, &wire);
                        }
                        continue;
                    }
                };
                let (resp, force_plain) =
                    dispatch_session_frame(&ctx, &state, &mut session, frame.msg_type, frame.flags, &frame.payload);
                if let Ok(wire) = encode_session_response(&mut session, &resp, force_plain) {
                    let _ = write_frame(&mut uart, &wire);
                }
            }
        }
        Err(e) => {
            println!("[hirsel-os] COM2 unavailable ({e}); keeping TCP/root thread alive.");
            loop {
                let next = unsafe { zx_clock_get_monotonic() }.saturating_add(5_000_000_000);
                unsafe { zx_nanosleep(next) };
            }
        }
    }
}

fn reconcile_persisted_vms(ctx: &Arc<BootContext>, state: &Mutex<NodeState>) {
    let persisted_specs: Vec<(String, VmSpec)> = {
        let st = state.lock().unwrap();
        let db = st.dir_backend.lock().unwrap();
        let Some(disk) = db.disk.as_ref() else {
            return;
        };
        let mut out = Vec::new();
        for f in disk.fs_list() {
            if let Some(id) = f.name.strip_prefix("vm-spec:") {
                match VmSpec::decode_bytes(&f.data) {
                    Ok(spec) if spec.autostart => out.push((id.to_owned(), spec)),
                    Ok(_) => {}
                    Err(e) => println!("[hirsel-reconcile] ignoring corrupt spec `{id}`: {e}"),
                }
            }
        }
        out
    };

    if persisted_specs.is_empty() {
        return;
    }
    println!(
        "[hirsel-reconcile] found {} declarative autostart VM spec(s) on virtio-blk; reconciling...",
        persisted_specs.len()
    );
    for (id, spec) in persisted_specs {
        let resolve_target = |t: &RunTarget| -> Result<Vec<u8>, String> {
            match t {
                RunTarget::Bootfs(p) => ctx.read_bootfs_bytes(p),
                RunTarget::Digest(d) => {
                    let st = state.lock().unwrap();
                    st.cache
                        .get(d)
                        .map(|img| img.bytes.clone())
                        .ok_or_else(|| format!("cached image missing: sha256:{}", hex_encode(d)))
                }
            }
        };
        let kernel_bytes = match resolve_target(&spec.kernel) {
            Ok(b) => b,
            Err(e) => {
                println!("[hirsel-reconcile] skipping VM `{id}`: {e}");
                continue;
            }
        };
        let initrd_bytes = match spec.initrd.as_ref() {
            Some(rd) => match resolve_target(rd) {
                Ok(b) => Some(b),
                Err(e) => {
                    println!("[hirsel-reconcile] skipping VM `{id}` initrd: {e}");
                    continue;
                }
            },
            None => None,
        };
        let mut st = state.lock().unwrap();
        let dir_backend = Arc::clone(&st.dir_backend);
        let dns_ip = st.dns_ip;
        match st
            .vm_manager
            .start_vm(ctx, &dir_backend, dns_ip, spec, kernel_bytes, initrd_bytes, false)
        {
            Ok(_) => {
                st.tier2_runs += 1;
                println!("[hirsel-reconcile] auto-started declared VM `{id}`");
            }
            Err(e) => println!("[hirsel-reconcile] failed to auto-start `{id}`: {e}"),
        }
    }
}

fn slot_label(slot: u8) -> &'static str {
    match slot {
        0 => "A",
        1 => "B",
        _ => "none",
    }
}

fn encode_session_response(
    session: &mut SessionState,
    resp: &Response,
    force_plain: bool,
) -> Result<Vec<u8>, String> {
    if !force_plain {
        if let Some(c) = session.cipher_mut() {
            return resp.encode_encrypted(c);
        }
    }
    resp.encode()
}

