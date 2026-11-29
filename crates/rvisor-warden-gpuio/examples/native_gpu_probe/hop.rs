//! Same-run latency of one ioctl issued directly vs. through the broker (SHM ring, UDS).

use std::io;
use std::time::Instant;

use rvisor_warden_gpuio::{BrokerClient, BrokerFd};

use crate::issuer::broker_err;
use crate::sys;

const WARMUP: usize = 200;

/// One ioctl to time: its struct, an optional nested buffer, and where its status lives.
pub struct HopSpec {
    pub request: u64,
    pub arg: Vec<u8>,
    pub nested: Option<(usize, Vec<u8>)>,
    pub status_at: Option<usize>,
}

#[derive(Clone, Copy)]
pub struct Stats {
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub mean: f64,
}

pub fn stats(mut ns: Vec<u64>) -> Stats {
    ns.sort_unstable();
    let n = ns.len().max(1);
    let pct = |p: f64| ns[((n as f64 * p) as usize).min(n - 1)] as f64 / 1000.0;
    let sum: u128 = ns.iter().map(|&v| u128::from(v)).sum();
    Stats {
        p50: pct(0.50),
        p95: pct(0.95),
        p99: pct(0.99),
        mean: sum as f64 / n as f64 / 1000.0,
    }
}

fn time_calls(iters: usize, mut call: impl FnMut() -> io::Result<()>) -> io::Result<Stats> {
    for _ in 0..WARMUP {
        call()?;
    }
    let mut ns = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t = Instant::now();
        call()?;
        ns.push(t.elapsed().as_nanos() as u64);
    }
    Ok(stats(ns))
}

fn check_status(buf: &[u8], status_at: Option<usize>) -> io::Result<()> {
    let Some(at) = status_at else { return Ok(()) };
    let st = u32::from_le_bytes(buf[at..at + 4].try_into().unwrap());
    if st == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!("NV status {st:#x}")))
    }
}

fn time_direct(fd: i32, spec: &HopSpec, iters: usize) -> io::Result<Stats> {
    let mut arg = spec.arg.clone();
    let mut nested = spec.nested.clone();
    if let Some((at, buf)) = nested.as_mut() {
        let ptr = buf.as_mut_ptr() as usize as u64;
        arg[*at..*at + 8].copy_from_slice(&ptr.to_le_bytes());
    }
    time_calls(iters, || {
        // SAFETY: `arg` holds the struct for `spec.request`; its nested pointer targets
        // `nested`, which lives across the whole loop and is only read between calls.
        unsafe { sys::ioctl(fd, spec.request, arg.as_mut_ptr().cast())? };
        check_status(&arg, spec.status_at)
    })
}

fn time_broker(
    client: &BrokerClient,
    fd: i32,
    spec: &HopSpec,
    iters: usize,
    uds: bool,
) -> io::Result<Stats> {
    let nested_off = spec.arg.len().next_multiple_of(64);
    let total = nested_off + spec.nested.as_ref().map_or(0, |(_, b)| b.len());
    let mut lease = client.arena().alloc(total).map_err(broker_err)?;
    let mut arg = spec.arg.clone();
    if let Some((at, buf)) = &spec.nested {
        let va = lease.broker_va_at(nested_off).map_err(broker_err)?;
        arg[*at..*at + 8].copy_from_slice(&va.to_le_bytes());
        lease.write(nested_off, buf).map_err(broker_err)?;
    }
    lease.write(0, &arg).map_err(broker_err)?;
    let bfd = BrokerFd(fd as u32);
    let mut head = vec![0u8; spec.arg.len()];
    time_calls(iters, || {
        if uds {
            client.ioctl_via_uds(bfd, spec.request, lease.offset() as u64, total as u32)
        } else {
            client.ioctl_with_lease(bfd, spec.request, &lease)
        }
        .map_err(broker_err)?;
        lease.read(0, &mut head).map_err(broker_err)?;
        check_status(&head, spec.status_at)
    })
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// Prints per-round and summary rows for direct, broker SHM ring and broker UDS.
#[allow(clippy::too_many_arguments)]
pub fn measure(
    label: &str,
    rounds: usize,
    iters: usize,
    direct_fd: i32,
    direct_spec: &HopSpec,
    client: &BrokerClient,
    broker_fd: i32,
    broker_spec: &HopSpec,
) -> io::Result<()> {
    let names = ["direct", "broker_shm_ring", "broker_uds"];
    let mut per: [Vec<Stats>; 3] = Default::default();
    for round in 1..=rounds {
        let row = [
            time_direct(direct_fd, direct_spec, iters)?,
            time_broker(client, broker_fd, broker_spec, iters, false)?,
            time_broker(client, broker_fd, broker_spec, iters, true)?,
        ];
        for (i, s) in row.iter().enumerate() {
            println!(
                "  hop {label} round={round}/{rounds} n={iters} {:<16} p50={:.2}us p95={:.2}us p99={:.2}us mean={:.2}us",
                names[i], s.p50, s.p95, s.p99, s.mean
            );
            per[i].push(*s);
        }
    }
    let base = median(per[0].iter().map(|s| s.p50).collect());
    for (i, rows) in per.iter().enumerate() {
        let p50s: Vec<f64> = rows.iter().map(|s| s.p50).collect();
        let lo = p50s.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = p50s.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let p50 = median(p50s);
        println!(
            "  hop {label} summary {:<16} median_p50={p50:.2}us p50_spread={lo:.2}..{hi:.2}us median_p95={:.2}us median_p99={:.2}us delta_vs_direct={:+.2}us",
            names[i],
            median(rows.iter().map(|s| s.p95).collect()),
            median(rows.iter().map(|s| s.p99).collect()),
            p50 - base
        );
    }
    Ok(())
}
