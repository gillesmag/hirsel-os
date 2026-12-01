use super::*;

fn smol_now() -> SmolInstant {
    let us = (unsafe { zx_clock_get_monotonic() } / 1000) as i64;
    SmolInstant::from_micros(us)
}

struct RawFrame {
    header_aad: [u8; 12],
    msg_type: u8,
    flags: u16,
    payload: Vec<u8>,
}

/// Attempts to parse one complete `HRSL` frame from the front of `buf`.
fn try_pop_frame(buf: &mut Vec<u8>) -> Option<Result<RawFrame, String>> {
    if let Some(pos) = buf.windows(4).position(|w| w == FRAME_MAGIC) {
        if pos > 0 {
            buf.drain(0..pos);
        }
    } else {
        if buf.len() > 3 {
            let keep = buf.len() - 3;
            buf.drain(0..keep);
        }
        return None;
    }

    if buf.len() < FRAME_HEADER_LEN {
        return None;
    }
    let version = buf[4];
    let msg_type = buf[5];
    let flags = u16::from_le_bytes(buf[6..8].try_into().unwrap());
    let payload_len = u32::from_le_bytes(buf[8..12].try_into().unwrap()) as usize;
    if version != PROTO_VERSION || payload_len > MAX_FRAME_PAYLOAD {
        buf.drain(0..4);
        return Some(Err(format!(
            "invalid frame header (version={version}, len={payload_len})"
        )));
    }
    let total = FRAME_HEADER_LEN + payload_len;
    if buf.len() < total {
        return None;
    }

    let expected_crc = u32::from_le_bytes(buf[12..16].try_into().unwrap());
    let actual_crc = crc32(&[&buf[0..12], &buf[FRAME_HEADER_LEN..total]]);
    let header_aad: [u8; 12] = buf[0..12].try_into().unwrap();
    let payload = buf[FRAME_HEADER_LEN..total].to_vec();
    buf.drain(0..total);
    if actual_crc != expected_crc {
        return Some(Err(format!(
            "CRC32 mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
        )));
    }
    Some(Ok(RawFrame {
        header_aad,
        msg_type,
        flags,
        payload,
    }))
}

