use crate::codec::{
    Cursor, encode_frame_with_cipher, put_bytes, put_string, put_string_vec, put_vm_summary,
    put_volume_info,
};
use crate::crypto::SessionCipher;
use crate::*;

impl Response {
    pub fn to_parts(&self) -> (u8, Vec<u8>) {
        let mut p = Vec::new();
        let ty = match self {
            Response::AuthChallenge {
                server_nonce,
                server_pubkey,
                server_mac,
            } => {
                p.extend_from_slice(server_nonce);
                p.extend_from_slice(server_pubkey);
                p.extend_from_slice(server_mac);
                RESP_AUTH_CHALLENGE
            }
            Response::AuthOk => RESP_AUTH_OK,
            Response::Pong { nonce, mono_ns } => {
                p.extend_from_slice(&nonce.to_le_bytes());
                p.extend_from_slice(&mono_ns.to_le_bytes());
                RESP_PONG
            }
            Response::Info(info) => {
                p.extend_from_slice(&info.mono_ns.to_le_bytes());
                p.extend_from_slice(&info.boot_ns.to_le_bytes());
                p.push(u8::from(info.has_vmex));
                p.push(u8::from(info.has_hypervisor));
                p.push(u8::from(info.has_net));
                p.push(u8::from(info.has_blk));
                p.push(u8::from(info.auth_enabled));
                p.push(u8::from(info.pfs_x25519));
                p.push(u8::from(info.dhcp_active));
                p.extend_from_slice(&info.ipv4);
                p.extend_from_slice(&info.gateway_ip);
                p.push(info.active_slot);
                p.push(info.pending_slot);
                p.extend_from_slice(&info.disk_mib.to_le_bytes());
                p.extend_from_slice(&info.persisted_images.to_le_bytes());
                p.extend_from_slice(&info.cached_images.to_le_bytes());
                p.extend_from_slice(&info.tier1_runs.to_le_bytes());
                p.extend_from_slice(&info.tier2_runs.to_le_bytes());
                put_string_vec(&mut p, &info.bootfs_entries);
                RESP_INFO
            }
            Response::ImageList(list) => {
                p.extend_from_slice(&(list.len() as u32).to_le_bytes());
                for item in list {
                    p.extend_from_slice(&item.digest);
                    put_string(&mut p, &item.name);
                    p.extend_from_slice(&item.size.to_le_bytes());
                    p.push(u8::from(item.persisted));
                }
                RESP_IMAGE_LIST
            }
            Response::ImageStatus { present, size } => {
                p.push(u8::from(*present));
                p.extend_from_slice(&size.to_le_bytes());
                RESP_IMAGE_STATUS
            }
            Response::Ok => RESP_OK,
            Response::ChunkAck { received } => {
                p.extend_from_slice(&received.to_le_bytes());
                RESP_CHUNK_ACK
            }
            Response::RunResult(r) => {
                p.extend_from_slice(&r.exit_code.to_le_bytes());
                put_bytes(&mut p, &r.stdout);
                p.extend_from_slice(&r.elapsed_us.to_le_bytes());
                p.extend_from_slice(&r.io_exits.to_le_bytes());
                p.extend_from_slice(&r.mmio_exits.to_le_bytes());
                p.extend_from_slice(&r.bells.to_le_bytes());
                RESP_RUN_RESULT
            }
            Response::UpgradeInfo(u) => {
                p.push(u.active_slot);
                p.push(u.pending_slot);
                p.extend_from_slice(&u.staged_digest);
                p.extend_from_slice(&u.staged_size.to_le_bytes());
                p.extend_from_slice(&u.boot_attempts.to_le_bytes());
                RESP_UPGRADE_INFO
            }
            Response::VmInfo(s) => {
                put_vm_summary(&mut p, s);
                RESP_VM_INFO
            }
            Response::VmList(list) => {
                p.extend_from_slice(&(list.len() as u32).to_le_bytes());
                for item in list {
                    put_vm_summary(&mut p, item);
                }
                RESP_VM_LIST
            }
            Response::VmLogs {
                data,
                next_offset,
                status,
            } => {
                put_bytes(&mut p, data);
                p.extend_from_slice(&next_offset.to_le_bytes());
                p.push(*status as u8);
                RESP_VM_LOGS
            }
            Response::ExecResult { exit_code, stdout } => {
                p.extend_from_slice(&exit_code.to_le_bytes());
                put_bytes(&mut p, stdout);
                RESP_VM_EXEC
            }
            Response::VolumeInfo(v) => {
                put_volume_info(&mut p, v);
                RESP_VOL_INFO
            }
            Response::VolumeList(list) => {
                p.extend_from_slice(&(list.len() as u32).to_le_bytes());
                for v in list {
                    put_volume_info(&mut p, v);
                }
                RESP_VOL_LIST
            }
            Response::Error { message } => {
                put_string(&mut p, message);
                RESP_ERROR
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
            RESP_AUTH_CHALLENGE => Ok(Response::AuthChallenge {
                server_nonce: c.digest()?,
                server_pubkey: c.digest()?,
                server_mac: c.digest()?,
            }),
            RESP_AUTH_OK => Ok(Response::AuthOk),
            RESP_PONG => Ok(Response::Pong {
                nonce: c.u64()?,
                mono_ns: c.u64()?,
            }),
            RESP_INFO => Ok(Response::Info(NodeInfo {
                mono_ns: c.u64()?,
                boot_ns: c.u64()?,
                has_vmex: c.u8()? != 0,
                has_hypervisor: c.u8()? != 0,
                has_net: c.u8()? != 0,
                has_blk: c.u8()? != 0,
                auth_enabled: c.u8()? != 0,
                pfs_x25519: c.u8()? != 0,
                dhcp_active: c.u8()? != 0,
                ipv4: c.take(4)?.try_into().unwrap(),
                gateway_ip: c.take(4)?.try_into().unwrap(),
                active_slot: c.u8()?,
                pending_slot: c.u8()?,
                disk_mib: c.u32()?,
                persisted_images: c.u32()?,
                cached_images: c.u32()?,
                tier1_runs: c.u64()?,
                tier2_runs: c.u64()?,
                bootfs_entries: c.string_vec()?,
            })),
            RESP_IMAGE_LIST => {
                let count = c.u32()? as usize;
                let mut list = Vec::with_capacity(count);
                for _ in 0..count {
                    list.push(ImageEntry {
                        digest: c.digest()?,
                        name: c.string()?,
                        size: c.u64()?,
                        persisted: c.u8()? != 0,
                    });
                }
                Ok(Response::ImageList(list))
            }
            RESP_IMAGE_STATUS => Ok(Response::ImageStatus {
                present: c.u8()? != 0,
                size: c.u64()?,
            }),
            RESP_OK => Ok(Response::Ok),
            RESP_CHUNK_ACK => Ok(Response::ChunkAck { received: c.u64()? }),
            RESP_RUN_RESULT => Ok(Response::RunResult(RunResult {
                exit_code: c.i64()?,
                stdout: c.bytes()?,
                elapsed_us: c.u64()?,
                io_exits: c.u64()?,
                mmio_exits: c.u64()?,
                bells: c.u64()?,
            })),
            RESP_UPGRADE_INFO => Ok(Response::UpgradeInfo(UpgradeInfo {
                active_slot: c.u8()?,
                pending_slot: c.u8()?,
                staged_digest: c.digest()?,
                staged_size: c.u64()?,
                boot_attempts: c.u32()?,
            })),
            RESP_VM_INFO => Ok(Response::VmInfo(c.vm_summary()?)),
            RESP_VM_LIST => {
                let count = c.u32()? as usize;
                let mut list = Vec::with_capacity(count);
                for _ in 0..count {
                    list.push(c.vm_summary()?);
                }
                Ok(Response::VmList(list))
            }
            RESP_VM_LOGS => Ok(Response::VmLogs {
                data: c.bytes()?,
                next_offset: c.u64()?,
                status: c.vm_status()?,
            }),
            RESP_VM_EXEC => Ok(Response::ExecResult {
                exit_code: c.i32()?,
                stdout: c.bytes()?,
            }),
            RESP_VOL_INFO => Ok(Response::VolumeInfo(c.volume_info()?)),
            RESP_VOL_LIST => {
                let count = c.u32()? as usize;
                let mut list = Vec::with_capacity(count);
                for _ in 0..count {
                    list.push(c.volume_info()?);
                }
                Ok(Response::VolumeList(list))
            }
            RESP_ERROR => Ok(Response::Error {
                message: c.string()?,
            }),
            other => Err(format!("unknown Response type {other:#x}")),
        }
    }
}

