//! A sandbox's GPU set as `rvisor-warden` is told it on its command line, and the one
//! call that connects to the sandbox's broker and installs the guest device files.
//!
//! Flags (all absent: no GPUs, and the warden does nothing GPU-related):
//!
//! - `--gpu-broker <socket>`: the `rvisor-warden-gpuio` broker started for this sandbox.
//! - `--nvidia-driver <version>`: driver version of an ABI profile (`abi`), e.g. `580.196.11`.
//! - `--nvidia-gpu <spec>`, repeatable, in guest order (`nvidia0`, `nvidia1`, ...):
//!   `minor=<host minor>,id=<RM gpu id>,uuid=GPU-<uuid>[,pci=<dddd:bb:ss.f>][,pci-id=<vvvv:dddd>][,vram=<bytes>][,model=<name>]`.
//! - `--nvidia-dev-dir <dir>`: where the broker finds the host nodes (default `/dev`).
//! - `--dxg-adapter <high:low>`, repeatable: a WSL2 `/dev/dxg` adapter LUID, hex.

use std::path::PathBuf;

use crate::abi::{DriverAbi, DriverVersion};
use crate::dxg::WinLuid;
use crate::inventory::parse_gpu_uuid;
use crate::nvidia::HostGpuConfig;

/// The GPU flags `rvisor-warden` accepts.
pub const GPU_FLAGS: [&str; 5] = [
    "--gpu-broker",
    "--nvidia-driver",
    "--nvidia-gpu",
    "--nvidia-dev-dir",
    "--dxg-adapter",
];

/// The GPU flags as given, before [`Self::resolve`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GpuFlags {
    broker: Option<String>,
    nvidia_driver: Option<String>,
    nvidia_dev_dir: Option<String>,
    nvidia_gpus: Vec<String>,
    dxg_adapters: Vec<String>,
}

/// What a sandbox with GPUs is given.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxGpus {
    pub broker: PathBuf,
    pub devices: SandboxDevices,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SandboxDevices {
    Nvidia {
        driver: String,
        dev_dir: String,
        gpus: Vec<HostGpuConfig>,
    },
    Dxg {
        adapters: Vec<WinLuid>,
    },
}

impl GpuFlags {
    /// Record `flag value`; `flag` must be one of [`GPU_FLAGS`].
    pub fn set(&mut self, flag: &str, value: String) -> Result<(), String> {
        let slot = match flag {
            "--gpu-broker" => &mut self.broker,
            "--nvidia-driver" => &mut self.nvidia_driver,
            "--nvidia-dev-dir" => &mut self.nvidia_dev_dir,
            "--nvidia-gpu" => {
                self.nvidia_gpus.push(value);
                return Ok(());
            }
            "--dxg-adapter" => {
                self.dxg_adapters.push(value);
                return Ok(());
            }
            _ => return Err(format!("`{flag}` is not a GPU flag")),
        };
        if slot.replace(value).is_some() {
            return Err(format!("duplicate flag `{flag}`"));
        }
        Ok(())
    }

    /// Check the flags and build the sandbox's GPU set; `None` when no GPU flag was given.
    pub fn resolve(self) -> Result<Option<SandboxGpus>, String> {
        let nvidia = self.nvidia_driver.is_some()
            || self.nvidia_dev_dir.is_some()
            || !self.nvidia_gpus.is_empty();
        let dxg = !self.dxg_adapters.is_empty();
        let Some(broker) = self.broker else {
            if nvidia || dxg {
                return Err("GPU flags need `--gpu-broker <socket>`".into());
            }
            return Ok(None);
        };
        let devices = match (nvidia, dxg) {
            (false, false) => {
                return Err("`--gpu-broker` needs `--nvidia-gpu` or `--dxg-adapter`".into());
            }
            (true, true) => return Err("a sandbox gets NVIDIA GPUs or /dev/dxg, not both".into()),
            (true, false) => {
                nvidia_devices(self.nvidia_driver, self.nvidia_dev_dir, &self.nvidia_gpus)?
            }
            (false, true) => SandboxDevices::Dxg {
                adapters: self
                    .dxg_adapters
                    .iter()
                    .map(|s| parse_luid(s))
                    .collect::<Result<_, _>>()?,
            },
        };
        Ok(Some(SandboxGpus {
            broker: PathBuf::from(broker),
            devices,
        }))
    }
}

