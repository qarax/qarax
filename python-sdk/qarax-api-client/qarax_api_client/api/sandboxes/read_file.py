from http import HTTPStatus
from typing import Any, cast
from urllib.parse import quote
from uuid import UUID

import httpx2

from ... import errors
from ...client import AuthenticatedClient, Client
from ...types import UNSET, Response


def _get_kwargs(
    sandbox_id: UUID,
    *,
    path: str,
) -> dict[str, Any]:

    params: dict[str, Any] = {}

    params["path"] = path

    params = {k: v for k, v in params.items() if v is not UNSET and v is not None}

    _kwargs: dict[str, Any] = {
        "method": "get",
        "url": "/v1/sandboxes/{sandbox_id}/files".format(
            sandbox_id=quote(str(sandbox_id), safe=""),
        ),
        "params": params,
    }

    return _kwargs


def _parse_response(*, client: AuthenticatedClient | Client, response: httpx2.Response) -> Any | str | None:
    if response.status_code == 200:
        response_200 = cast(str, response.content)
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


def _build_response(*, client: AuthenticatedClient | Client, response: httpx2.Response) -> Response[Any | str]:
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
    path: str,
) -> Response[Any | str]:
    """Read a file

     The regular file at `path` in the sandbox's guest, raw, to its end as it is
    read. The headers say what it was when the read began: its size
    (`x-qarax-file-size`), kind (`x-qarax-file-kind`), mode
    (`x-qarax-file-mode`) and when it last changed (`last-modified`).

    Args:
        sandbox_id (UUID):
        path (str):

    Raises:
        errors.UnexpectedStatus: If the server returns an undocumented status code and Client.raise_on_unexpected_status is True.
        httpx2.TimeoutException: If the request takes longer than Client.timeout.

    Returns:
        Response[Any | str]
    """

    kwargs = _get_kwargs(
        sandbox_id=sandbox_id,
        path=path,
    )

    response = client.get_httpx_client().request(
        **kwargs,
    )

    return _build_response(client=client, response=response)


def sync(
    sandbox_id: UUID,
    *,
    client: AuthenticatedClient | Client,
    path: str,
) -> Any | str | None:
    """Read a file

     The regular file at `path` in the sandbox's guest, raw, to its end as it is
    read. The headers say what it was when the read began: its size
    (`x-qarax-file-size`), kind (`x-qarax-file-kind`), mode
    (`x-qarax-file-mode`) and when it last changed (`last-modified`).

    Args:
        sandbox_id (UUID):
        path (str):

    Raises:
        errors.UnexpectedStatus: If the server returns an undocumented status code and Client.raise_on_unexpected_status is True.
        httpx2.TimeoutException: If the request takes longer than Client.timeout.

    Returns:
        Any | str
    """

    return sync_detailed(
        sandbox_id=sandbox_id,
        client=client,
        path=path,
    ).parsed


async def asyncio_detailed(
    sandbox_id: UUID,
    *,
    client: AuthenticatedClient | Client,
    path: str,
) -> Response[Any | str]:
    """Read a file

     The regular file at `path` in the sandbox's guest, raw, to its end as it is
    read. The headers say what it was when the read began: its size
    (`x-qarax-file-size`), kind (`x-qarax-file-kind`), mode
    (`x-qarax-file-mode`) and when it last changed (`last-modified`).

    Args:
        sandbox_id (UUID):
        path (str):

    Raises:
        errors.UnexpectedStatus: If the server returns an undocumented status code and Client.raise_on_unexpected_status is True.
        httpx2.TimeoutException: If the request takes longer than Client.timeout.

    Returns:
        Response[Any | str]
    """

    kwargs = _get_kwargs(
        sandbox_id=sandbox_id,
        path=path,
    )

    response = await client.get_async_httpx_client().request(**kwargs)

    return _build_response(client=client, response=response)


async def asyncio(
    sandbox_id: UUID,
    *,
    client: AuthenticatedClient | Client,
    path: str,
) -> Any | str | None:
    """Read a file

     The regular file at `path` in the sandbox's guest, raw, to its end as it is
    read. The headers say what it was when the read began: its size
    (`x-qarax-file-size`), kind (`x-qarax-file-kind`), mode
    (`x-qarax-file-mode`) and when it last changed (`last-modified`).

    Args:
        sandbox_id (UUID):
        path (str):

    Raises:
        errors.UnexpectedStatus: If the server returns an undocumented status code and Client.raise_on_unexpected_status is True.
        httpx2.TimeoutException: If the request takes longer than Client.timeout.

    Returns:
        Any | str
    """

    return (
        await asyncio_detailed(
            sandbox_id=sandbox_id,
            client=client,
            path=path,
        )
    ).parsed
