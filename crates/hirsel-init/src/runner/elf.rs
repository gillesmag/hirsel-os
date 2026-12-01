use super::*;

pub(super) fn parse_bootfs_directory(vmo: zx_handle_t) -> Result<HashMap<String, (u32, u32)>, String> {
    let mut hdr = [0u8; 16];
    check(
        unsafe { zx_vmo_read(vmo, hdr.as_mut_ptr(), 0, hdr.len()) },
        "zx_vmo_read(bootfs header)",
    )?;
    let magic = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
    let dirsize = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
    if magic != ZBI_BOOTFS_MAGIC {
        return Err(format!("bad BOOTFS magic {magic:#x}"));
    }
    let mut dir = vec![0u8; dirsize];
    check(
        unsafe { zx_vmo_read(vmo, dir.as_mut_ptr(), 16, dirsize) },
        "zx_vmo_read(bootfs dir)",
    )?;
    let mut map = HashMap::new();
    let mut pos = 0usize;
    while pos + 12 <= dir.len() {
        let name_len = u32::from_le_bytes(dir[pos..pos + 4].try_into().unwrap()) as usize;
        let data_len = u32::from_le_bytes(dir[pos + 4..pos + 8].try_into().unwrap());
        let data_off = u32::from_le_bytes(dir[pos + 8..pos + 12].try_into().unwrap());
        if name_len == 0 || pos + 12 + name_len > dir.len() {
            break;
        }
        let raw_name = &dir[pos + 12..pos + 12 + name_len];
        let trimmed = raw_name.strip_suffix(&[0]).unwrap_or(raw_name);
        if let Ok(s) = std::str::from_utf8(trimmed) {
            map.insert(s.to_owned(), (data_off, data_len));
        }
        pos += (12 + name_len + 3) & !3;
    }
    Ok(map)
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Elf64Ehdr {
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
pub(super) struct Elf64Phdr {
    p_type: u32,
    p_flags: u32,
    p_offset: u64,
    p_vaddr: u64,
    p_paddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_align: u64,
}

pub(super) fn read_elf_headers(vmo: zx_handle_t) -> Result<(Elf64Ehdr, Vec<Elf64Phdr>), String> {
    let mut ehdr_bytes = [0u8; size_of::<Elf64Ehdr>()];
    check(
        unsafe { zx_vmo_read(vmo, ehdr_bytes.as_mut_ptr(), 0, ehdr_bytes.len()) },
        "zx_vmo_read(ehdr)",
    )?;
    if &ehdr_bytes[0..4] != b"\x7fELF" {
        return Err("not an ELF binary".into());
    }
    let ehdr: Elf64Ehdr = unsafe { ptr::read_unaligned(ehdr_bytes.as_ptr().cast()) };
    let ph_size = (ehdr.e_phnum as usize) * size_of::<Elf64Phdr>();
    let mut ph_bytes = vec![0u8; ph_size];
    check(
        unsafe { zx_vmo_read(vmo, ph_bytes.as_mut_ptr(), ehdr.e_phoff, ph_size) },
        "zx_vmo_read(phdrs)",
    )?;
    let mut phdrs = Vec::with_capacity(ehdr.e_phnum as usize);
    for chunk in ph_bytes.chunks_exact(size_of::<Elf64Phdr>()) {
        phdrs.push(unsafe { ptr::read_unaligned(chunk.as_ptr().cast()) });
    }
    Ok((ehdr, phdrs))
}

pub(super) fn read_elf_interp(vmo: zx_handle_t) -> Result<Option<String>, String> {
    let (_, phdrs) = read_elf_headers(vmo)?;
    for ph in phdrs {
        if ph.p_type == PT_INTERP {
            let mut buf = vec![0u8; ph.p_filesz as usize];
            check(
                unsafe { zx_vmo_read(vmo, buf.as_mut_ptr(), ph.p_offset, buf.len()) },
                "zx_vmo_read(PT_INTERP)",
            )?;
            let trimmed = buf.strip_suffix(&[0]).unwrap_or(&buf);
            return Ok(Some(String::from_utf8_lossy(trimmed).into_owned()));
        }
    }
    Ok(None)
}

pub(super) struct LoadedElf {
    pub(super) vmar: zx_handle_t,
    pub(super) base: usize,
    pub(super) entry: usize,
}

pub(super) fn page_down(x: usize) -> usize {
    x & !(PAGE_SIZE - 1)
}

pub(super) fn page_up(x: usize) -> usize {
    (x + PAGE_SIZE - 1) & !(PAGE_SIZE - 1)
}

pub(super) fn load_elf(vmo: zx_handle_t, root_vmar: zx_handle_t) -> Result<LoadedElf, String> {
    let (ehdr, phdrs) = read_elf_headers(vmo)?;
    let mut min_vaddr = usize::MAX;
    let mut max_vaddr = 0usize;
    for ph in &phdrs {
        if ph.p_type == PT_LOAD && ph.p_memsz > 0 {
            let lo = page_down(ph.p_vaddr as usize);
            let hi = page_up((ph.p_vaddr + ph.p_memsz) as usize);
            min_vaddr = min_vaddr.min(lo);
            max_vaddr = max_vaddr.max(hi);
        }
    }
    if min_vaddr >= max_vaddr {
        return Err("ELF has no PT_LOAD segments".into());
    }
    let span = max_vaddr - min_vaddr;
    let mut sub_vmar = ZX_HANDLE_INVALID;
    let mut base = 0usize;
    check(
        unsafe {
            zx_vmar_allocate(
                root_vmar,
                ZX_VM_CAN_MAP_READ
                    | ZX_VM_CAN_MAP_WRITE
                    | ZX_VM_CAN_MAP_EXECUTE
                    | ZX_VM_CAN_MAP_SPECIFIC,
                0,
                span,
                &mut sub_vmar,
                &mut base,
            )
        },
        "zx_vmar_allocate(elf)",
    )?;

    let mut vmo_size = 0u64;
    let _ = unsafe { zx_vmo_get_size(vmo, &mut vmo_size) };

    for ph in &phdrs {
        if ph.p_type != PT_LOAD || ph.p_memsz == 0 {
            continue;
        }
        let seg_vaddr = ph.p_vaddr as usize;
        let seg_start = page_down(seg_vaddr);
        let page_off = seg_vaddr - seg_start;
        let vmar_off = seg_start - min_vaddr;
        let file_off = page_down(ph.p_offset as usize) as u64;
        let filesz_total = page_off + (ph.p_filesz as usize);
        let memsz_total = page_up(page_off + (ph.p_memsz as usize));
        let map_filesz = page_up(filesz_total);

        let mut perms: zx_vm_option_t = ZX_VM_SPECIFIC;
        if (ph.p_flags & PF_R) != 0 {
            perms |= ZX_VM_PERM_READ;
        }
        if (ph.p_flags & PF_W) != 0 {
            perms |= ZX_VM_PERM_WRITE;
        }
        if (ph.p_flags & PF_X) != 0 {
            perms |= ZX_VM_PERM_EXECUTE;
        }

        if (ph.p_flags & PF_W) != 0 {
            // Writable segment: copy-on-write child VMO (size = memsz_total so BSS is auto-zeroed).
            let mut seg_vmo = ZX_HANDLE_INVALID;
            check(
                unsafe {
                    zx_vmo_create_child(
                        vmo,
                        ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE,
                        file_off,
                        memsz_total as u64,
                        &mut seg_vmo,
                    )
                },
                "zx_vmo_create_child(rw segment)",
            )?;
            // Zero any trailing file bytes past `filesz_total` in the last file-backed page.
            if filesz_total < map_filesz {
                let zero_len = map_filesz - filesz_total;
                let zeros = vec![0u8; zero_len];
                check(
                    unsafe {
                        zx_vmo_write(seg_vmo, zeros.as_ptr(), filesz_total as u64, zero_len)
                    },
                    "zx_vmo_write(bss tail)",
                )?;
            }
            // Zero any pages beyond `map_filesz` if parent VMO had bytes there.
            if map_filesz < memsz_total && (file_off + map_filesz as u64) < vmo_size {
                let extra = memsz_total - map_filesz;
                let zeros = vec![0u8; extra];
                check(
                    unsafe { zx_vmo_write(seg_vmo, zeros.as_ptr(), map_filesz as u64, extra) },
                    "zx_vmo_write(bss pages)",
                )?;
            }
            let mut mapped = 0usize;
            check(
                unsafe {
                    zx_vmar_map(sub_vmar, perms, vmar_off, seg_vmo, 0, memsz_total, &mut mapped)
                },
                "zx_vmar_map(rw segment)",
            )?;
            unsafe { zx_handle_close(seg_vmo) };
        } else {
            // Read-only / executable segment: map directly from executable VMO.
            let mut mapped = 0usize;
            check(
                unsafe {
                    zx_vmar_map(
                        sub_vmar,
                        perms,
                        vmar_off,
                        vmo,
                        file_off,
                        map_filesz,
                        &mut mapped,
                    )
                },
                "zx_vmar_map(rx segment)",
            )?;
        }
    }

    Ok(LoadedElf {
        vmar: sub_vmar,
        base,
        entry: base + (ehdr.e_entry as usize - min_vaddr),
    })
}

pub(super) fn write_processargs(
    channel: zx_handle_t,
    args: &[&str],
    env: &[&str],
    handles: &[(u32, zx_handle_t)],
) -> Result<(), String> {
    let mut buf = Vec::new();
    buf.resize(size_of::<zx_proc_args_t>(), 0);

    let handle_info_off = buf.len() as u32;
    let mut raw_handles = Vec::with_capacity(handles.len());
    for &(info, h) in handles {
        buf.extend_from_slice(&info.to_le_bytes());
        raw_handles.push(h);
    }

    let args_off = buf.len() as u32;
    for a in args {
        buf.extend_from_slice(a.as_bytes());
        buf.push(0);
    }
    let environ_off = buf.len() as u32;
    for e in env {
        buf.extend_from_slice(e.as_bytes());
        buf.push(0);
    }

    let hdr = zx_proc_args_t {
        protocol: ZX_PROCARGS_PROTOCOL,
        version: ZX_PROCARGS_VERSION,
        handle_info_off,
        args_off,
        args_num: args.len() as u32,
        environ_off,
        environ_num: env.len() as u32,
        names_off: 0,
        names_num: 0,
    };
    let hdr_bytes = unsafe {
        core::slice::from_raw_parts(ptr::from_ref(&hdr).cast::<u8>(), size_of::<zx_proc_args_t>())
    };
    buf[..hdr_bytes.len()].copy_from_slice(hdr_bytes);

    check(
        unsafe {
            zx_channel_write(
                channel,
                0,
                buf.as_ptr(),
                buf.len() as u32,
                raw_handles.as_ptr(),
                raw_handles.len() as u32,
            )
        },
        "zx_channel_write(processargs)",
    )
}

pub(super) fn serve_ldsvc(
    server: zx_handle_t,
    bootfs_vmo: zx_handle_t,
    vmex: zx_handle_t,
    index: &HashMap<String, (u32, u32)>,
    files: &HashMap<u32, zx_handle_t>,
) {
    let mut buf = [0u8; 4096];
    let mut handles = [0u32; 8];
    loop {
        let mut obs: zx_signals_t = 0;
        let st = unsafe {
            zx_object_wait_one(
                server,
                ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                ZX_TIME_INFINITE,
                &mut obs,
            )
        };
        if st != ZX_OK || (obs & ZX_CHANNEL_READABLE) == 0 {
            break;
        }
        let mut nbytes = 0u32;
        let mut nhandles = 0u32;
        let rd = unsafe {
            zx_channel_read(
                server,
                0,
                buf.as_mut_ptr(),
                handles.as_mut_ptr(),
                buf.len() as u32,
                handles.len() as u32,
                &mut nbytes,
                &mut nhandles,
            )
        };
        if rd != ZX_OK || nbytes < 16 {
            break;
        }
        for &h in &handles[..nhandles as usize] {
            unsafe { zx_handle_close(h) };
        }

        let txid = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let ordinal = u64::from_le_bytes(buf[8..16].try_into().unwrap());

        match ordinal {
            ORD_LDSVC_DONE => break,
            ORD_LDSVC_LOAD_OBJECT => {
                // FIDL string payload: size u64 at [16..24], presence u64 at [24..32], bytes at [32..32+len].
                let name = if nbytes >= 32 {
                    let len = u64::from_le_bytes(buf[16..24].try_into().unwrap()) as usize;
                    let end = (32 + len).min(nbytes as usize);
                    String::from_utf8_lossy(&buf[32..end]).into_owned()
                } else {
                    String::new()
                };
                let key = format!("lib/{name}");
                let vmo_res = index.get(&key).and_then(|&(off, len)| {
                    if let Some(&h) = files.get(&off) {
                        dup(h).ok()
                    } else {
                        let mut child = ZX_HANDLE_INVALID;
                        let st1 = unsafe {
                            zx_vmo_create_child(
                                bootfs_vmo,
                                ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE | ZX_VMO_CHILD_NO_WRITE,
                                off as u64,
                                len as u64,
                                &mut child,
                            )
                        };
                        if st1 != ZX_OK {
                            return None;
                        }
                        let mut exec = ZX_HANDLE_INVALID;
                        let st2 =
                            unsafe { zx_vmo_replace_as_executable(child, vmex, &mut exec) };
                        if st2 == ZX_OK { Some(exec) } else { None }
                    }
                });

                let mut resp = [0u8; 24];
                resp[0..4].copy_from_slice(&txid.to_le_bytes());
                resp[4] = 0x02; // FIDL wire format v2 flag
                resp[7] = 0x01; // FIDL magic number
                resp[8..16].copy_from_slice(&ordinal.to_le_bytes());
                if let Some(vmo) = vmo_res {
                    resp[16..20].copy_from_slice(&ZX_OK.to_le_bytes());
                    resp[20..24].copy_from_slice(&u32::MAX.to_le_bytes()); // handle present
                    let out_h = [vmo];
                    let _ = unsafe {
                        zx_channel_write(
                            server,
                            0,
                            resp.as_ptr(),
                            resp.len() as u32,
                            out_h.as_ptr(),
                            1,
                        )
                    };
                } else {
                    resp[16..20].copy_from_slice(&ZX_ERR_NOT_FOUND.to_le_bytes());
                    resp[20..24].copy_from_slice(&0u32.to_le_bytes()); // handle absent
                    let _ = unsafe {
                        zx_channel_write(
                            server,
                            0,
                            resp.as_ptr(),
                            resp.len() as u32,
                            ptr::null(),
                            0,
                        )
                    };
                }
            }
            ORD_LDSVC_CONFIG | ORD_LDSVC_CLONE => {
                let rv = if ordinal == ORD_LDSVC_CONFIG {
                    ZX_OK
                } else {
                    ZX_ERR_NOT_SUPPORTED
                };
                let mut resp = [0u8; 24];
                resp[0..4].copy_from_slice(&txid.to_le_bytes());
                resp[4] = 0x02;
                resp[7] = 0x01;
                resp[8..16].copy_from_slice(&ordinal.to_le_bytes());
                resp[16..20].copy_from_slice(&rv.to_le_bytes());
                let _ = unsafe {
                    zx_channel_write(server, 0, resp.as_ptr(), resp.len() as u32, ptr::null(), 0)
                };
            }
            _ => break,
        }
    }
}
