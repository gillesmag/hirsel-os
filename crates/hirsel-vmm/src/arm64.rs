//! Tier 2 ARM64 (EL2 / GICv3) Hardware-Isolated MicroVM Backend for Hirsel-OS on Zircon.
//!
//! Provides:
//!   - ARM64 Linux `Image` boot header parser (`parse_arm64_image_header`).
//!   - Dependency-free Flattened Device Tree (FDT v17 / DTB) generator (`build_arm64_dtb`)
//!     describing RAM, PSCI CPUs, GICv3, PL011 UART (`0x0900_0000`), and virtio-mmio
//!     console (`0x0a00_0000`), block (`0x0a00_1000`), and net (`0x0a00_2000`) devices.
//!   - Full `run_managed_linux_vm` implementation on `aarch64-unknown-fuchsia` using Zircon
//!     `zx_guest_create`, `zx_vcpu_create`, `zx_vcpu_enter`, and pre-decoded
//!     `zx_packet_guest_mem_t` MMIO traps.

pub const ARM64_RAM_BASE: u64 = 0x4000_0000;
pub const ARM64_GICD_BASE: u64 = 0x0800_0000;
pub const ARM64_GICD_SIZE: u64 = 0x0001_0000;
pub const ARM64_GICR_BASE: u64 = 0x080A_0000;
pub const ARM64_GICR_SIZE: u64 = 0x00F6_0000;
pub const ARM64_PL011_BASE: u64 = 0x0900_0000;
pub const ARM64_PL011_SIZE: u64 = 0x0000_1000;
pub const ARM64_VIRTIO_CON_BASE: u64 = 0x0A00_0000;
pub const ARM64_VIRTIO_BLK_BASE: u64 = 0x0A00_1000;
pub const ARM64_VIRTIO_NET_BASE: u64 = 0x0A00_2000;
pub const ARM64_VIRTIO_STRIDE: u64 = 0x0000_1000;

pub const ARM64_IMAGE_MAGIC: u32 = 0x644D_5241; // "ARM\x64"

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arm64ImageHeader {
    pub text_offset: u64,
    pub image_size: u64,
    pub flags: u64,
}

/// Parses the 64-byte ARM64 Linux kernel `Image` boot header (`Documentation/arch/arm64/booting.rst`).
pub fn parse_arm64_image_header(image: &[u8]) -> Result<Arm64ImageHeader, String> {
    if image.len() < 64 {
        return Err("ARM64 Linux Image smaller than 64 bytes".into());
    }
    let magic = u32::from_le_bytes(image[56..60].try_into().unwrap());
    if magic != ARM64_IMAGE_MAGIC {
        return Err(format!(
            "invalid ARM64 Linux Image magic 0x{magic:08x} (expected 0x{ARM64_IMAGE_MAGIC:08x})"
        ));
    }
    let text_offset = u64::from_le_bytes(image[8..16].try_into().unwrap());
    let image_size = u64::from_le_bytes(image[16..24].try_into().unwrap());
    let flags = u64::from_le_bytes(image[24..32].try_into().unwrap());
    Ok(Arm64ImageHeader {
        text_offset: if text_offset == 0 { 0x80000 } else { text_offset },
        image_size: if image_size == 0 { image.len() as u64 } else { image_size },
        flags,
    })
}

// ── Minimal FDT v17 (DTB) Builder ────────────────────────────────────────────

const FDT_MAGIC: u32 = 0xD00D_FEED;
const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_END: u32 = 9;

struct FdtBuilder {
    structs: Vec<u8>,
    strings: Vec<u8>,
}

impl FdtBuilder {
    fn new() -> Self {
        Self { structs: Vec::with_capacity(2048), strings: Vec::with_capacity(512) }
    }

    fn push_u32(&mut self, v: u32) {
        self.structs.extend_from_slice(&v.to_be_bytes());
    }

    fn align4(&mut self) {
        while (self.structs.len() & 3) != 0 {
            self.structs.push(0);
        }
    }

    fn intern_str(&mut self, name: &str) -> u32 {
        let needle = [name.as_bytes(), &[0]].concat();
        if let Some(pos) = self.strings.windows(needle.len()).position(|w| w == needle) {
            return pos as u32;
        }
        let off = self.strings.len() as u32;
        self.strings.extend_from_slice(&needle);
        off
    }

