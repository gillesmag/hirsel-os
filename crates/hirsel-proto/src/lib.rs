//! Zero-dependency binary RPC wire protocol, CRC32, SHA-256, and RFC 8439
//! ChaCha20-Poly1305 AEAD transport shared between `hirsel-init` and `hirsel-os-ctl`.
//!
//! Frame layout (little-endian):
//! ```text
//!   [0..4]   magic       = b"HRSL"
//!   [4]      version     = 1
//!   [5]      msg_type    = u8
//!   [6..8]   flags       = u16 (bit 0 = FLAG_ENCRYPTED)
//!   [8..12]  payload_len = u32 (<= MAX_FRAME_PAYLOAD)
//!   [12..16] crc32       = IEEE CRC32 over header[0..12] || payload
//!   [16..]   payload     = [u8; payload_len] (AEAD ciphertext||tag if FLAG_ENCRYPTED)
//! ```

mod codec;
pub mod crypto;
mod request;
mod response;
pub mod x25519;

use codec::{Cursor, put_vm_spec};


pub const FRAME_MAGIC: [u8; 4] = *b"HRSL";
pub const PROTO_VERSION: u8 = 1;
pub const FRAME_HEADER_LEN: usize = 16;
pub const MAX_FRAME_PAYLOAD: usize = 16 * 1024 * 1024;
pub const DEFAULT_CHUNK_SIZE: usize = 48 * 1024;
pub const FLAG_ENCRYPTED: u16 = 0x0001;

// Request message types (0x01..0x7F)
pub(crate) const REQ_PING: u8 = 0x01;
pub(crate) const REQ_INFO: u8 = 0x02;
pub(crate) const REQ_HAS_IMAGE: u8 = 0x03;
pub(crate) const REQ_PUT_IMAGE_START: u8 = 0x04;
pub(crate) const REQ_PUT_IMAGE_CHUNK: u8 = 0x05;
pub(crate) const REQ_PUT_IMAGE_FINISH: u8 = 0x06;
pub(crate) const REQ_RUN_TIER1: u8 = 0x07;
pub(crate) const REQ_RUN_TIER2: u8 = 0x08;
pub(crate) const REQ_AUTH_HELLO: u8 = 0x09;
pub(crate) const REQ_AUTH_VERIFY: u8 = 0x0A;
pub(crate) const REQ_LIST_IMAGES: u8 = 0x0B;
pub(crate) const REQ_UPGRADE_START: u8 = 0x0C;
pub(crate) const REQ_UPGRADE_CHUNK: u8 = 0x0D;
pub(crate) const REQ_UPGRADE_FINISH: u8 = 0x0E;
pub(crate) const REQ_UPGRADE_STATUS: u8 = 0x0F;
pub(crate) const REQ_VM_START: u8 = 0x10;
pub(crate) const REQ_VM_LIST: u8 = 0x11;
pub(crate) const REQ_VM_INSPECT: u8 = 0x12;
pub(crate) const REQ_VM_LOGS: u8 = 0x13;
pub(crate) const REQ_VM_CONSOLE_WRITE: u8 = 0x14;
pub(crate) const REQ_VM_STOP: u8 = 0x15;
pub(crate) const REQ_VM_REMOVE: u8 = 0x16;
pub(crate) const REQ_VM_EXEC: u8 = 0x17;
pub(crate) const REQ_VOL_CREATE: u8 = 0x18;
pub(crate) const REQ_VOL_LIST: u8 = 0x19;
pub(crate) const REQ_VOL_REMOVE: u8 = 0x1A;
pub(crate) const REQ_UPGRADE_COMMIT: u8 = 0x1B;
pub(crate) const REQ_UPGRADE_ROLLBACK: u8 = 0x1C;
pub(crate) const REQ_NODE_REBOOT: u8 = 0x1D;

