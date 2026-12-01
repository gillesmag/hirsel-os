use super::*;

pub(super) fn handle_request(
    ctx: &Arc<BootContext>,
    state: &Mutex<NodeState>,
    session: &mut SessionState,
    req: Request,
) -> Response {
    match req {
        Request::AuthHello { .. } | Request::AuthVerify { .. } => unreachable!(),
        Request::Ping { nonce } => Response::Pong {
            nonce,
            mono_ns: unsafe { zx_clock_get_monotonic() } as u64,
        },
        Request::Info => {
            let mut entries: Vec<String> = ctx.bootfs_index.keys().cloned().collect();
            entries.sort();
            let st = state.lock().unwrap();
            let (persisted_images, active_slot, pending_slot) = {
                let db = st.dir_backend.lock().unwrap();
                match db.disk.as_ref() {
                    Some(d) => {
                        let up = d.upgrade_info();
                        (d.entry_count(), up.active_slot, up.pending_slot)
                    }
                    None => (0, 0, 0xFF),
                }
            };
            Response::Info(NodeInfo {
                mono_ns: unsafe { zx_clock_get_monotonic() } as u64,
                boot_ns: unsafe { zx_clock_get_boot() } as u64,
                has_vmex: ctx.vmex_resource != ZX_HANDLE_INVALID,
                has_hypervisor: ctx.hypervisor_resource != ZX_HANDLE_INVALID,
                has_net: st.has_net,
                has_blk: st.has_blk,
                auth_enabled: true,
                pfs_x25519: true,
                dhcp_active: st.dhcp_active,
                ipv4: st.ipv4,
                gateway_ip: st.gateway_ip,
                active_slot,
                pending_slot,
                disk_mib: st.disk_mib,
                persisted_images,
                cached_images: st.cache.len() as u32,
                tier1_runs: st.tier1_runs,
                tier2_runs: st.tier2_runs,
                bootfs_entries: entries,
            })
        }
        Request::ListImages => {
            let st = state.lock().unwrap();
            let mut list: Vec<ImageEntry> = st
                .cache
                .iter()
                .map(|(&digest, img)| ImageEntry {
                    digest,
                    name: img.name.clone(),
                    size: img.bytes.len() as u64,
                    persisted: img.persisted,
                })
                .collect();
            list.sort_by(|a, b| a.name.cmp(&b.name));
            Response::ImageList(list)
        }
        Request::HasImage { digest } => {
            let st = state.lock().unwrap();
            match st.cache.get(&digest) {
                Some(img) => Response::ImageStatus {
                    present: true,
                    size: img.bytes.len() as u64,
                },
                None => Response::ImageStatus {
                    present: false,
                    size: 0,
                },
            }
        }
        Request::PutImageStart {
            digest,
            total_size,
            name,
        } => {
            let max_size = 64 * 1024 * 1024u64;
            if total_size == 0 || total_size > max_size {
                return Response::Error {
                    message: format!("invalid image size {total_size}"),
                };
            }
            session.pending = Some(PendingUpload {
                digest,
                total_size: total_size as usize,
                name,
                buf: Vec::with_capacity(total_size as usize),
            });
            Response::Ok
        }
        Request::PutImageChunk { offset, data } => {
            let Some(up) = session.pending.as_mut() else {
                return Response::Error {
                    message: "no active image upload".into(),
                };
            };
            if offset as usize != up.buf.len() {
                return Response::Error {
                    message: format!(
                        "chunk offset mismatch: got {offset}, expected {}",
                        up.buf.len()
                    ),
                };
            }
            if up.buf.len() + data.len() > up.total_size {
                return Response::Error {
                    message: "chunk exceeds declared total_size".into(),
                };
            }
            up.buf.extend_from_slice(&data);
            Response::ChunkAck {
                received: up.buf.len() as u64,
            }
        }
        Request::PutImageFinish { digest } => {
            let Some(up) = session.pending.take() else {
                return Response::Error {
                    message: "no active image upload".into(),
                };
            };
            if up.digest != digest {
                return Response::Error {
                    message: "finish digest does not match upload start".into(),
                };
            }
            if up.buf.len() != up.total_size {
                return Response::Error {
                    message: format!(
                        "incomplete upload: got {}, expected {}",
                        up.buf.len(),
                        up.total_size
                    ),
                };
            }
            let actual = sha256(&up.buf);
            if actual != digest {
                return Response::Error {
                    message: format!(
                        "SHA-256 mismatch: expected {}, got {}",
                        hex_encode(&digest),
                        hex_encode(&actual)
                    ),
                };
            }
            let exec_vmo = match ctx.seal_executable_vmo(&up.name, &up.buf) {
                Ok(v) => v,
                Err(e) => return Response::Error { message: e },
            };
            let size = up.buf.len() as u64;
            let short = &hex_encode(&digest)[..12];

            let mut st = state.lock().unwrap();
            let persisted = {
                let mut db = st.dir_backend.lock().unwrap();
                if let Some(disk) = db.disk.as_mut() {
                    match disk.put_image(digest, &up.name, &up.buf) {
                        Ok(_) => true,
                        Err(e) => {
                            println!(
                                "[hirsel-stored] warning: persist failed for `{}`: {e}",
                                up.name
                            );
                            false
                        }
                    }
                } else {
                    false
                }
            };

            println!(
                "[hirsel-api] admitted immutable VMO `{}` (sha256:{short}, {size} bytes, persisted={persisted})",
                up.name
            );
            if let Some(old) = st.cache.insert(
                digest,
                CachedImage {
                    name: up.name,
                    bytes: up.buf,
                    exec_vmo,
                    persisted,
                },
            ) {
                unsafe { zx_handle_close(old.exec_vmo) };
            }
            Response::ImageStatus {
                present: true,
                size,
            }
        }
        Request::UpgradeStart { digest, total_size } => {
            let max_size = 16 * 1024 * 1024u64;
            if total_size < 32 || total_size > max_size {
                return Response::Error {
                    message: format!("invalid ZBI upgrade size {total_size}"),
                };
            }
            session.pending_upgrade = Some(PendingUpgrade {
                digest,
                total_size: total_size as usize,
                buf: Vec::with_capacity(total_size as usize),
            });
            Response::Ok
        }
        Request::UpgradeChunk { offset, data } => {
            let Some(up) = session.pending_upgrade.as_mut() else {
                return Response::Error {
                    message: "no active ZBI upgrade upload".into(),
                };
            };
            if offset as usize != up.buf.len() {
                return Response::Error {
                    message: format!(
                        "upgrade chunk offset mismatch: got {offset}, expected {}",
                        up.buf.len()
                    ),
                };
            }
            if up.buf.len() + data.len() > up.total_size {
                return Response::Error {
                    message: "upgrade chunk exceeds total_size".into(),
                };
            }
            up.buf.extend_from_slice(&data);
            Response::ChunkAck {
                received: up.buf.len() as u64,
            }
        }
        Request::UpgradeFinish { digest } => {
            let Some(up) = session.pending_upgrade.take() else {
                return Response::Error {
                    message: "no active ZBI upgrade upload".into(),
                };
            };
            if up.digest != digest || up.buf.len() != up.total_size {
                return Response::Error {
                    message: "incomplete or mismatched ZBI upgrade".into(),
                };
            }
            let dir_backend = Arc::clone(&state.lock().unwrap().dir_backend);
            let mut db = dir_backend.lock().unwrap();
            let Some(disk) = db.disk.as_mut() else {
                return Response::Error {
                    message: "A/B ZBI upgrade requires persistent virtio-blk disk".into(),
                };
            };
            match disk.stage_upgrade_zbi(digest, &up.buf) {
                Ok(info) => {
                    let short = &hex_encode(&info.staged_digest)[..12];
                    println!(
                        "[hirsel-upgrade] staged verified ZBI (sha256:{short}, {} bytes) to slot {}",
                        info.staged_size,
                        slot_label(info.pending_slot),
                    );
                    Response::UpgradeInfo(info)
                }
                Err(e) => Response::Error { message: e },
            }
        }
        Request::UpgradeStatus => {
            let dir_backend = Arc::clone(&state.lock().unwrap().dir_backend);
            let db = dir_backend.lock().unwrap();
            let info = match db.disk.as_ref() {
                Some(d) => d.upgrade_info(),
                None => UpgradeInfo {
                    active_slot: 0,
                    pending_slot: 0xFF,
                    staged_digest: [0u8; 32],
                    staged_size: 0,
                    boot_attempts: 0,
                },
            };
            Response::UpgradeInfo(info)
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
            let t0 = unsafe { zx_clock_get_monotonic() };
            let dir_backend = if grant_dir {
                Some(Arc::clone(&state.lock().unwrap().dir_backend))
            } else {
                None
            };
            let opts = Tier1LaunchOpts {
                args,
                env,
                timeout_ms,
                dir_backend,
                grant_net,
            };
            let res = match target {
                RunTarget::Bootfs(path) => ctx.run_tier1_job_with_opts(&path, opts),
                RunTarget::Digest(digest) => {
                    let cached = {
                        let st = state.lock().unwrap();
                        st.cache
                            .get(&digest)
                            .map(|img| (img.name.clone(), img.exec_vmo))
                    };
                    match cached {
                        Some((img_name, vmo)) => {
                            ctx.run_tier1_cached_vmo_with_opts(&img_name, vmo, opts)
                        }
                        None => Err(format!("image not in cache: sha256:{}", hex_encode(&digest))),
                    }
                }
            };
            match res {
                Ok((exit_code, stdout)) => {
                    let mut st = state.lock().unwrap();
                    st.tier1_runs += 1;
                    let elapsed_us = ((unsafe { zx_clock_get_monotonic() } - t0) / 1000) as u64;
                    println!(
                        "[hirsel-api] Tier 1 `{name}` exited code={exit_code} in {elapsed_us} us (dir={grant_dir}, net={grant_net})"
                    );
                    Response::RunResult(RunResult {
                        exit_code,
                        stdout,
                        elapsed_us,
                        io_exits: 0,
                        mmio_exits: 0,
                        bells: 0,
                    })
                }
                Err(e) => Response::Error { message: e },
            }
        }
        Request::RunTier2 {
            target,
            ram_mib,
            max_vm_exits,
            mode,
            cmdline,
            initrd,
        } => {
            let cfg = hirsel_vmm::MicroVmConfig {
                ram_bytes: (ram_mib.max(2) as usize) * 1024 * 1024,
                max_vm_exits: if max_vm_exits == 0 {
                    if mode == Tier2Mode::LinuxKernel {
                        2_000_000
                    } else {
                        200_000
                    }
                } else {
                    max_vm_exits
                },
            };
            let resolve_bytes = |t: RunTarget| -> Result<Vec<u8>, String> {
                match t {
                    RunTarget::Bootfs(path) => ctx.read_bootfs_bytes(&path),
                    RunTarget::Digest(digest) => {
                        let bytes = {
                            let st = state.lock().unwrap();
                            st.cache.get(&digest).map(|img| img.bytes.clone())
                        };
                        bytes.ok_or_else(|| {
                            format!("image not in cache: sha256:{}", hex_encode(&digest))
                        })
                    }
                }
            };
            let res = resolve_bytes(target).and_then(|payload| match mode {
                Tier2Mode::RawElf => hirsel_vmm::run_elf_microvm(
                    ctx.hypervisor_resource,
                    ctx.vmex_resource,
                    &payload,
                    cfg,
                ),
                Tier2Mode::LinuxUserElf => {
                    let shim = ctx.read_bootfs_bytes(LINUX_SHIM_BOOTFS_PATH)?;
                    hirsel_vmm::run_linux_user_elf(
                        ctx.hypervisor_resource,
                        ctx.vmex_resource,
                        &shim,
                        &payload,
                        cfg,
                    )
                }
                Tier2Mode::LinuxKernel => {
                    let rd_bytes = match initrd {
                        Some(rd) => Some(resolve_bytes(rd)?),
                        None => None,
                    };
                    hirsel_vmm::run_linux_kernel(
                        ctx.hypervisor_resource,
                        ctx.vmex_resource,
                        &payload,
                        rd_bytes.as_deref(),
                        &cmdline,
                        cfg,
                    )
                }
            });
            match res {
                Ok(report) => {
                    let mut st = state.lock().unwrap();
                    st.tier2_runs += 1;
                    println!(
                        "[hirsel-api] Tier 2 MicroVM ({mode:?}) exited code={} in {} us (io={}, mmio={}, bells={})",
                        report.exit_code,
                        report.elapsed_us,
                        report.io_exits,
                        report.mmio_exits,
                        report.bell_count,
                    );
                    Response::RunResult(RunResult {
                        exit_code: i64::from(report.exit_code),
                        stdout: report.stdout,
                        elapsed_us: report.elapsed_us,
                        io_exits: report.io_exits,
                        mmio_exits: report.mmio_exits,
                        bells: report.bell_count,
                    })
                }
                Err(e) => Response::Error { message: e },
            }
        }
        Request::UpgradeCommit => {
            let dir_backend = Arc::clone(&state.lock().unwrap().dir_backend);
            let mut db = dir_backend.lock().unwrap();
            let Some(disk) = db.disk.as_mut() else {
                return Response::Error {
                    message: "A/B ZBI upgrade requires persistent virtio-blk disk".into(),
                };
            };
            match disk.commit_upgrade() {
                Ok(info) => {
                    println!(
                        "[hirsel-upgrade] committed A/B slot -> active={}",
                        slot_label(info.active_slot)
                    );
                    Response::UpgradeInfo(info)
                }
                Err(e) => Response::Error { message: e },
            }
        }
        Request::UpgradeRollback => {
            let dir_backend = Arc::clone(&state.lock().unwrap().dir_backend);
            let mut db = dir_backend.lock().unwrap();
            let Some(disk) = db.disk.as_mut() else {
                return Response::Error {
                    message: "A/B ZBI upgrade requires persistent virtio-blk disk".into(),
                };
            };
            match disk.rollback_upgrade() {
                Ok(info) => {
                    println!(
                        "[hirsel-upgrade] rolled back A/B slot -> active={} pending={}",
                        slot_label(info.active_slot),
                        slot_label(info.pending_slot)
                    );
                    Response::UpgradeInfo(info)
                }
                Err(e) => Response::Error { message: e },
            }
        }
        Request::NodeReboot => {
            println!("[hirsel-os] operator requested clean node reboot: stopping VMs & flushing virtio-blk...");
            let dir_backend = {
                let st = state.lock().unwrap();
                st.vm_manager.stop_all_vms();
                Arc::clone(&st.dir_backend)
            };
            if let Some(disk) = dir_backend.lock().unwrap().disk.as_mut() {
                let _ = disk.flush_blk();
            }
            let ioport = ctx.ioport_resource;
            thread::spawn(move || {
                // Allow encrypted Response::Ok to flush over TCP/COM2 before hardware reset.
                let next = unsafe { zx_clock_get_monotonic() }.saturating_add(150_000_000);
                unsafe { zx_nanosleep(next) };
                println!("[hirsel-os] pulsing x86 hardware reset (0xCF9 / 0x64)...");
                unsafe {
                    let _ = zx_ioports_request(ioport, 0x0CF9, 1);
                    outb(0x0CF9, 0x02);
                    outb(0x0CF9, 0x06);
                    let _ = zx_ioports_request(ioport, 0x0064, 1);
                    outb(0x0064, 0xFE);
                }
            });
            Response::Ok
        }
        Request::VmStart(spec) => {
            let resolve_bytes = |t: &RunTarget| -> Result<Vec<u8>, String> {
                match t {
                    RunTarget::Bootfs(path) => ctx.read_bootfs_bytes(path),
                    RunTarget::Digest(digest) => {
                        let bytes = {
                            let st = state.lock().unwrap();
                            st.cache.get(digest).map(|img| img.bytes.clone())
                        };
                        bytes.ok_or_else(|| {
                            format!("image not in cache: sha256:{}", hex_encode(digest))
                        })
                    }
                }
            };
            let kernel_bytes = match resolve_bytes(&spec.kernel) {
                Ok(b) => b,
                Err(e) => return Response::Error { message: e },
            };
            let initrd_bytes = match spec.initrd.as_ref() {
                Some(rd) => match resolve_bytes(rd) {
                    Ok(b) => Some(b),
                    Err(e) => return Response::Error { message: e },
                },
                None => None,
            };
            let mut st = state.lock().unwrap();
            let dir_backend = Arc::clone(&st.dir_backend);
            let dns_ip = st.dns_ip;
            match st
                .vm_manager
                .start_vm(ctx, &dir_backend, dns_ip, spec, kernel_bytes, initrd_bytes, true)
            {
                Ok(summary) => {
                    st.tier2_runs += 1;
                    Response::VmInfo(summary)
                }
                Err(e) => Response::Error { message: e },
            }
        }
        Request::VmList => {
            let st = state.lock().unwrap();
            Response::VmList(st.vm_manager.list_vms())
        }
        Request::VmInspect { id } => {
            let st = state.lock().unwrap();
            match st.vm_manager.inspect_vm(&id) {
                Ok(summary) => Response::VmInfo(summary),
                Err(e) => Response::Error { message: e },
            }
        }
        Request::VmLogs {
            id,
            offset,
            max_bytes,
        } => {
            let st = state.lock().unwrap();
            match st.vm_manager.read_logs(&id, offset, max_bytes) {
                Ok((data, next_offset, status)) => Response::VmLogs {
                    data,
                    next_offset,
                    status,
                },
                Err(e) => Response::Error { message: e },
            }
        }
        Request::VmConsoleWrite { id, data } => {
            let st = state.lock().unwrap();
            match st.vm_manager.write_console(&id, &data) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error { message: e },
            }
        }
        Request::VmStop { id } => {
            let st = state.lock().unwrap();
            match st.vm_manager.stop_vm(&id) {
                Ok(summary) => Response::VmInfo(summary),
                Err(e) => Response::Error { message: e },
            }
        }
        Request::VmRemove { id } => {
            let mut st = state.lock().unwrap();
            let dir_backend = Arc::clone(&st.dir_backend);
            match st.vm_manager.remove_vm(&id, &dir_backend) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error { message: e },
            }
        }
        Request::VmExec {
            id,
            command,
            timeout_ms,
        } => {
            let handle_res = {
                let st = state.lock().unwrap();
                st.vm_manager.get_exec_handle(&id)
            };
            match handle_res {
                Ok((channel, exec_lock)) => {
                    match exec_over_console(&channel, &exec_lock, &command, timeout_ms) {
                        Ok((exit_code, stdout)) => Response::ExecResult { exit_code, stdout },
                        Err(e) => Response::Error { message: e },
                    }
                }
                Err(e) => Response::Error { message: e },
            }
        }
        Request::VolumeCreate {
            name,
            size_mib,
            initial_image,
        } => {
            let init_bytes = match initial_image {
                Some(RunTarget::Bootfs(p)) => match ctx.read_bootfs_bytes(&p) {
                    Ok(b) => Some(b),
                    Err(e) => return Response::Error { message: e },
                },
                Some(RunTarget::Digest(d)) => {
                    let st = state.lock().unwrap();
                    match st.cache.get(&d) {
                        Some(img) => Some(img.bytes.clone()),
                        None => {
                            return Response::Error {
                                message: format!("initial volume image not cached: sha256:{}", hex_encode(&d)),
                            };
                        }
                    }
                }
                None => None,
            };
            let dir_backend = Arc::clone(&state.lock().unwrap().dir_backend);
            let mut db = dir_backend.lock().unwrap();
            let Some(disk) = db.disk.as_mut() else {
                return Response::Error {
                    message: "persistent volumes require outer virtio-blk disk".into(),
                };
            };
            match disk.create_volume(&name, size_mib, init_bytes.as_deref()) {
                Ok(v) => {
                    println!(
                        "[hirsel-stored] created persistent volume `{}` ({} MiB, sector {}..{})",
                        v.name,
                        v.size_mib,
                        v.start_sector,
                        v.start_sector + v.sectors
                    );
                    Response::VolumeInfo(v)
                }
                Err(e) => Response::Error { message: e },
            }
        }
        Request::VolumeList => {
            let dir_backend = Arc::clone(&state.lock().unwrap().dir_backend);
            let db = dir_backend.lock().unwrap();
            let list = db
                .disk
                .as_ref()
                .map(|d| d.list_volumes().to_vec())
                .unwrap_or_default();
            Response::VolumeList(list)
        }
        Request::VolumeRemove { name } => {
            let st = state.lock().unwrap();
            if st.vm_manager.is_volume_in_use(&name) {
                return Response::Error {
                    message: format!("volume `{name}` is currently attached to a running VM"),
                };
            }
            let dir_backend = Arc::clone(&st.dir_backend);
            drop(st);
            let mut db = dir_backend.lock().unwrap();
            let Some(disk) = db.disk.as_mut() else {
                return Response::Error {
                    message: "persistent volumes require outer virtio-blk disk".into(),
                };
            };
            match disk.delete_volume(&name) {
                Ok(true) => {
                    println!("[hirsel-stored] deleted persistent volume `{name}`");
                    Response::Ok
                }
                Ok(false) => Response::Error {
                    message: format!("volume `{name}` not found"),
                },
                Err(e) => Response::Error { message: e },
            }
        }
    }
}
