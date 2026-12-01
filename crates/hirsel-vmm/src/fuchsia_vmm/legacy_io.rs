use crate::ManagedVmControl;
use std::collections::VecDeque;

pub(super) struct Uart16550 {
    pub(super) ier: u8,
    pub(super) lcr: u8,
    pub(super) mcr: u8,
    pub(super) scr: u8,
    pub(super) dll: u8,
    pub(super) dlm: u8,
    pub(super) fcr: u8,
    pub(super) thr_ipending: bool,
    pub(super) rx_queue: VecDeque<u8>,
}

impl Uart16550 {
    pub(super) fn new() -> Self {
        Self {
            ier: 0,
            lcr: 0x03, // 8N1
            mcr: 0,
            scr: 0,
            dll: 0x01, // 115200 baud
            dlm: 0,
            fcr: 0,
            thr_ipending: false,
            rx_queue: VecDeque::with_capacity(64),
        }
    }

    pub(super) fn dlab(&self) -> bool {
        (self.lcr & 0x80) != 0
    }

    pub(super) fn read(&mut self, reg: u16) -> u8 {
        match reg {
            0 => {
                if self.dlab() {
                    self.dll
                } else {
                    self.rx_queue.pop_front().unwrap_or(0)
                }
            }
            1 => {
                if self.dlab() {
                    self.dlm
                } else {
                    self.ier
                }
            }
            2 => {
                // IIR: bit 0 = 0 if interrupt pending, 1 if none; bits 6..7 = FIFO enabled.
                let fifo = if (self.fcr & 1) != 0 { 0xC0 } else { 0x00 };
                if !self.rx_queue.is_empty() && (self.ier & 0x01) != 0 {
                    fifo | 0x04 // RDA interrupt pending
                } else if self.thr_ipending && (self.ier & 0x02) != 0 {
                    self.thr_ipending = false;
                    fifo | 0x02 // THRE interrupt pending
                } else {
                    fifo | 0x01 // No interrupt pending
                }
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => {
                // LSR: THRE (0x20) | TEMT (0x40), plus DR (0x01) if RX byte queued.
                if !self.rx_queue.is_empty() { 0x61 } else { 0x60 }
            }
            6 => {
                // MSR: in loopback mode (MCR bit 4), reflect MCR[3:0] into MSR[7:4].
                if (self.mcr & 0x10) != 0 {
                    let mut msr = 0u8;
                    if (self.mcr & 0x02) != 0 {
                        msr |= 0x10; // RTS -> CTS
                    }
                    if (self.mcr & 0x01) != 0 {
                        msr |= 0x20; // DTR -> DSR
                    }
                    if (self.mcr & 0x04) != 0 {
                        msr |= 0x40; // OUT1 -> RI
                    }
                    if (self.mcr & 0x08) != 0 {
                        msr |= 0x80; // OUT2 -> DCD
                    }
                    msr
                } else {
                    0xB0 // DCD | DSR | CTS
                }
            }
            7 => self.scr,
            _ => 0,
        }
    }

    pub(super) fn write(&mut self, reg: u16, val: u8, stdout: &mut Vec<u8>, managed: Option<&ManagedVmControl>) {
        match reg {
            0 => {
                if self.dlab() {
                    self.dll = val;
                } else if (self.mcr & 0x10) != 0 {
                    // Hardware loopback self-test (MCR bit 4): route TX back to RBR.
                    self.rx_queue.push_back(val);
                } else {
                    if let Some(ctrl) = managed {
                        ctrl.push_console_out(val);
                    } else {
                        stdout.push(val);
                    }
                    if (self.ier & 0x02) != 0 {
                        self.thr_ipending = true;
                    }
                }
            }
            1 => {
                if self.dlab() {
                    self.dlm = val;
                } else {
                    let prev = self.ier;
                    self.ier = val;
                    if (prev & 0x02) == 0 && (val & 0x02) != 0 {
                        self.thr_ipending = true;
                    }
                }
            }
            2 => self.fcr = val,
            3 => self.lcr = val,
            4 => self.mcr = val,
            7 => self.scr = val,
            _ => {}
        }
    }
    pub(super) fn irq_pending(&self) -> bool {
        // Gate COM1 IRQ 4 through OUT2 (MCR bit 3) and suppress during loopback (MCR bit 4).
        (self.mcr & 0x18) == 0x08
            && ((self.thr_ipending && (self.ier & 0x02) != 0)
                || (!self.rx_queue.is_empty() && (self.ier & 0x01) != 0))
    }
}

/// Minimal Intel 8259A PIC chip emulation so Linux can receive COM1 IRQ 4 cleanly.
pub(super) struct Pic8259 {
    pub(super) icw_step: u8,
    pub(super) icw4_needed: bool,
    pub(super) vector_base: u8,
    pub(super) imr: u8,
    pub(super) isr: u8,
    pub(super) read_isr: bool,
}

impl Pic8259 {
    pub(super) fn new() -> Self {
        Self {
            icw_step: 0,
            icw4_needed: false,
            vector_base: 0,
            imr: 0xFF,
            isr: 0,
            read_isr: false,
        }
    }

