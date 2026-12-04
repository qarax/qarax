from __future__ import annotations

from collections.abc import Mapping
from typing import Any, TypeVar, cast

from attrs import define as _attrs_define
from attrs import field as _attrs_field

from ..types import UNSET, Unset

T = TypeVar("T", bound="ProcessOutput")


@_attrs_define
class ProcessOutput:
    """What a reply quotes of a process's output.

    Attributes:
        from_ (int): The offset `text` starts at: past the one asked for when the output
            there was dropped to make room for newer output.
        next_offset (int): The end of the output when it was read: ask `since` it for only what
            comes after.
        omitted_bytes (int): How many bytes between `from` and `next_offset` `text` leaves out.
        text (str): The output from `from` to `next_offset`: whole, or its start and its
            end, with a line between them that says how much is left out and
            where the rest is.
        log_path (None | str | Unset): Where all of the output is in the guest, for commands that search it.
            Null once it was deleted to make room for newer output.
    """

    from_: int
    next_offset: int
    omitted_bytes: int
    text: str
    log_path: None | str | Unset = UNSET
    additional_properties: dict[str, Any] = _attrs_field(init=False, factory=dict)

    def to_dict(self) -> dict[str, Any]:
        from_ = self.from_

        next_offset = self.next_offset

        omitted_bytes = self.omitted_bytes

        text = self.text

        log_path: None | str | Unset
        if isinstance(self.log_path, Unset):
            log_path = UNSET
        else:
            log_path = self.log_path

        field_dict: dict[str, Any] = {}
        field_dict.update(self.additional_properties)
        field_dict.update(
            {
                "from": from_,
                "next_offset": next_offset,
                "omitted_bytes": omitted_bytes,
                "text": text,
            }
        )
        if log_path is not UNSET:
            field_dict["log_path"] = log_path

        return field_dict

    @classmethod
    def from_dict(cls: type[T], src_dict: Mapping[str, Any]) -> T:
        d = dict(src_dict)
        from_ = d.pop("from")

        next_offset = d.pop("next_offset")

        omitted_bytes = d.pop("omitted_bytes")

        text = d.pop("text")

        def _parse_log_path(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        log_path = _parse_log_path(d.pop("log_path", UNSET))

        process_output = cls(
            from_=from_,
            next_offset=next_offset,
            omitted_bytes=omitted_bytes,
            text=text,
            log_path=log_path,
        )

        process_output.additional_properties = d
        return process_output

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
