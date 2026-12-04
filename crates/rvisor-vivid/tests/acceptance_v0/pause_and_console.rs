use core::sync::atomic::{AtomicUsize, Ordering};
use std::io::{self, Cursor};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_vivid::block::{
    Block, BlockBackend, MAX_REQUESTS_PER_NOTIFY, VIRTIO_BLK_S_OK, VIRTIO_BLK_T_IN,
};
use rvisor_vivid::console;
use rvisor_vivid::mmio::{
    INTERRUPT_VRING, REG_INTERRUPT_ACK, REG_INTERRUPT_STATUS, REG_QUEUE_NOTIFY,
};
use rvisor_vivid::queue::{VIRTQ_DESC_F_NEXT, VIRTQ_DESC_F_WRITE};
use rvisor_vivid::x86_64::layout::{IOAPIC_ADDR, LAPIC_ADDR, virtio_mmio_addr};
use rvisor_vivid::x86_64::{ConsoleConfig, MachineConfig, MachineExit, X86_64Machine};
use rvisor_vivid::{Error, GuestAddress};

use crate::helpers::encode_blk_hdr;
use crate::x86_helpers::*;

struct HoldGate {
    state: Mutex<(bool, bool)>,
    cv: Condvar,
}

impl HoldGate {
    fn new() -> Self {
        Self {
            state: Mutex::new((false, false)),
            cv: Condvar::new(),
        }
    }

    fn enter_and_wait(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.0 = true;
        self.cv.notify_all();
        while !st.1 {
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn wait_entered(&self, deadline: Instant) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !st.0 {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, timeout) = self
                .cv
                .wait_timeout(st, deadline.saturating_duration_since(now))
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
            if timeout.timed_out() {
                return st.0;
            }
        }
        true
    }

    fn release(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.1 = true;
        self.cv.notify_all();
    }
}

struct ReleaseGatesOnDrop(Vec<Arc<HoldGate>>);

impl Drop for ReleaseGatesOnDrop {
    fn drop(&mut self) {
        for gate in &self.0 {
            gate.release();
        }
    }
}

struct HoldBlockBackend {
    disk: Vec<u8>,
    read_counts: Arc<Vec<AtomicUsize>>,
    hold_first: Arc<HoldGate>,
    hold_post_budget: Arc<HoldGate>,
    post_budget_offset: u64,
}