    fn begin_node(&mut self, name: &str) {
        self.push_u32(FDT_BEGIN_NODE);
        self.structs.extend_from_slice(name.as_bytes());
        self.structs.push(0);
        self.align4();
    }

    fn end_node(&mut self) {
        self.push_u32(FDT_END_NODE);
    }

    fn prop_bytes(&mut self, name: &str, val: &[u8]) {
        let name_off = self.intern_str(name);
        self.push_u32(FDT_PROP);
        self.push_u32(val.len() as u32);
        self.push_u32(name_off);
        self.structs.extend_from_slice(val);
        self.align4();
    }

    fn prop_u32(&mut self, name: &str, v: u32) {
        self.prop_bytes(name, &v.to_be_bytes());
    }

    fn prop_u64(&mut self, name: &str, v: u64) {
        self.prop_bytes(name, &v.to_be_bytes());
    }

    fn prop_str(&mut self, name: &str, s: &str) {
        let mut b = s.as_bytes().to_vec();
        b.push(0);
        self.prop_bytes(name, &b);
    }

    fn prop_u32s(&mut self, name: &str, vals: &[u32]) {
        let mut b = Vec::with_capacity(vals.len() * 4);
        for v in vals {
            b.extend_from_slice(&v.to_be_bytes());
        }
        self.prop_bytes(name, &b);
    }

    fn prop_u64s(&mut self, name: &str, vals: &[u64]) {
        let mut b = Vec::with_capacity(vals.len() * 8);
        for v in vals {
            b.extend_from_slice(&v.to_be_bytes());
        }
        self.prop_bytes(name, &b);
    }

    fn finish(mut self) -> Vec<u8> {
        self.push_u32(FDT_END);
        let hdr_size = 40u32;
        let mem_rsv_size = 16u32; // empty terminating entry (0, 0)
        let off_mem_rsvmap = hdr_size;
        let off_dt_struct = off_mem_rsvmap + mem_rsv_size;
        let size_dt_struct = self.structs.len() as u32;
        let off_dt_strings = off_dt_struct + size_dt_struct;
        let size_dt_strings = self.strings.len() as u32;
        let totalsize = off_dt_strings + size_dt_strings;

        let mut out = Vec::with_capacity(totalsize as usize);
        for w in [
            FDT_MAGIC,
            totalsize,
            off_dt_struct,
            off_dt_strings,
            off_mem_rsvmap,
            17, // version
            16, // last_comp_version
            0,  // boot_cpuid_phys
            size_dt_strings,
            size_dt_struct,
        ] {
            out.extend_from_slice(&w.to_be_bytes());
        }
        out.extend_from_slice(&[0u8; 16]);
        out.extend_from_slice(&self.structs);
        out.extend_from_slice(&self.strings);
        out
    }
}