// Response message types (0x81..0xFF)
pub(crate) const RESP_PONG: u8 = 0x81;
pub(crate) const RESP_INFO: u8 = 0x82;
pub(crate) const RESP_IMAGE_STATUS: u8 = 0x83;
pub(crate) const RESP_OK: u8 = 0x84;
pub(crate) const RESP_CHUNK_ACK: u8 = 0x85;
pub(crate) const RESP_RUN_RESULT: u8 = 0x86;
pub(crate) const RESP_AUTH_CHALLENGE: u8 = 0x87;
pub(crate) const RESP_AUTH_OK: u8 = 0x88;
pub(crate) const RESP_IMAGE_LIST: u8 = 0x89;
pub(crate) const RESP_UPGRADE_INFO: u8 = 0x8A;
pub(crate) const RESP_VM_INFO: u8 = 0x8B;
pub(crate) const RESP_VM_LIST: u8 = 0x8C;
pub(crate) const RESP_VM_LOGS: u8 = 0x8D;
pub(crate) const RESP_VM_EXEC: u8 = 0x8E;
pub(crate) const RESP_VOL_INFO: u8 = 0x8F;
pub(crate) const RESP_VOL_LIST: u8 = 0x90;
pub(crate) const RESP_ERROR: u8 = 0xFF;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunTarget {
    /// Content-addressed SHA-256 digest of a previously uploaded image.
    Digest([u8; 32]),
    /// Path inside the immutable BOOTFS image (e.g. `bin/hirsel-hello`).
    Bootfs(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier2Mode {
    /// Freestanding 64-bit Ring-0 ELF binary booted directly inside AMD SVM / Intel VMX.
    RawElf = 0,
    /// Unmodified Linux x86-64 static ELF booted in Ring 3 inside `bin/hirsel-linux-shim.elf`.
    LinuxUserElf = 1,
    /// Full upstream Linux x86-64 kernel (`vmlinux` ELF or `bzImage`) + optional `initramfs`.
    LinuxKernel = 2,
}

/// L4 TCP port forward from Hirsel-OS node `host_port` to guest VM `guest_port`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PortForward {
    pub host_port: u16,
    pub guest_port: u16,
}

/// Virtual Ethernet + IPv4 + port-forwarding configuration for a managed Linux MicroVM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmNetSpec {
    pub guest_ip: [u8; 4],
    pub gateway_ip: [u8; 4],
    pub prefix_len: u8,
    pub mac: [u8; 6],
    pub ports: Vec<PortForward>,
}

/// Declarative specification for launching a persistent managed Tier 2 Linux MicroVM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmSpec {
    pub name: String,
    pub kernel: RunTarget,
    pub initrd: Option<RunTarget>,
    pub ram_mib: u32,
    pub vcpus: u8,
    pub cmdline: String,
    pub net: Option<VmNetSpec>,
    /// Optional persistent volume name (from `vol create`) attached at `/dev/vda`.
    pub disk: Option<String>,
    /// If true, persist spec in `HRSLFS01` and reconcile/auto-start on cold node boot.
    pub autostart: bool,
}

impl VmSpec {
    pub fn encode_bytes(&self) -> Vec<u8> {
        let mut p = Vec::new();
        put_vm_spec(&mut p, self);
        p
    }

    pub fn decode_bytes(buf: &[u8]) -> Result<Self, String> {
        let mut c = Cursor::new(buf);
        c.vm_spec()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmStatus {
    Running = 0,
    Exited = 1,
    Failed = 2,
}

impl VmStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            VmStatus::Running => "running",
            VmStatus::Exited => "exited",
            VmStatus::Failed => "failed",
        }
    }
}

/// Live runtime status and counters for a managed Tier 2 MicroVM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmSummary {
    pub id: String,
    pub name: String,
    pub status: VmStatus,
    pub exit_code: i32,
    pub error: String,
    pub ram_mib: u32,
    pub vcpus: u8,
    pub disk: String,
    pub autostart: bool,
    pub uptime_ms: u64,
    pub io_exits: u64,
    pub mmio_exits: u64,
    pub blk_reads: u64,
    pub blk_writes: u64,
    pub net_rx_packets: u64,
    pub net_tx_packets: u64,
    pub net: Option<VmNetSpec>,
}

