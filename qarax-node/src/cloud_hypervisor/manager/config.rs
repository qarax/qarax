use super::*;

impl VmManager {
    /// Convert proto VmConfig to SDK VmConfig
    pub(super) fn proto_to_sdk_config(
        &self,
        config: &ProtoVmConfig,
    ) -> Result<VmConfig, VmManagerError> {
        // Build payload config (required)
        let payload = config
            .payload
            .as_ref()
            .map(Self::proto_payload_to_sdk)
            .unwrap_or_else(|| PayloadConfig {
                firmware: None,
                kernel: None,
                cmdline: None,
                initramfs: None,
                igvm: None,
                host_data: None,
            });

        let mut sdk_config = VmConfig::new(payload);

        // CPU config
        if let Some(cpus) = &config.cpus {
            sdk_config.cpus = Some(Box::new(Self::proto_cpus_to_sdk(cpus)?));
        }

        // Memory config
        if let Some(memory) = &config.memory {
            sdk_config.memory = Some(Box::new(Self::proto_memory_to_sdk(memory)));
        }

        // Disks
        if !config.disks.is_empty() {
            sdk_config.disks = Some(
                config
                    .disks
                    .iter()
                    .map(Self::proto_disk_to_sdk)
                    .collect::<Result<_, _>>()?,
            );
        }

        if !config.pmem.is_empty() {
            sdk_config.pmem = Some(config.pmem.iter().map(Self::proto_pmem_to_sdk).collect());
        }

        if !config.rate_limit_groups.is_empty() {
            sdk_config.rate_limit_groups = Some(
                config
                    .rate_limit_groups
                    .iter()
                    .map(|group| {
                        let limiter = group.config.as_ref().ok_or_else(|| {
                            VmManagerError::InvalidConfig(format!(
                                "rate limit group {} has no limiter",
                                group.id
                            ))
                        })?;
                        Ok(models::RateLimitGroupConfig {
                            id: group.id.clone(),
                            rate_limiter_config: Box::new(Self::proto_rate_limiter_to_sdk(limiter)),
                        })
                    })
                    .collect::<Result<_, VmManagerError>>()?,
            );
        }

        // Networks
        if !config.networks.is_empty() {
            sdk_config.net = Some(
                config
                    .networks
                    .iter()
                    .map(Self::proto_net_to_sdk)
                    .collect::<Result<_, _>>()?,
            );
        }

        // RNG
        if let Some(rng) = &config.rng {
            sdk_config.rng = Some(Box::new(Self::proto_rng_to_sdk(rng)));
        }

        // Serial console
        if let Some(serial) = &config.serial {
            sdk_config.serial = Some(Box::new(Self::proto_serial_to_sdk(serial)));
        }

        // Console
        if let Some(console) = &config.console {
            sdk_config.console = Some(Box::new(Self::proto_console_to_sdk(console)));
        }

        // VFIO devices (GPU passthrough)
        if !config.devices.is_empty() {
            sdk_config.devices = Some(
                config
                    .devices
                    .iter()
                    .map(Self::proto_vfio_device_to_sdk)
                    .collect::<Result<_, _>>()?,
            );
        }

        // Virtio-vsock guest-agent channel
        if let Some(vsock) = &config.vsock {
            sdk_config.vsock = Some(Box::new(Self::proto_vsock_to_sdk(vsock)?));
        }

        // A balloon that never inflates, for its free page reporting: the
        // guest reports the pages it frees and Cloud Hypervisor drops them, so
        // a VM holds the memory it uses, not the most it has ever used.
        sdk_config.balloon = Some(Box::new(models::BalloonConfig {
            free_page_reporting: Some(true),
            ..models::BalloonConfig::new(0)
        }));

        // NUMA placement (optional)
        if let Some(placement) = &config.numa_placement {
            Self::apply_numa_placement(&mut sdk_config, placement);
        }

        Ok(sdk_config)
    }

