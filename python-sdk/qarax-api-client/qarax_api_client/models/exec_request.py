from __future__ import annotations

from collections.abc import Mapping
from typing import TYPE_CHECKING, Any, TypeVar, cast

from attrs import define as _attrs_define

from ..types import UNSET, Unset

if TYPE_CHECKING:
    from ..models.exec_request_env import ExecRequestEnv


T = TypeVar("T", bound="ExecRequest")


@_attrs_define
class ExecRequest:
    """A command to run in the guest. Give `command` or `argv`.

    Attributes:
        argv (list[str] | None | Unset): A program and its arguments, run without a shell.
        command (None | str | Unset): A command line for `/bin/sh -c`.
        cwd (None | str | Unset): The working directory: the image's working directory when unset.
        env (ExecRequestEnv | Unset): Environment variables, on top of the image's.
        kill_after_secs (int | None | Unset): Stop the process, and what it started, if it runs this long: SIGTERM,
            then SIGKILL 3 seconds later.
        max_output_bytes (int | None | Unset): The most output the reply quotes, 1 KiB to 1 MiB (default 16 KiB).
            Longer output is quoted by its start and its end; the process's log
            in the guest has all of it.
        stdin (None | str | Unset): The process's standard input, up to 1 MiB; none when unset.
        wait_secs (int | None | Unset): How long to wait for the process to finish, 0 to 300 seconds
            (default 30). One that runs longer goes on in the background, and the
            reply has it running: follow it with `GET .../processes/{process_id}`.
    """

    argv: list[str] | None | Unset = UNSET
    command: None | str | Unset = UNSET
    cwd: None | str | Unset = UNSET
    env: ExecRequestEnv | Unset = UNSET
    kill_after_secs: int | None | Unset = UNSET
    max_output_bytes: int | None | Unset = UNSET
    stdin: None | str | Unset = UNSET
    wait_secs: int | None | Unset = UNSET

    def to_dict(self) -> dict[str, Any]:
        argv: list[str] | None | Unset
        if isinstance(self.argv, Unset):
            argv = UNSET
        elif isinstance(self.argv, list):
            argv = self.argv

        else:
            argv = self.argv

        command: None | str | Unset
        if isinstance(self.command, Unset):
            command = UNSET
        else:
            command = self.command

        cwd: None | str | Unset
        if isinstance(self.cwd, Unset):
            cwd = UNSET
        else:
            cwd = self.cwd

        env: dict[str, Any] | Unset = UNSET
        if not isinstance(self.env, Unset):
            env = self.env.to_dict()

        kill_after_secs: int | None | Unset
        if isinstance(self.kill_after_secs, Unset):
            kill_after_secs = UNSET
        else:
            kill_after_secs = self.kill_after_secs

        max_output_bytes: int | None | Unset
        if isinstance(self.max_output_bytes, Unset):
            max_output_bytes = UNSET
        else:
            max_output_bytes = self.max_output_bytes

        stdin: None | str | Unset
        if isinstance(self.stdin, Unset):
            stdin = UNSET
        else:
            stdin = self.stdin

        wait_secs: int | None | Unset
        if isinstance(self.wait_secs, Unset):
            wait_secs = UNSET
        else:
            wait_secs = self.wait_secs

        field_dict: dict[str, Any] = {}

        field_dict.update({})
        if argv is not UNSET:
            field_dict["argv"] = argv
        if command is not UNSET:
            field_dict["command"] = command
        if cwd is not UNSET:
            field_dict["cwd"] = cwd
        if env is not UNSET:
            field_dict["env"] = env
        if kill_after_secs is not UNSET:
            field_dict["kill_after_secs"] = kill_after_secs
        if max_output_bytes is not UNSET:
            field_dict["max_output_bytes"] = max_output_bytes
        if stdin is not UNSET:
            field_dict["stdin"] = stdin
        if wait_secs is not UNSET:
            field_dict["wait_secs"] = wait_secs

        return field_dict

    @classmethod
    def from_dict(cls: type[T], src_dict: Mapping[str, Any]) -> T:
        from ..models.exec_request_env import ExecRequestEnv  # noqa: PLC0415

        d = dict(src_dict)

        def _parse_argv(data: object) -> list[str] | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            try:
                if not isinstance(data, list):
                    raise TypeError()
                argv_type_0 = cast(list[str], data)

                return argv_type_0
            except (TypeError, ValueError, AttributeError, KeyError):
                pass
            return cast(list[str] | None | Unset, data)

        argv = _parse_argv(d.pop("argv", UNSET))

        def _parse_command(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        command = _parse_command(d.pop("command", UNSET))

        def _parse_cwd(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        cwd = _parse_cwd(d.pop("cwd", UNSET))

        _env = d.pop("env", UNSET)
        env: ExecRequestEnv | Unset
        if isinstance(_env, Unset):
            env = UNSET
        else:
            env = ExecRequestEnv.from_dict(_env)

        def _parse_kill_after_secs(data: object) -> int | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(int | None | Unset, data)

        kill_after_secs = _parse_kill_after_secs(d.pop("kill_after_secs", UNSET))

        def _parse_max_output_bytes(data: object) -> int | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(int | None | Unset, data)

        max_output_bytes = _parse_max_output_bytes(d.pop("max_output_bytes", UNSET))

        def _parse_stdin(data: object) -> None | str | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(None | str | Unset, data)

        stdin = _parse_stdin(d.pop("stdin", UNSET))

        def _parse_wait_secs(data: object) -> int | None | Unset:
            if data is None:
                return data
            if isinstance(data, Unset):
                return data
            return cast(int | None | Unset, data)

        wait_secs = _parse_wait_secs(d.pop("wait_secs", UNSET))

        exec_request = cls(
            argv=argv,
            command=command,
            cwd=cwd,
            env=env,
            kill_after_secs=kill_after_secs,
            max_output_bytes=max_output_bytes,
            stdin=stdin,
            wait_secs=wait_secs,
        )

        return exec_request
