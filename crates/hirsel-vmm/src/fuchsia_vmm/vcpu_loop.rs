use super::*;

pub(super) struct SharedDevices {
    pub(super) stdout: Vec<u8>,
    pub(super) uart: Uart16550,
    pub(super) legacy: PcLegacyIo,
    pub(super) virtio_net: Option<VirtioNetMmio>,
    pub(super) virtio_blk: Option<VirtioBlkMmio>,
    pub(super) virtio_con: Option<VirtioConsoleMmio>,
    pub(super) latched_mono: u64,
    pub(super) exit_code: Option<i32>,
    pub(super) loop_err: Option<String>,
}

pub(super) struct SharedVmState {
    pub(super) guest: zx_handle_t,
    pub(super) host_ram_base: usize,
    pub(super) ram_bytes_len: usize,
    pub(super) trap_all_io: bool,
    pub(super) max_exits: u64,
    pub(super) max_vcpus: u8,
    pub(super) managed_ctrl: Option<Arc<ManagedVmControl>>,
    pub(super) stop_all: AtomicBool,
    pub(super) io_exits: AtomicU64,
    pub(super) mmio_exits: AtomicU64,
    pub(super) total_exits: AtomicU64,
    pub(super) devs: Mutex<SharedDevices>,
    pub(super) local_vcpu_dups: Mutex<Vec<zx_handle_t>>,
    pub(super) ap_threads: Mutex<Vec<Option<thread::JoinHandle<()>>>>,
}

impl SharedVmState {
    pub(super) fn register_vcpu(&self, apic_id: usize, vcpu: zx_handle_t) {
        let mut dup = ZX_HANDLE_INVALID;
        if unsafe { zx_handle_duplicate(vcpu, ZX_RIGHT_SAME_RIGHTS, &mut dup) } == ZX_OK {
            if let Some(ctrl) = self.managed_ctrl.as_ref() {
                ctrl.set_vcpu_dup(apic_id, dup);
            } else {
                let mut dups = self.local_vcpu_dups.lock().unwrap();
                if dups.len() <= apic_id {
                    dups.resize(apic_id + 1, ZX_HANDLE_INVALID);
                }
                if dups[apic_id] != ZX_HANDLE_INVALID {
                    unsafe { zx_handle_close(dups[apic_id]) };
                }
                dups[apic_id] = dup;
            }
        }
    }

    fn interrupt_vcpu(&self, apic_id: usize, vector: u32) {
        if let Some(ctrl) = self.managed_ctrl.as_ref() {
            ctrl.interrupt_vcpu(apic_id, vector);
        } else {
            let h = self
                .local_vcpu_dups
                .lock()
                .unwrap()
                .get(apic_id)
                .copied()
                .unwrap_or(ZX_HANDLE_INVALID);
            if h != ZX_HANDLE_INVALID {
                let _ = unsafe { zx_vcpu_interrupt(h, vector) };
            }
        }
    }

    pub(super) fn signal_stop(&self) {
        self.stop_all.store(true, Ordering::Release);
        if let Some(ctrl) = self.managed_ctrl.as_ref() {
            ctrl.kick_all();
        } else {
            let dups = self.local_vcpu_dups.lock().unwrap();
            for &h in dups.iter() {
                if h != ZX_HANDLE_INVALID {
                    unsafe { zx_vcpu_kick(h) };
                }
            }
        }
    }

    fn deliver_pic_irqs(&self, devs: &mut SharedDevices, cur_vcpu: zx_handle_t, apic_id: usize) {
        if !self.trap_all_io {
            return;
        }
        let mut inject = |irq: u8| {
            if let Some(vec) = devs.legacy.pic_master.try_deliver(irq) {
                if apic_id == 0 {
                    let _ = unsafe { zx_vcpu_interrupt(cur_vcpu, vec) };
                } else {
                    self.interrupt_vcpu(0, vec);
                }
            }
        };
        if devs.uart.irq_pending() {
            inject(4);
        }
        if devs.virtio_net.as_ref().is_some_and(|v| v.irq_pending()) {
            inject(VIRTIO_NET_IRQ);
        }
        if devs.virtio_blk.as_ref().is_some_and(|v| v.irq_pending()) {
            inject(VIRTIO_BLK_IRQ);
        }
        if devs.virtio_con.as_ref().is_some_and(|v| v.irq_pending()) {
            inject(VIRTIO_CON_IRQ);
        }
    }
}