    pub(super) fn read_cmd(&self) -> u8 {
        if self.read_isr { self.isr } else { 0 }
    }

    pub(super) fn read_data(&self) -> u8 {
        self.imr
    }

    pub(super) fn write_cmd(&mut self, val: u8) {
        if (val & 0x10) != 0 {
            // ICW1: start initialization sequence.
            self.icw_step = 1;
            self.icw4_needed = (val & 0x01) != 0;
            self.isr = 0;
        } else if (val & 0x20) != 0 {
            // OCW2: specific or non-specific EOI.
            if (val & 0x40) != 0 {
                let irq = val & 0x07;
                self.isr &= !(1u8 << irq);
            } else {
                self.isr = 0;
            }
        } else if (val & 0x08) != 0 {
            // OCW3: select IRR (0x0A) or ISR (0x0B) for next cmd read.
            if (val & 0x02) != 0 {
                self.read_isr = (val & 0x01) != 0;
            }
        }
    }

    pub(super) fn write_data(&mut self, val: u8) {
        match self.icw_step {
            1 => {
                self.vector_base = val & 0xF8;
                self.icw_step = 2;
            }
            2 => {
                self.icw_step = if self.icw4_needed { 3 } else { 0 };
            }
            3 => {
                self.icw_step = 0;
            }
            _ => {
                self.imr = val;
            }
        }
    }

    pub(super) fn try_deliver(&mut self, irq: u8) -> Option<u32> {
        let mask = 1u8 << irq;
        if self.vector_base >= 0x20 && (self.imr & mask) == 0 && (self.isr & mask) == 0 {
            self.isr |= mask;
            Some(u32::from(self.vector_base + irq))
        } else {
            None
        }
    }
}

/// Minimal PC legacy I/O state (8259A PIC, CMOS/RTC, i8042, Port 0x61, PIT) for Linux boot.
pub(super) struct PcLegacyIo {
    pub(super) pic_master: Pic8259,
    pub(super) pic_slave: Pic8259,
    pub(super) cmos_idx: u8,
    pub(super) i8042_cmd: u8,
    pub(super) port61: u8,
    pub(super) pit_tick: u16,
}

impl PcLegacyIo {
    pub(super) fn new() -> Self {
        Self {
            pic_master: Pic8259::new(),
            pic_slave: Pic8259::new(),
            cmos_idx: 0,
            i8042_cmd: 0,
            port61: 0,
            pit_tick: 0xFFFF,
        }
    }

    pub(super) fn read_cmos(&self) -> u8 {
        match self.cmos_idx {
            0x00 => 0x00, // seconds (BCD)
            0x02 => 0x00, // minutes
            0x04 => 0x12, // hours
            0x06 => 0x05, // day of week
            0x07 => 0x27, // day of month
            0x08 => 0x11, // month
            0x09 => 0x26, // year
            0x32 => 0x20, // century
            0x0A => 0x26, // Status A (UIP=0)
            0x0B => 0x02, // Status B (24-hour mode)
            0x0C => 0x00, // Status C
            0x0D => 0x80, // Status D (CMOS RAM valid)
            _ => 0,
        }
    }
}