/// Persistent named block volume carved out of Hirsel-OS's `virtio-blk` store (`HRSLVOL1`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeInfo {
    pub name: String,
    pub size_mib: u32,
    pub sectors: u64,
    pub start_sector: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    AuthHello {
        client_nonce: [u8; 32],
        client_pubkey: [u8; 32],
    },
    AuthVerify {
        client_mac: [u8; 32],
    },
    Ping {
        nonce: u64,
    },
    Info,
    ListImages,
    HasImage {
        digest: [u8; 32],
    },
    PutImageStart {
        digest: [u8; 32],
        total_size: u64,
        name: String,
    },
    PutImageChunk {
        offset: u64,
        data: Vec<u8>,
    },
    PutImageFinish {
        digest: [u8; 32],
    },
    RunTier1 {
        target: RunTarget,
        name: String,
        args: Vec<String>,
        env: Vec<String>,
        timeout_ms: u64,
        grant_dir: bool,
        grant_net: bool,
    },
    RunTier2 {
        target: RunTarget,
        ram_mib: u32,
        max_vm_exits: u64,
        mode: Tier2Mode,
        cmdline: String,
        initrd: Option<RunTarget>,
    },
    UpgradeStart {
        digest: [u8; 32],
        total_size: u64,
    },
    UpgradeChunk {
        offset: u64,
        data: Vec<u8>,
    },
    UpgradeFinish {
        digest: [u8; 32],
    },
    UpgradeStatus,
    UpgradeCommit,
    UpgradeRollback,
    NodeReboot,
    VmStart(VmSpec),
    VmList,
    VmInspect {
        id: String,
    },
    VmLogs {
        id: String,
        offset: u64,
        max_bytes: u32,
    },
    VmConsoleWrite {
        id: String,
        data: Vec<u8>,
    },
    VmStop {
        id: String,
    },
    VmRemove {
        id: String,
    },
    VmExec {
        id: String,
        command: String,
        timeout_ms: u64,
    },
    VolumeCreate {
        name: String,
        size_mib: u32,
        initial_image: Option<RunTarget>,
    },
    VolumeList,
    VolumeRemove {
        name: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeInfo {
    pub mono_ns: u64,
    pub boot_ns: u64,
    pub has_vmex: bool,
    pub has_hypervisor: bool,
    pub has_net: bool,
    pub has_blk: bool,
    pub auth_enabled: bool,
    pub pfs_x25519: bool,
    pub dhcp_active: bool,
    pub ipv4: [u8; 4],
    pub gateway_ip: [u8; 4],
    pub active_slot: u8,
    pub pending_slot: u8,
    pub disk_mib: u32,
    pub persisted_images: u32,
    pub cached_images: u32,
    pub tier1_runs: u64,
    pub tier2_runs: u64,
    pub bootfs_entries: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageEntry {
    pub digest: [u8; 32],
    pub name: String,
    pub size: u64,
    pub persisted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpgradeInfo {
    pub active_slot: u8,
    pub pending_slot: u8,
    pub staged_digest: [u8; 32],
    pub staged_size: u64,
    pub boot_attempts: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunResult {
    pub exit_code: i64,
    pub stdout: Vec<u8>,
    pub elapsed_us: u64,
    pub io_exits: u64,
    pub mmio_exits: u64,
    pub bells: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Response {
    AuthChallenge {
        server_nonce: [u8; 32],
        server_pubkey: [u8; 32],
        server_mac: [u8; 32],
    },
    AuthOk,
    Pong {
        nonce: u64,
        mono_ns: u64,
    },
    Info(NodeInfo),
    ImageList(Vec<ImageEntry>),
    ImageStatus {
        present: bool,
        size: u64,
    },
    Ok,
    ChunkAck {
        received: u64,
    },
    RunResult(RunResult),
    UpgradeInfo(UpgradeInfo),
    VmInfo(VmSummary),
    VmList(Vec<VmSummary>),
    VmLogs {
        data: Vec<u8>,
        next_offset: u64,
        status: VmStatus,
    },
    ExecResult {
        exit_code: i32,
        stdout: Vec<u8>,
    },
    VolumeInfo(VolumeInfo),
    VolumeList(Vec<VolumeInfo>),
    Error {
        message: String,
    },
}

/// Computes IEEE 802.3 CRC-32 (polynomial 0xEDB88320).

pub use codec::{
    DecodedFrame, crc32, encode_frame, encode_frame_with_cipher, hex_encode, read_frame,
    read_frame_with_cipher, sha256, write_frame,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::SessionCipher;
    use crate::crypto::{
        client_auth_mac, ct_eq_32, derive_cluster_key, derive_session_keys, server_auth_mac,
    };

    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            hex_encode(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn crc32_known_vector() {
        assert_eq!(crc32(&[b"123456789"]), 0xCBF4_3926);
    }

    #[test]
    fn encrypted_session_roundtrip() {
        let key = derive_cluster_key(crypto::DEFAULT_DEV_KEY_STR);
        let cn = sha256(b"client-nonce");
        let sn = sha256(b"server-nonce");
        let smac = server_auth_mac(&key, &cn, &sn);
        let cmac = client_auth_mac(&key, &cn, &sn);
        assert!(ct_eq_32(&smac, &server_auth_mac(&key, &cn, &sn)));
        assert!(ct_eq_32(&cmac, &client_auth_mac(&key, &cn, &sn)));

        let (c2s, s2c) = derive_session_keys(&key, &cn, &sn);
        let mut cli = SessionCipher::new(c2s, s2c);
        let mut srv = SessionCipher::new(s2c, c2s);

        let req = Request::RunTier1 {
            target: RunTarget::Digest(sha256(b"elf")),
            name: "app".into(),
            args: vec!["--flag".into(), "42".into()],
            env: vec!["MODE=prod".into()],
            timeout_ms: 5000,
            grant_dir: true,
            grant_net: true,
        };
        let wire = req.encode_encrypted(&mut cli).unwrap();
        let mut slice = wire.as_slice();
        let dec = read_frame_with_cipher(&mut slice, Some(&mut srv)).unwrap();
        assert_eq!(dec.flags & FLAG_ENCRYPTED, FLAG_ENCRYPTED);
        assert_eq!(Request::decode_body(dec.msg_type, &dec.payload).unwrap(), req);

        // Also verify managed VM spec + PFS handshake + volume/exec RPC wire roundtrip.
        let vm_spec = VmSpec {
            name: "dev-1".into(),
            kernel: RunTarget::Digest(sha256(b"vmlinux")),
            initrd: Some(RunTarget::Digest(sha256(b"initrd"))),
            ram_mib: 128,
            vcpus: 2,
            cmdline: "console=ttyS0".into(),
            net: Some(VmNetSpec {
                guest_ip: [10, 0, 3, 2],
                gateway_ip: [10, 0, 3, 1],
                prefix_len: 24,
                mac: [0x02, 0x48, 0x52, 0x53, 0x4c, 0x01],
                ports: vec![PortForward {
                    host_port: 2222,
                    guest_port: 22,
                }],
            }),
            disk: Some("data-1".into()),
            autostart: true,
        };
        assert_eq!(VmSpec::decode_bytes(&vm_spec.encode_bytes()).unwrap(), vm_spec);

        let vm_req = Request::VmStart(vm_spec);
        let wire2 = vm_req.encode_encrypted(&mut cli).unwrap();
        let mut slice2 = wire2.as_slice();
        let dec2 = read_frame_with_cipher(&mut slice2, Some(&mut srv)).unwrap();
        assert_eq!(Request::decode_body(dec2.msg_type, &dec2.payload).unwrap(), vm_req);

        // Verify X25519 PFS session key agreement & authenticated AEAD exchange.
        let cli_sec = sha256(b"cli-ephemeral-secret");
        let srv_sec = sha256(b"srv-ephemeral-secret");
        let cli_pub = x25519::x25519_public_key(&cli_sec);
        let srv_pub = x25519::x25519_public_key(&srv_sec);
        let ss_cli = x25519::x25519(&cli_sec, &srv_pub);
        let ss_srv = x25519::x25519(&srv_sec, &cli_pub);
        assert_eq!(ss_cli, ss_srv);

        let mut pfs_cli = SessionCipher::new_client_pfs(&key, &ss_cli, &cn, &sn);
        let mut pfs_srv = SessionCipher::new_server_pfs(&key, &ss_srv, &cn, &sn);
        let exec_req = Request::VmExec {
            id: "airgap-1".into(),
            command: "uname -r && nproc".into(),
            timeout_ms: 5000,
        };
        let wire3 = exec_req.encode_encrypted(&mut pfs_cli).unwrap();
        let mut slice3 = wire3.as_slice();
        let dec3 = read_frame_with_cipher(&mut slice3, Some(&mut pfs_srv)).unwrap();
        assert_eq!(Request::decode_body(dec3.msg_type, &dec3.payload).unwrap(), exec_req);
    }
}
