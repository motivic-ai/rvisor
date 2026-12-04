use super::*;

#[test]
fn compose_cmdline_omits_virtio_mmio_and_reboot_k() {
    assert_eq!(compose_cmdline(false, false, ""), "console=hvc0");
    assert_eq!(
        compose_cmdline(true, false, "vivid.exit=reboot"),
        "console=hvc0 root=/dev/vda rw vivid.exit=reboot"
    );
    assert_eq!(
        compose_cmdline(true, true, ""),
        "console=hvc0 root=/dev/vda ro"
    );
    assert_eq!(
        compose_cmdline(false, true, "init=/sbin/vivid-init"),
        "console=hvc0 init=/sbin/vivid-init"
    );
}

#[test]
fn uart_mmio_offset_and_register_mapping() {
    // Window bounds and straddling/overflow rejection.
    assert_eq!(uart_mmio_offset(UART_BASE - 1, 1), None);
    assert_eq!(uart_mmio_offset(UART_BASE - 1, 2), None);
    assert_eq!(uart_mmio_offset(UART_BASE, 1), Some(0));
    assert_eq!(uart_mmio_offset(UART_BASE + 7, 1), Some(7));
    assert_eq!(uart_mmio_offset(UART_END - 1, 1), Some(UART_SIZE - 1));
    assert_eq!(uart_mmio_offset(UART_END - 1, 2), None);
    assert_eq!(uart_mmio_offset(UART_END, 1), None);
    assert_eq!(uart_mmio_offset(u64::MAX, 1), None);

    for off in 0..UART_REG_COUNT {
        assert_eq!(uart_reg(off), Some(off as u16));
    }
    assert_eq!(uart_reg(UART_REG_COUNT), None);
    assert_eq!(uart_reg(UART_SIZE - 1), None);

    // Single-byte register writes/reads and out-of-register offsets inside the UART page.
    let mut uart = Serial8250::new();
    let (tx, tx_len) = uart_mmio_write(&mut uart, 0, b"A");
    assert_eq!(&tx[..tx_len], b"A");

    let (_tx, tx_len) = uart_mmio_write(&mut uart, 7, &[0x5a]);
    assert_eq!(tx_len, 0);
    let mut buf = [0u8; 1];
    uart_mmio_read(&uart, 7, &mut buf);
    assert_eq!(buf, [0x5a]);

    // Offsets >= 8 inside the UART page read as 0xff and ignore writes.
    let (tx, tx_len) = uart_mmio_write(&mut uart, 8, b"Z");
    assert_eq!(tx_len, 0);
    assert_eq!(&tx[..tx_len], b"");
    let mut out4 = [0u8; 4];
    uart_mmio_read(&uart, 8, &mut out4);
    assert_eq!(out4, [0xff; 4]);

    // Multi-byte access straddling register 7 into non-register offsets.
    let mut straddle = [0u8; 4];
    uart_mmio_read(&uart, 6, &mut straddle);
    assert_eq!(straddle[0], uart.read_reg(6));
    assert_eq!(straddle[1], 0x5a);
    assert_eq!(straddle[2], 0xff);
    assert_eq!(straddle[3], 0xff);

    // Multi-byte write across registers 0..4 (THR, IER, FCR, LCR).
    let (tx, tx_len) = uart_mmio_write(&mut uart, 0, &[b'B', 0x05, 0x01, 0x03]);
    assert_eq!(&tx[..tx_len], b"B");
    let mut regs = [0u8; 4];
    uart_mmio_read(&uart, 0, &mut regs);
    assert_eq!(regs[0], 0x00); // RBR
    assert_eq!(regs[1], 0x05); // IER
    assert_eq!(regs[2] >> 6, 3); // IIR FIFO enabled
    assert_eq!(regs[3], 0x03); // LCR
}

#[test]
fn uart_mmio_dispatch_rejects_len_above_8_for_read_and_write() {
    let mut uart = Serial8250::new();
    assert_eq!(
        uart_mmio_dispatch(&mut uart, 7, 1, true, &[0x5a, 0, 0, 0, 0, 0, 0, 0]),
        Ok(UartMmioResult::Write { tx: [0; 8], len: 0 })
    );

    let payload = [b'X'; 8];
    for bad_len in [9u8, 16, 64, u8::MAX] {
        assert_eq!(
            uart_mmio_dispatch(&mut uart, 0, bad_len, true, &payload),
            Err(PlatformError::InvalidArgument),
            "write with len={bad_len} must fail"
        );
        assert_eq!(
            uart_mmio_dispatch(&mut uart, 0, bad_len, false, &payload),
            Err(PlatformError::InvalidArgument),
            "read with len={bad_len} must fail"
        );
    }

    assert_eq!(uart.read_reg(7), 0x5a);
}

