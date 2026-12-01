//! Tier 1 Zircon Job + ELF/ldsvc process runner for Hirsel-OS.
//!
//! Parses `fuchsia.boot.Userboot` handles directly over Zircon channels,
//! reads BOOTFS entries, spawns compiled Hirsel binaries inside a strictly
//! sandboxed child `zx::Job`, serves `fuchsia.ldsvc.Loader` for `ld.so.1`,
//! and captures child stdout via a Zircon stream socket.

#![cfg(target_os = "fuchsia")]

mod elf;
use elf::*;

use std::collections::HashMap;
use std::mem::size_of;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::thread;
use zx_sys::*;

/// Per-job capability and resource grants for Tier 1 Zircon Job launches.
#[derive(Default)]
pub struct Tier1LaunchOpts {
    pub args: Vec<String>,
    pub env: Vec<String>,
    pub timeout_ms: u64,
    pub dir_backend: Option<Arc<Mutex<crate::caps::DirBackend>>>,
    pub grant_net: bool,
}

const PAGE_SIZE: usize = 4096;

// FIDL ordinals extracted from Fuchsia's generated IR (`fuchsia.boot/Userboot` & `fuchsia.ldsvc/Loader`).
const ORD_USERBOOT_POST_BOOTFS_VMO: u64 = 0x3ba7_5f7f_dc77_fff3;
const ORD_USERBOOT_POST_BOOTFS_FILES: u64 = 0x296d_4420_db7c_c694;
const ORD_USERBOOT_POST_BOOT_HANDLES: u64 = 0x6102_b541_75b3_f1eb;

const ORD_LDSVC_DONE: u64 = 0x63ba_6b76_d367_1001;
const ORD_LDSVC_LOAD_OBJECT: u64 = 0x48c5_a151_d6df_2853;
const ORD_LDSVC_CONFIG: u64 = 0x6a8a_1a14_6463_2841;
const ORD_LDSVC_CLONE: u64 = 0x57e6_43a9_ab6e_4c29;

const ZBI_BOOTFS_MAGIC: u32 = 0xa56d_3ff9;

const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;

fn check(status: zx_status_t, ctx: &str) -> Result<(), String> {
    if status == ZX_OK {
        Ok(())
    } else {
        Err(format!("{ctx}: zx_status={status}"))
    }
}

fn dup(h: zx_handle_t) -> Result<zx_handle_t, String> {
    let mut out = ZX_HANDLE_INVALID;
    check(
        unsafe { zx_handle_duplicate(h, ZX_RIGHT_SAME_RIGHTS, &mut out) },
        "zx_handle_duplicate",
    )?;
    Ok(out)
}

