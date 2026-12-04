from __future__ import annotations

from collections.abc import Mapping
from typing import TYPE_CHECKING, Any, TypeVar, cast
from uuid import UUID

from attrs import define as _attrs_define
from attrs import field as _attrs_field

from ..models.boot_mode import BootMode
from ..models.hypervisor import Hypervisor
from ..models.image_boot import ImageBoot
from ..types import UNSET, Unset

if TYPE_CHECKING:
    from ..models.new_vm_network import NewVmNetwork
    from ..models.placement_policy import PlacementPolicy
    from ..models.rate_limiter_config import RateLimiterConfig


T = TypeVar("T", bound="NewVm")


@_attrs_define
class NewVm:
    """
    Attributes:
        name (str):
        accelerator_config (Any | Unset): Accelerator (GPU) configuration. When set, GPU-aware scheduling picks a
            host with available GPUs matching these filters, and VFIO passthrough
            devices are attached to the VM.
        architecture (None | str | Unset):
        boot_mode (BootMode | None | Unset):
        boot_source_id (None | Unset | UUID):
        boot_vcpus (int | None | Unset):
        cloud_init_meta_data (None | str | Unset): Cloud-init meta-data (raw YAML). Auto-generated from vm id/name if
            omitted.
        cloud_init_network_config (None | str | Unset): Cloud-init network-config (raw YAML). When provided, kernel
            `ip=` cmdline
            params are suppressed so cloud-init owns networking.
        cloud_init_user_data (None | str | Unset): Cloud-init user-data (raw YAML). When provided a NoCloud seed image
            is
            generated and attached as a read-only disk to the VM.
        config (Any | Unset):
        cpu_topology (Any | Unset):
        description (None | str | Unset):
        disk_rate_limiter (None | RateLimiterConfig | Unset):
        guest_agent (bool | None | Unset): Enable the guest agent used by `vm exec`.
        ha_enabled (bool | None | Unset): Enable high availability for this VM. When its host fails, the VM is
            automatically restarted on another eligible host. Requires all disks
            to live on shared storage pools.
        hypervisor (Hypervisor | None | Unset):
        image_boot (ImageBoot | None | Unset):
        image_ref (None | str | Unset): OCI image reference to use as root filesystem (e.g.
            "docker.io/library/ubuntu:22.04").
            When set, the handler will check whether the selected host has an OverlayBD storage pool
            and the image is served via lazy block loading (virtio-blk).
        instance_type_id (None | Unset | UUID):
        kvm_hyperv (bool | None | Unset):
        max_vcpus (int | None | Unset):
        memory_hotplug_size (int | None | Unset):
        memory_hugepage_size (int | None | Unset):
        memory_hugepages (bool | None | Unset):
        memory_mergeable (bool | None | Unset):
        memory_prefault (bool | None | Unset):
        memory_shared (bool | None | Unset):
        memory_size (int | None | Unset):
        memory_thp (bool | None | Unset):
        network_id (None | Unset | UUID): Network ID to attach the VM to (triggers IPAM allocation).
        networks (list[NewVmNetwork] | None | Unset): Optional network interfaces to attach at create time (passed to
            qarax-node).
        numa_config (Any | Unset): NUMA configuration. When set, the VM is pinned to the specified NUMA node.
            If accelerator_config has prefer_local_numa=true (the default), GPU-local NUMA
            is used instead and this field is ignored.
        persistent_upper_pool_id (None | Unset | UUID): When set alongside `image_ref`, the OverlayBD upper layer
            (upper.data +
            upper.index) is stored as a persistent `OverlaybdUpper` StorageObject on
            this pool instead of being ephemeral. The pool must be Local or NFS and
            must be attached to the host running the VM. OverlayBD only.
        placement_policy (None | PlacementPolicy | Unset):
        root_disk_object_id (None | Unset | UUID):
        security_group_ids (list[str] | None | Unset): Security groups to bind to the VM. Rules apply to managed routed
            traffic
            on every managed NIC attached to the VM.
        tags (list[str] | None | Unset):
        vm_template_id (None | Unset | UUID):
    """

    name: str
    accelerator_config: Any | Unset = UNSET
    architecture: None | str | Unset = UNSET
    boot_mode: BootMode | None | Unset = UNSET
    boot_source_id: None | Unset | UUID = UNSET
    boot_vcpus: int | None | Unset = UNSET
    cloud_init_meta_data: None | str | Unset = UNSET
    cloud_init_network_config: None | str | Unset = UNSET
    cloud_init_user_data: None | str | Unset = UNSET
    config: Any | Unset = UNSET
    cpu_topology: Any | Unset = UNSET
    description: None | str | Unset = UNSET
    disk_rate_limiter: None | RateLimiterConfig | Unset = UNSET
    guest_agent: bool | None | Unset = UNSET
    ha_enabled: bool | None | Unset = UNSET
    hypervisor: Hypervisor | None | Unset = UNSET
    image_boot: ImageBoot | None | Unset = UNSET
    image_ref: None | str | Unset = UNSET
    instance_type_id: None | Unset | UUID = UNSET
    kvm_hyperv: bool | None | Unset = UNSET
    max_vcpus: int | None | Unset = UNSET
    memory_hotplug_size: int | None | Unset = UNSET
    memory_hugepage_size: int | None | Unset = UNSET
    memory_hugepages: bool | None | Unset = UNSET
    memory_mergeable: bool | None | Unset = UNSET
    memory_prefault: bool | None | Unset = UNSET
    memory_shared: bool | None | Unset = UNSET
    memory_size: int | None | Unset = UNSET
    memory_thp: bool | None | Unset = UNSET
    network_id: None | Unset | UUID = UNSET
    networks: list[NewVmNetwork] | None | Unset = UNSET
    numa_config: Any | Unset = UNSET
    persistent_upper_pool_id: None | Unset | UUID = UNSET
    placement_policy: None | PlacementPolicy | Unset = UNSET
    root_disk_object_id: None | Unset | UUID = UNSET
    security_group_ids: list[str] | None | Unset = UNSET
    tags: list[str] | None | Unset = UNSET
    vm_template_id: None | Unset | UUID = UNSET
    additional_properties: dict[str, Any] = _attrs_field(init=False, factory=dict)

    def to_dict(self) -> dict[str, Any]:
        from ..models.placement_policy import PlacementPolicy  # noqa: PLC0415
        from ..models.rate_limiter_config import RateLimiterConfig  # noqa: PLC0415

        name = self.name

        accelerator_config = self.accelerator_config

        architecture: None | str | Unset
        if isinstance(self.architecture, Unset):
            architecture = UNSET
        else:
            architecture = self.architecture

        boot_mode: None | str | Unset
        if isinstance(self.boot_mode, Unset):
            boot_mode = UNSET
        elif isinstance(self.boot_mode, BootMode):
            boot_mode = self.boot_mode.value
        else:
            boot_mode = self.boot_mode

        boot_source_id: None | str | Unset
        if isinstance(self.boot_source_id, Unset):
            boot_source_id = UNSET
        elif isinstance(self.boot_source_id, UUID):
            boot_source_id = str(self.boot_source_id)
        else:
            boot_source_id = self.boot_source_id

        boot_vcpus: int | None | Unset
        if isinstance(self.boot_vcpus, Unset):
            boot_vcpus = UNSET
        else:
            boot_vcpus = self.boot_vcpus

        cloud_init_meta_data: None | str | Unset
        if isinstance(self.cloud_init_meta_data, Unset):
            cloud_init_meta_data = UNSET
        else:
            cloud_init_meta_data = self.cloud_init_meta_data

        cloud_init_network_config: None | str | Unset
        if isinstance(self.cloud_init_network_config, Unset):
            cloud_init_network_config = UNSET
        else:
            cloud_init_network_config = self.cloud_init_network_config

        cloud_init_user_data: None | str | Unset
        if isinstance(self.cloud_init_user_data, Unset):
            cloud_init_user_data = UNSET
        else:
            cloud_init_user_data = self.cloud_init_user_data

        config = self.config

        cpu_topology = self.cpu_topology

        description: None | str | Unset
        if isinstance(self.description, Unset):
            description = UNSET
        else:
            description = self.description

        disk_rate_limiter: dict[str, Any] | None | Unset
        if isinstance(self.disk_rate_limiter, Unset):
            disk_rate_limiter = UNSET
        elif isinstance(self.disk_rate_limiter, RateLimiterConfig):
            disk_rate_limiter = self.disk_rate_limiter.to_dict()
        else:
            disk_rate_limiter = self.disk_rate_limiter

        guest_agent: bool | None | Unset
        if isinstance(self.guest_agent, Unset):
            guest_agent = UNSET
        else:
            guest_agent = self.guest_agent

        ha_enabled: bool | None | Unset
        if isinstance(self.ha_enabled, Unset):
            ha_enabled = UNSET
        else:
            ha_enabled = self.ha_enabled

        hypervisor: None | str | Unset
        if isinstance(self.hypervisor, Unset):
            hypervisor = UNSET
        elif isinstance(self.hypervisor, Hypervisor):
            hypervisor = self.hypervisor.value
        else:
            hypervisor = self.hypervisor

        image_boot: None | str | Unset
        if isinstance(self.image_boot, Unset):
            image_boot = UNSET
        elif isinstance(self.image_boot, ImageBoot):
            image_boot = self.image_boot.value
        else:
            image_boot = self.image_boot

        image_ref: None | str | Unset
        if isinstance(self.image_ref, Unset):
            image_ref = UNSET
        else:
            image_ref = self.image_ref

        instance_type_id: None | str | Unset
        if isinstance(self.instance_type_id, Unset):
            instance_type_id = UNSET
        elif isinstance(self.instance_type_id, UUID):
            instance_type_id = str(self.instance_type_id)
        else:
            instance_type_id = self.instance_type_id

        kvm_hyperv: bool | None | Unset
        if isinstance(self.kvm_hyperv, Unset):
            kvm_hyperv = UNSET
        else:
            kvm_hyperv = self.kvm_hyperv

        max_vcpus: int | None | Unset
        if isinstance(self.max_vcpus, Unset):
            max_vcpus = UNSET
        else:
            max_vcpus = self.max_vcpus

        memory_hotplug_size: int | None | Unset
        if isinstance(self.memory_hotplug_size, Unset):
            memory_hotplug_size = UNSET
        else:
            memory_hotplug_size = self.memory_hotplug_size

        memory_hugepage_size: int | None | Unset
        if isinstance(self.memory_hugepage_size, Unset):
            memory_hugepage_size = UNSET
        else:
            memory_hugepage_size = self.memory_hugepage_size

        memory_hugepages: bool | None | Unset
        if isinstance(self.memory_hugepages, Unset):
            memory_hugepages = UNSET
        else:
            memory_hugepages = self.memory_hugepages

        memory_mergeable: bool | None | Unset
        if isinstance(self.memory_mergeable, Unset):
            memory_mergeable = UNSET
        else:
            memory_mergeable = self.memory_mergeable

        memory_prefault: bool | None | Unset
        if isinstance(self.memory_prefault, Unset):
            memory_prefault = UNSET
        else:
            memory_prefault = self.memory_prefault

        memory_shared: bool | None | Unset
        if isinstance(self.memory_shared, Unset):
            memory_shared = UNSET
        else:
            memory_shared = self.memory_shared

        memory_size: int | None | Unset
        if isinstance(self.memory_size, Unset):
            memory_size = UNSET
        else:
            memory_size = self.memory_size

        memory_thp: bool | None | Unset
        if isinstance(self.memory_thp, Unset):
            memory_thp = UNSET
        else:
            memory_thp = self.memory_thp

        network_id: None | str | Unset
        if isinstance(self.network_id, Unset):
            network_id = UNSET
        elif isinstance(self.network_id, UUID):
            network_id = str(self.network_id)
        else:
            network_id = self.network_id

        networks: list[dict[str, Any]] | None | Unset
        if isinstance(self.networks, Unset):
            networks = UNSET
        elif isinstance(self.networks, list):
            networks = []
            for networks_type_0_item_data in self.networks:
                networks_type_0_item = networks_type_0_item_data.to_dict()
                networks.append(networks_type_0_item)

        else:
            networks = self.networks

        numa_config = self.numa_config

        persistent_upper_pool_id: None | str | Unset
        if isinstance(self.persistent_upper_pool_id, Unset):
            persistent_upper_pool_id = UNSET
        elif isinstance(self.persistent_upper_pool_id, UUID):
            persistent_upper_pool_id = str(self.persistent_upper_pool_id)
        else:
            persistent_upper_pool_id = self.persistent_upper_pool_id

        placement_policy: dict[str, Any] | None | Unset
        if isinstance(self.placement_policy, Unset):
            placement_policy = UNSET
        elif isinstance(self.placement_policy, PlacementPolicy):
            placement_policy = self.placement_policy.to_dict()
        else:
            placement_policy = self.placement_policy

        root_disk_object_id: None | str | Unset
        if isinstance(self.root_disk_object_id, Unset):
            root_disk_object_id = UNSET
        elif isinstance(self.root_disk_object_id, UUID):
            root_disk_object_id = str(self.root_disk_object_id)
        else:
            root_disk_object_id = self.root_disk_object_id

        security_group_ids: list[str] | None | Unset
        if isinstance(self.security_group_ids, Unset):
            security_group_ids = UNSET
        elif isinstance(self.security_group_ids, list):
            security_group_ids = self.security_group_ids

        else:
            security_group_ids = self.security_group_ids

        tags: list[str] | None | Unset
        if isinstance(self.tags, Unset):
            tags = UNSET
        elif isinstance(self.tags, list):
            tags = self.tags

        else:
            tags = self.tags

        vm_template_id: None | str | Unset
        if isinstance(self.vm_template_id, Unset):
            vm_template_id = UNSET
        elif isinstance(self.vm_template_id, UUID):
            vm_template_id = str(self.vm_template_id)
        else:
            vm_template_id = self.vm_template_id

        field_dict: dict[str, Any] = {}
        field_dict.update(self.additional_properties)
        field_dict.update(
            {
                "name": name,
            }
        )
        if accelerator_config is not UNSET:
            field_dict["accelerator_config"] = accelerator_config
        if architecture is not UNSET:
            field_dict["architecture"] = architecture
        if boot_mode is not UNSET:
            field_dict["boot_mode"] = boot_mode
        if boot_source_id is not UNSET:
            field_dict["boot_source_id"] = boot_source_id
        if boot_vcpus is not UNSET:
            field_dict["boot_vcpus"] = boot_vcpus
        if cloud_init_meta_data is not UNSET:
            field_dict["cloud_init_meta_data"] = cloud_init_meta_data
        if cloud_init_network_config is not UNSET:
            field_dict["cloud_init_network_config"] = cloud_init_network_config
        if cloud_init_user_data is not UNSET:
            field_dict["cloud_init_user_data"] = cloud_init_user_data
        if config is not UNSET:
            field_dict["config"] = config
        if cpu_topology is not UNSET:
            field_dict["cpu_topology"] = cpu_topology
        if description is not UNSET:
            field_dict["description"] = description
        if disk_rate_limiter is not UNSET:
            field_dict["disk_rate_limiter"] = disk_rate_limiter
        if guest_agent is not UNSET:
            field_dict["guest_agent"] = guest_agent
        if ha_enabled is not UNSET:
            field_dict["ha_enabled"] = ha_enabled
        if hypervisor is not UNSET:
            field_dict["hypervisor"] = hypervisor
        if image_boot is not UNSET:
            field_dict["image_boot"] = image_boot
        if image_ref is not UNSET:
            field_dict["image_ref"] = image_ref
        if instance_type_id is not UNSET:
            field_dict["instance_type_id"] = instance_type_id
        if kvm_hyperv is not UNSET:
            field_dict["kvm_hyperv"] = kvm_hyperv
        if max_vcpus is not UNSET:
            field_dict["max_vcpus"] = max_vcpus
        if memory_hotplug_size is not UNSET:
            field_dict["memory_hotplug_size"] = memory_hotplug_size
        if memory_hugepage_size is not UNSET:
            field_dict["memory_hugepage_size"] = memory_hugepage_size
        if memory_hugepages is not UNSET:
            field_dict["memory_hugepages"] = memory_hugepages
        if memory_mergeable is not UNSET:
            field_dict["memory_mergeable"] = memory_mergeable
        if memory_prefault is not UNSET:
            field_dict["memory_prefault"] = memory_prefault
        if memory_shared is not UNSET:
            field_dict["memory_shared"] = memory_shared
        if memory_size is not UNSET:
            field_dict["memory_size"] = memory_size
        if memory_thp is not UNSET:
            field_dict["memory_thp"] = memory_thp
        if network_id is not UNSET:
            field_dict["network_id"] = network_id
        if networks is not UNSET:
            field_dict["networks"] = networks
        if numa_config is not UNSET:
            field_dict["numa_config"] = numa_config
        if persistent_upper_pool_id is not UNSET:
            field_dict["persistent_upper_pool_id"] = persistent_upper_pool_id
        if placement_policy is not UNSET:
            field_dict["placement_policy"] = placement_policy
        if root_disk_object_id is not UNSET:
            field_dict["root_disk_object_id"] = root_disk_object_id
        if security_group_ids is not UNSET:
            field_dict["security_group_ids"] = security_group_ids
        if tags is not UNSET:
            field_dict["tags"] = tags
        if vm_template_id is not UNSET:
            field_dict["vm_template_id"] = vm_template_id

        return field_dict

    @classmethod
    def from_dict(cls: type[T], src_dict: Mapping[str, Any]) -> T:
        from ..models.new_vm_network import NewVmNetwork  # noqa: PLC0415
        from ..models.placement_policy import PlacementPolicy  # noqa: PLC0415
        from ..models.rate_limiter_config import RateLimiterConfig  # noqa: PLC0415

        d = dict(src_dict)
        name = d.pop("name")

        accelerator_config = d.pop("accelerator_config", UNSET)

        def _parse_architecture(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        architecture = _parse_architecture(d.pop("architecture", UNSET))

        def _parse_boot_mode(data: object) -> BootMode | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, str):
                    raise TypeError()
                boot_mode_type_0 = BootMode(data)

                return boot_mode_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(BootMode | None | Unset, data)

        boot_mode = _parse_boot_mode(d.pop("boot_mode", UNSET))

        def _parse_boot_source_id(data: object) -> None | Unset | UUID:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, str):
                    raise TypeError()
                boot_source_id_type_0 = UUID(data)

                return boot_source_id_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(None | Unset | UUID, data)

        boot_source_id = _parse_boot_source_id(d.pop("boot_source_id", UNSET))

        def _parse_boot_vcpus(data: object) -> int | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(int | None | Unset, data)

        boot_vcpus = _parse_boot_vcpus(d.pop("boot_vcpus", UNSET))

        def _parse_cloud_init_meta_data(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        cloud_init_meta_data = _parse_cloud_init_meta_data(d.pop("cloud_init_meta_data", UNSET))

        def _parse_cloud_init_network_config(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        cloud_init_network_config = _parse_cloud_init_network_config(d.pop("cloud_init_network_config", UNSET))

        def _parse_cloud_init_user_data(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        cloud_init_user_data = _parse_cloud_init_user_data(d.pop("cloud_init_user_data", UNSET))

        config = d.pop("config", UNSET)

        cpu_topology = d.pop("cpu_topology", UNSET)

        def _parse_description(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        description = _parse_description(d.pop("description", UNSET))

        def _parse_disk_rate_limiter(data: object) -> None | RateLimiterConfig | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, dict):
                    raise TypeError()
                disk_rate_limiter_type_0 = RateLimiterConfig.from_dict(data)

                return disk_rate_limiter_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(None | RateLimiterConfig | Unset, data)

        disk_rate_limiter = _parse_disk_rate_limiter(d.pop("disk_rate_limiter", UNSET))

        def _parse_guest_agent(data: object) -> bool | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(bool | None | Unset, data)

        guest_agent = _parse_guest_agent(d.pop("guest_agent", UNSET))

        def _parse_ha_enabled(data: object) -> bool | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(bool | None | Unset, data)

        ha_enabled = _parse_ha_enabled(d.pop("ha_enabled", UNSET))

        def _parse_hypervisor(data: object) -> Hypervisor | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, str):
                    raise TypeError()
                hypervisor_type_0 = Hypervisor(data)

                return hypervisor_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(Hypervisor | None | Unset, data)

        hypervisor = _parse_hypervisor(d.pop("hypervisor", UNSET))

        def _parse_image_boot(data: object) -> ImageBoot | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, str):
                    raise TypeError()
                image_boot_type_0 = ImageBoot(data)

                return image_boot_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(ImageBoot | None | Unset, data)

        image_boot = _parse_image_boot(d.pop("image_boot", UNSET))

        def _parse_image_ref(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        image_ref = _parse_image_ref(d.pop("image_ref", UNSET))

        def _parse_instance_type_id(data: object) -> None | Unset | UUID:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, str):
                    raise TypeError()
                instance_type_id_type_0 = UUID(data)

                return instance_type_id_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(None | Unset | UUID, data)

        instance_type_id = _parse_instance_type_id(d.pop("instance_type_id", UNSET))

        def _parse_kvm_hyperv(data: object) -> bool | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(bool | None | Unset, data)

        kvm_hyperv = _parse_kvm_hyperv(d.pop("kvm_hyperv", UNSET))

        def _parse_max_vcpus(data: object) -> int | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(int | None | Unset, data)

        max_vcpus = _parse_max_vcpus(d.pop("max_vcpus", UNSET))

        def _parse_memory_hotplug_size(data: object) -> int | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(int | None | Unset, data)

        memory_hotplug_size = _parse_memory_hotplug_size(d.pop("memory_hotplug_size", UNSET))

        def _parse_memory_hugepage_size(data: object) -> int | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(int | None | Unset, data)

        memory_hugepage_size = _parse_memory_hugepage_size(d.pop("memory_hugepage_size", UNSET))

        def _parse_memory_hugepages(data: object) -> bool | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(bool | None | Unset, data)

        memory_hugepages = _parse_memory_hugepages(d.pop("memory_hugepages", UNSET))

        def _parse_memory_mergeable(data: object) -> bool | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(bool | None | Unset, data)

        memory_mergeable = _parse_memory_mergeable(d.pop("memory_mergeable", UNSET))

        def _parse_memory_prefault(data: object) -> bool | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(bool | None | Unset, data)

        memory_prefault = _parse_memory_prefault(d.pop("memory_prefault", UNSET))

        def _parse_memory_shared(data: object) -> bool | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(bool | None | Unset, data)

        memory_shared = _parse_memory_shared(d.pop("memory_shared", UNSET))

        def _parse_memory_size(data: object) -> int | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(int | None | Unset, data)

        memory_size = _parse_memory_size(d.pop("memory_size", UNSET))

        def _parse_memory_thp(data: object) -> bool | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(bool | None | Unset, data)

        memory_thp = _parse_memory_thp(d.pop("memory_thp", UNSET))

        def _parse_network_id(data: object) -> None | Unset | UUID:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, str):
                    raise TypeError()
                network_id_type_0 = UUID(data)

                return network_id_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(None | Unset | UUID, data)

        network_id = _parse_network_id(d.pop("network_id", UNSET))

        def _parse_networks(data: object) -> list[NewVmNetwork] | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, list):
                    raise TypeError()
                networks_type_0 = []
                _networks_type_0 = data
                for networks_type_0_item_data in _networks_type_0:
                    networks_type_0_item = NewVmNetwork.from_dict(networks_type_0_item_data)

                    networks_type_0.append(networks_type_0_item)

                return networks_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(list[NewVmNetwork] | None | Unset, data)

        networks = _parse_networks(d.pop("networks", UNSET))

        numa_config = d.pop("numa_config", UNSET)

        def _parse_persistent_upper_pool_id(data: object) -> None | Unset | UUID:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, str):
                    raise TypeError()
                persistent_upper_pool_id_type_0 = UUID(data)

                return persistent_upper_pool_id_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(None | Unset | UUID, data)

        persistent_upper_pool_id = _parse_persistent_upper_pool_id(d.pop("persistent_upper_pool_id", UNSET))

        def _parse_placement_policy(data: object) -> None | PlacementPolicy | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, dict):
                    raise TypeError()
                placement_policy_type_0 = PlacementPolicy.from_dict(data)

                return placement_policy_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(None | PlacementPolicy | Unset, data)

        placement_policy = _parse_placement_policy(d.pop("placement_policy", UNSET))

        def _parse_root_disk_object_id(data: object) -> None | Unset | UUID:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, str):
                    raise TypeError()
                root_disk_object_id_type_0 = UUID(data)

                return root_disk_object_id_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(None | Unset | UUID, data)

        root_disk_object_id = _parse_root_disk_object_id(d.pop("root_disk_object_id", UNSET))

        def _parse_security_group_ids(data: object) -> list[str] | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, list):
                    raise TypeError()
                security_group_ids_type_0 = cast(list[str], data)

                return security_group_ids_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(list[str] | None | Unset, data)

        security_group_ids = _parse_security_group_ids(d.pop("security_group_ids", UNSET))

        def _parse_tags(data: object) -> list[str] | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, list):
                    raise TypeError()
                tags_type_0 = cast(list[str], data)

                return tags_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(list[str] | None | Unset, data)

        tags = _parse_tags(d.pop("tags", UNSET))

        def _parse_vm_template_id(data: object) -> None | Unset | UUID:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, str):
                    raise TypeError()
                vm_template_id_type_0 = UUID(data)

                return vm_template_id_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(None | Unset | UUID, data)

        vm_template_id = _parse_vm_template_id(d.pop("vm_template_id", UNSET))

        new_vm = cls(
            name=name,
            accelerator_config=accelerator_config,
            architecture=architecture,
            boot_mode=boot_mode,
            boot_source_id=boot_source_id,
            boot_vcpus=boot_vcpus,
            cloud_init_meta_data=cloud_init_meta_data,
            cloud_init_network_config=cloud_init_network_config,
            cloud_init_user_data=cloud_init_user_data,
            config=config,
            cpu_topology=cpu_topology,
            description=description,
            disk_rate_limiter=disk_rate_limiter,
            guest_agent=guest_agent,
            ha_enabled=ha_enabled,
            hypervisor=hypervisor,
            image_boot=image_boot,
            image_ref=image_ref,
            instance_type_id=instance_type_id,
            kvm_hyperv=kvm_hyperv,
            max_vcpus=max_vcpus,
            memory_hotplug_size=memory_hotplug_size,
            memory_hugepage_size=memory_hugepage_size,
            memory_hugepages=memory_hugepages,
            memory_mergeable=memory_mergeable,
            memory_prefault=memory_prefault,
            memory_shared=memory_shared,
            memory_size=memory_size,
            memory_thp=memory_thp,
            network_id=network_id,
            networks=networks,
            numa_config=numa_config,
            persistent_upper_pool_id=persistent_upper_pool_id,
            placement_policy=placement_policy,
            root_disk_object_id=root_disk_object_id,
            security_group_ids=security_group_ids,
            tags=tags,
            vm_template_id=vm_template_id,
        )

        new_vm.additional_properties = d
        return new_vm

    @property
    def additional_keys(self) -> list[str]:
        return list(self.additional_properties.keys())

    def __getitem__(self, key: str) -> Any:
        return self.additional_properties[key]

    def __setitem__(self, key: str, value: Any) -> None:
        self.additional_properties[key] = value

    def __delitem__(self, key: str) -> None:
        del self.additional_properties[key]

    def __contains__(self, key: str) -> bool:
        return key in self.additional_properties