impl BlockBackend for HoldBlockBackend {
    fn len(&self) -> u64 {
        self.disk.len() as u64
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if offset == 0 {
            self.hold_first.enter_and_wait();
        } else if offset == self.post_budget_offset {
            self.hold_post_budget.enter_and_wait();
        }
        let sector = (offset / 512) as usize;
        if let Some(counter) = self.read_counts.get(sector) {
            counter.fetch_add(1, Ordering::AcqRel);
        }
        let off = offset as usize;
        buf.copy_from_slice(&self.disk[off..off + buf.len()]);
        Ok(())
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<()> {
        Err(io::Error::other("read-only test backend"))
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn pause_stops_every_vcpu_and_device_and_resume_continues() {
    let Some(blk_irq_line) = query_blk_irq_line() else {
        return;
    };

    let blk_base = virtio_mmio_addr(1)
        .expect("virtio-mmio address for block slot 1")
        .raw();
    let ioapic_base = u64::from(IOAPIC_ADDR);
    let lapic_base = u64::from(LAPIC_ADDR);

    const TOTAL_REQS: usize = MAX_REQUESTS_PER_NOTIFY + 4;
    const Q_SIZE: u16 = 64;
    const SENTINEL: u8 = 0xa5;
    const IRQ_VECTOR: u8 = 0x40;

    const AP_CODE_ADDR: u64 = 0x1_0000;
    const AP_COUNTER_ADDR: u64 = AP_CODE_ADDR + 0x10;

    const SEG_BASE: u64 = 0x20_0000;
    const SEG_LEN: usize = 0x1_0000;
    const CODE_OFF: usize = 0x0000;
    const ISR_OFF: usize = 0x1000;
    const PML4_OFF: usize = 0x2000;
    const PDPT_OFF: usize = 0x3000;
    const PD0_OFF: usize = 0x4000;
    const PD3_OFF: usize = 0x5000;
    const IDT_OFF: usize = 0x6000;
    const DATA_OFF: usize = 0x7000;
    const VQ_DESC_OFF: usize = 0x8000;
    const VQ_AVAIL_OFF: usize = 0x9000;
    const VQ_USED_OFF: usize = 0xa000;
    const BLK_HDRS_OFF: usize = 0xb000;
    const BLK_STATUS_OFF: usize = 0xc000;
    const BLK_DATA_OFF: usize = 0xd000;

    const CODE_ADDR: u64 = SEG_BASE + CODE_OFF as u64;
    const ISR_ADDR: u64 = SEG_BASE + ISR_OFF as u64;
    const PML4_ADDR: u64 = SEG_BASE + PML4_OFF as u64;
    const IDT_ADDR: u64 = SEG_BASE + IDT_OFF as u64;
    const IDTR_ADDR: u64 = SEG_BASE + DATA_OFF as u64;
    const BSP_COUNTER_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x10;
    const COMPLETIONS_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x18;
    const IRQ_COUNT_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x20;
    const LAST_USED_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x28;
    const VQ_DESC_ADDR: u64 = SEG_BASE + VQ_DESC_OFF as u64;
    const VQ_AVAIL_ADDR: u64 = SEG_BASE + VQ_AVAIL_OFF as u64;
    const VQ_USED_ADDR: u64 = SEG_BASE + VQ_USED_OFF as u64;
    const BLK_HDRS_ADDR: u64 = SEG_BASE + BLK_HDRS_OFF as u64;
    const BLK_STATUS_ADDR: u64 = SEG_BASE + BLK_STATUS_OFF as u64;
    const BLK_DATA_ADDR: u64 = SEG_BASE + BLK_DATA_OFF as u64;

    let mut disk = vec![0u8; TOTAL_REQS * 512];
    for sec in 0..TOTAL_REQS {
        for b in 0..512 {
            disk[sec * 512 + b] = ((sec * 29 + b * 7 + 1) & 0xff) as u8;
        }
    }

    let mut seg = vec![0u8; SEG_LEN];
    init_identity_page_tables(&mut seg, PML4_OFF, PDPT_OFF, PD0_OFF, PD3_OFF, SEG_BASE);
    install_idt_gate(&mut seg, IDT_OFF, DATA_OFF, IDT_ADDR, IRQ_VECTOR, ISR_ADDR);

    // Pre-publish TOTAL_REQS block read requests (3 descriptors per request).
    for i in 0..TOTAL_REQS {
        let d = i * 3;
        let hdr_off = BLK_HDRS_OFF + i * 16;
        let st_off = BLK_STATUS_OFF + i;
        let data_off = BLK_DATA_OFF + i * 512;

        seg[hdr_off..hdr_off + 16].copy_from_slice(&encode_blk_hdr(VIRTIO_BLK_T_IN, i as u64));
        seg[st_off] = 0xff;
        seg[data_off..data_off + 512].fill(SENTINEL);

        write_vq_desc(
            &mut seg,
            VQ_DESC_OFF,
            d,
            BLK_HDRS_ADDR + (i as u64) * 16,
            16,
            VIRTQ_DESC_F_NEXT,
            (d + 1) as u16,
        );
        write_vq_desc(
            &mut seg,
            VQ_DESC_OFF,
            d + 1,
            BLK_DATA_ADDR + (i as u64) * 512,
            512,
            VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT,
            (d + 2) as u16,
        );
        write_vq_desc(
            &mut seg,
            VQ_DESC_OFF,
            d + 2,
            BLK_STATUS_ADDR + (i as u64),
            1,
            VIRTQ_DESC_F_WRITE,
            0,
        );
        let avail_slot_off = VQ_AVAIL_OFF + 4 + i * 2;
        seg[avail_slot_off..avail_slot_off + 2].copy_from_slice(&(d as u16).to_le_bytes());
    }
    seg[VQ_AVAIL_OFF + 2..VQ_AVAIL_OFF + 4].copy_from_slice(&(TOTAL_REQS as u16).to_le_bytes());

    // Interrupt handler: ACK virtio IRQ, count new used-ring completions, send LAPIC EOI.
    let mut isr = Asm64::new();
    isr.push(&[0x50, 0x53, 0x51, 0x52]); // push rax; push rbx; push rcx; push rdx
    isr.mov_rcx_imm64(blk_base);
    isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
    isr.mov_m32_rcx_disp_eax(REG_INTERRUPT_ACK as u32);
    isr.mov_rcx_imm64(VQ_USED_ADDR + 2);
    isr.mov_ax_m16_rcx();
    isr.mov_rdx_imm64(LAST_USED_ADDR);
    isr.mov_bx_m16_rdx();
    isr.mov_m16_rdx_ax();
    isr.sub_ax_bx();
    isr.movzx_rax_ax();
    isr.mov_rdx_imm64(COMPLETIONS_ADDR);
    isr.add_m64_rdx_rax();
    isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
    isr.inc_m64_rdx();
    isr.mov_rax_imm64(lapic_base);
    isr.mov_m32_rax_disp_imm32(0xb0, 0);
    isr.push(&[0x5a, 0x59, 0x5b, 0x58, 0x48, 0xcf]); // pop rdx; pop rcx; pop rbx; pop rax; iretq
    assert!(isr.0.len() <= 0x1000);
    seg[ISR_OFF..ISR_OFF + isr.0.len()].copy_from_slice(&isr.0);

    // Main BSP guest code: bring up APIC/IOAPIC, start AP (vCPU 1), bring up virtio-blk,
    // enable interrupts, ring QueueNotify, spin incrementing BSP_COUNTER until all
    // TOTAL_REQS completions have been observed by the ISR, then reset.
    let mut code = Asm64::new();
    code.emit_apic_and_ioapic_setup(
        PML4_ADDR,
        IDTR_ADDR,
        lapic_base,
        ioapic_base,
        blk_irq_line,
        IRQ_VECTOR,
    );
    code.emit_start_ap1_counter(lapic_base, AP_CODE_ADDR);
    code.emit_virtio_blk_bringup(
        blk_base,
        u32::from(Q_SIZE),
        VQ_DESC_ADDR,
        VQ_AVAIL_ADDR,
        VQ_USED_ADDR,
    );
    code.push(&[0xfb]); // sti
    code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 0);
    code.mov_rax_imm64(BSP_COUNTER_ADDR);
    code.mov_rdx_imm64(COMPLETIONS_ADDR);
    let spin_loop = code.pos();
    code.inc_m64_rax();
    code.cmp_m64_rdx_imm8(TOTAL_REQS as u8);
    code.jb_back(spin_loop);
    code.inc_m64_rax();
    code.emit_kbd_reset();
    assert!(code.0.len() <= 0x1000);
    seg[CODE_OFF..CODE_OFF + code.0.len()].copy_from_slice(&code.0);

    let elf = build_elf64(
        CODE_ADDR,
        &[ElfPhdrSpec {
            p_offset: 0x200,
            p_paddr: SEG_BASE,
            p_filesz: seg.len() as u64,
            p_memsz: seg.len() as u64,
        }],
        &[(0x200, &seg)],
    );

    let hold_first = Arc::new(HoldGate::new());
    let hold_post_budget = Arc::new(HoldGate::new());
    let read_counts = Arc::new(
        (0..TOTAL_REQS)
            .map(|_| AtomicUsize::new(0))
            .collect::<Vec<_>>(),
    );

    let backend = HoldBlockBackend {
        disk: disk.clone(),
        read_counts: Arc::clone(&read_counts),
        hold_first: Arc::clone(&hold_first),
        hold_post_budget: Arc::clone(&hold_post_budget),
        post_budget_offset: (MAX_REQUESTS_PER_NOTIFY as u64) * 512,
    };
    let block =
        Block::new(Box::new(backend) as Box<dyn BlockBackend>, true, Q_SIZE).expect("Block::new");

    let deadline = Instant::now() + FAULT_DEADLINE;
    let mut machine = X86_64Machine::start(
        MachineConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 2,
            initrd: None,
            extra_cmdline: String::new(),
            console: ConsoleConfig {
                output_capacity: 4096,
                input_capacity: 4096,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: Some(block),
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
        },
        &mut Cursor::new(elf),
    )
    .expect("start 2-vCPU pause/resume guest");
    // Declared after `machine` so unwinding drops the release guard first and unblocks
    // any held backend read before `machine`'s Drop joins the device thread.
    let _release_guard =
        ReleaseGatesOnDrop(vec![Arc::clone(&hold_first), Arc::clone(&hold_post_budget)]);

    // 1. Wait until sector 0 is deterministically in flight and both vCPUs are advancing.
    assert!(
        hold_first.wait_entered(deadline),
        "held block request did not enter backend before deadline"
    );
    while read_guest_u64(&machine, BSP_COUNTER_ADDR) == 0
        || read_guest_u64(&machine, AP_COUNTER_ADDR) == 0
    {
        assert!(
            Instant::now() < deadline,
            "both vCPUs did not advance their counters before deadline"
        );
        thread::sleep(Duration::from_millis(1));
    }

    // Save must be refused before pause.
    assert_eq!(machine.save_state(), Err(Error::NotPaused));
    assert_eq!(machine.save_ram(&mut io::sink()), Err(Error::NotPaused));

    // Call `pause` on another thread while sector 0 is held; confirm it does not return
    // until sector 0 is released.
    let (done_tx, done_rx) = mpsc::channel();
    thread::scope(|s| {
        let pause_handle = s.spawn(|| {
            let res = machine.pause();
            let _ = done_tx.send(res);
        });

        assert!(
            matches!(
                done_rx.recv_timeout(Duration::from_millis(50)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "pause must not return while an in-flight block request is still held"
        );

        hold_first.release();
        let pause_res = done_rx
            .recv_timeout(FAULT_DEADLINE)
            .expect("pause did not return after releasing held block request");
        assert_eq!(pause_res, Ok(()));
        pause_handle.join().expect("pause thread join");
    });

    assert!(machine.is_paused());
    // Pausing an already-paused machine is a no-op.
    assert_eq!(machine.pause(), Ok(()));

    // 2. While paused, take 4 samples over 150 ms: counters, used.idx, exit_counters, and
    // unstarted request buffers must not change.
    let paused_bsp = read_guest_u64(&machine, BSP_COUNTER_ADDR);
    let paused_ap = read_guest_u64(&machine, AP_COUNTER_ADDR);
    let paused_used = read_guest_u16(&machine, VQ_USED_ADDR + 2);
    let paused_completions = read_guest_u64(&machine, COMPLETIONS_ADDR);
    let paused_exits = machine.exit_counters();

    assert_eq!(
        usize::from(paused_used),
        MAX_REQUESTS_PER_NOTIFY,
        "first budgeted pass must have completed before pause returned"
    );
    // Requests 0..MAX_REQUESTS_PER_NOTIFY completed into guest RAM.
    for i in 0..MAX_REQUESTS_PER_NOTIFY {
        let mut st = [0u8; 1];
        machine
            .read_guest_memory(GuestAddress(BLK_STATUS_ADDR + i as u64), &mut st)
            .expect("read completed status");
        assert_eq!(st[0], VIRTIO_BLK_S_OK, "request {i} status");
        let mut got = [0u8; 512];
        machine
            .read_guest_memory(GuestAddress(BLK_DATA_ADDR + (i as u64) * 512), &mut got)
            .expect("read completed data");
        assert_eq!(
            got.as_slice(),
            &disk[i * 512..(i + 1) * 512],
            "request {i} data"
        );
    }

    let expected_untouched = [SENTINEL; 512];
    for sample in 0..4 {
        if sample > 0 {
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            read_guest_u64(&machine, BSP_COUNTER_ADDR),
            paused_bsp,
            "BSP counter changed while paused (sample {sample})"
        );
        assert_eq!(
            read_guest_u64(&machine, AP_COUNTER_ADDR),
            paused_ap,
            "AP counter changed while paused (sample {sample})"
        );
        assert_eq!(
            read_guest_u16(&machine, VQ_USED_ADDR + 2),
            paused_used,
            "used.idx changed while paused (sample {sample})"
        );
        assert_eq!(
            read_guest_u64(&machine, COMPLETIONS_ADDR),
            paused_completions,
            "guest completions changed while paused (sample {sample})"
        );
        assert_eq!(
            machine.exit_counters(),
            paused_exits,
            "exit_counters changed while paused (sample {sample})"
        );
        for i in MAX_REQUESTS_PER_NOTIFY..TOTAL_REQS {
            let mut st = [0u8; 1];
            machine
                .read_guest_memory(GuestAddress(BLK_STATUS_ADDR + i as u64), &mut st)
                .expect("read unstarted status");
            assert_eq!(
                st[0], 0xff,
                "unstarted request {i} status changed while paused (sample {sample})"
            );
            let mut buf = [0u8; 512];
            machine
                .read_guest_memory(GuestAddress(BLK_DATA_ADDR + (i as u64) * 512), &mut buf)
                .expect("read unstarted buffer");
            assert_eq!(
                buf, expected_untouched,
                "unstarted request {i} buffer changed while paused (sample {sample})"
            );
        }
    }

    // `wait_exit` deadline returns `None` promptly while paused without ending the machine.
    assert_eq!(
        machine.wait_exit(Instant::now() + Duration::from_millis(25)),
        None
    );
    assert!(machine.is_paused());

    // 3. Saving state and RAM succeeds while paused.
    let blob = machine
        .save_state()
        .expect("save_state must succeed while paused");
    assert!(
        !blob.is_empty(),
        "saved machine state blob must be non-empty"
    );
    let mut ram_bytes_saved = Vec::new();
    machine
        .save_ram(&mut ram_bytes_saved)
        .expect("save_ram must succeed while paused");
    assert_eq!(ram_bytes_saved.len() as u64, MIN_RAM_BYTES);

    // 4. Resume: notification kept in the block notify EventFd starts pass 2 without a
    // further guest QueueNotify; save is refused after resume; both counters advance;
    // every request completes exactly once; guest resets cleanly.
    machine.resume();
    assert!(!machine.is_paused());
    // Resuming a non-paused machine is a no-op.
    machine.resume();

    let resume_deadline = Instant::now() + FAULT_DEADLINE;
    assert!(
        hold_post_budget.wait_entered(resume_deadline),
        "post-budget block request was not serviced after resume without another QueueNotify"
    );
    assert_eq!(machine.save_state(), Err(Error::NotPaused));
    assert_eq!(machine.save_ram(&mut io::sink()), Err(Error::NotPaused));

    // AP makes no MMIO accesses so it advances even while the block transport lock is held
    // by `hold_post_budget`. BSP may be waiting on the block transport lock inside its ISR
    // (`REG_INTERRUPT_STATUS`), so release `hold_post_budget` before checking BSP's counter.
    while read_guest_u64(&machine, AP_COUNTER_ADDR) <= paused_ap {
        assert!(
            Instant::now() < resume_deadline,
            "AP vCPU did not advance after resume"
        );
        thread::sleep(Duration::from_millis(1));
    }

    hold_post_budget.release();
    let exit = machine.wait_exit(Instant::now() + FAULT_DEADLINE);
    assert_eq!(exit, Some(MachineExit::Reset));
    assert!(
        read_guest_u64(&machine, BSP_COUNTER_ADDR) > paused_bsp,
        "BSP vCPU did not advance after resume"
    );
    assert!(
        read_guest_u64(&machine, AP_COUNTER_ADDR) > paused_ap,
        "AP vCPU did not advance after resume"
    );

    assert_eq!(
        usize::from(read_guest_u16(&machine, VQ_USED_ADDR + 2)),
        TOTAL_REQS
    );
    assert_eq!(
        read_guest_u64(&machine, COMPLETIONS_ADDR),
        TOTAL_REQS as u64
    );
    assert!(read_guest_u64(&machine, IRQ_COUNT_ADDR) >= 1);
    for i in 0..TOTAL_REQS {
        let mut st = [0u8; 1];
        machine
            .read_guest_memory(GuestAddress(BLK_STATUS_ADDR + i as u64), &mut st)
            .expect("read final status");
        assert_eq!(st[0], VIRTIO_BLK_S_OK, "final status for request {i}");
        let mut got = [0u8; 512];
        machine
            .read_guest_memory(GuestAddress(BLK_DATA_ADDR + (i as u64) * 512), &mut got)
            .expect("read final data");
        assert_eq!(
            got.as_slice(),
            &disk[i * 512..(i + 1) * 512],
            "final data for request {i}"
        );
        assert_eq!(
            read_counts[i].load(Ordering::Acquire),
            1,
            "request {i} must complete exactly once"
        );
    }
    assert_eq!(machine.exit_counters().queue_notify_exits, 0);
    assert_eq!(machine.pause(), Err(Error::MachineEnded));
    assert_eq!(machine.save_state(), Err(Error::NotPaused));
    assert_eq!(machine.save_ram(&mut io::sink()), Err(Error::NotPaused));

    // 5. Separately: pause then `stop`, and pause then `drop`, both return promptly.
    const SPIN_BSP_COUNTER: u64 = 0x20_5000;
    let spin_elf = build_two_vcpu_spinner_elf(SPIN_BSP_COUNTER, AP_CODE_ADDR);

    {
        let mut m = X86_64Machine::start(
            MachineConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 2,
                initrd: None,
                extra_cmdline: String::new(),
                console: ConsoleConfig {
                    output_capacity: 4096,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: None,
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(spin_elf.clone()),
        )
        .expect("start spinner for pause+stop");
        let d = Instant::now() + FAULT_DEADLINE;
        while read_guest_u64(&m, SPIN_BSP_COUNTER) == 0 || read_guest_u64(&m, AP_COUNTER_ADDR) == 0
        {
            assert!(Instant::now() < d, "spinner counters did not advance");
            thread::sleep(Duration::from_millis(1));
        }
        m.pause().expect("pause spinner before stop");
        assert!(m.is_paused());
        let t0 = Instant::now();
        assert_eq!(m.stop(), MachineExit::Stopped);
        assert!(
            t0.elapsed() < FAULT_DEADLINE,
            "stop while paused took {:?}",
            t0.elapsed()
        );
    }

    {
        let mut m = X86_64Machine::start(
            MachineConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 2,
                initrd: None,
                extra_cmdline: String::new(),
                console: ConsoleConfig {
                    output_capacity: 4096,
                    input_capacity: 4096,
                    input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
                },
                root_disk: None,
                output_capacity: 0,
                agent_channel: None,
                extra: Default::default(),
            },
            &mut Cursor::new(spin_elf),
        )
        .expect("start spinner for pause+drop");
        let d = Instant::now() + FAULT_DEADLINE;
        while read_guest_u64(&m, SPIN_BSP_COUNTER) == 0 || read_guest_u64(&m, AP_COUNTER_ADDR) == 0
        {
            assert!(Instant::now() < d, "spinner counters did not advance");
            thread::sleep(Duration::from_millis(1));
        }
        m.pause().expect("pause spinner before drop");
        assert!(m.is_paused());
        let t0 = Instant::now();
        drop(m);
        assert!(
            t0.elapsed() < FAULT_DEADLINE,
            "drop while paused took {:?}",
            t0.elapsed()
        );
    }
}

struct ConsoleRxGuest {
    elf: Vec<u8>,
    vq_used_addr: u64,
    irq_count_addr: u64,
    rx_buf_base: u64,
}

const CONSOLE_RX_SENTINEL: u8 = 0xa5;

fn build_console_rx_guest_elf(
    console_base: u64,
    console_irq_line: u32,
    expected_irqs: u8,
) -> ConsoleRxGuest {
    let ioapic_base = u64::from(IOAPIC_ADDR);
    let lapic_base = u64::from(LAPIC_ADDR);

    const Q_SIZE: u16 = 8;
    const RX_BUFS: usize = 4;
    const RX_BUF_LEN: u32 = 64;
    const IRQ_VECTOR: u8 = 0x40;

    const SEG_BASE: u64 = 0x20_0000;
    const SEG_LEN: usize = 0x0c000;
    const CODE_OFF: usize = 0x0000;
    const ISR_OFF: usize = 0x1000;
    const PML4_OFF: usize = 0x2000;
    const PDPT_OFF: usize = 0x3000;
    const PD0_OFF: usize = 0x4000;
    const PD3_OFF: usize = 0x5000;
    const IDT_OFF: usize = 0x6000;
    const DATA_OFF: usize = 0x7000;
    const VQ_DESC_OFF: usize = 0x8000;
    const VQ_AVAIL_OFF: usize = 0x9000;
    const VQ_USED_OFF: usize = 0xa000;
    const RX_BUF_OFF: usize = 0xb000;

    const CODE_ADDR: u64 = SEG_BASE + CODE_OFF as u64;
    const ISR_ADDR: u64 = SEG_BASE + ISR_OFF as u64;
    const PML4_ADDR: u64 = SEG_BASE + PML4_OFF as u64;
    const IDT_ADDR: u64 = SEG_BASE + IDT_OFF as u64;
    const IDTR_ADDR: u64 = SEG_BASE + DATA_OFF as u64;
    const IRQ_COUNT_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x10;
    const LAST_USED_ADDR: u64 = SEG_BASE + DATA_OFF as u64 + 0x18;
    const VQ_DESC_ADDR: u64 = SEG_BASE + VQ_DESC_OFF as u64;
    const VQ_AVAIL_ADDR: u64 = SEG_BASE + VQ_AVAIL_OFF as u64;
    const VQ_USED_ADDR: u64 = SEG_BASE + VQ_USED_OFF as u64;
    const RX_BUF_BASE: u64 = SEG_BASE + RX_BUF_OFF as u64;

    let mut seg = vec![0u8; SEG_LEN];
    init_identity_page_tables(&mut seg, PML4_OFF, PDPT_OFF, PD0_OFF, PD3_OFF, SEG_BASE);
    install_idt_gate(&mut seg, IDT_OFF, DATA_OFF, IDT_ADDR, IRQ_VECTOR, ISR_ADDR);

    for i in 0..RX_BUFS {
        let buf_off = RX_BUF_OFF + i * (RX_BUF_LEN as usize);
        seg[buf_off..buf_off + (RX_BUF_LEN as usize)].fill(CONSOLE_RX_SENTINEL);
        write_vq_desc(
            &mut seg,
            VQ_DESC_OFF,
            i,
            RX_BUF_BASE + (i as u64) * u64::from(RX_BUF_LEN),
            RX_BUF_LEN,
            VIRTQ_DESC_F_WRITE,
            0,
        );
        let avail_slot_off = VQ_AVAIL_OFF + 4 + i * 2;
        seg[avail_slot_off..avail_slot_off + 2].copy_from_slice(&(i as u16).to_le_bytes());
    }
    seg[VQ_AVAIL_OFF + 2..VQ_AVAIL_OFF + 4].copy_from_slice(&(RX_BUFS as u16).to_le_bytes());

    // Interrupt handler: require InterruptStatus == INTERRUPT_VRING, write InterruptACK,
    // require InterruptStatus == 0, emit "B:<bytes>\n" from newly used RX buffers, EOI.
    let mut isr = Asm64::new();
    isr.push(&[0x50, 0x53, 0x51, 0x52, 0x56, 0x57]); // push rax,rbx,rcx,rdx,rsi,rdi
    isr.mov_rcx_imm64(console_base);
    isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
    isr.cmp_eax_imm32(INTERRUPT_VRING);
    let jne_bad_before = isr.jne_placeholder();
    isr.mov_m32_rcx_disp_eax(REG_INTERRUPT_ACK as u32);
    isr.mov_eax_m32_rcx_disp(REG_INTERRUPT_STATUS as u32);
    isr.cmp_eax_imm32(0);
    let jne_bad_after = isr.jne_placeholder();

    isr.mov_rcx_imm64(VQ_USED_ADDR + 2);
    isr.mov_ax_m16_rcx();
    isr.mov_rdx_imm64(LAST_USED_ADDR);
    isr.mov_bx_m16_rdx();
    isr.cmp_ax_bx();
    let je_bad_used = isr.je_placeholder();
    isr.mov_rdi_rax();

    isr.emit_serial_byte(b'B');
    isr.emit_serial_byte(b':');

    let used_loop = isr.pos();
    isr.cmp_bx_di();
    let je_used_done = isr.je_placeholder();
    isr.movzx_rax_bx();
    isr.and_eax_imm8((Q_SIZE - 1) as u8);
    isr.shl_rax_imm8(3);
    isr.mov_rcx_imm64(VQ_USED_ADDR + 4);
    isr.add_rcx_rax();
    isr.mov_eax_m32_rcx_disp(0);
    isr.shl_rax_imm8(6);
    isr.mov_rsi_imm64(RX_BUF_BASE);
    isr.add_rsi_rax();
    isr.mov_eax_m32_rcx_disp(4);
    isr.mov_rcx_rax();
    isr.test_rcx_rcx();
    let je_bad_used_len = isr.je_placeholder();
    isr.mov_dx_imm16(0x3f8);
    let byte_loop = isr.pos();
    isr.mov_al_m8_rsi();
    isr.out_dx_al();
    isr.inc_rsi();
    isr.dec_rcx();
    isr.jne_back(byte_loop);
    isr.inc_bx();
    isr.jmp_back(used_loop);

    let used_done = isr.pos();
    isr.patch(je_used_done, used_done);
    isr.mov_rdx_imm64(LAST_USED_ADDR);
    isr.mov_ax_bx();
    isr.mov_m16_rdx_ax();
    // The count is in memory before the newline the host waits for.
    isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
    isr.inc_m64_rdx();
    isr.emit_serial_byte(b'\n');
    let jmp_eoi_ok = isr.jmp_placeholder();

    let bad_before = isr.pos();
    isr.patch(jne_bad_before, bad_before);
    isr.emit_serial_byte(b'!');
    isr.emit_serial_byte(b'1');
    isr.emit_serial_byte(b'\n');
    isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
    isr.mov_m64_rdx_imm32(u32::from(expected_irqs));
    let jmp_eoi_b1 = isr.jmp_placeholder();

    let bad_after = isr.pos();
    isr.patch(jne_bad_after, bad_after);
    isr.emit_serial_byte(b'!');
    isr.emit_serial_byte(b'2');
    isr.emit_serial_byte(b'\n');
    isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
    isr.mov_m64_rdx_imm32(u32::from(expected_irqs));
    let jmp_eoi_b2 = isr.jmp_placeholder();

    let bad_used = isr.pos();
    isr.patch(je_bad_used, bad_used);
    isr.patch(je_bad_used_len, bad_used);
    isr.emit_serial_byte(b'!');
    isr.emit_serial_byte(b'3');
    isr.emit_serial_byte(b'\n');
    isr.mov_rdx_imm64(IRQ_COUNT_ADDR);
    isr.mov_m64_rdx_imm32(u32::from(expected_irqs));

    let eoi_pos = isr.pos();
    isr.patch(jmp_eoi_ok, eoi_pos);
    isr.patch(jmp_eoi_b1, eoi_pos);
    isr.patch(jmp_eoi_b2, eoi_pos);
    isr.mov_rax_imm64(lapic_base);
    isr.mov_m32_rax_disp_imm32(0xb0, 0);
    isr.push(&[0x5f, 0x5e, 0x5a, 0x59, 0x5b, 0x58, 0x48, 0xcf]); // pop rdi..rax; iretq
    assert!(isr.0.len() <= 0x1000);
    seg[ISR_OFF..ISR_OFF + isr.0.len()].copy_from_slice(&isr.0);

    // Main guest code: route console IRQ, bring up virtio console RX queue, notify via
    // ioeventfd, report "R\n" on 8250, halt with interrupts enabled until `expected_irqs`
    // interrupts have run, then reset.
    let mut code = Asm64::new();
    code.emit_apic_and_ioapic_setup(
        PML4_ADDR,
        IDTR_ADDR,
        lapic_base,
        ioapic_base,
        console_irq_line,
        IRQ_VECTOR,
    );
    code.emit_virtio_blk_bringup(
        console_base,
        u32::from(Q_SIZE),
        VQ_DESC_ADDR,
        VQ_AVAIL_ADDR,
        VQ_USED_ADDR,
    );
    code.mov_m32_rax_disp_imm32(REG_QUEUE_NOTIFY as u32, 0);
    code.emit_serial_byte(b'R');
    code.emit_serial_byte(b'\n');

    code.mov_rdx_imm64(IRQ_COUNT_ADDR);
    let wait_loop = code.pos();
    code.push(&[0xfa]); // cli
    code.cmp_m64_rdx_imm8(expected_irqs);
    let jae_done = code.jae_placeholder();
    code.push(&[0xfb, 0xf4]); // sti; hlt
    code.jmp_back(wait_loop);
    let done_pos = code.pos();
    code.patch(jae_done, done_pos);
    code.push(&[0xfa]); // cli
    code.emit_kbd_reset();
    assert!(code.0.len() <= 0x1000);
    seg[CODE_OFF..CODE_OFF + code.0.len()].copy_from_slice(&code.0);

    let elf = build_elf64(
        CODE_ADDR,
        &[ElfPhdrSpec {
            p_offset: 0x200,
            p_paddr: SEG_BASE,
            p_filesz: seg.len() as u64,
            p_memsz: seg.len() as u64,
        }],
        &[(0x200, &seg)],
    );

    ConsoleRxGuest {
        elf,
        vq_used_addr: VQ_USED_ADDR,
        irq_count_addr: IRQ_COUNT_ADDR,
        rx_buf_base: RX_BUF_BASE,
    }
}

#[test]
fn console_input_reaches_guest_and_interrupt_ack_clears_status() {
    let Some(console_irq_line) = query_irq_line(0) else {
        return;
    };
    let console_base = virtio_mmio_addr(0)
        .expect("virtio-mmio address for console slot 0")
        .raw();
    let guest = build_console_rx_guest_elf(console_base, console_irq_line, 2);

    let deadline = Instant::now() + FAULT_DEADLINE;
    let mut machine = X86_64Machine::start(
        MachineConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: ConsoleConfig {
                output_capacity: 4096,
                input_capacity: 64,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: None,
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
        },
        &mut Cursor::new(guest.elf),
    )
    .expect("start console-input guest");

    assert!(
        machine.wait_serial(b"R\n", deadline),
        "guest did not report console ready on 8250 (serial={:?})",
        String::from_utf8_lossy(&machine.serial_output().snapshot())
    );

    assert_eq!(machine.write_console_input(b"first-batch"), 11);
    assert!(
        machine.wait_serial(b"B:first-batch\n", deadline),
        "guest did not report first console input batch on 8250 (serial={:?})",
        String::from_utf8_lossy(&machine.serial_output().snapshot())
    );

    assert_eq!(machine.write_console_input(b"second-batch"), 12);
    assert!(
        machine.wait_serial(b"B:second-batch\n", deadline),
        "guest did not report second console input batch on 8250 (serial={:?})",
        String::from_utf8_lossy(&machine.serial_output().snapshot())
    );

    let exit = machine.wait_exit(deadline);
    let serial_snap = machine.serial_output().snapshot();
    assert_eq!(
        exit,
        Some(MachineExit::Reset),
        "guest must end with MachineExit::Reset (serial={:?})",
        String::from_utf8_lossy(&serial_snap)
    );
    assert_eq!(
        serial_snap.as_slice(),
        b"R\nB:first-batch\nB:second-batch\n",
        "unexpected 8250 output from console-input guest"
    );
    assert_eq!(read_guest_u64(&machine, guest.irq_count_addr), 2);
    let counters = machine.exit_counters();
    assert_eq!(
        counters.queue_notify_exits, 0,
        "console input delivery must not add QueueNotify exits (counters={counters:?})"
    );
    assert!(
        counters.mmio_exits > 0,
        "console setup and InterruptACK must produce MMIO exits (counters={counters:?})"
    );
    assert_eq!(machine.write_console_input(b"after-end"), 0);
}

#[test]
fn console_input_waits_while_paused_and_delivers_on_resume() {
    let Some(console_irq_line) = query_irq_line(0) else {
        return;
    };
    let console_base = virtio_mmio_addr(0)
        .expect("virtio-mmio address for console slot 0")
        .raw();
    let guest = build_console_rx_guest_elf(console_base, console_irq_line, 2);

    const IN_CAP: usize = 16;
    let deadline = Instant::now() + FAULT_DEADLINE;
    let mut machine = X86_64Machine::start(
        MachineConfig {
            ram_bytes: MIN_RAM_BYTES,
            vcpus: 1,
            initrd: None,
            extra_cmdline: String::new(),
            console: ConsoleConfig {
                output_capacity: 4096,
                input_capacity: IN_CAP,
                input_queue_size: console::DEFAULT_INPUT_QUEUE_SIZE,
            },
            root_disk: None,
            output_capacity: 0,
            agent_channel: None,
            extra: Default::default(),
        },
        &mut Cursor::new(guest.elf),
    )
    .expect("start paused console-input guest");

    assert!(
        machine.wait_serial(b"R\n", deadline),
        "guest did not report console ready on 8250 (serial={:?})",
        String::from_utf8_lossy(&machine.serial_output().snapshot())
    );

    assert_eq!(machine.write_console_input(b"pre-pause"), 9);
    assert!(
        machine.wait_serial(b"B:pre-pause\n", deadline),
        "guest did not report pre-pause batch (serial={:?})",
        String::from_utf8_lossy(&machine.serial_output().snapshot())
    );

    machine.pause().expect("pause console-input guest");
    assert!(machine.is_paused());

    let paused_used = read_guest_u16(&machine, guest.vq_used_addr + 2);
    let paused_irqs = read_guest_u64(&machine, guest.irq_count_addr);
    let paused_serial_written = machine.serial_output().total_written();
    let paused_exits = machine.exit_counters();
    assert_eq!(paused_used, 1);
    assert_eq!(paused_irqs, 1);

    // Write past the 16-byte input ring while paused: short count, non-blocking, bounded.
    assert_eq!(machine.write_console_input(b"0123456789abcdefXXXX"), IN_CAP);
    assert_eq!(machine.write_console_input(b"more"), 0);

    let rx_buf1 = guest.rx_buf_base + 64;
    for sample in 0..4 {
        if sample > 0 {
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            read_guest_u16(&machine, guest.vq_used_addr + 2),
            paused_used,
            "RX used.idx moved while paused (sample {sample})"
        );
        assert_eq!(
            read_guest_u64(&machine, guest.irq_count_addr),
            paused_irqs,
            "IRQ count moved while paused (sample {sample})"
        );
        assert_eq!(
            machine.serial_output().total_written(),
            paused_serial_written,
            "serial output moved while paused (sample {sample})"
        );
        assert_eq!(
            machine.exit_counters(),
            paused_exits,
            "exit counters moved while paused (sample {sample})"
        );
        let mut probe = [0u8; IN_CAP];
        machine
            .read_guest_memory(GuestAddress(rx_buf1), &mut probe)
            .expect("read paused RX buffer");
        assert_eq!(
            probe, [CONSOLE_RX_SENTINEL; IN_CAP],
            "RX guest buffer changed while paused (sample {sample})"
        );
    }

    // Resume with no further host write: the 16 accepted bytes must arrive in order.
    machine.resume();
    let resume_deadline = Instant::now() + FAULT_DEADLINE;
    assert!(
        machine.wait_serial(b"B:0123456789abcdef\n", resume_deadline),
        "bytes written while paused did not arrive after resume (serial={:?})",
        String::from_utf8_lossy(&machine.serial_output().snapshot())
    );

    let exit = machine.wait_exit(resume_deadline);
    let serial_snap = machine.serial_output().snapshot();
    assert_eq!(
        exit,
        Some(MachineExit::Reset),
        "guest must end with MachineExit::Reset (serial={:?})",
        String::from_utf8_lossy(&serial_snap)
    );
    assert_eq!(
        serial_snap.as_slice(),
        b"R\nB:pre-pause\nB:0123456789abcdef\n"
    );
    assert_eq!(read_guest_u64(&machine, guest.irq_count_addr), 2);
    assert_eq!(machine.exit_counters().queue_notify_exits, 0);
    assert_eq!(machine.write_console_input(b"ended"), 0);
}
