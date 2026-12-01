//! Tier 2 Hardware-Isolated MicroVM VMM for Hirsel-OS on Zircon.
//!
//! Uses Zircon's built-in kernel hypervisor (`zx_guest_create`, `zx_vcpu_create`,
//! `zx_vcpu_enter`, `zx_guest_set_trap`) backed by AMD SVM + NPT (and Intel VMX + EPT)
//! to execute:
//! - Freestanding 64-bit ELF payloads (`run_elf_microvm`),
//! - Unmodified Linux x86-64 static ELFs in Ring 3 (`run_linux_user_elf`), and
//! - Full upstream Linux x86-64 kernels (`vmlinux` ELF or `bzImage`) + `initramfs`
//!   (`run_linux_kernel`) with 16550A COM1 console, CMOS/RTC, i8042 `reboot=k`,
//!   KVM pvclock, and in-kernel x2APIC timer virtualization.

pub mod arm64;
pub mod linux_boot;
#[cfg(not(target_arch = "aarch64"))]
pub mod mmio;
pub mod nat;
pub mod virtio_blk_mmio;
pub mod virtio_console_mmio;
pub mod virtio_net_mmio;

use core::mem::size_of;
use core::ptr;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(all(target_os = "fuchsia", target_arch = "x86_64"))]
use virtio_blk_mmio::VmBlockBackend;
use virtio_console_mmio::VirtioConsoleChannel;
use virtio_net_mmio::VirtioNetChannel;

pub const PAGE_SIZE: usize = 4096;

/// Guest physical memory map constants.
pub const GPA_PML4: u64 = 0x0000_0000;
pub const GPA_PDPT: u64 = 0x0000_1000;
pub const GPA_PD_LOW: u64 = 0x0000_2000; // 0x0000_0000..0x4000_0000 (1 GiB, 2 MiB pages)
pub const GPA_PD_HIGH: u64 = 0x0000_3000; // 0xC000_0000..0x1_0000_0000 (MMIO window)
pub const GPA_BOOT_INFO: u64 = 0x0000_4000;
/// Auxiliary payload GPA (used to hand an unmodified Linux x86-64 static ELF to `hirsel-linux-shim`).
pub const GPA_AUX_PAYLOAD: u64 = 0x0020_0000;

/// Paravirt MMIO trap pages (unmapped in guest RAM -> trapped by NPT/EPT).
pub const GPA_MMIO_HEARTBEAT: u64 = 0xD000_0000;
pub const GPA_MMIO_BELL: u64 = 0xD000_1000;
pub const GPA_VIRTIO_CON: u64 = 0xD000_2000;

/// Virtual I/O ports.
pub const PORT_COM1_BASE: u16 = 0x03F8;
pub const PORT_COM1_LEN: usize = 8;
pub const PORT_PV_BASE: u16 = 0x0500;
pub const PORT_PV_LEN: usize = 16;

pub const PORT_PV_EXIT: u16 = 0x0500; // out u32: exit microVM with signed i32 status
pub const PORT_PV_MONO_LO: u16 = 0x0504; // in  u32: latch host monotonic ns, return low 32 bits
pub const PORT_PV_MONO_HI: u16 = 0x0508; // in  u32: return latched host monotonic ns high 32 bits
pub const PORT_PV_RNG: u16 = 0x050C; // in  u32: draw 32 bits from host zx_cprng_draw

pub const BOOT_INFO_MAGIC: u64 = 0x4852_534C_564D_3032; // "HRSLVM02"

/// Shared boot descriptor written at `GPA_BOOT_INFO` and passed to the guest in `RDI`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GuestBootInfo {
    pub magic: u64,
    pub version: u32,
    pub flags: u32,
    pub ram_bytes: u64,
    pub mmio_heartbeat_gpa: u64,
    pub mmio_bell_gpa: u64,
    pub scratch_gpa: u64,
    pub scratch_bytes: u64,
    /// Optional auxiliary payload GPA (e.g. unmodified Linux x86-64 static ELF).
    pub aux_gpa: u64,
    /// Byte length of the auxiliary payload (0 if none).
    pub aux_bytes: u64,
    /// Paravirt MMIO console window GPA (`GPA_VIRTIO_CON`).
    pub virtio_con_gpa: u64,
}