pub(super) fn serve_tcp_control_plane(
    ctx: Arc<BootContext>,
    state: Arc<Mutex<NodeState>>,
    net: VirtioNet,
) {
    let mut nat_net = NatVirtioNet::new(net);
    let outer_mac = nat_net.mac();
    let hw_addr = HardwareAddress::Ethernet(EthernetAddress(outer_mac));
    let mut cfg = IfaceConfig::new(hw_addr);
    let mut seed_bytes = [0u8; 8];
    unsafe { zx_cprng_draw(seed_bytes.as_mut_ptr(), seed_bytes.len()) };
    cfg.random_seed = u64::from_le_bytes(seed_bytes);

    let mut iface = Interface::new(cfg, &mut nat_net, smol_now());
    let mut nat = NatEngine::new([10, 0, 2, 15], outer_mac, [0x02, 0x48, 0x52, 0x53, 0x00, 0x01]);

    struct ConnSlot {
        handle: smoltcp::iface::SocketHandle,
        rx_accum: Vec<u8>,
        tx_queue: Vec<u8>,
        tx_offset: usize,
        session: SessionState,
    }

    const TCP_POOL_SIZE: usize = 4;
    let mut sockets = SocketSet::new(vec![]);
    let dhcp_handle = sockets.add(dhcpv4::Socket::new());
    let mut conns = Vec::with_capacity(TCP_POOL_SIZE);
    for _ in 0..TCP_POOL_SIZE {
        let rx_buf = tcp::SocketBuffer::new(vec![0u8; 128 * 1024]);
        let tx_buf = tcp::SocketBuffer::new(vec![0u8; 128 * 1024]);
        let mut sock = tcp::Socket::new(rx_buf, tx_buf);
        sock.set_nagle_enabled(false);
        sock.set_ack_delay(None);
        let _ = sock.listen(API_TCP_PORT);
        let handle = sockets.add(sock);
        conns.push(ConnSlot {
            handle,
            rx_accum: Vec::with_capacity(64 * 1024),
            tx_queue: Vec::new(),
            tx_offset: 0,
            session: SessionState::new(),
        });
    }

    let dhcp_fallback_deadline = unsafe { zx_clock_get_monotonic() }.saturating_add(1_500_000_000);
    let mut ip_configured = false;

    println!(
        "[hirsel-netd] DHCPv4 client started; Control Plane TCP API on :{API_TCP_PORT} ({TCP_POOL_SIZE} slots, X25519 PFS + ChaCha20-Poly1305)"
    );

    let mut scratch = [0u8; 16 * 1024];
    let mut vm_gateways: HashMap<String, ActiveVmGateway> = HashMap::new();
    let mut outbound_nat_frames: Vec<Vec<u8>> = Vec::with_capacity(32);

    loop {
        let now = smol_now();

        // Sync active managed VM virtual Ethernet gateways + L4 TCP port-forwarders.
        let active_atts = {
            let st = state.lock().unwrap();
            st.vm_manager.active_net_attachments()
        };
        let active_ids: std::collections::HashSet<&str> =
            active_atts.iter().map(|a| a.vm_id.as_str()).collect();
        let stale_ids: Vec<String> = vm_gateways
            .keys()
            .filter(|id| !active_ids.contains(id.as_str()))
            .cloned()
            .collect();
        for id in stale_ids {
            if let Some(gw) = vm_gateways.remove(&id) {
                gw.teardown(&mut sockets);
                nat.remove_vm(&id);
            }
        }
        for att in &active_atts {
            if !vm_gateways.contains_key(&att.vm_id) {
                let gw = ActiveVmGateway::new(att, &mut sockets, now);
                vm_gateways.insert(att.vm_id.clone(), gw);
            }
        }

        // Pump physical/PCI virtio-net RX: deliver NAT replies to VMs & queue local frames.
        let mut active = nat_net.pump_rx(&mut nat, &vm_gateways);

        let poll_res = iface.poll(now, &mut nat_net, &mut sockets);
        if !matches!(poll_res, smoltcp::iface::PollResult::None) {
            active = true;
        }

        // Process DHCPv4 lease events (dynamically configures IPv4, default route, DNS, and NAT).
        if let Some(ev) = sockets.get_mut::<dhcpv4::Socket>(dhcp_handle).poll() {
            active = true;
            match ev {
                dhcpv4::Event::Configured(config) => {
                    let ip_octets = config.address.address().octets();
                    let gw_octets = config
                        .router
                        .map(|r| r.octets())
                        .unwrap_or([ip_octets[0], ip_octets[1], ip_octets[2], 1]);
                    let dns_octets = config
                        .dns_servers
                        .first()
                        .map(|d| d.octets())
                        .unwrap_or([ip_octets[0], ip_octets[1], ip_octets[2], 3]);

                    iface.update_ip_addrs(|addrs| {
                        addrs.clear();
                        let _ = addrs.push(IpCidr::Ipv4(config.address));
                    });
                    if let Some(router) = config.router {
                        let _ = iface.routes_mut().add_default_ipv4_route(router);
                    }
                    nat.set_outer_network(ip_octets, gw_octets);
                    {
                        let mut st = state.lock().unwrap();
                        st.dhcp_active = true;
                        st.ipv4 = ip_octets;
                        st.gateway_ip = gw_octets;
                        st.dns_ip = dns_octets;
                    }
                    ip_configured = true;
                    println!(
                        "[hirsel-netd] DHCPv4 lease acquired: {}/{}, gw={}.{}.{}.{}, dns={}.{}.{}.{}",
                        config.address.address(),
                        config.address.prefix_len(),
                        gw_octets[0], gw_octets[1], gw_octets[2], gw_octets[3],
                        dns_octets[0], dns_octets[1], dns_octets[2], dns_octets[3],
                    );
                }
                dhcpv4::Event::Deconfigured => {
                    state.lock().unwrap().dhcp_active = false;
                    iface.update_ip_addrs(|addrs| addrs.clear());
                    iface.routes_mut().remove_default_ipv4_route();
                }
            }
        } else if !ip_configured && unsafe { zx_clock_get_monotonic() } >= dhcp_fallback_deadline {
            // Static fallback if no DHCP server answered on the link.
            iface.update_ip_addrs(|addrs| {
                addrs.clear();
                let _ = addrs.push(IpCidr::Ipv4(Ipv4Cidr::new(Ipv4Address::new(10, 0, 2, 15), 24)));
            });
            let _ = iface
                .routes_mut()
                .add_default_ipv4_route(Ipv4Address::new(10, 0, 2, 2));
            ip_configured = true;
            println!("[hirsel-netd] DHCPv4 timeout; falling back to static 10.0.2.15/24 gw=10.0.2.2");
        }

        outbound_nat_frames.clear();
        for gw in vm_gateways.values_mut() {
            if gw.poll(&mut sockets, &mut nat, &mut outbound_nat_frames, now) {
                active = true;
            }
        }
        for frame in outbound_nat_frames.drain(..) {
            if nat_net.send_raw(&frame) {
                active = true;
            }
        }

        for slot in &mut conns {
            let socket = sockets.get_mut::<tcp::Socket>(slot.handle);
            if !socket.is_open() {
                slot.rx_accum.clear();
                slot.tx_queue.clear();
                slot.tx_offset = 0;
                slot.session.reset();
                let _ = socket.listen(API_TCP_PORT);
                continue;
            }

            while socket.can_recv() {
                match socket.recv_slice(&mut scratch) {
                    Ok(n) if n > 0 => {
                        slot.rx_accum.extend_from_slice(&scratch[..n]);
                        active = true;
                    }
                    _ => break,
                }
            }

            while let Some(frame_res) = try_pop_frame(&mut slot.rx_accum) {
                active = true;
                let (resp, force_plain) = match frame_res {
                    Ok(raw) => {
                        let plaintext = if (raw.flags & FLAG_ENCRYPTED) != 0 {
                            match slot.session.cipher_mut() {
                                Some(c) => match c.open(&raw.header_aad, &raw.payload) {
                                    Ok(pt) => Ok(pt),
                                    Err(e) => Err(format!("AEAD auth error: {e}")),
                                },
                                None => Err("encrypted frame received before auth handshake".into()),
                            }
                        } else {
                            Ok(raw.payload)
                        };
                        match plaintext {
                            Ok(body) => dispatch_session_frame(
                                &ctx,
                                &state,
                                &mut slot.session,
                                raw.msg_type,
                                raw.flags,
                                &body,
                            ),
                            Err(e) => (Response::Error { message: e }, true),
                        }
                    }
                    Err(e) => (Response::Error { message: e }, true),
                };
                if let Ok(wire) = encode_session_response(&mut slot.session, &resp, force_plain) {
                    slot.tx_queue.extend_from_slice(&wire);
                }
            }

            if slot.tx_offset < slot.tx_queue.len() && socket.can_send() {
                if let Ok(sent) = socket.send_slice(&slot.tx_queue[slot.tx_offset..]) {
                    if sent > 0 {
                        slot.tx_offset += sent;
                        active = true;
                    }
                }
                if slot.tx_offset == slot.tx_queue.len() {
                    slot.tx_queue.clear();
                    slot.tx_offset = 0;
                }
            }

            if !socket.may_recv() && socket.may_send() && slot.tx_offset == slot.tx_queue.len() {
                socket.close();
                active = true;
            }
        }

        let _ = iface.poll(smol_now(), &mut nat_net, &mut sockets);

        if !active {
            let next = unsafe { zx_clock_get_monotonic() }.saturating_add(250_000);
            unsafe { zx_nanosleep(next) };
        }
    }
}

