"""
E2E test for the UI in the browser: the control-plane image carries its build
and serves it at /ui, to a browser that hasn't signed in.
"""

import re

import httpx2

from helpers import QARAX_URL


def test_the_image_serves_the_ui():
    """The page, the script it runs and the WebAssembly that script loads."""
    page = httpx2.get(f"{QARAX_URL}/ui").raise_for_status()
    script = re.search(r'from "(/ui/[^"]+\.js)"', page.text)
    assert script, page.text

    js = httpx2.get(f"{QARAX_URL}{script[1]}").raise_for_status()
    wasm = re.search(r"new URL\('([^']+\.wasm)', import\.meta\.url\)", js.text)
    assert wasm, "the script names no WebAssembly"

    module = httpx2.get(f"{QARAX_URL}/ui/{wasm[1]}").raise_for_status()
    assert module.headers["content-type"] == "application/wasm"
    assert module.content.startswith(b"\0asm")