fn object_name(h: zx_handle_t) -> String {
    let mut buf = [0u8; 32];
    let st = unsafe { zx_object_get_property(h, ZX_PROP_NAME, buf.as_mut_ptr(), buf.len()) };
    if st != ZX_OK {
        return String::new();
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

/// System capabilities handed off by Zircon `userboot` to `bin/hirsel-init`.
pub struct BootContext {
    pub root_job: zx_handle_t,
    pub vdso_vmo: zx_handle_t,
    pub vmex_resource: zx_handle_t,
    pub hypervisor_resource: zx_handle_t,
    pub iommu_resource: zx_handle_t,
    pub mmio_resource: zx_handle_t,
    pub ioport_resource: zx_handle_t,
    pub bootfs_vmo: zx_handle_t,
    /// Executable VMOs transferred out of `bootfs_vmo` by `userboot` (indexed by bootfs offset).
    pub bootfs_files: HashMap<u32, zx_handle_t>,
    /// Directory of `path -> (data_off, data_len)` parsed from `bootfs_vmo`.
    pub bootfs_index: HashMap<String, (u32, u32)>,
}

impl BootContext {
    pub fn take_from_userboot() -> Result<Self, String> {
        let root_job = unsafe { zx_job_default() };
        if root_job == ZX_HANDLE_INVALID {
            return Err("zx_job_default returned INVALID".into());
        }
        let vdso_vmo = unsafe { zx_take_startup_handle(pa_hnd(PA_VMO_VDSO, 0)) };
        if vdso_vmo == ZX_HANDLE_INVALID {
            return Err("PA_VMO_VDSO startup handle missing".into());
        }
        let userboot_ch = unsafe { zx_take_startup_handle(pa_hnd(PA_USER0, 0)) };
        if userboot_ch == ZX_HANDLE_INVALID {
            return Err("PA_USER0 (fuchsia.boot.Userboot) channel missing".into());
        }
        // Release the `fuchsia.ldsvc.Loader` channel held by libc so `userboot` finishes
        // serving our dynamic linker and posts `PostBootfsVmo` + `PostBootfsFiles`.
        let old_loader = unsafe { dl_set_loader_service(ZX_HANDLE_INVALID) };
        if old_loader != ZX_HANDLE_INVALID {
            unsafe { zx_handle_close(old_loader) };
        }

        let mut bootfs_vmo = ZX_HANDLE_INVALID;
        let mut system_resource = ZX_HANDLE_INVALID;
        let mut mmio_resource = ZX_HANDLE_INVALID;
        let mut ioport_resource = ZX_HANDLE_INVALID;
        let mut bootfs_files: HashMap<u32, zx_handle_t> = HashMap::new();

        // Drain pipelined messages from `userboot` until it closes its client end.
        let mut bytes = vec![0u8; 65536];
        let mut handles = vec![0u32; 64];
        loop {
            let mut obs: zx_signals_t = 0;
            let st = unsafe {
                zx_object_wait_one(
                    userboot_ch,
                    ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                    ZX_TIME_INFINITE,
                    &mut obs,
                )
            };
            if st != ZX_OK {
                break;
            }
            if (obs & ZX_CHANNEL_READABLE) == 0 {
                break;
            }
            let mut nbytes = 0u32;
            let mut nhandles = 0u32;
            let rd = unsafe {
                zx_channel_read(
                    userboot_ch,
                    0,
                    bytes.as_mut_ptr(),
                    handles.as_mut_ptr(),
                    bytes.len() as u32,
                    handles.len() as u32,
                    &mut nbytes,
                    &mut nhandles,
                )
            };
            if rd != ZX_OK {
                break;
            }
            if nbytes < 16 {
                continue;
            }
            let ordinal = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
            let got_handles = &handles[..nhandles as usize];

            match ordinal {
                ORD_USERBOOT_POST_BOOTFS_VMO => {
                    if let Some(&h) = got_handles.first() {
                        bootfs_vmo = h;
                    }
                }
                ORD_USERBOOT_POST_BOOT_HANDLES => {
                    for &h in got_handles {
                        match object_name(h).as_str() {
                            "system" => system_resource = h,
                            "mmio" => mmio_resource = h,
                            "io_port" | "ioport" => ioport_resource = h,
                            _ => unsafe {
                                zx_handle_close(h);
                            },
                        }
                    }
                }
                ORD_USERBOOT_POST_BOOTFS_FILES => {
                    // Header (16) + vector header (16: count u64, presence u64) + entries (8 bytes each: offset u32, present u32).
                    if nbytes >= 32 {
                        let count = u64::from_le_bytes(bytes[16..24].try_into().unwrap()) as usize;
                        for i in 0..count.min(got_handles.len()) {
                            let pos = 32 + i * 8;
                            if pos + 4 <= nbytes as usize {
                                let off =
                                    u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap());
                                bootfs_files.insert(off, got_handles[i]);
                            }
                        }
                    }
                }
                _ => {
                    for &h in got_handles {
                        unsafe { zx_handle_close(h) };
                    }
                }
            }
        }
        unsafe { zx_handle_close(userboot_ch) };

        if bootfs_vmo == ZX_HANDLE_INVALID {
            return Err("userboot did not deliver PostBootfsVmo".into());
        }
        if system_resource == ZX_HANDLE_INVALID {
            return Err("userboot did not deliver system resource".into());
        }

        let mut vmex_resource = ZX_HANDLE_INVALID;
        check(
            unsafe {
                zx_resource_create(
                    system_resource,
                    ZX_RSRC_KIND_SYSTEM,
                    ZX_RSRC_SYSTEM_VMEX_BASE,
                    1,
                    b"vmex".as_ptr(),
                    4,
                    &mut vmex_resource,
                )
            },
            "create vmex resource",
        )?;

        let mut hypervisor_resource = ZX_HANDLE_INVALID;
        let _ = unsafe {
            zx_resource_create(
                system_resource,
                ZX_RSRC_KIND_SYSTEM,
                ZX_RSRC_SYSTEM_HYPERVISOR_BASE,
                1,
                b"hypervisor".as_ptr(),
                10,
                &mut hypervisor_resource,
            )
        };
        let mut iommu_resource = ZX_HANDLE_INVALID;
        let _ = unsafe {
            zx_resource_create(
                system_resource,
                ZX_RSRC_KIND_SYSTEM,
                ZX_RSRC_SYSTEM_IOMMU_BASE,
                1,
                b"iommu".as_ptr(),
                5,
                &mut iommu_resource,
            )
        };
        unsafe { zx_handle_close(system_resource) };

        let bootfs_index = parse_bootfs_directory(bootfs_vmo)?;
        Ok(Self {
            root_job,
            vdso_vmo,
            vmex_resource,
            hypervisor_resource,
            iommu_resource,
            mmio_resource,
            ioport_resource,
            bootfs_vmo,
            bootfs_files,
            bootfs_index,
        })
    }

    pub fn read_bootfs_bytes(&self, path: &str) -> Result<Vec<u8>, String> {
        let &(off, len) = self
            .bootfs_index
            .get(path)
            .ok_or_else(|| format!("BOOTFS entry not found: {path}"))?;
        let mut data = vec![0u8; len as usize];
        if let Some(&transferred) = self.bootfs_files.get(&off) {
            check(
                unsafe { zx_vmo_read(transferred, data.as_mut_ptr(), 0, data.len()) },
                "zx_vmo_read(bootfs_file)",
            )?;
        } else {
            check(
                unsafe { zx_vmo_read(self.bootfs_vmo, data.as_mut_ptr(), off as u64, data.len()) },
                "zx_vmo_read(bootfs_vmo)",
            )?;
        }
        Ok(data)
    }

    pub fn open_executable_vmo(&self, path: &str) -> Result<zx_handle_t, String> {
        let &(off, len) = self
            .bootfs_index
            .get(path)
            .ok_or_else(|| format!("BOOTFS entry not found: {path}"))?;
        if let Some(&transferred) = self.bootfs_files.get(&off) {
            return dup(transferred);
        }
        let mut child = ZX_HANDLE_INVALID;
        check(
            unsafe {
                zx_vmo_create_child(
                    self.bootfs_vmo,
                    ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE | ZX_VMO_CHILD_NO_WRITE,
                    off as u64,
                    len as u64,
                    &mut child,
                )
            },
            "zx_vmo_create_child(bootfs)",
        )?;
        let mut exec = ZX_HANDLE_INVALID;
        check(
            unsafe { zx_vmo_replace_as_executable(child, self.vmex_resource, &mut exec) },
            "zx_vmo_replace_as_executable",
        )?;
        let _ = unsafe { zx_object_set_property(exec, ZX_PROP_NAME, path.as_ptr(), path.len()) };
        Ok(exec)
    }

    /// Seals raw ELF bytes into an immutable executable Zircon VMO backed by `vmex_resource`.
    pub fn seal_executable_vmo(&self, name: &str, bytes: &[u8]) -> Result<zx_handle_t, String> {
        let mut raw = ZX_HANDLE_INVALID;
        check(
            unsafe { zx_vmo_create(bytes.len() as u64, 0, &mut raw) },
            "zx_vmo_create(sealed)",
        )?;
        let write_res = check(
            unsafe { zx_vmo_write(raw, bytes.as_ptr(), 0, bytes.len()) },
            "zx_vmo_write(sealed)",
        );
        if let Err(e) = write_res {
            unsafe { zx_handle_close(raw) };
            return Err(e);
        }
        let mut exec = ZX_HANDLE_INVALID;
        check(
            unsafe { zx_vmo_replace_as_executable(raw, self.vmex_resource, &mut exec) },
            "zx_vmo_replace_as_executable(sealed)",
        )?;
        let _ = unsafe { zx_object_set_property(exec, ZX_PROP_NAME, name.as_ptr(), name.len()) };
        Ok(exec)
    }

    /// Runs a compiled Hirsel ELF from BOOTFS inside an isolated Tier 1 Zircon Job,
    /// returning its exit code and captured stdout bytes.
    pub fn run_tier1_job(&self, bootfs_path: &str) -> Result<(i64, Vec<u8>), String> {
        self.run_tier1_job_with_opts(bootfs_path, Tier1LaunchOpts::default())
    }

    pub fn run_tier1_job_with_opts(
        &self,
        bootfs_path: &str,
        opts: Tier1LaunchOpts,
    ) -> Result<(i64, Vec<u8>), String> {
        let prog_vmo = self.open_executable_vmo(bootfs_path)?;
        self.run_tier1_vmo(bootfs_path, prog_vmo, opts)
    }

    /// Runs a compiled Hirsel ELF from an existing executable VMO (taking ownership of a
    /// duplicate handle) inside an isolated Tier 1 Zircon Job.
    pub fn run_tier1_cached_vmo_with_opts(
        &self,
        name: &str,
        cached_vmo: zx_handle_t,
        opts: Tier1LaunchOpts,
    ) -> Result<(i64, Vec<u8>), String> {
        let prog_vmo = dup(cached_vmo)?;
        self.run_tier1_vmo(name, prog_vmo, opts)
    }

    fn run_tier1_vmo(
        &self,
        bootfs_path: &str,
        prog_vmo: zx_handle_t,
        opts: Tier1LaunchOpts,
    ) -> Result<(i64, Vec<u8>), String> {

        // 1. Create a sandboxed child Zircon Job with strict Tier 1 policies.
        let mut job = ZX_HANDLE_INVALID;
        check(
            unsafe { zx_job_create(self.root_job, 0, &mut job) },
            "zx_job_create",
        )?;
        let job_name = format!("hirsel:{bootfs_path}");
        let _ = unsafe {
            zx_object_set_property(job, ZX_PROP_NAME, job_name.as_ptr(), job_name.len())
        };
        let policies = [
            zx_policy_basic_v2_t {
                condition: ZX_POL_VMAR_WX,
                action: ZX_POL_ACTION_DENY,
                flags: ZX_POL_OVERRIDE_DENY,
            },
            zx_policy_basic_v2_t {
                condition: ZX_POL_AMBIENT_MARK_VMO_EXEC,
                action: ZX_POL_ACTION_DENY,
                flags: ZX_POL_OVERRIDE_DENY,
            },
            zx_policy_basic_v2_t {
                condition: ZX_POL_NEW_PROCESS,
                action: ZX_POL_ACTION_DENY,
                flags: ZX_POL_OVERRIDE_DENY,
            },
        ];
        check(
            unsafe {
                zx_job_set_policy(
                    job,
                    ZX_JOB_POL_RELATIVE,
                    ZX_JOB_POL_BASIC_V2,
                    policies.as_ptr().cast(),
                    policies.len() as u32,
                )
            },
            "zx_job_set_policy",
        )?;

        // 2. Create child process + initial thread.
        let mut proc_h = ZX_HANDLE_INVALID;
        let mut root_vmar = ZX_HANDLE_INVALID;
        check(
            unsafe {
                zx_process_create(
                    job,
                    bootfs_path.as_ptr(),
                    bootfs_path.len(),
                    0,
                    &mut proc_h,
                    &mut root_vmar,
                )
            },
            "zx_process_create",
        )?;
        let mut thread_h = ZX_HANDLE_INVALID;
        check(
            unsafe {
                zx_thread_create(
                    proc_h,
                    b"initial-thread".as_ptr(),
                    14,
                    0,
                    &mut thread_h,
                )
            },
            "zx_thread_create",
        )?;

        // 3. Create bootstrap channel & stdout capture socket.
        let (mut to_child_client, mut to_child_server) = (ZX_HANDLE_INVALID, ZX_HANDLE_INVALID);
        check(
            unsafe { zx_channel_create(0, &mut to_child_client, &mut to_child_server) },
            "zx_channel_create(bootstrap)",
        )?;
        let (mut stdout_local, mut stdout_child) = (ZX_HANDLE_INVALID, ZX_HANDLE_INVALID);
        check(
            unsafe { zx_socket_create(ZX_SOCKET_STREAM, &mut stdout_local, &mut stdout_child) },
            "zx_socket_create(stdout)",
        )?;

        // 4. Inspect program ELF for PT_INTERP (`ld.so.1`) and map ELF + vDSO + stack.
        let interp = read_elf_interp(prog_vmo)?;
        let mut ldsvc_server = ZX_HANDLE_INVALID;
        let entry_point = if let Some(interp_name) = interp {
            let lib_path = if interp_name.starts_with("lib/") {
                interp_name
            } else {
                format!("lib/{}", interp_name.trim_start_matches('/'))
            };
            let interp_vmo = self.open_executable_vmo(&lib_path)?;
            let loaded_interp = load_elf(interp_vmo, root_vmar)?;
            unsafe { zx_handle_close(interp_vmo) };

            let mut ldsvc_client = ZX_HANDLE_INVALID;
            check(
                unsafe { zx_channel_create(0, &mut ldsvc_client, &mut ldsvc_server) },
                "zx_channel_create(ldsvc)",
            )?;

            // Bootstrap message #1: for `ld.so.1` dynamic linker.
            let msg1_handles = [
                (pa_hnd(PA_VMO_EXECUTABLE, 0), prog_vmo),
                (pa_hnd(PA_FD, FDIO_FLAG_USE_FOR_STDIO), dup(stdout_child)?),
                (pa_hnd(PA_PROC_SELF, 0), dup(proc_h)?),
                (pa_hnd(PA_VMAR_ROOT, 0), dup(root_vmar)?),
                (pa_hnd(PA_VMAR_LOADED, 0), loaded_interp.vmar),
                (pa_hnd(PA_THREAD_SELF, 0), dup(thread_h)?),
                (pa_hnd(PA_LDSVC_LOADER, 0), ldsvc_client),
            ];
            write_processargs(to_child_client, &[], &[], &msg1_handles)?;
            loaded_interp.entry
        } else {
            let loaded = load_elf(prog_vmo, root_vmar)?;
            unsafe { zx_handle_close(prog_vmo) };
            let init_h = [
                dup(stdout_child)?,
                dup(proc_h)?,
                dup(root_vmar)?,
                loaded.vmar,
                dup(thread_h)?,
            ];
            check(
                unsafe {
                    zx_channel_write(
                        to_child_client,
                        0,
                        ptr::null(),
                        0,
                        init_h.as_ptr(),
                        init_h.len() as u32,
                    )
                },
                "zx_channel_write(static init)",
            )?;
            loaded.entry
        };

        let loaded_vdso = load_elf(self.vdso_vmo, root_vmar)?;
        unsafe { zx_handle_close(loaded_vdso.vmar) };

        let stack_size: usize = 256 * 1024;
        let mut stack_vmo = ZX_HANDLE_INVALID;
        check(
            unsafe { zx_vmo_create(stack_size as u64, 0, &mut stack_vmo) },
            "zx_vmo_create(stack)",
        )?;
        let mut stack_base = 0usize;
        check(
            unsafe {
                zx_vmar_map(
                    root_vmar,
                    ZX_VM_PERM_READ | ZX_VM_PERM_WRITE,
                    0,
                    stack_vmo,
                    0,
                    stack_size,
                    &mut stack_base,
                )
            },
            "zx_vmar_map(stack)",
        )?;
        // x86-64 ABI expects initial stack aligned to 16 bytes below stack top.
        let sp = (stack_base + stack_size) & !0xf;

        // Optional Tier 1 Zircon-channel capability grants (`Dir`, `Net`).
        let mut dir_server = ZX_HANDLE_INVALID;
        let mut net_server = ZX_HANDLE_INVALID;
        let mut msg2_handles = vec![
            (pa_hnd(PA_PROC_SELF, 0), dup(proc_h)?),
            (pa_hnd(PA_VMAR_ROOT, 0), dup(root_vmar)?),
            (pa_hnd(PA_THREAD_SELF, 0), dup(thread_h)?),
            (pa_hnd(PA_VMO_STACK, 0), stack_vmo),
            (pa_hnd(PA_FD, FDIO_FLAG_USE_FOR_STDIO), stdout_child),
        ];
        if opts.dir_backend.is_some() {
            let mut dir_client = ZX_HANDLE_INVALID;
            check(
                unsafe { zx_channel_create(0, &mut dir_client, &mut dir_server) },
                "zx_channel_create(dir)",
            )?;
            msg2_handles.push((pa_hnd(PA_USER0, 1), dir_client));
        }
        if opts.grant_net {
            let mut net_client = ZX_HANDLE_INVALID;
            check(
                unsafe { zx_channel_create(0, &mut net_client, &mut net_server) },
                "zx_channel_create(net)",
            )?;
            msg2_handles.push((pa_hnd(PA_USER0, 2), net_client));
        }

        let mut argv_refs: Vec<&str> = Vec::with_capacity(1 + opts.args.len());
        argv_refs.push(bootfs_path);
        for a in &opts.args {
            argv_refs.push(a.as_str());
        }
        let env_refs: Vec<&str> = opts.env.iter().map(|s| s.as_str()).collect();

        // Bootstrap message #2: for the child program (`libc` / `fdio` / Hirsel `main`).
        write_processargs(to_child_client, &argv_refs, &env_refs, &msg2_handles)?;
        unsafe { zx_handle_close(to_child_client) };

        // 5. Start the child process!
        check(
            unsafe {
                zx_process_start(
                    proc_h,
                    thread_h,
                    entry_point,
                    sp,
                    to_child_server,
                    loaded_vdso.base,
                )
            },
            "zx_process_start",
        )?;

        // 6. Serve `fuchsia.ldsvc.Loader` and optional `Dir` capability channel in background.
        let loader_thread = if ldsvc_server != ZX_HANDLE_INVALID {
            let bootfs_vmo = dup(self.bootfs_vmo)?;
            let vmex = dup(self.vmex_resource)?;
            let index = self.bootfs_index.clone();
            let mut files_dup = HashMap::with_capacity(self.bootfs_files.len());
            for (&off, &h) in &self.bootfs_files {
                files_dup.insert(off, dup(h)?);
            }
            Some(thread::spawn(move || {
                serve_ldsvc(ldsvc_server, bootfs_vmo, vmex, &index, &files_dup);
                unsafe {
                    zx_handle_close(ldsvc_server);
                    zx_handle_close(bootfs_vmo);
                    zx_handle_close(vmex);
                    for (_, h) in files_dup {
                        zx_handle_close(h);
                    }
                }
            }))
        } else {
            None
        };

        let dir_thread = if let (Some(backend), true) =
            (opts.dir_backend, dir_server != ZX_HANDLE_INVALID)
        {
            Some(thread::spawn(move || {
                crate::caps::serve_dir_channel(dir_server, backend);
            }))
        } else {
            None
        };

        let deadline = if opts.timeout_ms > 0 {
            unsafe { zx_clock_get_monotonic() }
                .saturating_add((opts.timeout_ms as i64).saturating_mul(1_000_000))
        } else {
            ZX_TIME_INFINITE
        };

        // 7. Capture stdout stream socket until peer closes or wall-clock timeout expires.
        let mut output = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut timed_out = false;
        loop {
            let mut obs: zx_signals_t = 0;
            let st = unsafe {
                zx_object_wait_one(
                    stdout_local,
                    ZX_SOCKET_READABLE | ZX_SOCKET_PEER_CLOSED,
                    deadline,
                    &mut obs,
                )
            };
            if st == ZX_ERR_TIMED_OUT {
                timed_out = true;
                unsafe { zx_task_kill(job) };
                break;
            }
            if st != ZX_OK {
                break;
            }
            if (obs & ZX_SOCKET_READABLE) != 0 {
                let mut actual = 0usize;
                let rd = unsafe {
                    zx_socket_read(stdout_local, 0, chunk.as_mut_ptr(), chunk.len(), &mut actual)
                };
                if rd == ZX_OK && actual > 0 {
                    output.extend_from_slice(&chunk[..actual]);
                } else if rd == ZX_ERR_PEER_CLOSED {
                    break;
                }
            } else if (obs & ZX_SOCKET_PEER_CLOSED) != 0 {
                break;
            }
        }

        // 8. Wait for process termination (enforcing timeout) and read its return code.
        let mut obs: zx_signals_t = 0;
        let wait_st = unsafe {
            zx_object_wait_one(
                proc_h,
                ZX_PROCESS_TERMINATED,
                if timed_out { ZX_TIME_INFINITE } else { deadline },
                &mut obs,
            )
        };
        if wait_st == ZX_ERR_TIMED_OUT {
            timed_out = true;
            unsafe { zx_task_kill(job) };
            let _ = unsafe {
                zx_object_wait_one(proc_h, ZX_PROCESS_TERMINATED, ZX_TIME_INFINITE, &mut obs)
            };
        }
        let mut info = zx_info_process_t::default();
        check(
            unsafe {
                zx_object_get_info(
                    proc_h,
                    ZX_INFO_PROCESS,
                    ptr::from_mut(&mut info).cast(),
                    size_of::<zx_info_process_t>(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            },
            "zx_object_get_info(ZX_INFO_PROCESS)",
        )?;

        unsafe { zx_task_kill(job) };
        if let Some(t) = loader_thread {
            let _ = t.join();
        }
        if let Some(t) = dir_thread {
            let _ = t.join();
        }
        unsafe {
            if net_server != ZX_HANDLE_INVALID {
                zx_handle_close(net_server);
            }
            zx_handle_close(stdout_local);
            zx_handle_close(thread_h);
            zx_handle_close(root_vmar);
            zx_handle_close(proc_h);
            zx_handle_close(job);
        }
        let ret_code = if timed_out { -124 } else { info.return_code };
        Ok((ret_code, output))
    }
}