/// Enforces mutual authentication + AEAD encryption before dispatching RPCs.
/// Returns `(Response, force_plaintext_reply)`.
pub(super) fn dispatch_session_frame(
    ctx: &Arc<BootContext>,
    state: &Mutex<NodeState>,
    session: &mut SessionState,
    msg_type: u8,
    flags: u16,
    body: &[u8],
) -> (Response, bool) {
    let req = match Request::decode_body(msg_type, body) {
        Ok(r) => r,
        Err(e) => return (Response::Error { message: e }, false),
    };

    // Always allow starting a fresh X25519 PFS mutual-auth handshake (supports serial reconnects).
    match req {
        Request::AuthHello {
            client_nonce,
            client_pubkey,
        } => {
            let key = state.lock().unwrap().auth_key;
            let mut server_nonce = [0u8; 32];
            let mut server_secret = [0u8; 32];
            unsafe {
                zx_cprng_draw(server_nonce.as_mut_ptr(), server_nonce.len());
                zx_cprng_draw(server_secret.as_mut_ptr(), server_secret.len());
            }
            let server_pubkey = x25519_public_key(&server_secret);
            let ecdh_shared = x25519(&server_secret, &client_pubkey);
            let server_mac = server_auth_mac_pfs(
                &key,
                &client_nonce,
                &client_pubkey,
                &server_nonce,
                &server_pubkey,
            );
            session.pending = None;
            session.pending_upgrade = None;
            session.auth = AuthState::ChallengeSent {
                client_nonce,
                client_pubkey,
                server_nonce,
                server_pubkey,
                ecdh_shared,
            };
            return (
                Response::AuthChallenge {
                    server_nonce,
                    server_pubkey,
                    server_mac,
                },
                true,
            );
        }
        Request::AuthVerify { client_mac } => {
            let (client_nonce, client_pubkey, server_nonce, server_pubkey, ecdh_shared) =
                match session.auth {
                    AuthState::ChallengeSent {
                        client_nonce,
                        client_pubkey,
                        server_nonce,
                        server_pubkey,
                        ecdh_shared,
                    } => (
                        client_nonce,
                        client_pubkey,
                        server_nonce,
                        server_pubkey,
                        ecdh_shared,
                    ),
                    _ => {
                        session.reset();
                        return (
                            Response::Error {
                                message: "AuthVerify without preceding AuthHello".into(),
                            },
                            true,
                        );
                    }
                };
            let key = state.lock().unwrap().auth_key;
            let expected = client_auth_mac_pfs(
                &key,
                &ecdh_shared,
                &client_nonce,
                &client_pubkey,
                &server_nonce,
                &server_pubkey,
            );
            if !ct_eq(&expected, &client_mac) {
                session.reset();
                println!("[hirsel-api] REJECTED unauthenticated client (invalid X25519 PFS MAC)");
                return (
                    Response::Error {
                        message: "authentication failed: invalid cluster key".into(),
                    },
                    true,
                );
            }
            let cipher =
                SessionCipher::new_server_pfs(&key, &ecdh_shared, &client_nonce, &server_nonce);
            session.auth = AuthState::Authenticated(cipher);
            // AuthOk is sent plaintext; all subsequent frames use PFS AEAD encryption.
            return (Response::AuthOk, true);
        }
        _ => {}
    }

    // All operational RPCs require an authenticated AEAD session.
    if !matches!(session.auth, AuthState::Authenticated(_)) {
        return (
            Response::Error {
                message: "authentication required: send AuthHello first".into(),
            },
            true,
        );
    }
    if (flags & FLAG_ENCRYPTED) == 0 {
        return (
            Response::Error {
                message: "plaintext operational frame rejected: ChaCha20-Poly1305 AEAD required"
                    .into(),
            },
            false,
        );
    }

    let resp = handle_request(ctx, state, session, req);
    (resp, false)
}

