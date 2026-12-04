from __future__ import annotations

from collections.abc import Mapping
from typing import Any, TypeVar

from attrs import define as _attrs_define

from ..models.process_signal import ProcessSignal
from ..types import UNSET, Unset

T = TypeVar("T", bound="SignalProcessRequest")


@_attrs_define
class SignalProcessRequest:
    """A signal to send a process, and what it started.

    Attributes:
        signal (ProcessSignal | Unset):
    """

    signal: ProcessSignal | Unset = UNSET

    def to_dict(self) -> dict[str, Any]:
        signal: str | Unset = UNSET
        if not isinstance(self.signal, Unset):
            signal = self.signal.value

        field_dict: dict[str, Any] = {}

        field_dict.update({})
        if signal is not UNSET:
            field_dict["signal"] = signal

        return field_dict

    @classmethod
    def from_dict(cls: type[T], src_dict: Mapping[str, Any]) -> T:
        d = dict(src_dict)
        _signal = d.pop("signal", UNSET)
        signal: ProcessSignal | Unset
        if isinstance(_signal, Unset):
            signal = UNSET
        else:
            signal = ProcessSignal(_signal)

        signal_process_request = cls(
            signal=signal,
        )

        return signal_process_request
