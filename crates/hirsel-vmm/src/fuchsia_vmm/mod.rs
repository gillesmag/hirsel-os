mod legacy_io;
mod vcpu_loop;

use legacy_io::{PcLegacyIo, Uart16550};
use vcpu_loop::{SharedDevices, SharedVmState, run_vcpu_loop};

use super::*;
use crate::mmio::{MmioAccess, decode_mmio_inst, fetch_guest_inst_bytes, get_gpr, set_gpr};
use crate::virtio_blk_mmio::{GPA_VIRTIO_BLK_MMIO, VIRTIO_BLK_IRQ, VirtioBlkMmio};
use crate::virtio_console_mmio::{GPA_VIRTIO_CON_MMIO, VIRTIO_CON_IRQ, VirtioConsoleMmio};
use crate::virtio_net_mmio::{GPA_VIRTIO_NET_MMIO, VIRTIO_NET_IRQ, VirtioNetMmio};
use std::thread;
use zx_sys::*;

const TRAP_KEY_COM1: u64 = 1;
const TRAP_KEY_PV: u64 = 2;
const TRAP_KEY_MMIO_HEARTBEAT: u64 = 3;
const TRAP_KEY_MMIO_BELL: u64 = 4;
const TRAP_KEY_VIRTIO_CON: u64 = 5;
const TRAP_KEY_ALL_IO: u64 = 6;
const TRAP_KEY_VIRTIO_NET: u64 = 7;
const TRAP_KEY_VIRTIO_BLK: u64 = 8;
const TRAP_KEY_VIRTIO_CON_MMIO: u64 = 9;

struct LaunchSpec {
    entry_gpa: u64,
    rsp: u64,
    rdi: u64,
    rsi: u64,
    trap_all_io: bool,
}

struct ManagedLaunch {
    ctrl: Arc<ManagedVmControl>,
    vcpus: u8,
    mac: Option<[u8; 6]>,
    blk_backend: Option<Arc<Mutex<dyn VmBlockBackend>>>,
}

/// Minimal 16550A UART state so Linux's `8250` serial driver probes and opens COM1 cleanly.

fn check(status: zx_status_t, ctx: &str) -> Result<(), String> {
    if status == ZX_OK {
        Ok(())
    } else {
        Err(format!("{ctx}: zx_status={status}"))
    }
}

fn read_packet<T: Copy>(pkt: &zx_port_packet_t) -> T {
    const { assert!(size_of::<T>() <= 32) };
    unsafe { ptr::read_unaligned(pkt.payload.as_ptr().cast()) }
}

/// Runs a freestanding 64-bit ELF binary inside a hardware-isolated Zircon hypervisor
/// microVM (AMD SVM + NPT or Intel VMX + EPT).
pub fn run_elf_microvm(
    hypervisor_resource: zx_handle_t,
    vmex_resource: zx_handle_t,
    elf_bytes: &[u8],
    config: MicroVmConfig,
) -> Result<VmRunReport, String> {
    let ram_bytes = config.ram_bytes;
    run_microvm_inner(hypervisor_resource, vmex_resource, config, None, |ram, _| {
        let entry_gpa = load_elf_into_ram(elf_bytes, ram)?;
        Ok(LaunchSpec {
            entry_gpa,
            rsp: (ram_bytes as u64 - 0x1000) & !0xf,
            rdi: GPA_BOOT_INFO,
            rsi: 0,
            trap_all_io: false,
        })
    })
}

/// Runs an unmodified Linux x86-64 static ELF in Ring 3 inside a Tier 2 microVM
/// hosted by our Ring-0 Linux syscall shim (`bin/hirsel-linux-shim.elf`).
pub fn run_linux_user_elf(
    hypervisor_resource: zx_handle_t,
    vmex_resource: zx_handle_t,
    shim_elf: &[u8],
    linux_user_elf: &[u8],
    config: MicroVmConfig,
) -> Result<VmRunReport, String> {
    let mut cfg = config;
    if cfg.ram_bytes < 16 * 1024 * 1024 {
        cfg.ram_bytes = 16 * 1024 * 1024;
    }
    let ram_bytes = cfg.ram_bytes;
    run_microvm_inner(
        hypervisor_resource,
        vmex_resource,
        cfg,
        None,
        |ram, boot_info| {
            let aux_start = GPA_AUX_PAYLOAD as usize;
            let aux_end = aux_start
                .checked_add(linux_user_elf.len())
                .ok_or_else(|| "Linux ELF size overflow".to_string())?;
            if aux_end > 0x0040_0000 {
                return Err(format!(
                    "Linux static ELF ({} bytes) exceeds 2 MiB staging window",
                    linux_user_elf.len()
                ));
            }
            ram[aux_start..aux_end].copy_from_slice(linux_user_elf);
            boot_info.aux_gpa = GPA_AUX_PAYLOAD;
            boot_info.aux_bytes = linux_user_elf.len() as u64;
            let _ = linux_boot::install_linux_boot_params(
                ram,
                "console=ttyS0 hirsel.tier=2",
                None,
                None,
            );
            let entry_gpa = load_elf_into_ram(shim_elf, ram)?;
            Ok(LaunchSpec {
                entry_gpa,
                rsp: (ram_bytes as u64 - 0x1000) & !0xf,
                rdi: GPA_BOOT_INFO,
                rsi: 0,
                trap_all_io: false,
            })
        },
    )
}