/// Builds a complete ARM64 Linux DTB for Hirsel-OS MicroVMs.
pub fn build_arm64_dtb(
    ram_bytes: u64,
    num_cpus: u32,
    cmdline: &str,
    initrd_range: Option<(u64, u64)>,
    has_blk: bool,
    has_net: bool,
) -> Vec<u8> {
    let mut b = FdtBuilder::new();
    b.begin_node("");
    b.prop_u32("#address-cells", 2);
    b.prop_u32("#size-cells", 2);
    b.prop_str("compatible", "linux,dummy-virt");
    b.prop_u32("interrupt-parent", 1);

    b.begin_node("chosen");
    b.prop_str("bootargs", cmdline);
    b.prop_str("stdout-path", "/pl011@9000000");
    if let Some((start, end)) = initrd_range {
        b.prop_u64("linux,initrd-start", start);
        b.prop_u64("linux,initrd-end", end);
    }
    b.end_node();

    b.begin_node(&format!("memory@{ARM64_RAM_BASE:x}"));
    b.prop_str("device_type", "memory");
    b.prop_u64s("reg", &[ARM64_RAM_BASE, ram_bytes]);
    b.end_node();

    b.begin_node("psci");
    b.prop_str("compatible", "arm,psci-0.2");
    b.prop_str("method", "hvc");
    b.end_node();

    b.begin_node("cpus");
    b.prop_u32("#address-cells", 1);
    b.prop_u32("#size-cells", 0);
    for cpu in 0..num_cpus.max(1) {
        b.begin_node(&format!("cpu@{cpu}"));
        b.prop_str("device_type", "cpu");
        b.prop_str("compatible", "arm,armv8");
        b.prop_str("enable-method", "psci");
        b.prop_u32("reg", cpu);
        b.end_node();
    }
    b.end_node();

    b.begin_node("timer");
    b.prop_str("compatible", "arm,armv8-timer");
    b.prop_u32s("interrupts", &[1, 13, 0xF08, 1, 14, 0xF08, 1, 11, 0xF08, 1, 10, 0xF08]);
    b.prop_bytes("always-on", &[]);
    b.end_node();

    b.begin_node(&format!("intc@{ARM64_GICD_BASE:x}"));
    b.prop_str("compatible", "arm,gic-v3");
    b.prop_u32("#interrupt-cells", 3);
    b.prop_bytes("interrupt-controller", &[]);
    b.prop_u32("phandle", 1);
    b.prop_u64s(
        "reg",
        &[ARM64_GICD_BASE, ARM64_GICD_SIZE, ARM64_GICR_BASE, ARM64_GICR_SIZE],
    );
    b.end_node();

    b.begin_node("apb-pclk");
    b.prop_str("compatible", "fixed-clock");
    b.prop_u32("#clock-cells", 0);
    b.prop_u32("clock-frequency", 24_000_000);
    b.prop_u32("phandle", 2);
    b.end_node();

    b.begin_node(&format!("pl011@{ARM64_PL011_BASE:x}"));
    b.prop_bytes("compatible", b"arm,pl011\0arm,primecell\0");
    b.prop_u64s("reg", &[ARM64_PL011_BASE, ARM64_PL011_SIZE]);
    b.prop_u32s("interrupts", &[0, 1, 4]); // SPI 1 (INTID 33)
    b.prop_u32s("clocks", &[2, 2]);
    b.prop_bytes("clock-names", b"uartclk\0apb_pclk\0");
    b.end_node();

    // Virtio-MMIO Console (SPI 16 -> INTID 48)
    b.begin_node(&format!("virtio_mmio@{ARM64_VIRTIO_CON_BASE:x}"));
    b.prop_str("compatible", "virtio,mmio");
    b.prop_u64s("reg", &[ARM64_VIRTIO_CON_BASE, ARM64_VIRTIO_STRIDE]);
    b.prop_u32s("interrupts", &[0, 16, 1]);
    b.end_node();

    if has_blk {
        b.begin_node(&format!("virtio_mmio@{ARM64_VIRTIO_BLK_BASE:x}"));
        b.prop_str("compatible", "virtio,mmio");
        b.prop_u64s("reg", &[ARM64_VIRTIO_BLK_BASE, ARM64_VIRTIO_STRIDE]);
        b.prop_u32s("interrupts", &[0, 17, 1]);
        b.end_node();
    }

    if has_net {
        b.begin_node(&format!("virtio_mmio@{ARM64_VIRTIO_NET_BASE:x}"));
        b.prop_str("compatible", "virtio,mmio");
        b.prop_u64s("reg", &[ARM64_VIRTIO_NET_BASE, ARM64_VIRTIO_STRIDE]);
        b.prop_u32s("interrupts", &[0, 18, 1]);
        b.end_node();
    }

    b.end_node();
    b.finish()
}

#[cfg(all(target_os = "fuchsia", target_arch = "aarch64"))]
pub mod fuchsia_arm64 {
    use super::*;
    use crate::virtio_blk_mmio::{VirtioBlkMmio, VmBlockBackend};
    use crate::virtio_console_mmio::VirtioConsoleMmio;
    use crate::virtio_net_mmio::VirtioNetMmio;
    use crate::{ManagedVmControl, VmRunReport};
    use std::ptr;
    use std::sync::{Arc, Mutex};
    use zx_sys::*;