/// Configuration for a Tier 2 microVM launch.
#[derive(Clone, Copy, Debug)]
pub struct MicroVmConfig {
    /// Guest RAM size in bytes (must be a multiple of 2 MiB, >= 2 MiB).
    pub ram_bytes: usize,
    /// Hard cap on VM exits before terminating a runaway/hostile guest.
    pub max_vm_exits: u64,
}

impl Default for MicroVmConfig {
    fn default() -> Self {
        Self {
            ram_bytes: 8 * 1024 * 1024, // 8 MiB default microVM RAM
            max_vm_exits: 100_000,
        }
    }
}

/// Outcome of a completed Tier 2 microVM execution.
#[derive(Clone, Debug)]
pub struct VmRunReport {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub io_exits: u64,
    pub mmio_exits: u64,
    pub bell_count: u64,
    pub elapsed_us: u64,
}

const MAX_CONSOLE_RING_BYTES: usize = 256 * 1024;

struct ConsoleRing {
    base_offset: u64,
    buf: VecDeque<u8>,
}

/// Live control & telemetry handle shared between a persistent managed Linux MicroVM
/// and `hirsel-init`'s VM manager / network stack.
pub struct ManagedVmControl {
    console_out: Mutex<ConsoleRing>,
    console_in: Mutex<VecDeque<u8>>,
    pub net_channel: Option<Arc<VirtioNetChannel>>,
    pub console_channel: Arc<VirtioConsoleChannel>,
    stop_requested: AtomicBool,
    pub io_exits: AtomicU64,
    pub mmio_exits: AtomicU64,
    pub blk_reads: AtomicU64,
    pub blk_writes: AtomicU64,
    #[cfg(target_os = "fuchsia")]
    vcpu_dups: Mutex<Vec<zx_sys::zx_handle_t>>,
}

impl ManagedVmControl {
    pub fn new(net_channel: Option<Arc<VirtioNetChannel>>) -> Arc<Self> {
        Arc::new(Self {
            console_out: Mutex::new(ConsoleRing {
                base_offset: 0,
                buf: VecDeque::with_capacity(16 * 1024),
            }),
            console_in: Mutex::new(VecDeque::with_capacity(256)),
            net_channel,
            console_channel: VirtioConsoleChannel::new(),
            stop_requested: AtomicBool::new(false),
            io_exits: AtomicU64::new(0),
            mmio_exits: AtomicU64::new(0),
            blk_reads: AtomicU64::new(0),
            blk_writes: AtomicU64::new(0),
            #[cfg(target_os = "fuchsia")]
            vcpu_dups: Mutex::new(Vec::new()),
        })
    }

    pub fn push_console_out(&self, byte: u8) {
        let mut ring = self.console_out.lock().unwrap();
        if ring.buf.len() >= MAX_CONSOLE_RING_BYTES {
            ring.buf.pop_front();
            ring.base_offset = ring.base_offset.saturating_add(1);
        }
        ring.buf.push_back(byte);
    }

    /// Reads up to `max_bytes` starting at logical stream `offset`, returning `(bytes, next_offset)`.
    pub fn read_console_logs(&self, offset: u64, max_bytes: usize) -> (Vec<u8>, u64) {
        let ring = self.console_out.lock().unwrap();
        let end_offset = ring.base_offset + ring.buf.len() as u64;
        let start = offset.max(ring.base_offset).min(end_offset);
        let rel_start = (start - ring.base_offset) as usize;
        let avail = ring.buf.len().saturating_sub(rel_start);
        let take = avail.min(max_bytes.max(1));
        let mut out = Vec::with_capacity(take);
        for b in ring.buf.iter().skip(rel_start).take(take) {
            out.push(*b);
        }
        let next = start + out.len() as u64;
        (out, next)
    }

