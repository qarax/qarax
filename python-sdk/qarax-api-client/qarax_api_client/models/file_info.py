from __future__ import annotations

import datetime
from collections.abc import Mapping
from typing import Any, TypeVar

from attrs import define as _attrs_define
from attrs import field as _attrs_field

from ..models.file_kind import FileKind

T = TypeVar("T", bound="FileInfo")


@_attrs_define
class FileInfo:
    """What is at a path in the guest.

    Attributes:
        kind (FileKind):
        mode (str): Its permission bits in octal, as chmod takes them, such as "0644".
        modified (datetime.datetime): When it last changed, by the guest's clock.
        size (int):
    """

    kind: FileKind
    mode: str
    modified: datetime.datetime
    size: int
    additional_properties: dict[str, Any] = _attrs_field(init=False, factory=dict)

    def to_dict(self) -> dict[str, Any]:
        kind = self.kind.value

        mode = self.mode

        modified = self.modified.isoformat()

        size = self.size

        field_dict: dict[str, Any] = {}
        field_dict.update(self.additional_properties)
        field_dict.update(
            {
                "kind": kind,
                "mode": mode,
                "modified": modified,
                "size": size,
            }
        )

        return field_dict

    @classmethod
    def from_dict(cls: type[T], src_dict: Mapping[str, Any]) -> T:
        d = dict(src_dict)
        kind = FileKind(d.pop("kind"))

        mode = d.pop("mode")

        modified = datetime.datetime.fromisoformat(d.pop("modified"))

        size = d.pop("size")

        file_info = cls(
            kind=kind,
            mode=mode,
            modified=modified,
            size=size,
        )

        file_info.additional_properties = d
        return file_info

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
