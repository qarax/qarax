from http import HTTPStatus
from typing import Any, cast
from urllib.parse import quote
from uuid import UUID

import httpx2

from ... import errors
from ...client import AuthenticatedClient, Client
from ...models.file_info import FileInfo
from ...types import UNSET, File, Response, Unset


def _get_kwargs(
    sandbox_id: UUID,
    *,
    body: File,
    path: str,
    mode: str | Unset = UNSET,
) -> dict[str, Any]:
    headers: dict[str, Any] = {}

    params: dict[str, Any] = {}

    params["path"] = path

    params["mode"] = mode

    params = {k: v for k, v in params.items() if v is not UNSET and v is not None}

    _kwargs: dict[str, Any] = {
        "method": "put",
        "url": "/v1/sandboxes/{sandbox_id}/files".format(
            sandbox_id=quote(str(sandbox_id), safe=""),
        ),
        "params": params,
    }

    _kwargs["content"] = body.payload
    headers["Content-Type"] = "application/octet-stream"

    _kwargs["headers"] = headers
    return _kwargs


def _parse_response(*, client: AuthenticatedClient | Client, response: httpx2.Response) -> Any | FileInfo | None:
    if response.status_code == 200:
        response_200 = FileInfo.from_dict(response.json())

        return response_200

    if response.status_code == 404:
        response_404 = cast(Any, None)
        return response_404

    if response.status_code == 409:
        response_409 = cast(Any, None)
        return response_409

    if response.status_code == 422:
        response_422 = cast(Any, None)
        return response_422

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


def _build_response(*, client: AuthenticatedClient | Client, response: httpx2.Response) -> Response[Any | FileInfo]:
    return Response(
        status_code=HTTPStatus(response.status_code),
        content=response.content,
        headers=response.headers,
        parsed=_parse_response(client=client, response=response),
    )


def sync_detailed(
    sandbox_id: UUID,
    *,
    client: AuthenticatedClient | Client,
    body: File,
    path: str,
    mode: str | Unset = UNSET,
) -> Response[Any | FileInfo]:
    """Write a file

     Replaces the file at `path` in the sandbox's guest with the request's body,
    or creates it and its missing parent directories. The new file takes the
    path's place at once, and only once the whole body has arrived: a
    request that fails midway leaves the path as it was.

    Args:
        sandbox_id (UUID):
        path (str):
        mode (str | Unset):
        body (File): A file's raw bytes, as a request body.

    Raises:
        errors.UnexpectedStatus: If the server returns an undocumented status code and Client.raise_on_unexpected_status is True.
        httpx2.TimeoutException: If the request takes longer than Client.timeout.

    Returns:
        Response[Any | FileInfo]
    """

    kwargs = _get_kwargs(
        sandbox_id=sandbox_id,
        body=body,
        path=path,
        mode=mode,
    )

    response = client.get_httpx_client().request(
        **kwargs,
    )

    return _build_response(client=client, response=response)


def sync(
    sandbox_id: UUID,
    *,
    client: AuthenticatedClient | Client,
    body: File,
    path: str,
    mode: str | Unset = UNSET,
) -> Any | FileInfo | None:
    """Write a file

     Replaces the file at `path` in the sandbox's guest with the request's body,
    or creates it and its missing parent directories. The new file takes the
    path's place at once, and only once the whole body has arrived: a
    request that fails midway leaves the path as it was.

    Args:
        sandbox_id (UUID):
        path (str):
        mode (str | Unset):
        body (File): A file's raw bytes, as a request body.

    Raises:
        errors.UnexpectedStatus: If the server returns an undocumented status code and Client.raise_on_unexpected_status is True.
        httpx2.TimeoutException: If the request takes longer than Client.timeout.

    Returns:
        Any | FileInfo
    """

    return sync_detailed(
        sandbox_id=sandbox_id,
        client=client,
        body=body,
        path=path,
        mode=mode,
    ).parsed


async def asyncio_detailed(
    sandbox_id: UUID,
    *,
    client: AuthenticatedClient | Client,
    body: File,
    path: str,
    mode: str | Unset = UNSET,
) -> Response[Any | FileInfo]:
    """Write a file

     Replaces the file at `path` in the sandbox's guest with the request's body,
    or creates it and its missing parent directories. The new file takes the
    path's place at once, and only once the whole body has arrived: a
    request that fails midway leaves the path as it was.

    Args:
        sandbox_id (UUID):
        path (str):
        mode (str | Unset):
        body (File): A file's raw bytes, as a request body.

    Raises:
        errors.UnexpectedStatus: If the server returns an undocumented status code and Client.raise_on_unexpected_status is True.
        httpx2.TimeoutException: If the request takes longer than Client.timeout.

    Returns:
        Response[Any | FileInfo]
    """

    kwargs = _get_kwargs(
        sandbox_id=sandbox_id,
        body=body,
        path=path,
        mode=mode,
    )

    response = await client.get_async_httpx_client().request(**kwargs)

    return _build_response(client=client, response=response)


async def asyncio(
    sandbox_id: UUID,
    *,
    client: AuthenticatedClient | Client,
    body: File,
    path: str,
    mode: str | Unset = UNSET,
) -> Any | FileInfo | None:
    """Write a file

     Replaces the file at `path` in the sandbox's guest with the request's body,
    or creates it and its missing parent directories. The new file takes the
    path's place at once, and only once the whole body has arrived: a
    request that fails midway leaves the path as it was.

    Args:
        sandbox_id (UUID):
        path (str):
        mode (str | Unset):
        body (File): A file's raw bytes, as a request body.

    Raises:
        errors.UnexpectedStatus: If the server returns an undocumented status code and Client.raise_on_unexpected_status is True.
        httpx2.TimeoutException: If the request takes longer than Client.timeout.

    Returns:
        Any | FileInfo
    """

    return (
        await asyncio_detailed(
            sandbox_id=sandbox_id,
            client=client,
            body=body,
            path=path,
            mode=mode,
        )
    ).parsed