    /// Apply NUMA placement constraints to the SDK VmConfig.
    ///
    /// Sets up:
    /// - `cpus.affinity`: per-vCPU host CPU pinning
    /// - `memory.zones`: one zone per NUMA node pinned to the correct host node
    /// - `numa`: single guest NUMA node 0 owning all vCPUs and memory zones
    pub(super) fn apply_numa_placement(sdk_config: &mut VmConfig, placement: &ProtoNumaPlacement) {
        // CPU affinity
        if !placement.cpu_pinning.is_empty() {
            let cpus = sdk_config.cpus.get_or_insert_with(|| {
                Box::new(CpusConfig {
                    boot_vcpus: 1,
                    max_vcpus: 1,
                    ..Default::default()
                })
            });
            cpus.affinity = Some(
                placement
                    .cpu_pinning
                    .iter()
                    .map(|p| CpuAffinity {
                        vcpu: p.vcpu,
                        host_cpus: p.host_cpus.clone(),
                    })
                    .collect(),
            );
        }

        // Memory zones pinned to the NUMA node(s)
        if !placement.host_numa_node_ids.is_empty() {
            let memory = sdk_config.memory.get_or_insert_with(|| {
                Box::new(MemoryConfig {
                    size: 0,
                    ..Default::default()
                })
            });

            let total_size = memory.size;
            let n = placement.host_numa_node_ids.len() as i64;
            let (zone_size, remainder) = if n > 0 {
                (total_size / n, total_size % n)
            } else {
                (total_size, 0)
            };

            // Preserve memory flags from base config
            let shared = memory.shared;
            let hugepages = memory.hugepages;
            let hugepage_size = memory.hugepage_size;
            let mergeable = memory.mergeable;
            let prefault = memory.prefault;

            let zones: Vec<MemoryZoneConfig> = placement
                .host_numa_node_ids
                .iter()
                .enumerate()
                .map(|(i, &node_id)| MemoryZoneConfig {
                    id: format!("zone{}", i),
                    size: if i == 0 {
                        zone_size + remainder
                    } else {
                        zone_size
                    },
                    host_numa_node: Some(node_id),
                    shared,
                    hugepages,
                    hugepage_size,
                    mergeable,
                    prefault,
                    ..Default::default()
                })
                .collect();

            // When zones are used, CH expects memory.size = 0 and zones provide the total.
            memory.size = 0;
            memory.zones = Some(zones);
        }

        // Guest NUMA topology: advertise a single node 0 containing all vCPUs
        if !placement.memory_zone_ids.is_empty() || !placement.cpu_pinning.is_empty() {
            let boot_vcpus = sdk_config.cpus.as_ref().map(|c| c.boot_vcpus).unwrap_or(1);
            let zone_ids = placement.memory_zone_ids.clone();

            sdk_config.numa = Some(vec![NumaConfig {
                guest_numa_id: 0,
                cpus: Some((0..boot_vcpus).collect()),
                memory_zones: if zone_ids.is_empty() {
                    None
                } else {
                    Some(zone_ids)
                },
                distances: None,
                pci_segments: None,
                device_id: None,
            }]);
        }
    }

    pub(super) fn proto_cpus_to_sdk(cpus: &ProtoCpusConfig) -> Result<CpusConfig, VmManagerError> {
        Ok(CpusConfig {
            boot_vcpus: cpus.boot_vcpus,
            max_vcpus: cpus.max_vcpus,
            topology: cpus
                .topology
                .as_ref()
                .map(|t| Self::proto_topology_to_sdk(t).map(Box::new))
                .transpose()?,
            kvm_hyperv: cpus.kvm_hyperv,
            max_phys_bits: cpus.max_phys_bits,
            ..Default::default()
        })
    }

    /// Cloud Hypervisor needs all four counts of a topology; the API lets a
    /// caller leave any of them out.
    fn proto_topology_to_sdk(
        topology: &ProtoCpuTopology,
    ) -> Result<models::CpuTopology, VmManagerError> {
        match (
            topology.threads_per_core,
            topology.cores_per_die,
            topology.dies_per_package,
            topology.packages,
        ) {
            (Some(threads_per_core), Some(cores_per_die), Some(dies_per_package), Some(packages)) => {
                Ok(models::CpuTopology {
                    threads_per_core,
                    cores_per_die,
                    dies_per_package,
                    packages,
                })
            }
            _ => Err(VmManagerError::InvalidConfig(
                "a CPU topology needs threads_per_core, cores_per_die, dies_per_package and packages"
                    .into(),
            )),
        }
    }

    pub(super) fn proto_memory_to_sdk(memory: &ProtoMemoryConfig) -> MemoryConfig {
        MemoryConfig {
            size: memory.size,
            hotplug_size: memory.hotplug_size,
            mergeable: memory.mergeable,
            shared: memory.shared,
            hugepages: memory.hugepages,
            hugepage_size: memory.hugepage_size,
            prefault: memory.prefault,
            thp: memory.thp,
            ..Default::default()
        }
    }