#[test]
fn uart_mmio_dispatch_handles_zero_and_valid_lengths() {
    let mut uart = Serial8250::new();
    let payload = [b'H', 0x05, 0x01, 0x03, 0x00, 0x00, 0x00, 0x7c];

    assert_eq!(
        uart_mmio_dispatch(&mut uart, 0, 0, true, &payload),
        Ok(UartMmioResult::Write { tx: [0; 8], len: 0 })
    );
    assert_eq!(
        uart_mmio_dispatch(&mut uart, 0, 0, false, &payload),
        Ok(UartMmioResult::Read {
            data: [0xff; 8],
            len: 0,
        })
    );
    assert_eq!(uart.read_reg(7), 0x00);

    let write_res = uart_mmio_dispatch(&mut uart, 0, 8, true, &payload).expect("8-byte write");
    match write_res {
        UartMmioResult::Write { tx, len } => assert_eq!(&tx[..len], b"H"),
        other => panic!("expected Write, got {other:?}"),
    }

    let read_res = uart_mmio_dispatch(&mut uart, 0, 8, false, &[0; 8]).expect("8-byte read");
    match read_res {
        UartMmioResult::Read { data, len } => {
            assert_eq!(len, 8);
            assert_eq!(data[0], 0x00); // RBR
            assert_eq!(data[1], 0x05); // IER
            assert_eq!(data[2] >> 6, 3); // IIR FIFO enabled
            assert_eq!(data[3], 0x03); // LCR
            assert_eq!(data[7], 0x7c); // SCR
        }
        other => panic!("expected Read, got {other:?}"),
    }

    for len in 1u8..=8 {
        assert!(uart_mmio_dispatch(&mut uart, 7, len, true, &[0x42; 8]).is_ok());
        let res = uart_mmio_dispatch(&mut uart, 7, len, false, &[0; 8]).expect("valid read");
        match res {
            UartMmioResult::Read { data, len: got_len } => {
                assert_eq!(got_len, usize::from(len));
                assert_eq!(data[0], 0x42);
                for &b in &data[1..got_len] {
                    assert_eq!(b, 0xff);
                }
            }
            other => panic!("expected Read, got {other:?}"),
        }
    }
}

#[test]
fn classify_system_exit_maps_reset_shutdown_and_leaves_fatal_exits_unhandled() {
    assert!(matches!(
        classify_system_exit(VmExit::SystemEvent(SystemEvent::Reset)),
        ExitAction::End(MachineExit::Reset)
    ));
    assert!(matches!(
        classify_system_exit(VmExit::SystemEvent(SystemEvent::Shutdown)),
        ExitAction::End(MachineExit::PowerOff)
    ));
    for fatal in [
        VmExit::SystemEvent(SystemEvent::Crash),
        VmExit::SystemEvent(SystemEvent::Suspend),
        VmExit::Halt,
        VmExit::DirtyRingFull,
        VmExit::FailEntry(1),
        VmExit::InternalError(2),
        VmExit::Unknown(99),
    ] {
        assert!(
            matches!(classify_system_exit(fatal), ExitAction::Unhandled),
            "expected ExitAction::Unhandled for {fatal:?}"
        );
    }
}

#[test]
fn build_rejects_zero_console_capacities() {
    use std::io::Cursor;

    let bad_out = Arm64Machine::build(
        MachineConfig {
            ram_bytes: 64 * 1024 * 1024,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: ConsoleConfig {
                output_capacity: 0,
                input_capacity: 64,
                input_queue_size: crate::console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: None,
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
        },
        &mut Cursor::new(Vec::<u8>::new()),
    );
    assert!(matches!(bad_out, Err(Error::Device(_))));

    let bad_in = Arm64Machine::build(
        MachineConfig {
            ram_bytes: 64 * 1024 * 1024,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: ConsoleConfig {
                output_capacity: 64,
                input_capacity: 0,
                input_queue_size: crate::console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: None,
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
        },
        &mut Cursor::new(Vec::<u8>::new()),
    );
    assert!(matches!(bad_in, Err(Error::Device(_))));
}
