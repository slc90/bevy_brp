"""通过本地 MCP stdio 验证键盘的多窗口路由和 Bevy 文本编辑。"""

import argparse
import ctypes
from ctypes import wintypes
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import time

from mcp_stdio import Mcp, listening


def process_alive(pid=None):
    selector = f"-Id {pid}" if pid is not None else "-Name keyboard_windows"
    result = subprocess.run(
        ["pwsh", "-NoProfile", "-Command",
         f"$keyboardFixtureProcess = Get-Process {selector} -ErrorAction SilentlyContinue; "
         "if (-not $keyboardFixtureProcess) { exit 0 }; "
         "if ($keyboardFixtureProcess.ProcessName -ne 'keyboard_windows') { exit 2 }; exit 1"],
        capture_output=True, text=True, creationflags=subprocess.CREATE_NO_WINDOW)
    if result.returncode not in (0, 1):
        raise RuntimeError(f"Could not inspect fixture PID {pid}: {result.stderr}")
    return result.returncode == 1


def background_windows(pid):
    user32 = ctypes.WinDLL("user32", use_last_error=True)
    user32.GetForegroundWindow.restype = wintypes.HWND
    foreground = user32.GetForegroundWindow()
    if not foreground:
        raise RuntimeError("A foreground desktop window is required to compare stacking order")
    order = []
    callback = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)

    @callback
    def collect(hwnd, _):
        order.append(hwnd)
        return True

    if not user32.EnumWindows(collect, 0):
        raise ctypes.WinError(ctypes.get_last_error())
    windows = {}
    # Winit also owns a visible, zero-sized event target. Only compare fixture windows.
    for handle in order:
        owner = wintypes.DWORD()
        hwnd = wintypes.HWND(handle)
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
        if owner.value == pid and user32.IsWindowVisible(hwnd):
            title = ctypes.create_unicode_buffer(128)
            user32.GetWindowTextW(hwnd, title, len(title))
            if title.value in {"Primary keyboard fixture", "Secondary keyboard fixture"}:
                cloaked = wintypes.DWORD()
                # DWMWA_CLOAKED reports whether DWM currently presents this window.
                status = ctypes.windll.dwmapi.DwmGetWindowAttribute(
                    hwnd, 14, ctypes.byref(cloaked), ctypes.sizeof(cloaked))
                if status != 0:
                    raise OSError(f"Cannot inspect DWM window state (HRESULT {status:#x})")
                # A cloaked transition has no surface on the desktop.
                if cloaked.value & 1:
                    continue
                if not user32.IsWindowEnabled(hwnd):
                    continue
                windows[title.value] = (bool(user32.IsZoomed(hwnd)), bool(user32.IsIconic(hwnd)))
                assert order.index(handle) > order.index(foreground), "Fixture obscures foreground"
                style = user32.GetWindowLongW(hwnd, -20)
                assert not style & 0x8, "Fixture window is topmost"
                assert not style & 0x08000000, "Fixture still rejects user activation"
    return windows


