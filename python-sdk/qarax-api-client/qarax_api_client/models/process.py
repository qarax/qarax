from __future__ import annotations

import datetime
from collections.abc import Mapping
from typing import TYPE_CHECKING, Any, TypeVar, cast

from attrs import define as _attrs_define
from attrs import field as _attrs_field

from ..models.process_state import ProcessState
from ..types import UNSET, Unset

if TYPE_CHECKING:
    from ..models.process_output import ProcessOutput


T = TypeVar("T", bound="Process")


@_attrs_define
class Process:
    """A process the guest agent started.

    Attributes:
        argv (list[str]):
        cwd (str):
        duration_ms (int): How long it has run, or ran.
        id (int): The process's id among the guest's processes, not its pid.
        started_at (datetime.datetime): By the guest's clock.
        state (ProcessState):
        timed_out (bool): Whether it ran past its `kill_after_secs`.
        exit_code (int | None | Unset): Once it has exited: its exit status, or 128 plus the number of the
            signal that ended it, as a shell reports it. 127 when it couldn't be
            started, with why in its output.
        output (None | ProcessOutput | Unset):
        signal (None | str | Unset): The signal that ended it, such as SIGKILL, if one did.
    """

    argv: list[str]
    cwd: str
    duration_ms: int
    id: int
    started_at: datetime.datetime
    state: ProcessState
    timed_out: bool
    exit_code: int | None | Unset = UNSET
    output: None | ProcessOutput | Unset = UNSET
    signal: None | str | Unset = UNSET
    additional_properties: dict[str, Any] = _attrs_field(init=False, factory=dict)

    def to_dict(self) -> dict[str, Any]:
        from ..models.process_output import ProcessOutput  # noqa: PLC0415

        argv = self.argv

        cwd = self.cwd

        duration_ms = self.duration_ms

        id = self.id

        started_at = self.started_at.isoformat()

        state = self.state.value

        timed_out = self.timed_out

        exit_code: int | None | Unset
        if isinstance(self.exit_code, Unset):
            exit_code = UNSET
        else:
            exit_code = self.exit_code

        output: dict[str, Any] | None | Unset
        if isinstance(self.output, Unset):
            output = UNSET
        elif isinstance(self.output, ProcessOutput):
            output = self.output.to_dict()
        else:
            output = self.output

        signal: None | str | Unset
        if isinstance(self.signal, Unset):
            signal = UNSET
        else:
            signal = self.signal

        field_dict: dict[str, Any] = {}
        field_dict.update(self.additional_properties)
        field_dict.update(
            {
                "argv": argv,
                "cwd": cwd,
                "duration_ms": duration_ms,
                "id": id,
                "started_at": started_at,
                "state": state,
                "timed_out": timed_out,
            }
        )
        if exit_code is not UNSET:
            field_dict["exit_code"] = exit_code
        if output is not UNSET:
            field_dict["output"] = output
        if signal is not UNSET:
            field_dict["signal"] = signal

        return field_dict

    @classmethod
    def from_dict(cls: type[T], src_dict: Mapping[str, Any]) -> T:
        from ..models.process_output import ProcessOutput  # noqa: PLC0415

        d = dict(src_dict)
        argv = cast(list[str], d.pop("argv"))

        cwd = d.pop("cwd")

        duration_ms = d.pop("duration_ms")

        id = d.pop("id")

        started_at = datetime.datetime.fromisoformat(d.pop("started_at"))

        state = ProcessState(d.pop("state"))

        timed_out = d.pop("timed_out")

        def _parse_exit_code(data: object) -> int | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(int | None | Unset, data)

        exit_code = _parse_exit_code(d.pop("exit_code", UNSET))

        def _parse_output(data: object) -> None | ProcessOutput | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, dict):
                    raise TypeError()
                output_type_0 = ProcessOutput.from_dict(data)

                return output_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(None | ProcessOutput | Unset, data)

        output = _parse_output(d.pop("output", UNSET))

        def _parse_signal(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        signal = _parse_signal(d.pop("signal", UNSET))

        process = cls(
            argv=argv,
            cwd=cwd,
            duration_ms=duration_ms,
            id=id,
            started_at=started_at,
            state=state,
            timed_out=timed_out,
            exit_code=exit_code,
            output=output,
            signal=signal,
        )

        process.additional_properties = d
        return process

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