fn nvidia_devices(
    driver: Option<String>,
    dev_dir: Option<String>,
    specs: &[String],
) -> Result<SandboxDevices, String> {
    let driver = driver.ok_or("`--nvidia-gpu` needs `--nvidia-driver <version>`")?;
    let version = DriverVersion::parse(&driver).map_err(|e| format!("`--nvidia-driver`: {e}"))?;
    DriverAbi::for_version(version, false).map_err(|e| format!("`--nvidia-driver`: {e}"))?;
    if specs.is_empty() {
        return Err("`--nvidia-driver` needs at least one `--nvidia-gpu`".into());
    }
    let dev_dir = dev_dir.unwrap_or_else(|| "/dev".into());
    if !dev_dir.starts_with('/') {
        return Err("`--nvidia-dev-dir` must be absolute".into());
    }
    let gpus: Vec<HostGpuConfig> = specs
        .iter()
        .map(|s| parse_nvidia_gpu(s, &driver).map_err(|e| format!("`--nvidia-gpu {s}`: {e}")))
        .collect::<Result<_, _>>()?;
    for (i, gpu) in gpus.iter().enumerate() {
        if gpus[..i].iter().any(|g| g.host_minor == gpu.host_minor) {
            return Err(format!(
                "`--nvidia-gpu`: minor {} given twice",
                gpu.host_minor
            ));
        }
    }
    Ok(SandboxDevices::Nvidia {
        driver,
        dev_dir: dev_dir.trim_end_matches('/').to_owned(),
        gpus,
    })
}

fn parse_nvidia_gpu(spec: &str, driver: &str) -> Result<HostGpuConfig, String> {
    let mut gpu = HostGpuConfig {
        host_minor: u32::MAX,
        host_gpu_id: 0,
        pci_domain: 0,
        pci_bus: 0,
        pci_slot: 0,
        pci_function: 0,
        pci_vendor_id: 0x10DE,
        pci_device_id: 0,
        model_name: String::new(),
        driver_version: driver.to_owned(),
        uuid: crate::nvidia::GpuUuid([0; 16]),
        total_vram_bytes: 0,
        mig_slice: None,
    };
    let (mut id, mut uuid) = (false, false);
    for field in spec.split(',') {
        let (key, val) = field
            .split_once('=')
            .ok_or_else(|| format!("`{field}` is not key=value"))?;
        let bad = || format!("bad {key} `{val}`");
        match key {
            "minor" => gpu.host_minor = val.parse().map_err(|_| bad())?,
            "id" => {
                gpu.host_gpu_id = parse_u32(val).ok_or_else(bad)?;
                id = true;
            }
            "uuid" => {
                gpu.uuid = parse_gpu_uuid(val).ok_or_else(bad)?;
                uuid = true;
            }
            "pci" => {
                (gpu.pci_domain, gpu.pci_bus, gpu.pci_slot, gpu.pci_function) =
                    parse_pci(val).ok_or_else(bad)?;
            }
            "pci-id" => {
                let (v, d) = val.split_once(':').ok_or_else(bad)?;
                gpu.pci_vendor_id = u16::from_str_radix(v, 16).map_err(|_| bad())?;
                gpu.pci_device_id = u16::from_str_radix(d, 16).map_err(|_| bad())?;
            }
            "vram" => gpu.total_vram_bytes = val.parse().map_err(|_| bad())?,
            "model" => gpu.model_name = val.to_owned(),
            _ => return Err(format!("unknown key `{key}`")),
        }
    }
    if gpu.host_minor >= 255 || !id || !uuid {
        return Err("needs minor=<0..254>, id=<gpu id> and uuid=GPU-<uuid>".into());
    }
    Ok(gpu)
}

fn parse_u32(s: &str) -> Option<u32> {
    match s.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => s.parse().ok(),
    }
}

fn parse_pci(s: &str) -> Option<(u32, u8, u8, u8)> {
    let (domain, rest) = s.split_once(':')?;
    let (bus, rest) = rest.split_once(':')?;
    let (slot, function) = rest.split_once('.')?;
    Some((
        u32::from_str_radix(domain, 16).ok()?,
        u8::from_str_radix(bus, 16).ok()?,
        u8::from_str_radix(slot, 16).ok()?,
        u8::from_str_radix(function, 16).ok()?,
    ))
}