def binary_sha256(path):
    with path.open("rb") as binary:
        return hashlib.file_digest(binary, "sha256").hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=15816)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if not 1 <= args.port <= 65535:
        parser.error("--port must be between 1 and 65535")
    repo = Path(__file__).resolve().parent.parent
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    if listening(args.port):
        raise RuntimeError(f"Port {args.port} is already in use")
    if process_alive():
        raise RuntimeError("A keyboard_windows fixture is already running; use an isolated session")
    mcp = Mcp(repo, output)
    pid = None
    fixture_log = None
    clean_shutdown = False
    try:
        mcp.request("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                                  "clientInfo": {"name": "keyboard-window-regression", "version": "1"}})
        mcp.process.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        mcp.process.stdin.flush()
        tools = mcp.request("tools/list", {})["tools"]
        for name in ["brp_extras_send_keys", "brp_extras_type_text"]:
            tool = next(tool for tool in tools if tool["name"] == name)
            assert "window" in tool["inputSchema"]["properties"]
            assert "window" not in tool["inputSchema"].get("required", [])
        (output / "tools-list.json").write_text(json.dumps(tools, indent=2), encoding="utf-8")
        launch = mcp.tool("brp_launch", {"target_name": "keyboard_windows", "search_order": "example",
                         "env": {"BRP_TEST_POSITION_AND_MAXIMIZE": "1"},
                         "package_name": "bevy_brp_test_apps", "path": str(repo / "tests/test-app"), "port": args.port})
        pid = launch["result"][0]["pid"]
        fixture_log = Path(launch["result"][0]["log_file"])
        deadline = time.monotonic() + 30
        while not listening(args.port):
            if time.monotonic() >= deadline:
                raise TimeoutError("Fixture did not start listening")
            time.sleep(0.1)

        def call(tool_name, **values):
            return mcp.tool(tool_name, {"port": args.port, **values})

        def named(name):
            found = call("world_find_entities_by_name", name=name)["result"]
            assert len(found) == 1, (name, found)
            return found[0]["entity"]

        primary, secondary = named("PrimaryWindow"), named("SecondaryWindow")
        evidence_type = "keyboard_windows::WindowInputEvidence"
        global_type = "keyboard_windows::GlobalKeyboardEvidence"

        def evidence(entity, component=evidence_type):
            return call("world_get_components", entity=entity, components=[component])["result"]["components"][component]

        def wait_for(getter, predicate):
            deadline = time.monotonic() + 15
            while True:
                value = getter()
                if predicate(value):
                    return value
                if time.monotonic() >= deadline:
                    raise TimeoutError(f"State did not converge: {value}")
                time.sleep(0.05)

        both = {"Primary keyboard fixture", "Secondary keyboard fixture"}
        wait_for(lambda: background_windows(pid), lambda windows: windows.keys() == both)
        window_type = "bevy_window::window::Window"

        wait_for(lambda: background_windows(pid),
                 lambda windows: windows.get("Primary keyboard fixture") == (True, False))
        call("world_mutate_components", entity=primary, component=window_type,
             path=".internal.maximize_request", value=False)
        wait_for(lambda: background_windows(pid),
                 lambda windows: windows.get("Primary keyboard fixture") == (False, False))

        wait_for(lambda: evidence(primary, window_type),
                 lambda window: window["position"] == {"At": [96, 110]} and not window["focused"])

        def request(path, value):
            call("world_mutate_components", entity=secondary, component=window_type,
                 path=path, value=value)

        request(".visible", False)
        wait_for(lambda: background_windows(pid), lambda windows: windows.keys() == {"Primary keyboard fixture"})
        request(".visible", True)
        wait_for(lambda: background_windows(pid), lambda windows: windows.keys() == both)
        request(".focused", True)
        request(".window_level", "AlwaysOnTop")
        wait_for(lambda: evidence(secondary, window_type),
                 lambda window: not window["focused"] and window["window_level"] == "Normal")
        assert background_windows(pid).keys() == both
        for field, value, expected in [
            ("maximize_request", True, (True, False)),
            ("maximize_request", False, (False, False)),
            ("minimize_request", True, (False, True)),
            ("minimize_request", False, (False, False)),
        ]:
            request(".internal." + field, value)
            wait_for(lambda: background_windows(pid),
                     lambda windows: windows.get("Secondary keyboard fixture") == expected)

        def click(window):
            call("brp_extras_move_mouse", window=window, position=[120, 100])
            time.sleep(0.15)
            call("brp_extras_click_mouse", window=window, button="Left")
            wait_for(lambda: evidence(window), lambda state: state["pointer_clicks"] > 0)

        click(secondary)
        call("brp_extras_send_keys", window=secondary, keys=["KeyA"], duration_ms=0)
        wait_for(lambda: evidence(secondary), lambda state: state["text"] == "a" and state["presses"] == state["releases"])
        assert evidence(primary)["text"] == ""
        call("brp_extras_type_text", window=secondary, text="Az!")
        secondary_text = wait_for(lambda: evidence(secondary), lambda state: state["text"] == "aAz!" and state["presses"] == state["releases"])
        assert evidence(primary)["text"] == ""
        call("brp_extras_screenshot", camera=named("SecondaryCamera"), path=str(output / "secondary.png"))
        click(primary)
        # 默认 keyboard 必须保持 PrimaryWindow，不能跟随最后移动过的 secondary cursor。
        call("brp_extras_move_mouse", window=secondary, position=[120, 100])
        call("brp_extras_send_keys", keys=["KeyP"], duration_ms=0)
        call("brp_extras_type_text", text="ok")
        primary_text = wait_for(lambda: evidence(primary), lambda state: state["text"] == "pok" and state["presses"] == state["releases"])
        assert evidence(secondary)["text"] == "aAz!"
        call("brp_extras_screenshot", camera=named("PrimaryCamera"), path=str(output / "primary.png"))

        for name, payload in [("brp_extras_send_keys", {"keys": ["KeyA"]}),
                              ("brp_extras_type_text", {"text": "bad"})]:
            invalid = mcp.tool(name, {"port": args.port, "window": 0, **payload}, error=True)
            assert invalid["error_info"]["code"] == -32602
            assert invalid["error_info"]["port"] == args.port

        before_hold_secondary = evidence(secondary)
        before_hold_primary = evidence(primary)
        call("brp_extras_send_keys", window=secondary, keys=["ControlLeft"], duration_ms=60000)
        wait_for(lambda: evidence(primary, global_type), lambda state:
                 state["ctrl_pressed"] and state["logical_ctrl_pressed"])
        held_keys_secondary = evidence(secondary)
        assert held_keys_secondary["presses"] == before_hold_secondary["presses"] + 1
        assert evidence(primary)["presses"] == before_hold_primary["presses"]
        call("brp_extras_type_text", window=secondary, text="B" * 10000)
        typing_started = wait_for(lambda: evidence(secondary), lambda state:
                                  state["presses"] >= held_keys_secondary["presses"] + 2
                                  and state["text"].startswith(secondary_text["text"] + "B"))
        modifiers_before_close = wait_for(lambda: evidence(primary, global_type), lambda state:
                                          state["ctrl_pressed"] and state["shift_pressed"]
                                          and state["active_operations"] == 2)
        call("brp_execute", method="fixture/close_window", params={"window": secondary})
        wait_for(lambda: call("world_find_entities_by_name", name="SecondaryWindow")["result"], lambda rows: not rows)
        final = wait_for(lambda: evidence(primary, global_type), lambda state:
                         not state["ctrl_pressed"] and not state["shift_pressed"]
                         and not state["logical_ctrl_pressed"] and state["active_operations"] == 0)
        assert evidence(primary)["text"] == "pok"
        for name, payload in [("brp_extras_send_keys", {"keys": ["ShiftLeft"]}),
                              ("brp_extras_type_text", {"text": "stale"})]:
            stale = mcp.tool(name, {"port": args.port, "window": secondary, **payload}, error=True)
            assert stale["error_info"]["code"] == -32602

        def editor_state():
            return evidence(primary, global_type)

        call("brp_extras_move_mouse", window=primary, position=[120, 160])
        call("brp_extras_click_mouse", window=primary, button="Left")
        wait_for(editor_state, lambda state: state["editor_focused"])
        call("brp_extras_type_text", window=primary, text="old")
        wait_for(editor_state, lambda state: state["edited_text"] == "old" and state["active_operations"] == 0)

        call("brp_extras_send_keys", window=primary, keys=["Backspace"])
        after_backspace = wait_for(editor_state, lambda state: state["edited_text"] == "ol")
        released = wait_for(lambda: evidence(primary), lambda state: state["presses"] == state["releases"])
        call("brp_extras_send_keys", window=primary, keys=["ControlLeft", "KeyA"])
        wait_for(lambda: evidence(primary), lambda state: state["releases"] >= released["releases"] + 2)
        wait_for(editor_state, lambda state: not state["logical_ctrl_pressed"])
        call("brp_extras_send_keys", window=primary, keys=["KeyX"])
        after_replace = wait_for(editor_state, lambda state: state["edited_text"] == "x")

        result = call("brp_shutdown", app_name="keyboard_windows")
        clean_shutdown = result["metadata"]["shutdown_method"] == "clean_shutdown"
        assert clean_shutdown
        wait_for(lambda: listening(args.port), lambda state: not state)
        wait_for(lambda: process_alive(pid), lambda state: not state)
        summary = {"primary": primary, "secondary": secondary, "primary_input": primary_text,
                   "secondary_input": secondary_text, "after_target_close": final,
                   "after_backspace": after_backspace, "after_replace": after_replace,
                   "typing_started": typing_started, "modifiers_before_close": modifiers_before_close,
                   "clean_shutdown": clean_shutdown, "port_released": True,
                   "binary_sha256": {name: binary_sha256(repo / "target/debug" / name)
                                     for name in ["bevy_brp_mcp.exe", "examples/keyboard_windows.exe"]},
                   "revision": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=repo, text=True).strip(),
                   "working_tree": subprocess.check_output(["git", "status", "--short"], cwd=repo, text=True)}
    finally:
        try:
            if pid is not None and process_alive(pid):
                try:
                    mcp.tool("brp_shutdown", {"app_name": "keyboard_windows", "port": args.port})
                except Exception as error:
                    print(f"Fixture shutdown failed during cleanup: {error}", flush=True)
                if process_alive(pid):
                    # 仅终止本轮 launcher 返回的 PID，不处理用户已有进程。
                    result = subprocess.run(["taskkill", "/PID", str(pid), "/F"], capture_output=True, text=True)
                    if result.returncode != 0 and process_alive(pid):
                        raise RuntimeError(f"Could not stop fixture PID {pid}: {result.stderr}")
                if process_alive(pid):
                    raise RuntimeError(f"Fixture PID {pid} was not released")
        finally:
            mcp.close()
            if fixture_log is not None:
                shutil.copyfile(fixture_log, output / "fixture-app.log")
                if not process_alive(pid):
                    fixture_log.unlink()
        if listening(args.port):
            raise RuntimeError(f"Port {args.port} was not released")
    summary["mcp_exited"] = mcp.process.poll() is not None
    summary["mcp_exit_code"] = mcp.process.returncode
    if mcp.process.returncode != 0:
        raise RuntimeError(f"MCP did not exit cleanly: {mcp.process.returncode}")
    (output / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
    print("Multi-window MCP to BRP keyboard regression passed.", flush=True)


if __name__ == "__main__":
    main()
