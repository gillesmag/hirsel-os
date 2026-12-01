use super::*;

/// `smoltcp::phy::Device` implementation bridged directly to a guest's `VirtioNetChannel`
/// for local gateway traffic (ARP, gateway ICMP, and inbound TCP port-forwards).
pub struct VmNetDevice {
    channel: Arc<VirtioNetChannel>,
    local_rx: VecDeque<Vec<u8>>,
}

pub struct VmNetRxToken(Vec<u8>);

impl phy::RxToken for VmNetRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

pub struct VmNetTxToken {
    channel: Arc<VirtioNetChannel>,
}

impl phy::TxToken for VmNetTxToken {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let r = f(&mut buf);
        self.channel.host_push_tx(buf);
        r
    }
}

impl Device for VmNetDevice {
    type RxToken<'a> = VmNetRxToken where Self: 'a;
    type TxToken<'a> = VmNetTxToken where Self: 'a;

    fn receive(&mut self, _timestamp: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let frame = self.local_rx.pop_front()?;
        Some((
            VmNetRxToken(frame),
            VmNetTxToken {
                channel: Arc::clone(&self.channel),
            },
        ))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(VmNetTxToken {
            channel: Arc::clone(&self.channel),
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps.max_burst_size = Some(16);
        caps
    }
}

/// Wraps Hirsel-OS's outer `VirtioNet` PCI NIC so incoming NAT replies for managed VMs
/// are intercepted and routed straight to their originating VM before reaching outer `smoltcp`.
pub struct NatVirtioNet {
    inner: VirtioNet,
    local_rx: VecDeque<Vec<u8>>,
}

pub struct NatOuterTxToken<'a> {
    inner: &'a mut VirtioNet,
}

impl phy::TxToken for NatOuterTxToken<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let r = f(&mut buf);
        let _ = self.inner.send_raw_frame(&buf);
        r
    }
}

impl NatVirtioNet {
    pub fn new(inner: VirtioNet) -> Self {
        Self {
            inner,
            local_rx: VecDeque::with_capacity(64),
        }
    }

    pub fn mac(&self) -> [u8; 6] {
        self.inner.mac
    }

    pub fn send_raw(&mut self, frame: &[u8]) -> bool {
        self.inner.send_raw_frame(frame)
    }

    /// Drains RX frames from the physical/PCI `virtio-net` NIC, forwarding NAT replies
    /// directly to their guest VM and queueing local host frames for outer `smoltcp`.
    pub fn pump_rx(
        &mut self,
        nat: &mut NatEngine,
        vm_gateways: &HashMap<String, ActiveVmGateway>,
    ) -> bool {
        let mut active = false;
        while let Some(frame) = self.inner.recv_raw_frame() {
            active = true;
            if let Some((vm_id, guest_frame)) = nat.inbound(&frame) {
                if let Some(gw) = vm_gateways.get(&vm_id) {
                    gw.deliver_nat_inbound(guest_frame);
                }
            } else {
                if self.local_rx.len() >= 128 {
                    self.local_rx.pop_front();
                }
                self.local_rx.push_back(frame);
            }
        }
        active
    }
}

impl Device for NatVirtioNet {
    type RxToken<'a> = VmNetRxToken where Self: 'a;
    type TxToken<'a> = NatOuterTxToken<'a> where Self: 'a;

