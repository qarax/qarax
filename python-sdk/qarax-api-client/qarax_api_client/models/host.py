from __future__ import annotations

import datetime
from collections.abc import Mapping
from typing import TYPE_CHECKING, Any, TypeVar, cast
from uuid import UUID

from attrs import define as _attrs_define
from attrs import field as _attrs_field

from ..models.host_status import HostStatus
from ..types import UNSET, Unset

if TYPE_CHECKING:
    from ..models.host_placement_labels import HostPlacementLabels


T = TypeVar("T", bound="Host")


@_attrs_define
class Host:
    """
    Attributes:
        address (str):
        erofs_image_boot (bool): Whether the host's node boots OCI images from EROFS (`image_boot:
            erofs`): it has mkfs.erofs from erofs-utils 1.9.4 or later, and
            qarax-init. Only such hosts get EROFS VMs.
        host_user (str):
        id (UUID):
        name (str):
        port (int):
        status (HostStatus):
        update_available (bool): True when `node_version` differs from the control-plane version.
        architecture (None | str | Unset):
        available_memory_bytes (int | None | Unset):
        cloud_hypervisor_version (None | str | Unset):
        disk_available_bytes (int | None | Unset):
        disk_total_bytes (int | None | Unset):
        firecracker_version (None | str | Unset):
        installation_error (None | str | Unset): Why the last deploy or upgrade failed. Set only while the status is
            `installation_failed`.
        kernel_version (None | str | Unset):
        last_deployed_image (None | str | Unset): Last bootc image deployed to this host via the `/deploy` endpoint.
        load_average (float | None | Unset):
        node_version (None | str | Unset): Version of the qarax-node agent running on this host.
        placement_labels (HostPlacementLabels | Unset): Arbitrary placement labels used by policy-based placement.
        reservation_class (None | str | Unset): Optional reservation class used by policy-based placement.
        resources_updated_at (datetime.datetime | None | Unset):
        total_cpus (int | None | Unset):
        total_memory_bytes (int | None | Unset):
    """

    address: str
    erofs_image_boot: bool
    host_user: str
    id: UUID
    name: str
    port: int
    status: HostStatus
    update_available: bool
    architecture: None | str | Unset = UNSET
    available_memory_bytes: int | None | Unset = UNSET
    cloud_hypervisor_version: None | str | Unset = UNSET
    disk_available_bytes: int | None | Unset = UNSET
    disk_total_bytes: int | None | Unset = UNSET
    firecracker_version: None | str | Unset = UNSET
    installation_error: None | str | Unset = UNSET
    kernel_version: None | str | Unset = UNSET
    last_deployed_image: None | str | Unset = UNSET
    load_average: float | None | Unset = UNSET
    node_version: None | str | Unset = UNSET
    placement_labels: HostPlacementLabels | Unset = UNSET
    reservation_class: None | str | Unset = UNSET
    resources_updated_at: datetime.datetime | None | Unset = UNSET
    total_cpus: int | None | Unset = UNSET
    total_memory_bytes: int | None | Unset = UNSET
    additional_properties: dict[str, Any] = _attrs_field(init=False, factory=dict)

    def to_dict(self) -> dict[str, Any]:
        address = self.address

        erofs_image_boot = self.erofs_image_boot

        host_user = self.host_user

        id = str(self.id)

        name = self.name

        port = self.port

        status = self.status.value

        update_available = self.update_available

        architecture: None | str | Unset
        if isinstance(self.architecture, Unset):
            architecture = UNSET
        else:
            architecture = self.architecture

        available_memory_bytes: int | None | Unset
        if isinstance(self.available_memory_bytes, Unset):
            available_memory_bytes = UNSET
        else:
            available_memory_bytes = self.available_memory_bytes

        cloud_hypervisor_version: None | str | Unset
        if isinstance(self.cloud_hypervisor_version, Unset):
            cloud_hypervisor_version = UNSET
        else:
            cloud_hypervisor_version = self.cloud_hypervisor_version

        disk_available_bytes: int | None | Unset
        if isinstance(self.disk_available_bytes, Unset):
            disk_available_bytes = UNSET
        else:
            disk_available_bytes = self.disk_available_bytes

        disk_total_bytes: int | None | Unset
        if isinstance(self.disk_total_bytes, Unset):
            disk_total_bytes = UNSET
        else:
            disk_total_bytes = self.disk_total_bytes

        firecracker_version: None | str | Unset
        if isinstance(self.firecracker_version, Unset):
            firecracker_version = UNSET
        else:
            firecracker_version = self.firecracker_version

        installation_error: None | str | Unset
        if isinstance(self.installation_error, Unset):
            installation_error = UNSET
        else:
            installation_error = self.installation_error

        kernel_version: None | str | Unset
        if isinstance(self.kernel_version, Unset):
            kernel_version = UNSET
        else:
            kernel_version = self.kernel_version

        last_deployed_image: None | str | Unset
        if isinstance(self.last_deployed_image, Unset):
            last_deployed_image = UNSET
        else:
            last_deployed_image = self.last_deployed_image

        load_average: float | None | Unset
        if isinstance(self.load_average, Unset):
            load_average = UNSET
        else:
            load_average = self.load_average

        node_version: None | str | Unset
        if isinstance(self.node_version, Unset):
            node_version = UNSET
        else:
            node_version = self.node_version

        placement_labels: dict[str, Any] | Unset = UNSET
        if not isinstance(self.placement_labels, Unset):
            placement_labels = self.placement_labels.to_dict()

        reservation_class: None | str | Unset
        if isinstance(self.reservation_class, Unset):
            reservation_class = UNSET
        else:
            reservation_class = self.reservation_class

        resources_updated_at: None | str | Unset
        if isinstance(self.resources_updated_at, Unset):
            resources_updated_at = UNSET
        elif isinstance(self.resources_updated_at, datetime.datetime):
            resources_updated_at = self.resources_updated_at.isoformat()
        else:
            resources_updated_at = self.resources_updated_at

        total_cpus: int | None | Unset
        if isinstance(self.total_cpus, Unset):
            total_cpus = UNSET
        else:
            total_cpus = self.total_cpus

        total_memory_bytes: int | None | Unset
        if isinstance(self.total_memory_bytes, Unset):
            total_memory_bytes = UNSET
        else:
            total_memory_bytes = self.total_memory_bytes

        field_dict: dict[str, Any] = {}
        field_dict.update(self.additional_properties)
        field_dict.update(
            {
                "address": address,
                "erofs_image_boot": erofs_image_boot,
                "host_user": host_user,
                "id": id,
                "name": name,
                "port": port,
                "status": status,
                "update_available": update_available,
            }
        )
        if architecture is not UNSET:
            field_dict["architecture"] = architecture
        if available_memory_bytes is not UNSET:
            field_dict["available_memory_bytes"] = available_memory_bytes
        if cloud_hypervisor_version is not UNSET:
            field_dict["cloud_hypervisor_version"] = cloud_hypervisor_version
        if disk_available_bytes is not UNSET:
            field_dict["disk_available_bytes"] = disk_available_bytes
        if disk_total_bytes is not UNSET:
            field_dict["disk_total_bytes"] = disk_total_bytes
        if firecracker_version is not UNSET:
            field_dict["firecracker_version"] = firecracker_version
        if installation_error is not UNSET:
            field_dict["installation_error"] = installation_error
        if kernel_version is not UNSET:
            field_dict["kernel_version"] = kernel_version
        if last_deployed_image is not UNSET:
            field_dict["last_deployed_image"] = last_deployed_image
        if load_average is not UNSET:
            field_dict["load_average"] = load_average
        if node_version is not UNSET:
            field_dict["node_version"] = node_version
        if placement_labels is not UNSET:
            field_dict["placement_labels"] = placement_labels
        if reservation_class is not UNSET:
            field_dict["reservation_class"] = reservation_class
        if resources_updated_at is not UNSET:
            field_dict["resources_updated_at"] = resources_updated_at
        if total_cpus is not UNSET:
            field_dict["total_cpus"] = total_cpus
        if total_memory_bytes is not UNSET:
            field_dict["total_memory_bytes"] = total_memory_bytes

        return field_dict

    @classmethod
    def from_dict(cls: type[T], src_dict: Mapping[str, Any]) -> T:
        from ..models.host_placement_labels import HostPlacementLabels  # noqa: PLC0415

        d = dict(src_dict)
        address = d.pop("address")

        erofs_image_boot = d.pop("erofs_image_boot")

        host_user = d.pop("host_user")

        id = UUID(d.pop("id"))

        name = d.pop("name")

        port = d.pop("port")

        status = HostStatus(d.pop("status"))

        update_available = d.pop("update_available")

        def _parse_architecture(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        architecture = _parse_architecture(d.pop("architecture", UNSET))

        def _parse_available_memory_bytes(data: object) -> int | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(int | None | Unset, data)

        available_memory_bytes = _parse_available_memory_bytes(d.pop("available_memory_bytes", UNSET))

        def _parse_cloud_hypervisor_version(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        cloud_hypervisor_version = _parse_cloud_hypervisor_version(d.pop("cloud_hypervisor_version", UNSET))

        def _parse_disk_available_bytes(data: object) -> int | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(int | None | Unset, data)

        disk_available_bytes = _parse_disk_available_bytes(d.pop("disk_available_bytes", UNSET))

        def _parse_disk_total_bytes(data: object) -> int | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(int | None | Unset, data)

        disk_total_bytes = _parse_disk_total_bytes(d.pop("disk_total_bytes", UNSET))

        def _parse_firecracker_version(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        firecracker_version = _parse_firecracker_version(d.pop("firecracker_version", UNSET))

        def _parse_installation_error(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        installation_error = _parse_installation_error(d.pop("installation_error", UNSET))

        def _parse_kernel_version(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        kernel_version = _parse_kernel_version(d.pop("kernel_version", UNSET))

        def _parse_last_deployed_image(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        last_deployed_image = _parse_last_deployed_image(d.pop("last_deployed_image", UNSET))

        def _parse_load_average(data: object) -> float | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(float | None | Unset, data)

        load_average = _parse_load_average(d.pop("load_average", UNSET))

        def _parse_node_version(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        node_version = _parse_node_version(d.pop("node_version", UNSET))

        _placement_labels = d.pop("placement_labels", UNSET)
        placement_labels: HostPlacementLabels | Unset
        if isinstance(_placement_labels, Unset):
            placement_labels = UNSET
        else:
            placement_labels = HostPlacementLabels.from_dict(_placement_labels)

        def _parse_reservation_class(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        reservation_class = _parse_reservation_class(d.pop("reservation_class", UNSET))

        def _parse_resources_updated_at(data: object) -> datetime.datetime | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, str):
                    raise TypeError()
                resources_updated_at_type_0 = datetime.datetime.fromisoformat(data)

                return resources_updated_at_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(datetime.datetime | None | Unset, data)

        resources_updated_at = _parse_resources_updated_at(d.pop("resources_updated_at", UNSET))

        def _parse_total_cpus(data: object) -> int | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(int | None | Unset, data)

        total_cpus = _parse_total_cpus(d.pop("total_cpus", UNSET))

        def _parse_total_memory_bytes(data: object) -> int | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(int | None | Unset, data)

        total_memory_bytes = _parse_total_memory_bytes(d.pop("total_memory_bytes", UNSET))

        host = cls(
            address=address,
            erofs_image_boot=erofs_image_boot,
            host_user=host_user,
            id=id,
            name=name,
            port=port,
            status=status,
            update_available=update_available,
            architecture=architecture,
            available_memory_bytes=available_memory_bytes,
            cloud_hypervisor_version=cloud_hypervisor_version,
            disk_available_bytes=disk_available_bytes,
            disk_total_bytes=disk_total_bytes,
            firecracker_version=firecracker_version,
            installation_error=installation_error,
            kernel_version=kernel_version,
            last_deployed_image=last_deployed_image,
            load_average=load_average,
            node_version=node_version,
            placement_labels=placement_labels,
            reservation_class=reservation_class,
            resources_updated_at=resources_updated_at,
            total_cpus=total_cpus,
            total_memory_bytes=total_memory_bytes,
        )

        host.additional_properties = d
        return host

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