    pub fn write_console_in(&self, bytes: &[u8]) {
        {
            let mut q = self.console_in.lock().unwrap();
            for &b in bytes {
                if q.len() >= 4096 {
                    q.pop_front();
                }
                q.push_back(b);
            }
        }
        self.kick();
    }

    pub fn drain_console_in(&self, dst: &mut VecDeque<u8>) -> bool {
        let mut q = self.console_in.lock().unwrap();
        if q.is_empty() {
            return false;
        }
        while let Some(b) = q.pop_front() {
            dst.push_back(b);
        }
        true
    }

    pub fn is_stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::Acquire)
    }

    pub fn request_stop(&self) {
        self.stop_requested.store(true, Ordering::Release);
        self.kick_all();
    }

    #[cfg(target_os = "fuchsia")]
    pub fn kick(&self) {
        let dups = self.vcpu_dups.lock().unwrap();
        if let Some(&h) = dups.first() {
            if h != zx_sys::ZX_HANDLE_INVALID {
                unsafe { zx_sys::zx_vcpu_kick(h) };
            }
        }
    }

    #[cfg(not(target_os = "fuchsia"))]
    pub fn kick(&self) {}

    #[cfg(target_os = "fuchsia")]
    pub fn kick_all(&self) {
        let dups = self.vcpu_dups.lock().unwrap();
        for &h in dups.iter() {
            if h != zx_sys::ZX_HANDLE_INVALID {
                unsafe { zx_sys::zx_vcpu_kick(h) };
            }
        }
    }

    #[cfg(not(target_os = "fuchsia"))]
    pub fn kick_all(&self) {}

    #[cfg(target_os = "fuchsia")]
    pub fn interrupt_vcpu(&self, apic_id: usize, vector: u32) {
        let h = {
            let dups = self.vcpu_dups.lock().unwrap();
            dups.get(apic_id).copied().unwrap_or(zx_sys::ZX_HANDLE_INVALID)
        };
        if h != zx_sys::ZX_HANDLE_INVALID {
            let _ = unsafe { zx_sys::zx_vcpu_interrupt(h, vector) };
        }
    }

    #[cfg(target_os = "fuchsia")]
    fn set_vcpu_dup(&self, apic_id: usize, handle: zx_sys::zx_handle_t) {
        let mut dups = self.vcpu_dups.lock().unwrap();
        if dups.len() <= apic_id {
            dups.resize(apic_id + 1, zx_sys::ZX_HANDLE_INVALID);
        }
        if dups[apic_id] != zx_sys::ZX_HANDLE_INVALID {
            unsafe { zx_sys::zx_handle_close(dups[apic_id]) };
        }
        dups[apic_id] = handle;
    }

    #[cfg(target_os = "fuchsia")]
    fn clear_vcpu_dups(&self) {
        let mut dups = self.vcpu_dups.lock().unwrap();
        for h in dups.drain(..) {
            if h != zx_sys::ZX_HANDLE_INVALID {
                unsafe { zx_sys::zx_handle_close(h) };
            }
        }
    }
}

