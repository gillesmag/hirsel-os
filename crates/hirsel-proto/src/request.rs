use crate::codec::{
    Cursor, encode_frame_with_cipher, put_bytes, put_string, put_string_vec, put_target,
    put_vm_spec,
};
use crate::crypto::SessionCipher;
use crate::*;

impl Request {
    pub fn to_parts(&self) -> (u8, Vec<u8>) {
        let mut p = Vec::new();
        let ty = match self {
            Request::AuthHello {
                client_nonce,
                client_pubkey,
            } => {
                p.extend_from_slice(client_nonce);
                p.extend_from_slice(client_pubkey);
                REQ_AUTH_HELLO
            }
            Request::AuthVerify { client_mac } => {
                p.extend_from_slice(client_mac);
                REQ_AUTH_VERIFY
            }
            Request::Ping { nonce } => {
                p.extend_from_slice(&nonce.to_le_bytes());
                REQ_PING
            }
            Request::Info => REQ_INFO,
            Request::ListImages => REQ_LIST_IMAGES,
            Request::HasImage { digest } => {
                p.extend_from_slice(digest);
                REQ_HAS_IMAGE
            }
            Request::PutImageStart {
                digest,
                total_size,
                name,
            } => {
                p.extend_from_slice(digest);
                p.extend_from_slice(&total_size.to_le_bytes());
                put_string(&mut p, name);
                REQ_PUT_IMAGE_START
            }
            Request::PutImageChunk { offset, data } => {
                p.extend_from_slice(&offset.to_le_bytes());
                put_bytes(&mut p, data);
                REQ_PUT_IMAGE_CHUNK
            }
            Request::PutImageFinish { digest } => {
                p.extend_from_slice(digest);
                REQ_PUT_IMAGE_FINISH
            }
            Request::RunTier1 {
                target,
                name,
                args,
                env,
                timeout_ms,
                grant_dir,
                grant_net,
            } => {
                put_target(&mut p, target);
                put_string(&mut p, name);
                put_string_vec(&mut p, args);
                put_string_vec(&mut p, env);
                p.extend_from_slice(&timeout_ms.to_le_bytes());
                p.push(u8::from(*grant_dir));
                p.push(u8::from(*grant_net));
                REQ_RUN_TIER1
            }
            Request::RunTier2 {
                target,
                ram_mib,
                max_vm_exits,
                mode,
                cmdline,
                initrd,
            } => {
                put_target(&mut p, target);
                p.extend_from_slice(&ram_mib.to_le_bytes());
                p.extend_from_slice(&max_vm_exits.to_le_bytes());
                p.push(*mode as u8);
                put_string(&mut p, cmdline);
                match initrd {
                    Some(rd) => {
                        p.push(1);
                        put_target(&mut p, rd);
                    }
                    None => p.push(0),
                }
                REQ_RUN_TIER2
            }
            Request::UpgradeStart { digest, total_size } => {
                p.extend_from_slice(digest);
                p.extend_from_slice(&total_size.to_le_bytes());
                REQ_UPGRADE_START
            }
            Request::UpgradeChunk { offset, data } => {
                p.extend_from_slice(&offset.to_le_bytes());
                put_bytes(&mut p, data);
                REQ_UPGRADE_CHUNK
            }
            Request::UpgradeFinish { digest } => {
                p.extend_from_slice(digest);
                REQ_UPGRADE_FINISH
            }
            Request::UpgradeStatus => REQ_UPGRADE_STATUS,
            Request::UpgradeCommit => REQ_UPGRADE_COMMIT,
            Request::UpgradeRollback => REQ_UPGRADE_ROLLBACK,
            Request::NodeReboot => REQ_NODE_REBOOT,
            Request::VmStart(spec) => {
                put_vm_spec(&mut p, spec);
                REQ_VM_START
            }
            Request::VmList => REQ_VM_LIST,
            Request::VmInspect { id } => {
                put_string(&mut p, id);
                REQ_VM_INSPECT
            }
            Request::VmLogs {
                id,
                offset,
                max_bytes,
            } => {
                put_string(&mut p, id);
                p.extend_from_slice(&offset.to_le_bytes());
                p.extend_from_slice(&max_bytes.to_le_bytes());
                REQ_VM_LOGS
            }
            Request::VmConsoleWrite { id, data } => {
                put_string(&mut p, id);
                put_bytes(&mut p, data);
                REQ_VM_CONSOLE_WRITE
            }
            Request::VmStop { id } => {
                put_string(&mut p, id);
                REQ_VM_STOP
            }
            Request::VmRemove { id } => {
                put_string(&mut p, id);
                REQ_VM_REMOVE
            }
            Request::VmExec {
                id,
                command,
                timeout_ms,
            } => {
                put_string(&mut p, id);
                put_string(&mut p, command);
                p.extend_from_slice(&timeout_ms.to_le_bytes());
                REQ_VM_EXEC
            }
            Request::VolumeCreate {
                name,
                size_mib,
                initial_image,
            } => {
                put_string(&mut p, name);
                p.extend_from_slice(&size_mib.to_le_bytes());
                match initial_image {
                    Some(t) => {
                        p.push(1);
                        put_target(&mut p, t);
                    }
                    None => p.push(0),
                }
                REQ_VOL_CREATE
            }
            Request::VolumeList => REQ_VOL_LIST,
            Request::VolumeRemove { name } => {
                put_string(&mut p, name);
                REQ_VOL_REMOVE
            }
        };
        (ty, p)
    }