    fn proto_payload_to_sdk(payload: &ProtoPayloadConfig) -> PayloadConfig {
        PayloadConfig {
            firmware: payload.firmware.clone(),
            kernel: payload.kernel.clone(),
            cmdline: payload.cmdline.clone(),
            initramfs: payload.initramfs.clone(),
            igvm: None,
            host_data: None,
        }
    }

    /// Cloud Hypervisor's image type for `disk`. Always explicit: left to
    /// autodetect, CH refuses writes to sector 0 of a raw image, which breaks
    /// ext4 superblock updates.
    pub(super) fn image_type_to_sdk(format: ProtoImageFormat, path: Option<&str>) -> ImageType {
        let format = match path {
            Some(path) => crate::disk_image::recorded_or_probed(format, Path::new(path)),
            None => format,
        };
        match format {
            ProtoImageFormat::Qcow2 => ImageType::Qcow2,
            _ => ImageType::Raw,
        }
    }

    pub(super) fn proto_disk_to_sdk(
        disk: &ProtoDiskConfig,
    ) -> Result<models::DiskConfig, VmManagerError> {
        Ok(models::DiskConfig {
            path: disk.path.clone(),
            readonly: disk.readonly,
            direct: disk.direct,
            num_queues: Self::num_queues_to_sdk(disk.num_queues)?,
            queue_size: disk.queue_size,
            vhost_user: disk.vhost_user,
            vhost_socket: disk.vhost_socket.clone(),
            rate_limiter_config: disk
                .rate_limiter
                .as_ref()
                .map(|r| Box::new(Self::proto_rate_limiter_to_sdk(r))),
            pci_segment: Self::pci_segment_to_sdk(disk.pci_segment)?,
            id: Some(disk.id.clone()),
            serial: disk.serial.clone(),
            rate_limit_group: disk.rate_limit_group.clone(),
            image_type: Some(Self::image_type_to_sdk(
                disk.image_format(),
                disk.path.as_deref(),
            )),
            ..Default::default()
        })
    }

    /// A file the guest maps read-only: Cloud Hypervisor maps it private
    /// (`discard_writes`), so the guest's writes stay in its own copy and the
    /// file, which other VMs may map too, is never written.
    fn proto_pmem_to_sdk(pmem: &crate::rpc::node::PmemConfig) -> models::PmemConfig {
        models::PmemConfig {
            id: Some(pmem.id.clone()),
            discard_writes: Some(true),
            ..models::PmemConfig::new(pmem.path.clone())
        }
    }

    pub(super) fn proto_net_to_sdk(
        net: &ProtoNetConfig,
    ) -> Result<models::NetConfig, VmManagerError> {
        Ok(models::NetConfig {
            tap: net.tap.clone(),
            ip: net.ip.clone(),
            mask: net.mask.clone(),
            mac: net.mac.clone(),
            host_mac: net.host_mac.clone(),
            mtu: net.mtu,
            iommu: Self::iommu_to_sdk(net.iommu),
            num_queues: Self::num_queues_to_sdk(net.num_queues)?,
            queue_size: net.queue_size,
            vhost_user: net.vhost_user,
            vhost_socket: net.vhost_socket.clone(),
            vhost_mode: net.vhost_mode.map(|m| {
                if m == ProtoVhostMode::Server as i32 {
                    models::net_config::VhostMode::Server
                } else {
                    models::net_config::VhostMode::Client
                }
            }),
            id: Some(net.id.clone()),
            pci_segment: Self::pci_segment_to_sdk(net.pci_segment)?,
            rate_limiter_config: net
                .rate_limiter
                .as_ref()
                .map(|r| Box::new(Self::proto_rate_limiter_to_sdk(r))),
            offload_tso: net.offload_tso,
            offload_ufo: net.offload_ufo,
            offload_csum: net.offload_csum,
            ..Default::default()
        })
    }

    fn proto_rng_to_sdk(rng: &ProtoRngConfig) -> models::RngConfig {
        models::RngConfig {
            src: rng.src.clone(),
            iommu: Self::iommu_to_sdk(rng.iommu),
            ..Default::default()
        }
    }