/// Writes x86-64 4-level identity page tables (2 MiB pages) at offsets `0x0000..0x4000`
/// of `ram`, covering `[0, 1 GiB)` and `[3 GiB, 4 GiB)` (so MMIO addresses at `0xD000_0000`
/// translate cleanly through guest paging and fault at the NPT/EPT layer).
pub fn init_identity_page_tables(ram: &mut [u8]) -> Result<(), String> {
    if ram.len() < 0x5000 {
        return Err("guest RAM too small for identity page tables".into());
    }
    const P: u64 = 1 << 0;
    const W: u64 = 1 << 1;
    const PS: u64 = 1 << 7;

    ram[0..0x4000].fill(0);

    let write_u64 = |buf: &mut [u8], off: usize, val: u64| {
        buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
    };

    write_u64(ram, GPA_PML4 as usize, GPA_PDPT | P | W);
    write_u64(ram, GPA_PDPT as usize, GPA_PD_LOW | P | W);
    write_u64(ram, GPA_PDPT as usize + 3 * 8, GPA_PD_HIGH | P | W);

    for i in 0..512u64 {
        let entry = (i << 21) | P | W | PS;
        write_u64(ram, GPA_PD_LOW as usize + (i as usize) * 8, entry);
    }
    for i in 0..512u64 {
        let entry = (0xC000_0000u64 + (i << 21)) | P | W | PS;
        write_u64(ram, GPA_PD_HIGH as usize + (i as usize) * 8, entry);
    }
    Ok(())
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Elf64Ehdr {
    e_ident: [u8; 16],
    e_type: u16,
    e_machine: u16,
    e_version: u32,
    e_entry: u64,
    e_phoff: u64,
    e_shoff: u64,
    e_flags: u32,
    e_ehsize: u16,
    e_phentsize: u16,
    e_phnum: u16,
    e_shentsize: u16,
    e_shnum: u16,
    e_shstrndx: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Elf64Phdr {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_paddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_align: u64,
}

const PT_LOAD: u32 = 1;
const EM_X86_64: u16 = 62;

/// Loads a static 64-bit x86-64 ELF image (`vmlinux` or freestanding guest) into `ram`
/// and returns its entry GPA.
pub fn load_elf_into_ram(elf: &[u8], ram: &mut [u8]) -> Result<u64, String> {
    if elf.len() < size_of::<Elf64Ehdr>() || &elf[0..4] != b"\x7fELF" {
        return Err("guest image is not an ELF64 binary".into());
    }
    if elf[4] != 2 || elf[5] != 1 {
        return Err("guest ELF must be 64-bit little-endian".into());
    }
    let ehdr: Elf64Ehdr = unsafe { ptr::read_unaligned(elf.as_ptr().cast()) };
    if ehdr.e_machine != EM_X86_64 {
        return Err(format!("guest ELF machine {} != EM_X86_64", ehdr.e_machine));
    }
    let phoff = ehdr.e_phoff as usize;
    let phentsize = ehdr.e_phentsize as usize;
    let phnum = ehdr.e_phnum as usize;
    if phentsize < size_of::<Elf64Phdr>() || phoff + phnum * phentsize > elf.len() {
        return Err("guest ELF program header table out of bounds".into());
    }

    let mut loaded_any = false;
    for i in 0..phnum {
        let ph_ptr = unsafe { elf.as_ptr().add(phoff + i * phentsize).cast::<Elf64Phdr>() };
        let ph = unsafe { ptr::read_unaligned(ph_ptr) };
        if ph.p_type != PT_LOAD || ph.p_memsz == 0 {
            continue;
        }
        let dst_addr = if ph.p_paddr != 0 { ph.p_paddr } else { ph.p_vaddr } as usize;
        let filesz = ph.p_filesz as usize;
        let memsz = ph.p_memsz as usize;
        let src_off = ph.p_offset as usize;
        if filesz > memsz {
            return Err("guest ELF PT_LOAD filesz > memsz".into());
        }
        if src_off.checked_add(filesz).is_none_or(|e| e > elf.len()) {
            return Err("guest ELF PT_LOAD file range out of bounds".into());
        }
        if dst_addr < 0x5000 || dst_addr.checked_add(memsz).is_none_or(|e| e > ram.len()) {
            return Err(format!(
                "guest ELF PT_LOAD [{dst_addr:#x}, {:#x}) outside usable guest RAM ({} MiB)",
                dst_addr.saturating_add(memsz),
                ram.len() / (1024 * 1024),
            ));
        }
        ram[dst_addr..dst_addr + filesz].copy_from_slice(&elf[src_off..src_off + filesz]);
        if memsz > filesz {
            ram[dst_addr + filesz..dst_addr + memsz].fill(0);
        }
        loaded_any = true;
    }
    if !loaded_any {
        return Err("guest ELF has no PT_LOAD segments".into());
    }
    if (ehdr.e_entry as usize) >= ram.len() {
        return Err(format!("guest ELF entry {:#x} outside guest RAM", ehdr.e_entry));
    }
    Ok(ehdr.e_entry)
}

/// Loads either an uncompressed Linux `vmlinux` ELF64 or a Linux `bzImage` into `ram`,
/// populates Linux `boot_params` @ `0x7000`, cmdline @ `0x20000`, E820 map, SMP ACPI
/// MADT/DSDT tables, and optional `initramfs`, returning the 64-bit `startup_64` entry GPA.
pub fn load_linux_kernel_into_ram_smp(
    kernel: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
    ram: &mut [u8],
    vcpus: u8,
) -> Result<u64, String> {
    if kernel.len() >= 4 && &kernel[0..4] == b"\x7fELF" {
        let entry = load_elf_into_ram(kernel, ram)?;
        linux_boot::install_linux_boot_params_smp(ram, cmdline, initrd, None, vcpus)?;
        Ok(entry)
    } else {
        let bz = linux_boot::parse_bzimage(kernel)?;
        let payload = &kernel[bz.payload_offset..];
        let dst = bz.pref_address as usize;
        if dst.checked_add(payload.len()).is_none_or(|e| e > ram.len()) {
            return Err(format!(
                "bzImage payload ({} bytes at {dst:#x}) exceeds guest RAM ({} MiB)",
                payload.len(),
                ram.len() / (1024 * 1024),
            ));
        }
        ram[dst..dst + payload.len()].copy_from_slice(payload);
        linux_boot::install_linux_boot_params_smp(ram, cmdline, initrd, Some(kernel), vcpus)?;
        Ok(bz.code64_entry)
    }
}

pub fn load_linux_kernel_into_ram(
    kernel: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
    ram: &mut [u8],
) -> Result<u64, String> {
    load_linux_kernel_into_ram_smp(kernel, initrd, cmdline, ram, 1)
}
#[cfg(all(target_os = "fuchsia", target_arch = "x86_64"))]
mod fuchsia_vmm;

#[cfg(all(target_os = "fuchsia", target_arch = "x86_64"))]
pub use fuchsia_vmm::{
    run_elf_microvm, run_linux_kernel, run_linux_user_elf, run_managed_linux_vm, run_raw_microvm,
};

#[cfg(all(target_os = "fuchsia", target_arch = "aarch64"))]
pub use arm64::fuchsia_arm64::run_managed_linux_vm;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_page_tables_map_low_and_mmio() {
        let mut ram = vec![0u8; 0x8000];
        init_identity_page_tables(&mut ram).unwrap();
        let pml4_0 = u64::from_le_bytes(ram[0..8].try_into().unwrap());
        assert_eq!(pml4_0, GPA_PDPT | 0x3);
        let pdpt_0 = u64::from_le_bytes(ram[0x1000..0x1008].try_into().unwrap());
        assert_eq!(pdpt_0, GPA_PD_LOW | 0x3);
        let pdpt_3 = u64::from_le_bytes(ram[0x1018..0x1020].try_into().unwrap());
        assert_eq!(pdpt_3, GPA_PD_HIGH | 0x3);
        let mmio_pde = u64::from_le_bytes(
            ram[GPA_PD_HIGH as usize + 128 * 8..GPA_PD_HIGH as usize + 129 * 8]
                .try_into()
                .unwrap(),
        );
        assert_eq!(mmio_pde, GPA_MMIO_HEARTBEAT | 0x83);
    }

    #[test]
    fn boot_info_layout() {
        assert_eq!(size_of::<GuestBootInfo>(), 80);
    }
}