    fn receive(&mut self, _timestamp: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let frame = self.local_rx.pop_front()?;
        Some((
            VmNetRxToken(frame),
            NatOuterTxToken {
                inner: &mut self.inner,
            },
        ))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(NatOuterTxToken {
            inner: &mut self.inner,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        self.inner.capabilities()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TunnelState {
    Listening,
    Connecting,
    Active,
}

struct PortTunnel {
    pf: PortForward,
    outer_handle: SocketHandle,
    inner_handle: SocketHandle,
    state: TunnelState,
}

/// Per-VM virtual Ethernet gateway (`10.0.3.1/24`), inbound L4 TCP port forwarder,
/// and outbound NAT tap.
pub struct ActiveVmGateway {
    vm_id: String,
    gw_ip: [u8; 4],
    dev: VmNetDevice,
    inner_iface: Interface,
    inner_sockets: SocketSet<'static>,
    guest_ip: Ipv4Address,
    tunnels: Vec<PortTunnel>,
    next_ephemeral: u16,
}

impl ActiveVmGateway {
    pub fn new(
        att: &ActiveNetAttachment,
        outer_sockets: &mut SocketSet<'static>,
        now: SmolInstant,
    ) -> Self {
        let mut dev = VmNetDevice {
            channel: Arc::clone(&att.channel),
            local_rx: VecDeque::with_capacity(64),
        };
        let gw_mac = EthernetAddress([0x02, 0x48, 0x52, 0x53, 0x00, 0x01]);
        let mut cfg = IfaceConfig::new(HardwareAddress::Ethernet(gw_mac));
        let mut seed = [0u8; 8];
        unsafe { zx_cprng_draw(seed.as_mut_ptr(), seed.len()) };
        cfg.random_seed = u64::from_le_bytes(seed);

        let mut inner_iface = Interface::new(cfg, &mut dev, now);
        let gw = att.net.gateway_ip;
        let prefix = att.net.prefix_len;
        inner_iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::new(IpAddress::v4(gw[0], gw[1], gw[2], gw[3]), prefix));
        });

        let mut inner_sockets = SocketSet::new(vec![]);
        let mut tunnels = Vec::new();
        const SLOTS_PER_PORT: usize = 2;

        for &pf in &att.net.ports {
            for _ in 0..SLOTS_PER_PORT {
                let mut outer = tcp::Socket::new(
                    tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
                    tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
                );
                outer.set_nagle_enabled(false);
                outer.set_ack_delay(None);
                let _ = outer.listen(pf.host_port);
                let outer_handle = outer_sockets.add(outer);

                let mut inner = tcp::Socket::new(
                    tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
                    tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
                );
                inner.set_nagle_enabled(false);
                inner.set_ack_delay(None);
                let inner_handle = inner_sockets.add(inner);

                tunnels.push(PortTunnel {
                    pf,
                    outer_handle,
                    inner_handle,
                    state: TunnelState::Listening,
                });
            }
            println!(
                "[hirsel-netd] forwarding node :{} -> VM `{}` {}.{}.{}.{}:{} (outbound NAT enabled)",
                pf.host_port,
                att.vm_id,
                att.net.guest_ip[0],
                att.net.guest_ip[1],
                att.net.guest_ip[2],
                att.net.guest_ip[3],
                pf.guest_port
            );
        }

        let g = att.net.guest_ip;
        Self {
            vm_id: att.vm_id.clone(),
            gw_ip: gw,
            dev,
            inner_iface,
            inner_sockets,
            guest_ip: Ipv4Address::new(g[0], g[1], g[2], g[3]),
            tunnels,
            next_ephemeral: 40_000,
        }
    }

    pub fn deliver_nat_inbound(&self, frame: Vec<u8>) {
        self.dev.channel.host_push_tx(frame);
    }

    /// Removes this gateway's outer listening sockets when the VM stops.
    pub fn teardown(self, outer_sockets: &mut SocketSet<'static>) {
        for t in self.tunnels {
            outer_sockets.remove(t.outer_handle);
        }
    }

    /// Polls the VM's virtual L2 link (ARP/ICMP/TCP), intercepts external outbound traffic
    /// for NAT masquerading, and pumps active inbound port-forward tunnels.
    pub fn poll(
        &mut self,
        outer_sockets: &mut SocketSet<'static>,
        nat: &mut NatEngine,
        outbound_nat_frames: &mut Vec<Vec<u8>>,
        now: SmolInstant,
    ) -> bool {
        let mut active = false;

        // Partition guest TX frames: external IPv4 -> outbound NAT; local/ARP -> inner smoltcp.
        while let Some(frame) = self.dev.channel.host_pop_rx() {
            active = true;
            if NatEngine::should_nat_outbound(&frame, self.gw_ip) {
                if let Some(rewritten) = nat.outbound(&self.vm_id, self.gw_ip, &frame) {
                    outbound_nat_frames.push(rewritten);
                }
            } else {
                if self.dev.local_rx.len() >= 128 {
                    self.dev.local_rx.pop_front();
                }
                self.dev.local_rx.push_back(frame);
            }
        }

        if !matches!(
            self.inner_iface
                .poll(now, &mut self.dev, &mut self.inner_sockets),
            smoltcp::iface::PollResult::None
        ) {
            active = true;
        }

        for t in &mut self.tunnels {
            let outer = outer_sockets.get_mut::<tcp::Socket>(t.outer_handle);
            let inner = self.inner_sockets.get_mut::<tcp::Socket>(t.inner_handle);

            match t.state {
                TunnelState::Listening => {
                    if !outer.is_open() {
                        let _ = outer.listen(t.pf.host_port);
                    } else if outer.is_active() {
                        let local_port = self.next_ephemeral;
                        self.next_ephemeral = if self.next_ephemeral >= 60_000 {
                            40_000
                        } else {
                            self.next_ephemeral + 1
                        };
                        if inner
                            .connect(
                                self.inner_iface.context(),
                                (self.guest_ip, t.pf.guest_port),
                                local_port,
                            )
                            .is_ok()
                        {
                            t.state = TunnelState::Connecting;
                            active = true;
                        } else {
                            outer.abort();
                        }
                    }
                }
                TunnelState::Connecting => {
                    if !outer.is_open() || !inner.is_open() {
                        outer.abort();
                        inner.abort();
                        let _ = outer.listen(t.pf.host_port);
                        t.state = TunnelState::Listening;
                        active = true;
                    } else if inner.may_send() {
                        t.state = TunnelState::Active;
                        active = true;
                    }
                }
                TunnelState::Active => {
                    // Pump outer -> inner (zero-copy backpressure-preserving closure).
                    while outer.can_recv() && inner.can_send() {
                        let moved = outer
                            .recv(|data| {
                                let n = inner.send_slice(data).unwrap_or(0);
                                (n, n)
                            })
                            .unwrap_or(0);
                        if moved == 0 {
                            break;
                        }
                        active = true;
                    }
                    // Pump inner -> outer.
                    while inner.can_recv() && outer.can_send() {
                        let moved = inner
                            .recv(|data| {
                                let n = outer.send_slice(data).unwrap_or(0);
                                (n, n)
                            })
                            .unwrap_or(0);
                        if moved == 0 {
                            break;
                        }
                        active = true;
                    }

                    if !outer.may_recv() && inner.may_send() {
                        inner.close();
                        active = true;
                    }
                    if !inner.may_recv() && outer.may_send() {
                        outer.close();
                        active = true;
                    }
                    if !outer.is_open() && !inner.is_open() {
                        let _ = outer.listen(t.pf.host_port);
                        t.state = TunnelState::Listening;
                        active = true;
                    }
                }
            }
        }

        if !matches!(
            self.inner_iface
                .poll(now, &mut self.dev, &mut self.inner_sockets),
            smoltcp::iface::PollResult::None
        ) {
            active = true;
        }
        active
    }
}
