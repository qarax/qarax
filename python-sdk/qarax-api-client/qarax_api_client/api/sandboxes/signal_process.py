from http import HTTPStatus
from typing import Any, cast
from urllib.parse import quote
from uuid import UUID

import httpx2

from ... import errors
from ...client import AuthenticatedClient, Client
from ...models.process import Process
from ...models.signal_process_request import SignalProcessRequest
from ...types import Response


def _get_kwargs(
    sandbox_id: UUID,
    process_id: int,
    *,
    body: SignalProcessRequest,
) -> dict[str, Any]:
    headers: dict[str, Any] = {}

    _kwargs: dict[str, Any] = {
        "method": "post",
        "url": "/v1/sandboxes/{sandbox_id}/processes/{process_id}/signal".format(
            sandbox_id=quote(str(sandbox_id), safe=""),
            process_id=quote(str(process_id), safe=""),
        ),
    }

    _kwargs["json"] = body.to_dict()

    headers["Content-Type"] = "application/json"

    _kwargs["headers"] = headers
    return _kwargs


def _parse_response(*, client: AuthenticatedClient | Client, response: httpx2.Response) -> Any | Process | None:
    if response.status_code == 200:
        response_200 = Process.from_dict(response.json())

        return response_200

    if response.status_code == 404:
        response_404 = cast(Any, None)
        return response_404

    if response.status_code == 409:
        response_409 = cast(Any, None)
        return response_409

    if response.status_code == 502:
        response_502 = cast(Any, None)
        return response_502

    if response.status_code == 503:
        response_503 = cast(Any, None)
        return response_503

    if response.status_code == 504:
        response_504 = cast(Any, None)
        return response_504

    if client.raise_on_unexpected_status:
        raise errors.UnexpectedStatus(response.status_code, response.content)
    else:
        return None


def _build_response(*, client: AuthenticatedClient | Client, response: httpx2.Response) -> Response[Any | Process]:
    return Response(
        status_code=HTTPStatus(response.status_code),
        content=response.content,
        headers=response.headers,
        parsed=_parse_response(client=client, response=response),
    )


def sync_detailed(
    sandbox_id: UUID,
    process_id: int,
    *,
    client: AuthenticatedClient | Client,
    body: SignalProcessRequest,
) -> Response[Any | Process]:
    """Signal a process

     Sends the signal to the process and to what it started, its process
    group, including what it left running in the background after it exited.

    Args:
        sandbox_id (UUID):
        process_id (int):
        body (SignalProcessRequest): A signal to send a process, and what it started.

    Raises:
        errors.UnexpectedStatus: If the server returns an undocumented status code and Client.raise_on_unexpected_status is True.
        httpx2.TimeoutException: If the request takes longer than Client.timeout.

    Returns:
        Response[Any | Process]
    """

    kwargs = _get_kwargs(
        sandbox_id=sandbox_id,
        process_id=process_id,
        body=body,
    )

    response = client.get_httpx_client().request(
        **kwargs,
    )

    return _build_response(client=client, response=response)


def sync(
    sandbox_id: UUID,
    process_id: int,
    *,
    client: AuthenticatedClient | Client,
    body: SignalProcessRequest,
) -> Any | Process | None:
    """Signal a process

     Sends the signal to the process and to what it started, its process
    group, including what it left running in the background after it exited.

    Args:
        sandbox_id (UUID):
        process_id (int):
        body (SignalProcessRequest): A signal to send a process, and what it started.

    Raises:
        errors.UnexpectedStatus: If the server returns an undocumented status code and Client.raise_on_unexpected_status is True.
        httpx2.TimeoutException: If the request takes longer than Client.timeout.

    Returns:
        Any | Process
    """

    return sync_detailed(
        sandbox_id=sandbox_id,
        process_id=process_id,
        client=client,
        body=body,
    ).parsed


async def asyncio_detailed(
    sandbox_id: UUID,
    process_id: int,
    *,
    client: AuthenticatedClient | Client,
    body: SignalProcessRequest,
) -> Response[Any | Process]:
    """Signal a process

     Sends the signal to the process and to what it started, its process
    group, including what it left running in the background after it exited.

    Args:
        sandbox_id (UUID):
        process_id (int):
        body (SignalProcessRequest): A signal to send a process, and what it started.

    Raises:
        errors.UnexpectedStatus: If the server returns an undocumented status code and Client.raise_on_unexpected_status is True.
        httpx2.TimeoutException: If the request takes longer than Client.timeout.

    Returns:
        Response[Any | Process]
    """

    kwargs = _get_kwargs(
        sandbox_id=sandbox_id,
        process_id=process_id,
        body=body,
    )

    response = await client.get_async_httpx_client().request(**kwargs)

    return _build_response(client=client, response=response)


async def asyncio(
    sandbox_id: UUID,
    process_id: int,
    *,
    client: AuthenticatedClient | Client,
    body: SignalProcessRequest,
) -> Any | Process | None:
    """Signal a process

     Sends the signal to the process and to what it started, its process
    group, including what it left running in the background after it exited.

    Args:
        sandbox_id (UUID):
        process_id (int):
        body (SignalProcessRequest): A signal to send a process, and what it started.

    Raises:
        errors.UnexpectedStatus: If the server returns an undocumented status code and Client.raise_on_unexpected_status is True.
        httpx2.TimeoutException: If the request takes longer than Client.timeout.

    Returns:
        Any | Process
    """

    return (
        await asyncio_detailed(
            sandbox_id=sandbox_id,
            process_id=process_id,
            client=client,
            body=body,
        )
    ).parsed