pub(super) fn run_vcpu_loop(vcpu: zx_handle_t, apic_id: usize, state: Arc<SharedVmState>) {
    let ram_slice = unsafe {
        core::slice::from_raw_parts_mut(state.host_ram_base as *mut u8, state.ram_bytes_len)
    };

    while !state.stop_all.load(Ordering::Acquire) {
        if state.total_exits.load(Ordering::Relaxed) >= state.max_exits {
            break;
        }

        // On BSP, drain incoming console stdin, Virtio-Net RX, and Virtio-Console RX before entering.
        if apic_id == 0 {
            if let Some(ctrl) = state.managed_ctrl.as_deref() {
                if ctrl.is_stop_requested() {
                    let mut devs = state.devs.lock().unwrap();
                    devs.exit_code.get_or_insert(0);
                    drop(devs);
                    state.signal_stop();
                    break;
                }
            }
            let mut devs = state.devs.lock().unwrap();
            if let Some(ctrl) = state.managed_ctrl.as_deref() {
                let _ = ctrl.drain_console_in(&mut devs.uart.rx_queue);
            }
            if let Some(vnet) = devs.virtio_net.as_mut() {
                let _ = vnet.process_rx(ram_slice);
            }
            if let Some(vcon) = devs.virtio_con.as_mut() {
                let _ = vcon.process_rx(ram_slice);
            }
            state.deliver_pic_irqs(&mut devs, vcpu, 0);
        }

        let mut pkt = zx_port_packet_t::default();
        let st = unsafe { zx_vcpu_enter(vcpu, &mut pkt) };
        if st == ZX_ERR_CANCELED {
            if state.stop_all.load(Ordering::Acquire)
                || state
                    .managed_ctrl
                    .as_deref()
                    .is_some_and(|c| c.is_stop_requested())
            {
                if apic_id == 0 {
                    let mut devs = state.devs.lock().unwrap();
                    devs.exit_code.get_or_insert(0);
                }
                state.signal_stop();
                break;
            }
            continue;
        }
        if st != ZX_OK {
            let mut devs = state.devs.lock().unwrap();
            if state.trap_all_io
                && st == ZX_ERR_BAD_STATE
                && (!devs.stdout.is_empty() || state.managed_ctrl.is_some())
            {
                devs.exit_code.get_or_insert(0);
                drop(devs);
                state.signal_stop();
                break;
            }
            let mut st_regs = zx_vcpu_state_t::default();
            let _ = unsafe {
                zx_vcpu_read_state(
                    vcpu,
                    ZX_VCPU_STATE,
                    ptr::from_mut(&mut st_regs).cast(),
                    size_of::<zx_vcpu_state_t>(),
                )
            };
            devs.loop_err.get_or_insert_with(|| {
                format!(
                    "vcpu[{apic_id}] zx_vcpu_enter exited with zx_status={st} (io_exits={}, mmio_exits={}, rsp={:#x}, rax={:#x}, rflags={:#x})",
                    state.io_exits.load(Ordering::Relaxed),
                    state.mmio_exits.load(Ordering::Relaxed),
                    st_regs.rsp,
                    st_regs.rax,
                    st_regs.rflags
                )
            });
            drop(devs);
            state.signal_stop();
            break;
        }

        state.total_exits.fetch_add(1, Ordering::Relaxed);

        match pkt.packet_type {
            ZX_PKT_TYPE_GUEST_VCPU => {
                let vp: zx_packet_guest_vcpu_t = read_packet(&pkt);
                match vp.r#type as u8 {
                    ZX_PKT_GUEST_VCPU_INTERRUPT => {
                        let mask = vp.word0;
                        let vec = (vp.word1 & 0xFF) as u32;
                        for cpu in 0..usize::from(state.max_vcpus) {
                            if (mask & (1u64 << cpu)) != 0 {
                                state.interrupt_vcpu(cpu, vec);
                            }
                        }
                    }
                    ZX_PKT_GUEST_VCPU_STARTUP => {
                        let target = vp.word0 as usize;
                        let entry = vp.word1 as usize;
                        if target >= 1 && target < usize::from(state.max_vcpus) {
                            let mut aps = state.ap_threads.lock().unwrap();
                            if aps.len() <= target {
                                aps.resize_with(target + 1, || None);
                            }
                            if aps[target].is_none() {
                                let ready = Arc::new(AtomicBool::new(false));
                                let ready_c = Arc::clone(&ready);
                                let state_c = Arc::clone(&state);
                                let jh = thread::spawn(move || {
                                    let mut ap_vcpu = ZX_HANDLE_INVALID;
                                    let res = unsafe {
                                        zx_vcpu_create(state_c.guest, 0, entry, &mut ap_vcpu)
                                    };
                                    if res != ZX_OK {
                                        println!(
                                            "[hirsel-vmm] AP[{target}] zx_vcpu_create(entry={entry:#x}) failed: {res}"
                                        );
                                        ready_c.store(true, Ordering::Release);
                                        return;
                                    }
                                    state_c.register_vcpu(target, ap_vcpu);
                                    ready_c.store(true, Ordering::Release);
                                    run_vcpu_loop(ap_vcpu, target, state_c);
                                    unsafe { zx_handle_close(ap_vcpu) };
                                });
                                aps[target] = Some(jh);
                                drop(aps);
                                // Wait briefly for deterministic VPID ordering & handle registration.
                                for _ in 0..200 {
                                    if ready.load(Ordering::Acquire) {
                                        break;
                                    }
                                    let next = unsafe { zx_clock_get_monotonic() }
                                        .saturating_add(100_000);
                                    unsafe { zx_nanosleep(next) };
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            ZX_PKT_TYPE_GUEST_IO => {
                let n_io = state.io_exits.fetch_add(1, Ordering::Relaxed) + 1;
                if let Some(ctrl) = state.managed_ctrl.as_deref() {
                    ctrl.io_exits.store(n_io, Ordering::Relaxed);
                }
                let io: zx_packet_guest_io_t = read_packet(&pkt);
                let is_in = io.input != 0;
                let mut reply: Option<zx_vcpu_io_t> = None;
                let mut should_stop = false;

                {
                    let mut devs = state.devs.lock().unwrap();
                    match io.port {
                        PORT_COM1_BASE..=0x03FF => {
                            let reg = io.port - PORT_COM1_BASE;
                            if is_in {
                                let b = devs.uart.read(reg);
                                reply = Some(zx_vcpu_io_t {
                                    access_size: io.access_size,
                                    _pad: [0; 3],
                                    data: [b, 0, 0, 0],
                                });
                            } else {
                                let d = &mut *devs;
                                d.uart.write(
                                    reg,
                                    io.data[0],
                                    &mut d.stdout,
                                    state.managed_ctrl.as_deref(),
                                );
                            }
                        }
                        0x0020 => {
                            if is_in {
                                reply = Some(zx_vcpu_io_t {
                                    access_size: 1,
                                    _pad: [0; 3],
                                    data: [devs.legacy.pic_master.read_cmd(), 0, 0, 0],
                                });
                            } else {
                                devs.legacy.pic_master.write_cmd(io.data[0]);
                            }
                        }
                        0x0021 => {
                            if is_in {
                                reply = Some(zx_vcpu_io_t {
                                    access_size: 1,
                                    _pad: [0; 3],
                                    data: [devs.legacy.pic_master.read_data(), 0, 0, 0],
                                });
                            } else {
                                devs.legacy.pic_master.write_data(io.data[0]);
                            }
                        }
                        0x00A0 => {
                            if is_in {
                                reply = Some(zx_vcpu_io_t {
                                    access_size: 1,
                                    _pad: [0; 3],
                                    data: [devs.legacy.pic_slave.read_cmd(), 0, 0, 0],
                                });
                            } else {
                                devs.legacy.pic_slave.write_cmd(io.data[0]);
                            }
                        }
                        0x00A1 => {
                            if is_in {
                                reply = Some(zx_vcpu_io_t {
                                    access_size: 1,
                                    _pad: [0; 3],
                                    data: [devs.legacy.pic_slave.read_data(), 0, 0, 0],
                                });
                            } else {
                                devs.legacy.pic_slave.write_data(io.data[0]);
                            }
                        }
                        0x0060 => {
                            if is_in {
                                let v = if devs.legacy.i8042_cmd == 0xAA { 0x55 } else { 0x00 };
                                reply = Some(zx_vcpu_io_t {
                                    access_size: 1,
                                    _pad: [0; 3],
                                    data: [v, 0, 0, 0],
                                });
                            }
                        }
                        0x0064 => {
                            if is_in {
                                reply = Some(zx_vcpu_io_t {
                                    access_size: 1,
                                    _pad: [0; 3],
                                    data: [0x01, 0, 0, 0],
                                });
                            } else {
                                devs.legacy.i8042_cmd = io.data[0];
                                if io.data[0] == 0xFE {
                                    devs.exit_code.get_or_insert(0);
                                    should_stop = true;
                                }
                            }
                        }
                        0x0061 => {
                            if is_in {
                                devs.legacy.port61 ^= 0x20;
                                reply = Some(zx_vcpu_io_t {
                                    access_size: 1,
                                    _pad: [0; 3],
                                    data: [devs.legacy.port61, 0, 0, 0],
                                });
                            } else {
                                devs.legacy.port61 =
                                    (devs.legacy.port61 & 0xF0) | (io.data[0] & 0x0F);
                            }
                        }
                        0x0070 => {
                            if !is_in {
                                devs.legacy.cmos_idx = io.data[0] & 0x7F;
                            } else {
                                reply = Some(zx_vcpu_io_t {
                                    access_size: 1,
                                    _pad: [0; 3],
                                    data: [devs.legacy.cmos_idx, 0, 0, 0],
                                });
                            }
                        }
                        0x0071 => {
                            if is_in {
                                reply = Some(zx_vcpu_io_t {
                                    access_size: 1,
                                    _pad: [0; 3],
                                    data: [devs.legacy.read_cmos(), 0, 0, 0],
                                });
                            }
                        }
                        0x0040..=0x0043 => {
                            if is_in {
                                devs.legacy.pit_tick =
                                    devs.legacy.pit_tick.wrapping_sub(0x101);
                                reply = Some(zx_vcpu_io_t {
                                    access_size: 1,
                                    _pad: [0; 3],
                                    data: [(devs.legacy.pit_tick & 0xFF) as u8, 0, 0, 0],
                                });
                            }
                        }
                        0x0600..=0x0607 => {
                            if is_in {
                                reply = Some(zx_vcpu_io_t {
                                    access_size: io.access_size,
                                    _pad: [0; 3],
                                    data: [0; 4],
                                });
                            }
                        }
                        0x0CF9 => {
                            if is_in {
                                reply = Some(zx_vcpu_io_t {
                                    access_size: io.access_size,
                                    _pad: [0; 3],
                                    data: [0; 4],
                                });
                            } else if (io.data[0] & 0x04) != 0 {
                                devs.exit_code.get_or_insert(0);
                                should_stop = true;
                            }
                        }
                        PORT_PV_EXIT => {
                            if !is_in {
                                let code = i32::from_le_bytes(io.data);
                                devs.exit_code.get_or_insert(code);
                                should_stop = true;
                            }
                        }
                        PORT_PV_MONO_LO => {
                            if is_in {
                                devs.latched_mono =
                                    unsafe { zx_clock_get_monotonic() } as u64;
                                reply = Some(zx_vcpu_io_t {
                                    access_size: 4,
                                    _pad: [0; 3],
                                    data: (devs.latched_mono as u32).to_le_bytes(),
                                });
                            }
                        }
                        PORT_PV_MONO_HI => {
                            if is_in {
                                reply = Some(zx_vcpu_io_t {
                                    access_size: 4,
                                    _pad: [0; 3],
                                    data: ((devs.latched_mono >> 32) as u32).to_le_bytes(),
                                });
                            }
                        }
                        PORT_PV_RNG => {
                            if is_in {
                                let mut rng = [0u8; 4];
                                unsafe { zx_cprng_draw(rng.as_mut_ptr(), rng.len()) };
                                reply = Some(zx_vcpu_io_t {
                                    access_size: 4,
                                    _pad: [0; 3],
                                    data: rng,
                                });
                            }
                        }
                        _ => {
                            if is_in {
                                reply = Some(zx_vcpu_io_t {
                                    access_size: io.access_size,
                                    _pad: [0; 3],
                                    data: [0xff; 4],
                                });
                            }
                        }
                    }
                    if !should_stop {
                        state.deliver_pic_irqs(&mut devs, vcpu, apic_id);
                    }
                }

                if should_stop {
                    state.signal_stop();
                    break;
                }
                if let Some(io_reply) = reply {
                    let st = unsafe {
                        zx_vcpu_write_state(
                            vcpu,
                            ZX_VCPU_IO,
                            ptr::from_ref(&io_reply).cast(),
                            size_of::<zx_vcpu_io_t>(),
                        )
                    };
                    if st != ZX_OK {
                        state.devs.lock().unwrap().loop_err.get_or_insert_with(|| {
                            format!("zx_vcpu_write_state(ZX_VCPU_IO): zx_status={st}")
                        });
                        state.signal_stop();
                        break;
                    }
                }
            }
            ZX_PKT_TYPE_GUEST_MEM => {
                let n_mmio = state.mmio_exits.fetch_add(1, Ordering::Relaxed) + 1;
                if let Some(ctrl) = state.managed_ctrl.as_deref() {
                    ctrl.mmio_exits.store(n_mmio, Ordering::Relaxed);
                }
                let mem: zx_packet_guest_mem_t = read_packet(&pkt);
                let is_virtio = (pkt.key == TRAP_KEY_VIRTIO_NET
                    && mem.addr >= GPA_VIRTIO_NET_MMIO
                    && mem.addr < GPA_VIRTIO_NET_MMIO + PAGE_SIZE as u64)
                    || (pkt.key == TRAP_KEY_VIRTIO_BLK
                        && mem.addr >= GPA_VIRTIO_BLK_MMIO
                        && mem.addr < GPA_VIRTIO_BLK_MMIO + PAGE_SIZE as u64)
                    || (pkt.key == TRAP_KEY_VIRTIO_CON_MMIO
                        && mem.addr >= GPA_VIRTIO_CON_MMIO
                        && mem.addr < GPA_VIRTIO_CON_MMIO + PAGE_SIZE as u64);

                if is_virtio {
                    let mut inst_buf = [0u8; 15];
                    let n =
                        fetch_guest_inst_bytes(ram_slice, mem.cr3, mem.rip, &mut inst_buf);
                    match decode_mmio_inst(&inst_buf[..n]) {
                        Ok(access) => {
                            let mut regs = zx_vcpu_state_t::default();
                            let _ = unsafe {
                                zx_vcpu_read_state(
                                    vcpu,
                                    ZX_VCPU_STATE,
                                    ptr::from_mut(&mut regs).cast(),
                                    size_of::<zx_vcpu_state_t>(),
                                )
                            };
                            let mut need_write_regs = false;
                            {
                                let mut devs = state.devs.lock().unwrap();
                                let val_opt: Option<u32> = match pkt.key {
                                    TRAP_KEY_VIRTIO_NET => {
                                        let off = mem.addr - GPA_VIRTIO_NET_MMIO;
                                        match (devs.virtio_net.as_mut(), access) {
                                            (Some(v), MmioAccess::Read { size, .. }) => {
                                                Some(v.read(off, size))
                                            }
                                            (Some(v), MmioAccess::WriteReg { reg, .. }) => {
                                                v.write(
                                                    off,
                                                    get_gpr(&regs, reg) as u32,
                                                    ram_slice,
                                                );
                                                None
                                            }
                                            (
                                                Some(v),
                                                MmioAccess::WriteImm { value, .. },
                                            ) => {
                                                v.write(off, value as u32, ram_slice);
                                                None
                                            }
                                            (None, MmioAccess::Read { .. }) => Some(0),
                                            (None, _) => None,
                                        }
                                    }
                                    TRAP_KEY_VIRTIO_BLK => {
                                        let off = mem.addr - GPA_VIRTIO_BLK_MMIO;
                                        let res = match (devs.virtio_blk.as_mut(), access) {
                                            (Some(v), MmioAccess::Read { size, .. }) => {
                                                Some(v.read(off, size))
                                            }
                                            (Some(v), MmioAccess::WriteReg { reg, .. }) => {
                                                v.write(
                                                    off,
                                                    get_gpr(&regs, reg) as u32,
                                                    ram_slice,
                                                );
                                                None
                                            }
                                            (
                                                Some(v),
                                                MmioAccess::WriteImm { value, .. },
                                            ) => {
                                                v.write(off, value as u32, ram_slice);
                                                None
                                            }
                                            (None, MmioAccess::Read { .. }) => Some(0),
                                            (None, _) => None,
                                        };
                                        if let (Some(ctrl), Some(v)) = (
                                            state.managed_ctrl.as_deref(),
                                            devs.virtio_blk.as_ref(),
                                        ) {
                                            ctrl.blk_reads.store(
                                                v.reads.load(Ordering::Relaxed),
                                                Ordering::Relaxed,
                                            );
                                            ctrl.blk_writes.store(
                                                v.writes.load(Ordering::Relaxed),
                                                Ordering::Relaxed,
                                            );
                                        }
                                        res
                                    }
                                    TRAP_KEY_VIRTIO_CON_MMIO => {
                                        let off = mem.addr - GPA_VIRTIO_CON_MMIO;
                                        match (devs.virtio_con.as_mut(), access) {
                                            (Some(v), MmioAccess::Read { size, .. }) => {
                                                Some(v.read(off, size))
                                            }
                                            (Some(v), MmioAccess::WriteReg { reg, .. }) => {
                                                v.write(
                                                    off,
                                                    get_gpr(&regs, reg) as u32,
                                                    ram_slice,
                                                );
                                                None
                                            }
                                            (
                                                Some(v),
                                                MmioAccess::WriteImm { value, .. },
                                            ) => {
                                                v.write(off, value as u32, ram_slice);
                                                None
                                            }
                                            (None, MmioAccess::Read { .. }) => Some(0),
                                            (None, _) => None,
                                        }
                                    }
                                    _ => None,
                                };
                                if let (
                                    Some(val),
                                    MmioAccess::Read {
                                        reg,
                                        size,
                                        zero_extend,
                                    },
                                ) = (val_opt, access)
                                {
                                    set_gpr(&mut regs, reg, size, zero_extend, u64::from(val));
                                    need_write_regs = true;
                                }
                                state.deliver_pic_irqs(&mut devs, vcpu, apic_id);
                            }
                            if need_write_regs {
                                let _ = unsafe {
                                    zx_vcpu_write_state(
                                        vcpu,
                                        ZX_VCPU_STATE,
                                        ptr::from_ref(&regs).cast(),
                                        size_of::<zx_vcpu_state_t>(),
                                    )
                                };
                            }
                        }
                        Err(e) => {
                            state.devs.lock().unwrap().loop_err.get_or_insert_with(|| {
                                format!(
                                    "virtio MMIO decode error at addr={:#x} rip={:#x} bytes={:02x?}: {e}",
                                    mem.addr,
                                    mem.rip,
                                    &inst_buf[..n.min(8)]
                                )
                            });
                            state.signal_stop();
                            break;
                        }
                    }
                    continue;
                }

                let in_hb = pkt.key == TRAP_KEY_MMIO_HEARTBEAT
                    && mem.addr >= GPA_MMIO_HEARTBEAT
                    && mem.addr < GPA_MMIO_HEARTBEAT + PAGE_SIZE as u64;
                let in_con = pkt.key == TRAP_KEY_VIRTIO_CON
                    && mem.addr >= GPA_VIRTIO_CON
                    && mem.addr < GPA_VIRTIO_CON + PAGE_SIZE as u64;
                if !in_hb && !in_con {
                    state.devs.lock().unwrap().loop_err.get_or_insert_with(|| {
                        format!(
                            "unexpected GUEST_MEM trap addr={:#x} rip={:#x}",
                            mem.addr, mem.rip
                        )
                    });
                    state.signal_stop();
                    break;
                }
            }
            other => {
                state.devs.lock().unwrap().loop_err.get_or_insert_with(|| {
                    format!("unhandled guest packet type={other}")
                });
                state.signal_stop();
                break;
            }
        }
    }
}