    pub fn encode(&self) -> Result<Vec<u8>, String> {
        let (ty, p) = self.to_parts();
        encode_frame(ty, &p)
    }

    pub fn encode_encrypted(&self, cipher: &mut SessionCipher) -> Result<Vec<u8>, String> {
        let (ty, p) = self.to_parts();
        encode_frame_with_cipher(ty, &p, Some(cipher))
    }

    pub fn decode_body(msg_type: u8, payload: &[u8]) -> Result<Self, String> {
        let mut c = Cursor::new(payload);
        match msg_type {
            REQ_AUTH_HELLO => Ok(Request::AuthHello {
                client_nonce: c.digest()?,
                client_pubkey: c.digest()?,
            }),
            REQ_AUTH_VERIFY => Ok(Request::AuthVerify {
                client_mac: c.digest()?,
            }),
            REQ_PING => Ok(Request::Ping { nonce: c.u64()? }),
            REQ_INFO => Ok(Request::Info),
            REQ_LIST_IMAGES => Ok(Request::ListImages),
            REQ_HAS_IMAGE => Ok(Request::HasImage { digest: c.digest()? }),
            REQ_PUT_IMAGE_START => Ok(Request::PutImageStart {
                digest: c.digest()?,
                total_size: c.u64()?,
                name: c.string()?,
            }),
            REQ_PUT_IMAGE_CHUNK => Ok(Request::PutImageChunk {
                offset: c.u64()?,
                data: c.bytes()?,
            }),
            REQ_PUT_IMAGE_FINISH => Ok(Request::PutImageFinish { digest: c.digest()? }),
            REQ_RUN_TIER1 => Ok(Request::RunTier1 {
                target: c.target()?,
                name: c.string()?,
                args: c.string_vec()?,
                env: c.string_vec()?,
                timeout_ms: c.u64()?,
                grant_dir: c.u8()? != 0,
                grant_net: c.u8()? != 0,
            }),
            REQ_RUN_TIER2 => {
                let target = c.target()?;
                let ram_mib = c.u32()?;
                let max_vm_exits = c.u64()?;
                let mode = match c.u8()? {
                    0 => Tier2Mode::RawElf,
                    1 => Tier2Mode::LinuxUserElf,
                    2 => Tier2Mode::LinuxKernel,
                    other => return Err(format!("unknown Tier2Mode {other}")),
                };
                let cmdline = c.string()?;
                let initrd = if c.u8()? != 0 {
                    Some(c.target()?)
                } else {
                    None
                };
                Ok(Request::RunTier2 {
                    target,
                    ram_mib,
                    max_vm_exits,
                    mode,
                    cmdline,
                    initrd,
                })
            }
            REQ_UPGRADE_START => Ok(Request::UpgradeStart {
                digest: c.digest()?,
                total_size: c.u64()?,
            }),
            REQ_UPGRADE_CHUNK => Ok(Request::UpgradeChunk {
                offset: c.u64()?,
                data: c.bytes()?,
            }),
            REQ_UPGRADE_FINISH => Ok(Request::UpgradeFinish { digest: c.digest()? }),
            REQ_UPGRADE_STATUS => Ok(Request::UpgradeStatus),
            REQ_UPGRADE_COMMIT => Ok(Request::UpgradeCommit),
            REQ_UPGRADE_ROLLBACK => Ok(Request::UpgradeRollback),
            REQ_NODE_REBOOT => Ok(Request::NodeReboot),
            REQ_VM_START => Ok(Request::VmStart(c.vm_spec()?)),
            REQ_VM_LIST => Ok(Request::VmList),
            REQ_VM_INSPECT => Ok(Request::VmInspect { id: c.string()? }),
            REQ_VM_LOGS => Ok(Request::VmLogs {
                id: c.string()?,
                offset: c.u64()?,
                max_bytes: c.u32()?,
            }),
            REQ_VM_CONSOLE_WRITE => Ok(Request::VmConsoleWrite {
                id: c.string()?,
                data: c.bytes()?,
            }),
            REQ_VM_STOP => Ok(Request::VmStop { id: c.string()? }),
            REQ_VM_REMOVE => Ok(Request::VmRemove { id: c.string()? }),
            REQ_VM_EXEC => Ok(Request::VmExec {
                id: c.string()?,
                command: c.string()?,
                timeout_ms: c.u64()?,
            }),
            REQ_VOL_CREATE => {
                let name = c.string()?;
                let size_mib = c.u32()?;
                let initial_image = if c.u8()? != 0 {
                    Some(c.target()?)
                } else {
                    None
                };
                Ok(Request::VolumeCreate {
                    name,
                    size_mib,
                    initial_image,
                })
            }
            REQ_VOL_LIST => Ok(Request::VolumeList),
            REQ_VOL_REMOVE => Ok(Request::VolumeRemove { name: c.string()? }),
            other => Err(format!("unknown Request type {other:#x}")),
        }
    }
}