    fn proto_console_mode_to_sdk(mode: i32) -> ConsoleMode {
        match ProtoConsoleMode::try_from(mode) {
            Ok(ProtoConsoleMode::Off) => ConsoleMode::Off,
            Ok(ProtoConsoleMode::Pty) => ConsoleMode::Pty,
            Ok(ProtoConsoleMode::Tty) => ConsoleMode::Tty,
            Ok(ProtoConsoleMode::File) => ConsoleMode::File,
            Ok(ProtoConsoleMode::Socket) => ConsoleMode::Socket,
            Ok(ProtoConsoleMode::Null) => ConsoleMode::Null,
            _ => ConsoleMode::Null,
        }
    }

    pub(super) fn proto_console_to_sdk(console: &ProtoConsoleConfig) -> models::ConsoleConfig {
        models::ConsoleConfig {
            file: console.file.clone(),
            socket: console.socket.clone(),
            mode: Self::proto_console_mode_to_sdk(console.mode),
            iommu: Self::iommu_to_sdk(console.iommu),
            ..Default::default()
        }
    }

    /// The serial port isn't a virtio device, so it has no `iommu` setting.
    pub(super) fn proto_serial_to_sdk(serial: &ProtoConsoleConfig) -> models::SerialConfig {
        models::SerialConfig {
            file: serial.file.clone(),
            socket: serial.socket.clone(),
            tcp: None,
            mode: Self::proto_console_mode_to_sdk(serial.mode),
        }
    }

    pub(super) fn proto_vsock_to_sdk(
        vsock: &ProtoVsockConfig,
    ) -> Result<SdkVsockConfig, VmManagerError> {
        let cid = vsock
            .cid
            .ok_or_else(|| VmManagerError::InvalidConfig("vsock.cid is required".into()))?;
        let socket = vsock
            .socket
            .clone()
            .ok_or_else(|| VmManagerError::InvalidConfig("vsock.socket is required".into()))?;

        Ok(SdkVsockConfig {
            cid,
            socket,
            iommu: Self::iommu_to_sdk(vsock.iommu),
            pci_segment: Self::pci_segment_to_sdk(vsock.pci_segment)?,
            id: vsock.id.clone(),
            ..Default::default()
        })
    }

    pub(super) fn proto_vfio_device_to_sdk(
        device: &ProtoVfioDeviceConfig,
    ) -> Result<models::DeviceConfig, VmManagerError> {
        Ok(models::DeviceConfig {
            path: Some(device.path.clone()),
            iommu: Self::iommu_to_sdk(device.iommu),
            pci_segment: Self::pci_segment_to_sdk(device.pci_segment)?,
            id: Some(device.id.clone()),
            ..Default::default()
        })
    }

    /// Cloud Hypervisor 54 replaced the boolean `iommu` device flag with the
    /// IOMMU to attach the device to. qarax only exposes on/off, and "on" has
    /// always meant virtio-iommu.
    fn iommu_to_sdk(iommu: Option<bool>) -> Option<IommuType> {
        iommu.map(|on| {
            if on {
                IommuType::Virtio
            } else {
                IommuType::Off
            }
        })
    }

    /// The API carries PCI segments as i32, Cloud Hypervisor as i16. Reject
    /// values that don't fit instead of wrapping them onto another segment.
    pub(super) fn num_queues_to_sdk(queues: Option<i32>) -> Result<Option<u16>, VmManagerError> {
        queues
            .map(|q| {
                u16::try_from(q).map_err(|_| {
                    VmManagerError::InvalidConfig(format!("num_queues {q} is out of range"))
                })
            })
            .transpose()
    }

    pub(super) fn pci_segment_to_sdk(segment: Option<i32>) -> Result<Option<i16>, VmManagerError> {
        segment
            .map(|s| {
                i16::try_from(s).map_err(|_| {
                    VmManagerError::InvalidConfig(format!("pci_segment {s} is out of range"))
                })
            })
            .transpose()
    }

    fn proto_rate_limiter_to_sdk(
        rate_limiter: &ProtoRateLimiterConfig,
    ) -> models::RateLimiterConfig {
        models::RateLimiterConfig {
            bandwidth: rate_limiter
                .bandwidth
                .as_ref()
                .map(|b| Box::new(Self::proto_token_bucket_to_sdk(b))),
            ops: rate_limiter
                .ops
                .as_ref()
                .map(|o| Box::new(Self::proto_token_bucket_to_sdk(o))),
        }
    }

    fn proto_token_bucket_to_sdk(bucket: &ProtoTokenBucket) -> models::TokenBucket {
        models::TokenBucket {
            size: bucket.size,
            refill_time: bucket.refill_time,
            one_time_burst: bucket.one_time_burst,
            ..Default::default()
        }
    }
}
