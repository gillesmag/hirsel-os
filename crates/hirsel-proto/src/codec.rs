use crate::crypto::SessionCipher;
use crate::{
    FLAG_ENCRYPTED, FRAME_HEADER_LEN, FRAME_MAGIC, MAX_FRAME_PAYLOAD, PROTO_VERSION, PortForward,
    RunTarget, VmNetSpec, VmSpec, VmStatus, VmSummary, VolumeInfo,
};
use std::io::{self, Read, Write};

pub fn crc32(parts: &[&[u8]]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for part in parts {
        for &byte in *part {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
    }
    !crc
}

/// Pure-Rust FIPS 180-4 SHA-256 digest.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut chunks = data.chunks_exact(64);
    for block in &mut chunks {
        compress_sha256(&mut h, block, &K);
    }
    let rem = chunks.remainder();
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let total_tail = if rem.len() < 56 { 64 } else { 128 };
    tail[total_tail - 8..total_tail].copy_from_slice(&bit_len.to_be_bytes());
    compress_sha256(&mut h, &tail[..64], &K);
    if total_tail == 128 {
        compress_sha256(&mut h, &tail[64..128], &K);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn compress_sha256(h: &mut [u32; 8], block: &[u8], k: &[u32; 64]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes(block[i * 4..(i + 1) * 4].try_into().unwrap());
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(k[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);

        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
    h[4] = h[4].wrapping_add(e);
    h[5] = h[5].wrapping_add(f);
    h[6] = h[6].wrapping_add(g);
    h[7] = h[7].wrapping_add(hh);
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

pub(crate) struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| "frame decode overflow".to_string())?;
        if end > self.buf.len() {
            return Err("unexpected EOF in frame payload".into());
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    pub(crate) fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    pub(crate) fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    pub(crate) fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub(crate) fn i32(&mut self) -> Result<i32, String> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub(crate) fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub(crate) fn i64(&mut self) -> Result<i64, String> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub(crate) fn digest(&mut self) -> Result<[u8; 32], String> {
        Ok(self.take(32)?.try_into().unwrap())
    }
    pub(crate) fn bytes(&mut self) -> Result<Vec<u8>, String> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }
    pub(crate) fn string(&mut self) -> Result<String, String> {
        let raw = self.bytes()?;
        String::from_utf8(raw).map_err(|e| format!("invalid UTF-8: {e}"))
    }
    pub(crate) fn string_vec(&mut self) -> Result<Vec<String>, String> {
        let count = self.u32()? as usize;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(self.string()?);
        }
        Ok(out)
    }
    pub(crate) fn target(&mut self) -> Result<RunTarget, String> {
        match self.u8()? {
            0 => Ok(RunTarget::Digest(self.digest()?)),
            1 => Ok(RunTarget::Bootfs(self.string()?)),
            tag => Err(format!("unknown RunTarget tag {tag}")),
        }
    }
    pub(crate) fn vm_net_spec(&mut self) -> Result<Option<VmNetSpec>, String> {
        if self.u8()? == 0 {
            return Ok(None);
        }
        let guest_ip: [u8; 4] = self.take(4)?.try_into().unwrap();
        let gateway_ip: [u8; 4] = self.take(4)?.try_into().unwrap();
        let prefix_len = self.u8()?;
        let mac: [u8; 6] = self.take(6)?.try_into().unwrap();
        let port_count = self.u32()? as usize;
        let mut ports = Vec::with_capacity(port_count);
        for _ in 0..port_count {
            ports.push(PortForward {
                host_port: self.u16()?,
                guest_port: self.u16()?,
            });
        }
        Ok(Some(VmNetSpec {
            guest_ip,
            gateway_ip,
            prefix_len,
            mac,
            ports,
        }))
    }
    pub(crate) fn vm_status(&mut self) -> Result<VmStatus, String> {
        match self.u8()? {
            0 => Ok(VmStatus::Running),
            1 => Ok(VmStatus::Exited),
            2 => Ok(VmStatus::Failed),
            other => Err(format!("unknown VmStatus {other}")),
        }
    }
    pub(crate) fn vm_spec(&mut self) -> Result<VmSpec, String> {
        let name = self.string()?;
        let kernel = self.target()?;
        let initrd = if self.u8()? != 0 {
            Some(self.target()?)
        } else {
            None
        };
        let ram_mib = self.u32()?;
        let vcpus = self.u8()?.max(1);
        let cmdline = self.string()?;
        let net = self.vm_net_spec()?;
        let disk = if self.u8()? != 0 {
            Some(self.string()?)
        } else {
            None
        };
        let autostart = self.u8()? != 0;
        Ok(VmSpec {
            name,
            kernel,
            initrd,
            ram_mib,
            vcpus,
            cmdline,
            net,
            disk,
            autostart,
        })
    }
    pub(crate) fn volume_info(&mut self) -> Result<VolumeInfo, String> {
        Ok(VolumeInfo {
            name: self.string()?,
            size_mib: self.u32()?,
            sectors: self.u64()?,
            start_sector: self.u64()?,
        })
    }
    pub(crate) fn vm_summary(&mut self) -> Result<VmSummary, String> {
        Ok(VmSummary {
            id: self.string()?,
            name: self.string()?,
            status: self.vm_status()?,
            exit_code: self.i32()?,
            error: self.string()?,
            ram_mib: self.u32()?,
            vcpus: self.u8()?,
            disk: self.string()?,
            autostart: self.u8()? != 0,
            uptime_ms: self.u64()?,
            io_exits: self.u64()?,
            mmio_exits: self.u64()?,
            blk_reads: self.u64()?,
            blk_writes: self.u64()?,
            net_rx_packets: self.u64()?,
            net_tx_packets: self.u64()?,
            net: self.vm_net_spec()?,
        })
    }
}

pub(crate) fn put_vm_spec(out: &mut Vec<u8>, spec: &VmSpec) {
    put_string(out, &spec.name);
    put_target(out, &spec.kernel);
    match &spec.initrd {
        Some(rd) => {
            out.push(1);
            put_target(out, rd);
        }
        None => out.push(0),
    }
    out.extend_from_slice(&spec.ram_mib.to_le_bytes());
    out.push(spec.vcpus.max(1));
    put_string(out, &spec.cmdline);
    put_vm_net_spec(out, &spec.net);
    match &spec.disk {
        Some(d) => {
            out.push(1);
            put_string(out, d);
        }
        None => out.push(0),
    }
    out.push(u8::from(spec.autostart));
}

pub(crate) fn put_volume_info(out: &mut Vec<u8>, v: &VolumeInfo) {
    put_string(out, &v.name);
    out.extend_from_slice(&v.size_mib.to_le_bytes());
    out.extend_from_slice(&v.sectors.to_le_bytes());
    out.extend_from_slice(&v.start_sector.to_le_bytes());
}

pub(crate) fn put_vm_net_spec(out: &mut Vec<u8>, net: &Option<VmNetSpec>) {
    match net {
        None => out.push(0),
        Some(n) => {
            out.push(1);
            out.extend_from_slice(&n.guest_ip);
            out.extend_from_slice(&n.gateway_ip);
            out.push(n.prefix_len);
            out.extend_from_slice(&n.mac);
            out.extend_from_slice(&(n.ports.len() as u32).to_le_bytes());
            for pf in &n.ports {
                out.extend_from_slice(&pf.host_port.to_le_bytes());
                out.extend_from_slice(&pf.guest_port.to_le_bytes());
            }
        }
    }
}

pub(crate) fn put_vm_summary(out: &mut Vec<u8>, s: &VmSummary) {
    put_string(out, &s.id);
    put_string(out, &s.name);
    out.push(s.status as u8);
    out.extend_from_slice(&s.exit_code.to_le_bytes());
    put_string(out, &s.error);
    out.extend_from_slice(&s.ram_mib.to_le_bytes());
    out.push(s.vcpus);
    put_string(out, &s.disk);
    out.push(u8::from(s.autostart));
    out.extend_from_slice(&s.uptime_ms.to_le_bytes());
    out.extend_from_slice(&s.io_exits.to_le_bytes());
    out.extend_from_slice(&s.mmio_exits.to_le_bytes());
    out.extend_from_slice(&s.blk_reads.to_le_bytes());
    out.extend_from_slice(&s.blk_writes.to_le_bytes());
    out.extend_from_slice(&s.net_rx_packets.to_le_bytes());
    out.extend_from_slice(&s.net_tx_packets.to_le_bytes());
    put_vm_net_spec(out, &s.net);
}

pub(crate) fn put_bytes(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
}

pub(crate) fn put_string(out: &mut Vec<u8>, s: &str) {
    put_bytes(out, s.as_bytes());
}

pub(crate) fn put_string_vec(out: &mut Vec<u8>, xs: &[String]) {
    out.extend_from_slice(&(xs.len() as u32).to_le_bytes());
    for s in xs {
        put_string(out, s);
    }
}

pub(crate) fn put_target(out: &mut Vec<u8>, t: &RunTarget) {
    match t {
        RunTarget::Digest(d) => {
            out.push(0);
            out.extend_from_slice(d);
        }
        RunTarget::Bootfs(p) => {
            out.push(1);
            put_string(out, p);
        }
    }
}

pub fn encode_frame_with_cipher(
    msg_type: u8,
    payload: &[u8],
    cipher: Option<&mut SessionCipher>,
) -> Result<Vec<u8>, String> {
    let flags = if cipher.is_some() { FLAG_ENCRYPTED } else { 0 };
    let wire_len = payload.len() + if cipher.is_some() { 16 } else { 0 };
    if wire_len > MAX_FRAME_PAYLOAD {
        return Err(format!("frame payload {wire_len} exceeds max"));
    }
    let mut header = [0u8; FRAME_HEADER_LEN];
    header[0..4].copy_from_slice(&FRAME_MAGIC);
    header[4] = PROTO_VERSION;
    header[5] = msg_type;
    header[6..8].copy_from_slice(&flags.to_le_bytes());
    header[8..12].copy_from_slice(&(wire_len as u32).to_le_bytes());

    let wire_payload = match cipher {
        Some(c) => c.seal(&header[0..12], payload),
        None => payload.to_vec(),
    };
    let sum = crc32(&[&header[0..12], &wire_payload]);
    header[12..16].copy_from_slice(&sum.to_le_bytes());

    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + wire_payload.len());
    frame.extend_from_slice(&header);
    frame.extend_from_slice(&wire_payload);
    Ok(frame)
}