/// Parse a LUID written `<high>:<low>` in hex.
pub fn parse_luid(s: &str) -> Result<WinLuid, String> {
    let bad = || format!("`--dxg-adapter {s}`: expected <high>:<low> in hex");
    let (high, low) = s.split_once(':').ok_or_else(bad)?;
    let b = u32::from_str_radix(high, 16).map_err(|_| bad())?;
    let a = u32::from_str_radix(low, 16).map_err(|_| bad())?;
    Ok(WinLuid::new(a, b))
}

#[cfg(target_os = "linux")]
mod install {
    use std::sync::Arc;

    use rvisor_kernel_fs::{Filesystem, Vfs};
    use rvisor_kernel_table::RegisteredThread;

    use super::{SandboxDevices, SandboxGpus};
    use crate::broker_transport::GpuioBrokerTransport;
    use crate::chardev::{install_dxg_device, install_nvidia_devices};
    use crate::dxg::{DXG_DEVICE_PATH, DxgProxy, probe_host_adapters};
    use crate::nvidia::NvidiaProxy;
    use crate::passthrough::{BrokerTransport, CapabilityMask, PassthroughFd};

    const O_RDWR: u32 = 2;

    impl SandboxGpus {
        /// Attach to the broker as the active warden, check that it opens every assigned
        /// node (or holds every assigned `/dev/dxg` adapter), then create the device files in
        /// `dev`. Any failure leaves no device file the guest could see.
        pub fn install(
            &self,
            vfs: &Vfs,
            thread: &RegisteredThread,
            dev: &Filesystem,
        ) -> Result<(), String> {
            let broker = self.broker.display();
            let transport = GpuioBrokerTransport::attach_active(&self.broker)
                .map_err(|e| format!("cannot attach to GPU broker {broker}: {e}"))?;
            match &self.devices {
                SandboxDevices::Nvidia {
                    driver,
                    dev_dir,
                    gpus,
                } => {
                    let proxy = NvidiaProxy::with_driver_version_str(
                        transport,
                        gpus.clone(),
                        CapabilityMask::DEFAULT_COMPUTE,
                        driver,
                        false,
                    )
                    .map_err(|e| format!("NVIDIA driver {driver}: {e}"))?
                    .with_dev_dir(dev_dir.as_str());
                    let probe = |what: String, opened: Result<PassthroughFd, _>| {
                        let fd = opened.map_err(|e| {
                            format!("GPU broker {broker} does not open {what}: {e}")
                        })?;
                        proxy
                            .close_fd(fd.guest_fd)
                            .map(|_| ())
                            .map_err(|e| e.to_string())
                    };
                    probe(format!("{dev_dir}/nvidiactl"), proxy.open_ctl(O_RDWR))?;
                    probe(format!("{dev_dir}/nvidia-uvm"), proxy.open_uvm(O_RDWR))?;
                    for gpu in proxy.assigned_gpus() {
                        let what = format!("{dev_dir}/nvidia{}", gpu.host_minor);
                        probe(what, proxy.open_gpu(gpu.virtual_index, O_RDWR))?;
                    }
                    install_nvidia_devices(vfs, thread, dev, Arc::new(proxy))
                        .map_err(|e| format!("cannot create NVIDIA device files: {e:?}"))
                }
                SandboxDevices::Dxg { adapters } => {
                    let fd = transport
                        .open_device(DXG_DEVICE_PATH, O_RDWR)
                        .map_err(|e| format!("GPU broker {broker} does not open /dev/dxg: {e}"))?;
                    let host = probe_host_adapters(&transport, fd);
                    let _ = transport.close_fd(fd);
                    let host = host.map_err(|e| format!("cannot list /dev/dxg adapters: {e}"))?;
                    if let Some(missing) = adapters
                        .iter()
                        .find(|want| !host.iter().any(|h| h.luid == **want))
                    {
                        return Err(format!(
                            "/dev/dxg adapter {:08x}:{:08x} is not on this host",
                            missing.b, missing.a
                        ));
                    }
                    let proxy = DxgProxy::new(transport, adapters.clone());
                    install_dxg_device(vfs, thread, dev, Arc::new(proxy))
                        .map_err(|e| format!("cannot create /dev/dxg: {e:?}"))
                }
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl SandboxGpus {
    /// The broker runs on Linux only.
    pub fn install(
        &self,
        _vfs: &rvisor_kernel_fs::Vfs,
        _thread: &rvisor_kernel_table::RegisteredThread,
        _dev: &rvisor_kernel_fs::Filesystem,
    ) -> Result<(), String> {
        Err("GPU sandboxes need a Linux host".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(pairs: &[(&str, &str)]) -> Result<Option<SandboxGpus>, String> {
        let mut f = GpuFlags::default();
        for (k, v) in pairs {
            f.set(k, (*v).to_owned())?;
        }
        f.resolve()
    }

    const UUID: &str = "GPU-01020304-0506-0708-090a-0b0c0d0e0f10";

    #[test]
    fn no_gpu_flags_means_no_gpus() {
        assert_eq!(flags(&[]), Ok(None));
    }

    #[test]
    fn nvidia_gpu_spec_parses_every_field() {
        let spec = format!(
            "minor=3,id=0x300,uuid={UUID},pci=0000:03:00.0,pci-id=10de:2b85,vram=34359738368,model=RTX"
        );
        let got = flags(&[
            ("--gpu-broker", "/run/b.sock"),
            ("--nvidia-driver", "580.196.11"),
            ("--nvidia-gpu", &spec),
            ("--nvidia-dev-dir", "/host/dev/"),
        ])
        .unwrap()
        .unwrap();
        let SandboxDevices::Nvidia {
            driver,
            dev_dir,
            gpus,
        } = got.devices
        else {
            panic!("expected NVIDIA devices");
        };
        assert_eq!(
            (driver.as_str(), dev_dir.as_str()),
            ("580.196.11", "/host/dev")
        );
        let g = &gpus[0];
        assert_eq!((g.host_minor, g.host_gpu_id, g.pci_bus), (3, 0x300, 3));
        assert_eq!((g.pci_vendor_id, g.pci_device_id), (0x10DE, 0x2B85));
        assert_eq!(g.uuid.0[0], 1);
        assert_eq!(
            (g.total_vram_bytes, g.model_name.as_str()),
            (32 << 30, "RTX")
        );
    }

    #[test]
    fn dxg_adapter_parses_high_then_low() {
        let got = flags(&[("--gpu-broker", "/b"), ("--dxg-adapter", "1:abc")])
            .unwrap()
            .unwrap();
        assert_eq!(
            got.devices,
            SandboxDevices::Dxg {
                adapters: vec![WinLuid::new(0xABC, 1)]
            }
        );
    }

    #[test]
    fn inconsistent_gpu_flags_are_refused() {
        let gpu = format!("minor=0,id=1,uuid={UUID}");
        let cases: &[&[(&str, &str)]] = &[
            &[("--nvidia-gpu", &gpu)],
            &[("--gpu-broker", "/b")],
            &[("--gpu-broker", "/b"), ("--nvidia-gpu", &gpu)],
            &[
                ("--gpu-broker", "/b"),
                ("--nvidia-driver", "1.2.3"),
                ("--nvidia-gpu", &gpu),
            ],
            &[("--gpu-broker", "/b"), ("--nvidia-driver", "580.196.11")],
            &[
                ("--gpu-broker", "/b"),
                ("--nvidia-driver", "580.196.11"),
                ("--nvidia-gpu", &gpu),
                ("--nvidia-gpu", &gpu),
            ],
            &[
                ("--gpu-broker", "/b"),
                ("--nvidia-driver", "580.196.11"),
                ("--nvidia-gpu", "minor=0,id=1"),
            ],
            &[
                ("--gpu-broker", "/b"),
                ("--nvidia-driver", "580.196.11"),
                ("--nvidia-gpu", &gpu),
                ("--dxg-adapter", "0:1"),
            ],
            &[
                ("--gpu-broker", "/b"),
                ("--nvidia-driver", "580.196.11"),
                ("--nvidia-gpu", &gpu),
                ("--nvidia-dev-dir", "dev"),
            ],
            &[("--gpu-broker", "/b"), ("--dxg-adapter", "zz")],
            &[("--gpu-broker", "/b"), ("--gpu-broker", "/c")],
        ];
        for case in cases {
            assert!(flags(case).is_err(), "accepted {case:?}");
        }
    }
}
