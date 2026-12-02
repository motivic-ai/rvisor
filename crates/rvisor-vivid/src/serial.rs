//! Polled, transmit-only 8250/16550A UART register model.

// Polled, transmit-only 8250/16550A UART register model (port I/O 0x3f8..0x400 on x86-64;
// MMIO at `arm64::layout::UART_ADDR` on arm64).
// Checked against Linux 6.1.193 `drivers/tty/serial/8250/8250_port.c`: `autoconfig`,
// `autoconfig_16550a`, `serial8250_console_write`, `serial8250_console_putchar`.
pub struct Serial8250 {
    dll: u8,
    dlm: u8,
    ier: u8,
    fifo_enabled: bool,
    lcr: u8,
    mcr: u8,
    scr: u8,
}

impl Serial8250 {
    const UART_LCR_DLAB: u8 = 0x80;
    const UART_LCR_CONF_MODE_B: u8 = 0xbf;
    const UART_MCR_DTR: u8 = 0x01;
    const UART_MCR_RTS: u8 = 0x02;
    const UART_MCR_OUT1: u8 = 0x04;
    const UART_MCR_OUT2: u8 = 0x08;
    const UART_MCR_LOOP: u8 = 0x10;
    const UART_IIR_NO_INT: u8 = 0x01;
    const UART_IIR_FIFO_ENABLED: u8 = 0xc0;
    const UART_FCR_ENABLE_FIFO: u8 = 0x01;
    const UART_LSR_THRE: u8 = 0x20;
    const UART_LSR_TEMT: u8 = 0x40;
    const UART_MSR_CTS: u8 = 0x10;
    const UART_MSR_DSR: u8 = 0x20;
    const UART_MSR_RI: u8 = 0x40;
    const UART_MSR_DCD: u8 = 0x80;

    pub const fn new() -> Self {
        Self {
            dll: 0x0c,
            dlm: 0,
            ier: 0,
            fifo_enabled: false,
            lcr: 0x03,
            mcr: 0,
            scr: 0,
        }
    }

    const fn dlab(&self) -> bool {
        (self.lcr & Self::UART_LCR_DLAB) != 0
    }

    pub fn read_reg(&self, offset: u16) -> u8 {
        match offset {
            0 => {
                if self.dlab() {
                    self.dll
                } else {
                    0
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
                let fifo = if self.fifo_enabled {
                    Self::UART_IIR_FIFO_ENABLED
                } else {
                    0
                };
                fifo | Self::UART_IIR_NO_INT
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => Self::UART_LSR_TEMT | Self::UART_LSR_THRE,
            6 => {
                if (self.mcr & Self::UART_MCR_LOOP) != 0 {
                    let mut msr = 0u8;
                    if (self.mcr & Self::UART_MCR_RTS) != 0 {
                        msr |= Self::UART_MSR_CTS;
                    }
                    if (self.mcr & Self::UART_MCR_DTR) != 0 {
                        msr |= Self::UART_MSR_DSR;
                    }
                    if (self.mcr & Self::UART_MCR_OUT1) != 0 {
                        msr |= Self::UART_MSR_RI;
                    }
                    if (self.mcr & Self::UART_MCR_OUT2) != 0 {
                        msr |= Self::UART_MSR_DCD;
                    }
                    msr
                } else {
                    Self::UART_MSR_DCD | Self::UART_MSR_DSR | Self::UART_MSR_CTS
                }
            }
            7 => self.scr,
            _ => 0xff,
        }
    }

    pub fn write_reg(&mut self, offset: u16, val: u8) -> Option<u8> {
        match offset {
            0 => {
                if self.dlab() {
                    self.dll = val;
                    None
                } else if (self.mcr & Self::UART_MCR_LOOP) != 0 {
                    None
                } else {
                    Some(val)
                }
            }
            1 => {
                if self.dlab() {
                    self.dlm = val;
                } else {
                    self.ier = val & 0x0f;
                }
                None
            }
            2 => {
                if self.lcr != Self::UART_LCR_CONF_MODE_B {
                    self.fifo_enabled = (val & Self::UART_FCR_ENABLE_FIFO) != 0;
                }
                None
            }
            3 => {
                self.lcr = val;
                None
            }
            4 => {
                self.mcr = val & 0x1f;
                None
            }
            7 => {
                self.scr = val;
                None
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial8250_passes_linux_autoconfig_and_captures_tx() {
        let mut uart = Serial8250::new();

        // Linux 6.1.193 drivers/tty/serial/8250/8250_port.c::autoconfig IER existence test.
        let saved_ier = uart.read_reg(1);
        assert_eq!(uart.write_reg(1, 0x00), None);
        assert_eq!(uart.read_reg(1) & 0x0f, 0x00);
        assert_eq!(uart.write_reg(1, 0x0f), None);
        assert_eq!(uart.read_reg(1) & 0x0f, 0x0f);
        assert_eq!(uart.write_reg(1, saved_ier), None);

        // Loopback test (MCR = LOOP | 0x0a -> MSR & 0xf0 == 0x90).
        let saved_mcr = uart.read_reg(4);
        assert_eq!(uart.write_reg(4, Serial8250::UART_MCR_LOOP | 0x0a), None);
        assert_eq!(uart.read_reg(6) & 0xf0, 0x90);
        // Loopback writes must not emit console bytes.
        assert_eq!(uart.write_reg(0, b'X'), None);
        assert_eq!(uart.write_reg(4, saved_mcr), None);

        // FIFO detection (LCR = 0xbf, EFR = 0, LCR = 0, FCR = 1 -> IIR >> 6 == 3 => PORT_16550A).
        assert_eq!(uart.write_reg(3, Serial8250::UART_LCR_CONF_MODE_B), None);
        assert_eq!(uart.write_reg(2, 0), None);
        assert_eq!(uart.write_reg(3, 0), None);
        assert_eq!(uart.write_reg(2, Serial8250::UART_FCR_ENABLE_FIFO), None);
        assert_eq!(uart.read_reg(2) >> 6, 3);

        // Scratch register read/write.
        assert_eq!(uart.write_reg(7, 0xa5), None);
        assert_eq!(uart.read_reg(7), 0xa5);

        // LSR reports transmitter ready, and normal THR writes emit bytes.
        assert_eq!(
            uart.read_reg(5),
            Serial8250::UART_LSR_TEMT | Serial8250::UART_LSR_THRE
        );
        assert_eq!(uart.write_reg(0, b'O'), Some(b'O'));
        assert_eq!(uart.write_reg(0, b'K'), Some(b'K'));

        // DLAB divisor latch writes do not emit TX bytes.
        assert_eq!(uart.write_reg(3, Serial8250::UART_LCR_DLAB | 0x03), None);
        assert_eq!(uart.write_reg(0, 0x01), None);
        assert_eq!(uart.write_reg(1, 0x00), None);
        assert_eq!(uart.read_reg(0), 0x01);
        assert_eq!(uart.read_reg(1), 0x00);
    }
}