/// Boots a REAL upstream Linux x86-64 kernel (`vmlinux` ELF or `bzImage`) + optional
/// `initramfs` inside a hardware-isolated Zircon hypervisor microVM (one-shot).
pub fn run_linux_kernel(
    hypervisor_resource: zx_handle_t,
    vmex_resource: zx_handle_t,
    kernel_bytes: &[u8],
    initrd_bytes: Option<&[u8]>,
    cmdline: &str,
    config: MicroVmConfig,
) -> Result<VmRunReport, String> {
    let mut cfg = config;
    if cfg.ram_bytes < 64 * 1024 * 1024 {
        cfg.ram_bytes = 128 * 1024 * 1024;
    }
    if cfg.max_vm_exits < 500_000 {
        cfg.max_vm_exits = 2_000_000;
    }
    let cmdline_eff = if cmdline.is_empty() {
        "console=ttyS0 reboot=k panic=1 pci=off nomodules"
    } else {
        cmdline
    };
    run_microvm_inner(hypervisor_resource, vmex_resource, cfg, None, |ram, _| {
        let entry_gpa =
            load_linux_kernel_into_ram(kernel_bytes, initrd_bytes, cmdline_eff, ram)?;
        Ok(LaunchSpec {
            entry_gpa,
            rsp: 0x0000_6000,
            rdi: 0,
            rsi: linux_boot::GPA_ZERO_PAGE,
            trap_all_io: true,
        })
    })
}

/// Runs a persistent, operator-managed upstream Linux x86-64 MicroVM with SMP multi-vCPU
/// support, live console streaming/input, optional Virtio-MMIO `virtio-net` (IRQ 5),
/// optional persistent Virtio-MMIO `virtio-blk` (IRQ 6 -> `/dev/vda`), Virtio-MMIO
/// `virtio-console` (IRQ 7 -> `/dev/hvc0`), and clean remote stop via `ManagedVmControl`.
#[allow(clippy::too_many_arguments)]
pub fn run_managed_linux_vm(
    hypervisor_resource: zx_handle_t,
    vmex_resource: zx_handle_t,
    kernel_bytes: &[u8],
    initrd_bytes: Option<&[u8]>,
    cmdline: &str,
    ram_bytes: usize,
    vcpus: u8,
    mac: Option<[u8; 6]>,
    blk_backend: Option<Arc<Mutex<dyn VmBlockBackend>>>,
    ctrl: Arc<ManagedVmControl>,
) -> Result<VmRunReport, String> {
    let vcpus_eff = vcpus.clamp(1, 8);
    let cfg = MicroVmConfig {
        ram_bytes: ram_bytes.max(64 * 1024 * 1024),
        max_vm_exits: u64::MAX,
    };
    let cmdline_eff = if cmdline.is_empty() {
        "console=ttyS0 reboot=k panic=1 pci=off nomodules"
    } else {
        cmdline
    };
    run_microvm_inner(
        hypervisor_resource,
        vmex_resource,
        cfg,
        Some(ManagedLaunch {
            ctrl,
            vcpus: vcpus_eff,
            mac,
            blk_backend,
        }),
        |ram, _| {
            let entry_gpa = load_linux_kernel_into_ram_smp(
                kernel_bytes,
                initrd_bytes,
                cmdline_eff,
                ram,
                vcpus_eff,
            )?;
            Ok(LaunchSpec {
                entry_gpa,
                rsp: 0x0000_6000,
                rdi: 0,
                rsi: linux_boot::GPA_ZERO_PAGE,
                trap_all_io: true,
            })
        },
    )
}