pub fn encode_frame(msg_type: u8, payload: &[u8]) -> Result<Vec<u8>, String> {
    encode_frame_with_cipher(msg_type, payload, None)
}


pub struct DecodedFrame {
    pub msg_type: u8,
    pub flags: u16,
    pub payload: Vec<u8>,
}

/// Reads and verifies one framed message from `r`, optionally decrypting if `FLAG_ENCRYPTED`.
pub fn read_frame_with_cipher<R: Read>(
    r: &mut R,
    cipher: Option<&mut SessionCipher>,
) -> io::Result<DecodedFrame> {
    let mut matched = 0usize;
    let mut byte = [0u8; 1];
    while matched < 4 {
        r.read_exact(&mut byte)?;
        if byte[0] == FRAME_MAGIC[matched] {
            matched += 1;
        } else if byte[0] == FRAME_MAGIC[0] {
            matched = 1;
        } else {
            matched = 0;
        }
    }
    let mut rest = [0u8; FRAME_HEADER_LEN - 4];
    r.read_exact(&mut rest)?;
    let mut header = [0u8; FRAME_HEADER_LEN];
    header[0..4].copy_from_slice(&FRAME_MAGIC);
    header[4..16].copy_from_slice(&rest);

    let version = header[4];
    if version != PROTO_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported protocol version {version}"),
        ));
    }
    let msg_type = header[5];
    let flags = u16::from_le_bytes(header[6..8].try_into().unwrap());
    let payload_len = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
    if payload_len > MAX_FRAME_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame payload {payload_len} exceeds limit"),
        ));
    }
    let expected_crc = u32::from_le_bytes(header[12..16].try_into().unwrap());
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        r.read_exact(&mut payload)?;
    }
    let actual_crc = crc32(&[&header[0..12], &payload]);
    if actual_crc != expected_crc {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("CRC32 mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"),
        ));
    }
    let plain = if (flags & FLAG_ENCRYPTED) != 0 {
        let Some(c) = cipher else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "received encrypted frame without active session cipher",
            ));
        };
        c.open(&header[0..12], &payload)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
    } else {
        payload
    };
    Ok(DecodedFrame {
        msg_type,
        flags,
        payload: plain,
    })
}

pub fn read_frame<R: Read>(r: &mut R) -> io::Result<(u8, Vec<u8>)> {
    let f = read_frame_with_cipher(r, None)?;
    Ok((f.msg_type, f.payload))
}

pub fn write_frame<W: Write>(w: &mut W, frame: &[u8]) -> io::Result<()> {
    w.write_all(frame)?;
    w.flush()
}