    pub fn run_managed_linux_vm(
        hypervisor_resource: zx_handle_t,
        _vmex_resource: zx_handle_t,
        kernel_bytes: &[u8],
        initrd_bytes: Option<&[u8]>,
        cmdline: &str,
        ram_bytes: usize,
        num_vcpus: u32,
        net_mac: Option<[u8; 6]>,
        blk_backend: Option<Arc<Mutex<dyn VmBlockBackend>>>,
        ctrl: Arc<ManagedVmControl>,
    ) -> Result<VmRunReport, String> {
        let hdr = parse_arm64_image_header(kernel_bytes)?;
        let ram_bytes = ram_bytes.max(64 * 1024 * 1024);

        let mut guest: zx_handle_t = ZX_HANDLE_INVALID;
        let mut guest_vmar: zx_handle_t = ZX_HANDLE_INVALID;
        let st = unsafe { zx_guest_create(hypervisor_resource, 0, &mut guest, &mut guest_vmar) };
        if st != ZX_OK {
            return Err(format!("zx_guest_create failed on aarch64: status={st} (EL2/nested virt required)"));
        }

        let mut ram_vmo: zx_handle_t = ZX_HANDLE_INVALID;
        let st = unsafe { zx_vmo_create(ram_bytes as u64, 0, &mut ram_vmo) };
        if st != ZX_OK {
            unsafe {
                zx_handle_close(guest_vmar);
                zx_handle_close(guest);
            }
            return Err(format!("zx_vmo_create failed: {st}"));
        }

        let mut guest_ram_addr: zx_vaddr_t = 0;
        let st = unsafe {
            zx_vmar_map(
                guest_vmar,
                ZX_VM_PERM_READ | ZX_VM_PERM_WRITE | ZX_VM_PERM_EXECUTE | ZX_VM_SPECIFIC,
                ARM64_RAM_BASE as usize,
                ram_vmo,
                0,
                ram_bytes,
                &mut guest_ram_addr,
            )
        };
        if st != ZX_OK {
            unsafe {
                zx_handle_close(ram_vmo);
                zx_handle_close(guest_vmar);
                zx_handle_close(guest);
            }
            return Err(format!("guest zx_vmar_map failed: {st}"));
        }

        let host_root = unsafe { zx_vmar_root_self() };
        let mut host_ram_addr: zx_vaddr_t = 0;
        let st = unsafe {
            zx_vmar_map(
                host_root,
                ZX_VM_PERM_READ | ZX_VM_PERM_WRITE,
                0,
                ram_vmo,
                0,
                ram_bytes,
                &mut host_ram_addr,
            )
        };
        if st != ZX_OK {
            unsafe {
                zx_handle_close(ram_vmo);
                zx_handle_close(guest_vmar);
                zx_handle_close(guest);
            }
            return Err(format!("host zx_vmar_map failed: {st}"));
        }

        let ram_slice = unsafe { std::slice::from_raw_parts_mut(host_ram_addr as *mut u8, ram_bytes) };

        // Load ARM64 kernel Image at RAM_BASE + text_offset
        let k_off = hdr.text_offset as usize;
        if k_off + kernel_bytes.len() > ram_bytes {
            return Err("ARM64 kernel Image exceeds guest RAM".into());
        }
        ram_slice[k_off..k_off + kernel_bytes.len()].copy_from_slice(kernel_bytes);

        // Place initrd near top of RAM (64 KiB aligned) and DTB right before it.
        let initrd_range = if let Some(rd) = initrd_bytes {
            let rd_off = (ram_bytes.saturating_sub(rd.len() + 0x20000)) & !0xFFFF;
            ram_slice[rd_off..rd_off + rd.len()].copy_from_slice(rd);
            let start = ARM64_RAM_BASE + rd_off as u64;
            Some((start, start + rd.len() as u64))
        } else {
            None
        };

        let dtb = build_arm64_dtb(
            ram_bytes as u64,
            num_vcpus,
            cmdline,
            initrd_range,
            blk_backend.is_some(),
            net_mac.is_some(),
        );
        let dtb_off = (ram_bytes.saturating_sub(0x10000)) & !0xFFF;
        ram_slice[dtb_off..dtb_off + dtb.len()].copy_from_slice(&dtb);
        let dtb_gpa = ARM64_RAM_BASE + dtb_off as u64;

        // Register MMIO traps for PL011 UART and virtio-mmio devices
        for (addr, len) in [
            (ARM64_PL011_BASE, ARM64_PL011_SIZE),
            (ARM64_VIRTIO_CON_BASE, ARM64_VIRTIO_STRIDE),
            (ARM64_VIRTIO_BLK_BASE, ARM64_VIRTIO_STRIDE),
            (ARM64_VIRTIO_NET_BASE, ARM64_VIRTIO_STRIDE),
        ] {
            let _ = unsafe {
                zx_guest_set_trap(
                    guest,
                    ZX_GUEST_TRAP_MEM,
                    addr as usize,
                    len as usize,
                    ZX_HANDLE_INVALID,
                    0,
                )
            };
        }

        let entry = (ARM64_RAM_BASE + hdr.text_offset) as usize;
        let mut vcpu: zx_handle_t = ZX_HANDLE_INVALID;
        let st = unsafe { zx_vcpu_create(guest, 0, entry, &mut vcpu) };
        if st != ZX_OK {
            unsafe {
                zx_vmar_unmap(host_root, host_ram_addr, ram_bytes);
                zx_handle_close(ram_vmo);
                zx_handle_close(guest_vmar);
                zx_handle_close(guest);
            }
            return Err(format!("zx_vcpu_create failed: {st}"));
        }

        let mut vcpu_state = zx_vcpu_state_t::default();
        vcpu_state.x[0] = dtb_gpa;
        let _ = unsafe {
            zx_vcpu_write_state(
                vcpu,
                ZX_VCPU_STATE,
                (&vcpu_state as *const zx_vcpu_state_t).cast::<u8>(),
                core::mem::size_of::<zx_vcpu_state_t>(),
            )
        };

        let mut vcon = VirtioConsoleMmio::new(Arc::clone(&ctrl.console_channel));
        let mut vblk = blk_backend.map(VirtioBlkMmio::new);
        let mut vnet = match (net_mac, ctrl.net_channel.as_ref()) {
            (Some(mac), Some(ch)) => Some(VirtioNetMmio::new(mac, Arc::clone(ch))),
            _ => None,
        };
        let mut uart_rx = std::collections::VecDeque::<u8>::new();

        let t0 = unsafe { zx_clock_get_monotonic() };
        let mut mmio_exits = 0u64;
        let mut pkt = zx_port_packet_t::default();

        while !ctrl.is_stop_requested() {
            ctrl.drain_console_in(&mut uart_rx);
            let st = unsafe { zx_vcpu_enter(vcpu, &mut pkt) };
            if st != ZX_OK {
                break;
            }
            if pkt.packet_type == ZX_PKT_TYPE_GUEST_MEM {
                mmio_exits += 1;
                let mem: zx_packet_guest_mem_t =
                    unsafe { ptr::read_unaligned(pkt.payload.as_ptr().cast()) };
                let gpa = mem.addr;
                let is_read = mem.read != 0;
                let size = mem.access_size.max(1);
                let mut val = mem.data as u32;

                if (ARM64_PL011_BASE..ARM64_PL011_BASE + ARM64_PL011_SIZE).contains(&gpa) {
                    let off = (gpa - ARM64_PL011_BASE) as u32;
                    if is_read {
                        val = match off {
                            0x000 => uart_rx.pop_front().unwrap_or(0) as u32,
                            0x018 => {
                                // UARTFR: TXFE(1<<7) | RXFE(1<<4 if empty)
                                if uart_rx.is_empty() { 0x90 } else { 0x80 }
                            }
                            0xFE0 => 0x11,
                            0xFE4 => 0x10,
                            0xFE8 => 0x14,
                            0xFEC => 0x00,
                            0xFF0 => 0x0D,
                            0xFF4 => 0xF0,
                            0xFF8 => 0x05,
                            0xFFC => 0xB1,
                            _ => 0,
                        };
                    } else if off == 0x000 {
                        ctrl.push_console_out((val & 0xFF) as u8);
                    }
                } else if (ARM64_VIRTIO_CON_BASE..ARM64_VIRTIO_CON_BASE + ARM64_VIRTIO_STRIDE)
                    .contains(&gpa)
                {
                    let off = gpa - ARM64_VIRTIO_CON_BASE;
                    if is_read {
                        val = vcon.read(off, size);
                    } else {
                        vcon.write(off, val, ram_slice);
                        if vcon.irq_pending() {
                            let _ = unsafe { zx_vcpu_interrupt(vcpu, 48) };
                        }
                    }
                } else if (ARM64_VIRTIO_BLK_BASE..ARM64_VIRTIO_BLK_BASE + ARM64_VIRTIO_STRIDE)
                    .contains(&gpa)
                {
                    let off = gpa - ARM64_VIRTIO_BLK_BASE;
                    if let Some(ref mut blk) = vblk {
                        if is_read {
                            val = blk.read(off, size);
                        } else {
                            blk.write(off, val, ram_slice);
                            if blk.irq_pending() {
                                let _ = unsafe { zx_vcpu_interrupt(vcpu, 49) };
                            }
                        }
                    } else {
                        val = 0;
                    }
                } else if (ARM64_VIRTIO_NET_BASE..ARM64_VIRTIO_NET_BASE + ARM64_VIRTIO_STRIDE)
                    .contains(&gpa)
                {
                    let off = gpa - ARM64_VIRTIO_NET_BASE;
                    if let Some(ref mut net) = vnet {
                        if is_read {
                            val = net.read(off, size);
                        } else {
                            net.write(off, val, ram_slice);
                            if net.irq_pending() {
                                let _ = unsafe { zx_vcpu_interrupt(vcpu, 50) };
                            }
                        }
                    } else {
                        val = 0;
                    }
                }

                if is_read && (mem.xt as usize) < 31 {
                    let _ = unsafe {
                        zx_vcpu_read_state(
                            vcpu,
                            ZX_VCPU_STATE,
                            (&mut vcpu_state as *mut zx_vcpu_state_t).cast::<u8>(),
                            core::mem::size_of::<zx_vcpu_state_t>(),
                        )
                    };
                    vcpu_state.x[mem.xt as usize] = val as u64;
                    let _ = unsafe {
                        zx_vcpu_write_state(
                            vcpu,
                            ZX_VCPU_STATE,
                            (&vcpu_state as *const zx_vcpu_state_t).cast::<u8>(),
                            core::mem::size_of::<zx_vcpu_state_t>(),
                        )
                    };
                }
            }
        }

        let elapsed_us = ((unsafe { zx_clock_get_monotonic() } - t0).max(0) as u64) / 1000;
        unsafe {
            zx_handle_close(vcpu);
            zx_vmar_unmap(host_root, host_ram_addr, ram_bytes);
            zx_handle_close(ram_vmo);
            zx_handle_close(guest_vmar);
            zx_handle_close(guest);
        }

        Ok(VmRunReport {
            exit_code: 0,
            stdout: Vec::new(),
            io_exits: 0,
            mmio_exits,
            bell_count: 0,
            elapsed_us,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm64_dtb_has_valid_fdt_header_and_devices() {
        let dtb = build_arm64_dtb(
            128 * 1024 * 1024,
            2,
            "console=ttyAMA0 hirsel.name=vm-codex",
            Some((0x4400_0000, 0x4420_0000)),
            true,
            true,
        );
        assert!(dtb.len() > 256);
        assert_eq!(u32::from_be_bytes(dtb[0..4].try_into().unwrap()), FDT_MAGIC);
        assert_eq!(u32::from_be_bytes(dtb[4..8].try_into().unwrap()) as usize, dtb.len());
        let ascii = String::from_utf8_lossy(&dtb);
        assert!(ascii.contains("arm,gic-v3"));
        assert!(ascii.contains("arm,pl011"));
        assert!(ascii.contains("virtio,mmio"));
        assert!(ascii.contains("hirsel.name=vm-codex"));
    }

    #[test]
    fn arm64_image_header_validation() {
        let mut fake = vec![0u8; 64];
        fake[8..16].copy_from_slice(&0x80000u64.to_le_bytes());
        fake[16..24].copy_from_slice(&0x1000000u64.to_le_bytes());
        fake[56..60].copy_from_slice(&ARM64_IMAGE_MAGIC.to_le_bytes());
        let h = parse_arm64_image_header(&fake).unwrap();
        assert_eq!(h.text_offset, 0x80000);
        assert_eq!(h.image_size, 0x1000000);
    }
}