/// Runs raw x86-64 machine code placed at `entry_gpa` inside a hardware-isolated
/// Zircon hypervisor microVM (useful for self-tests and isolation checks).
pub fn run_raw_microvm(
    hypervisor_resource: zx_handle_t,
    vmex_resource: zx_handle_t,
    entry_gpa: u64,
    code: &[u8],
    config: MicroVmConfig,
) -> Result<VmRunReport, String> {
    let ram_bytes = config.ram_bytes;
    run_microvm_inner(hypervisor_resource, vmex_resource, config, None, |ram, _| {
        let start = entry_gpa as usize;
        if start < 0x5000 || start + code.len() > ram.len() {
            return Err("raw guest code out of guest RAM bounds".into());
        }
        ram[start..start + code.len()].copy_from_slice(code);
        Ok(LaunchSpec {
            entry_gpa,
            rsp: (ram_bytes as u64 - 0x1000) & !0xf,
            rdi: GPA_BOOT_INFO,
            rsi: 0,
            trap_all_io: false,
        })
    })
}

fn run_microvm_inner<F>(
    hypervisor_resource: zx_handle_t,
    vmex_resource: zx_handle_t,
    config: MicroVmConfig,
    managed: Option<ManagedLaunch>,
    load_guest: F,
) -> Result<VmRunReport, String>
where
    F: FnOnce(&mut [u8], &mut GuestBootInfo) -> Result<LaunchSpec, String>,
{
    if hypervisor_resource == ZX_HANDLE_INVALID {
        return Err("hypervisor resource handle is invalid".into());
    }
    if vmex_resource == ZX_HANDLE_INVALID {
        return Err("vmex resource handle is invalid".into());
    }
    if config.ram_bytes < 2 * 1024 * 1024 || (config.ram_bytes & (PAGE_SIZE - 1)) != 0 {
        return Err("ram_bytes must be page-aligned and >= 2 MiB".into());
    }

    let t0 = unsafe { zx_clock_get_monotonic() };

    // 1. Create Zircon Guest + guest physical VMAR (NPT/EPT address space).
    let mut guest = ZX_HANDLE_INVALID;
    let mut guest_vmar = ZX_HANDLE_INVALID;
    check(
        unsafe { zx_guest_create(hypervisor_resource, 0, &mut guest, &mut guest_vmar) },
        "zx_guest_create",
    )?;

    // 2. Allocate guest RAM VMO, mark executable via `vmex_resource`, and map into
    //    both host VMM (`RW`) and guest NPT/EPT VMAR (`RWX`).
    let mut raw_ram_vmo = ZX_HANDLE_INVALID;
    check(
        unsafe { zx_vmo_create(config.ram_bytes as u64, 0, &mut raw_ram_vmo) },
        "zx_vmo_create(guest_ram)",
    )?;
    let mut ram_vmo = ZX_HANDLE_INVALID;
    check(
        unsafe { zx_vmo_replace_as_executable(raw_ram_vmo, vmex_resource, &mut ram_vmo) },
        "zx_vmo_replace_as_executable(guest_ram)",
    )?;
    let _ = unsafe {
        zx_object_set_property(ram_vmo, ZX_PROP_NAME, b"hirsel-vm-ram".as_ptr(), 13)
    };

    let host_root_vmar = unsafe { zx_vmar_root_self() };
    let mut host_ram_base: usize = 0;
    check(
        unsafe {
            zx_vmar_map(
                host_root_vmar,
                ZX_VM_PERM_READ | ZX_VM_PERM_WRITE,
                0,
                ram_vmo,
                0,
                config.ram_bytes,
                &mut host_ram_base,
            )
        },
        "zx_vmar_map(host_ram)",
    )?;

    let mut guest_ram_base: usize = 0;
    let map_guest_res = check(
        unsafe {
            zx_vmar_map(
                guest_vmar,
                ZX_VM_PERM_READ | ZX_VM_PERM_WRITE | ZX_VM_PERM_EXECUTE | ZX_VM_SPECIFIC,
                0,
                ram_vmo,
                0,
                config.ram_bytes,
                &mut guest_ram_base,
            )
        },
        "zx_vmar_map(guest_ram)",
    );
    if let Err(e) = map_guest_res {
        unsafe {
            zx_vmar_unmap(host_root_vmar, host_ram_base, config.ram_bytes);
            zx_handle_close(ram_vmo);
            zx_handle_close(guest_vmar);
            zx_handle_close(guest);
        }
        return Err(e);
    }

    // 3. Populate 4-level identity page tables, GuestBootInfo, and guest image.
    let load_res = {
        let ram_slice =
            unsafe { core::slice::from_raw_parts_mut(host_ram_base as *mut u8, config.ram_bytes) };
        init_identity_page_tables(ram_slice).and_then(|()| {
            let mut boot_info = GuestBootInfo {
                magic: BOOT_INFO_MAGIC,
                version: 2,
                flags: 0,
                ram_bytes: config.ram_bytes as u64,
                mmio_heartbeat_gpa: GPA_MMIO_HEARTBEAT,
                mmio_bell_gpa: GPA_MMIO_BELL,
                scratch_gpa: 0x0040_0000,
                scratch_bytes: 0x0010_0000,
                aux_gpa: 0,
                aux_bytes: 0,
                virtio_con_gpa: GPA_VIRTIO_CON,
            };
            let spec = load_guest(ram_slice, &mut boot_info)?;
            unsafe {
                ptr::write_unaligned(
                    ram_slice.as_mut_ptr().add(GPA_BOOT_INFO as usize).cast::<GuestBootInfo>(),
                    boot_info,
                );
            }
            Ok(spec)
        })
    };

    let spec = match load_res {
        Ok(s) => s,
        Err(err) => {
            unsafe {
                zx_vmar_unmap(host_root_vmar, host_ram_base, config.ram_bytes);
                zx_handle_close(ram_vmo);
                zx_handle_close(guest_vmar);
                zx_handle_close(guest);
            }
            return Err(err);
        }
    };

    // 4. Register hardware traps: I/O ports + MMIO devices.
    let mut bell_port = ZX_HANDLE_INVALID;
    let setup_traps = check(unsafe { zx_port_create(0, &mut bell_port) }, "zx_port_create")
        .and_then(|()| {
            if spec.trap_all_io {
                check(
                    unsafe {
                        zx_guest_set_trap(
                            guest,
                            ZX_GUEST_TRAP_IO,
                            0,
                            0xFFFF,
                            ZX_HANDLE_INVALID,
                            TRAP_KEY_ALL_IO,
                        )
                    },
                    "zx_guest_set_trap(ALL_IO)",
                )
                .and_then(|()| {
                    check(
                        unsafe {
                            zx_guest_set_trap(
                                guest,
                                ZX_GUEST_TRAP_MEM,
                                GPA_VIRTIO_NET_MMIO as usize,
                                PAGE_SIZE,
                                ZX_HANDLE_INVALID,
                                TRAP_KEY_VIRTIO_NET,
                            )
                        },
                        "zx_guest_set_trap(VIRTIO_NET)",
                    )
                })
                .and_then(|()| {
                    check(
                        unsafe {
                            zx_guest_set_trap(
                                guest,
                                ZX_GUEST_TRAP_MEM,
                                GPA_VIRTIO_BLK_MMIO as usize,
                                PAGE_SIZE,
                                ZX_HANDLE_INVALID,
                                TRAP_KEY_VIRTIO_BLK,
                            )
                        },
                        "zx_guest_set_trap(VIRTIO_BLK)",
                    )
                })
                .and_then(|()| {
                    check(
                        unsafe {
                            zx_guest_set_trap(
                                guest,
                                ZX_GUEST_TRAP_MEM,
                                GPA_VIRTIO_CON_MMIO as usize,
                                PAGE_SIZE,
                                ZX_HANDLE_INVALID,
                                TRAP_KEY_VIRTIO_CON_MMIO,
                            )
                        },
                        "zx_guest_set_trap(VIRTIO_CON_MMIO)",
                    )
                })
            } else {
                check(
                    unsafe {
                        zx_guest_set_trap(
                            guest,
                            ZX_GUEST_TRAP_IO,
                            PORT_COM1_BASE as usize,
                            PORT_COM1_LEN,
                            ZX_HANDLE_INVALID,
                            TRAP_KEY_COM1,
                        )
                    },
                    "zx_guest_set_trap(COM1)",
                )
                .and_then(|()| {
                    check(
                        unsafe {
                            zx_guest_set_trap(
                                guest,
                                ZX_GUEST_TRAP_IO,
                                PORT_PV_BASE as usize,
                                PORT_PV_LEN,
                                ZX_HANDLE_INVALID,
                                TRAP_KEY_PV,
                            )
                        },
                        "zx_guest_set_trap(PV)",
                    )
                })
                .and_then(|()| {
                    check(
                        unsafe {
                            zx_guest_set_trap(
                                guest,
                                ZX_GUEST_TRAP_MEM,
                                GPA_MMIO_HEARTBEAT as usize,
                                PAGE_SIZE,
                                ZX_HANDLE_INVALID,
                                TRAP_KEY_MMIO_HEARTBEAT,
                            )
                        },
                        "zx_guest_set_trap(MMIO_HEARTBEAT)",
                    )
                })
                .and_then(|()| {
                    check(
                        unsafe {
                            zx_guest_set_trap(
                                guest,
                                ZX_GUEST_TRAP_BELL,
                                GPA_MMIO_BELL as usize,
                                PAGE_SIZE,
                                bell_port,
                                TRAP_KEY_MMIO_BELL,
                            )
                        },
                        "zx_guest_set_trap(MMIO_BELL)",
                    )
                })
                .and_then(|()| {
                    check(
                        unsafe {
                            zx_guest_set_trap(
                                guest,
                                ZX_GUEST_TRAP_MEM,
                                GPA_VIRTIO_CON as usize,
                                PAGE_SIZE,
                                ZX_HANDLE_INVALID,
                                TRAP_KEY_VIRTIO_CON,
                            )
                        },
                        "zx_guest_set_trap(VIRTIO_CON)",
                    )
                })
            }
        });

    if let Err(err) = setup_traps {
        unsafe {
            if bell_port != ZX_HANDLE_INVALID {
                zx_handle_close(bell_port);
            }
            zx_vmar_unmap(host_root_vmar, host_ram_base, config.ram_bytes);
            zx_handle_close(ram_vmo);
            zx_handle_close(guest_vmar);
            zx_handle_close(guest);
        }
        return Err(err);
    }

    // 5. Run BSP (and dynamically spawned SMP AP vCPUs) on dedicated Zircon threads.
    let max_exits = config.max_vm_exits;
    let ram_bytes_len = config.ram_bytes;
    let max_vcpus = managed.as_ref().map_or(1, |m| m.vcpus.clamp(1, 8));

    let vcpu_res = thread::spawn(move || -> Result<VmRunReport, String> {
        let mut vcpu = ZX_HANDLE_INVALID;
        check(
            unsafe { zx_vcpu_create(guest, 0, spec.entry_gpa as usize, &mut vcpu) },
            "zx_vcpu_create",
        )?;

        let initial_state = zx_vcpu_state_t {
            rsp: spec.rsp,
            rdi: spec.rdi,
            rsi: spec.rsi,
            rflags: 0x2,
            ..Default::default()
        };
        let init_res = check(
            unsafe {
                zx_vcpu_write_state(
                    vcpu,
                    ZX_VCPU_STATE,
                    ptr::from_ref(&initial_state).cast(),
                    size_of::<zx_vcpu_state_t>(),
                )
            },
            "zx_vcpu_write_state(init)",
        );
        if let Err(e) = init_res {
            unsafe { zx_handle_close(vcpu) };
            return Err(e);
        }

        let managed_ctrl = managed.as_ref().map(|m| Arc::clone(&m.ctrl));
        let virtio_net = managed.as_ref().and_then(|m| {
            m.ctrl.net_channel.as_ref().map(|ch| {
                let mac = m.mac.unwrap_or([0x02, 0x48, 0x52, 0x53, 0x4c, 0x01]);
                VirtioNetMmio::new(mac, Arc::clone(ch))
            })
        });
        let virtio_blk = managed
            .as_ref()
            .and_then(|m| m.blk_backend.as_ref().map(|b| VirtioBlkMmio::new(Arc::clone(b))));
        let virtio_con = managed
            .as_ref()
            .map(|m| VirtioConsoleMmio::new(Arc::clone(&m.ctrl.console_channel)));

        let state = Arc::new(SharedVmState {
            guest,
            host_ram_base,
            ram_bytes_len,
            trap_all_io: spec.trap_all_io,
            max_exits,
            max_vcpus,
            managed_ctrl: managed_ctrl.clone(),
            stop_all: AtomicBool::new(false),
            io_exits: AtomicU64::new(0),
            mmio_exits: AtomicU64::new(0),
            total_exits: AtomicU64::new(0),
            devs: Mutex::new(SharedDevices {
                stdout: Vec::new(),
                uart: Uart16550::new(),
                legacy: PcLegacyIo::new(),
                virtio_net,
                virtio_blk,
                virtio_con,
                latched_mono: 0,
                exit_code: None,
                loop_err: None,
            }),
            local_vcpu_dups: Mutex::new(Vec::new()),
            ap_threads: Mutex::new(Vec::new()),
        });

        state.register_vcpu(0, vcpu);
        if let Some(ctrl) = managed_ctrl.as_ref() {
            if let Some(ch) = ctrl.net_channel.as_ref() {
                let ctrl_w = Arc::clone(ctrl);
                ch.set_wake_guest(Some(Box::new(move || ctrl_w.kick())));
            }
            {
                let ctrl_w = Arc::clone(ctrl);
                ctrl.console_channel
                    .set_wake_guest(Some(Box::new(move || ctrl_w.kick())));
            }
        }

        // Watchdog for one-shot Linux kernel boots only (managed VMs run persistently).
        let done_flag = Arc::new(AtomicBool::new(false));
        let mut watchdog = if spec.trap_all_io && managed_ctrl.is_none() {
            let done_c = Arc::clone(&done_flag);
            let mut vcpu_dup = ZX_HANDLE_INVALID;
            let _ = unsafe { zx_handle_duplicate(vcpu, ZX_RIGHT_SAME_RIGHTS, &mut vcpu_dup) };
            Some(thread::spawn(move || {
                for _ in 0..120 {
                    if done_c.load(Ordering::Relaxed) {
                        unsafe { zx_handle_close(vcpu_dup) };
                        return;
                    }
                    let next = unsafe { zx_clock_get_monotonic() }.saturating_add(100_000_000);
                    unsafe { zx_nanosleep(next) };
                }
                if !done_c.load(Ordering::Relaxed) {
                    println!("[hirsel-vmm] watchdog kicking VCPU after 12s timeout");
                    unsafe { zx_vcpu_kick(vcpu_dup) };
                }
                unsafe { zx_handle_close(vcpu_dup) };
            }))
        } else {
            None
        };

        run_vcpu_loop(vcpu, 0, Arc::clone(&state));

        // Stop and join all spawned SMP AP threads before closing guest handles!
        state.signal_stop();
        let aps: Vec<_> = state
            .ap_threads
            .lock()
            .unwrap()
            .drain(..)
            .flatten()
            .collect();
        for jh in aps {
            let _ = jh.join();
        }

        done_flag.store(true, Ordering::Relaxed);
        if let Some(w) = watchdog.take() {
            let _ = w.join();
        }
        if let Some(ctrl) = managed_ctrl.as_ref() {
            if let Some(ch) = ctrl.net_channel.as_ref() {
                ch.set_wake_guest(None);
            }
            ctrl.console_channel.set_wake_guest(None);
            ctrl.clear_vcpu_dups();
        }
        for h in state.local_vcpu_dups.lock().unwrap().drain(..) {
            if h != ZX_HANDLE_INVALID {
                unsafe { zx_handle_close(h) };
            }
        }
        unsafe { zx_handle_close(vcpu) };

        let io_exits = state.io_exits.load(Ordering::Relaxed);
        let mmio_exits = state.mmio_exits.load(Ordering::Relaxed);
        let mut devs = state.devs.lock().unwrap();
        if let Some(err) = devs.loop_err.take() {
            return Err(err);
        }
        let code = devs
            .exit_code
            .ok_or_else(|| format!("guest exceeded max_vm_exits ({max_exits})"))?;
        let stdout = core::mem::take(&mut devs.stdout);
        drop(devs);

        let mut bell_count: u64 = 0;
        loop {
            let mut bpkt = zx_port_packet_t::default();
            let st = unsafe { zx_port_wait(bell_port, 0, &mut bpkt) };
            if st == ZX_OK && bpkt.packet_type == ZX_PKT_TYPE_GUEST_BELL {
                bell_count += 1;
            } else {
                break;
            }
        }

        let elapsed_us = ((unsafe { zx_clock_get_monotonic() } - t0) / 1000) as u64;
        Ok(VmRunReport {
            exit_code: code,
            stdout,
            io_exits,
            mmio_exits,
            bell_count,
            elapsed_us,
        })
    })
    .join()
    .map_err(|_| "VCPU thread panicked".to_string())?;

    // 6. Teardown guest handles & unmap host RAM mirror cleanly.
    unsafe {
        zx_handle_close(bell_port);
        zx_vmar_unmap(host_root_vmar, host_ram_base, config.ram_bytes);
        zx_handle_close(ram_vmo);
        zx_handle_close(guest_vmar);
        zx_handle_close(guest);
    }

    vcpu_res
}
