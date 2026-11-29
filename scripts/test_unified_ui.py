#!/usr/bin/env python3
"""Comprehensive live QEMU/KVM E2E test for Hirsel-OS Unified UI Framework (`ui@1`),
Multi-Instance Runtime, Dual Renderers (Flatland + Figments DOM), Multi-Instance `browser`,
Live-Editable `wm` Unit with Non-Brickable Invariant Guard, `which`, MCP tools, and Cold-Reboot Persistence.
"""
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import zlib

ROOT = "/workspace/hirsel-os"
FUCHSIA = f"{ROOT}/third-party/fuchsia"
PB_SYS = f"{FUCHSIA}/out/hirsel-desktop.x64/obj/products/hirsel_desktop/hirsel_desktop.x64/product_bundle/system_a"
QEMU = f"{FUCHSIA}/prebuilt/third_party/qemu/linux-x64/bin/qemu-system-x86_64"
QEMU_SHARE = f"{FUCHSIA}/prebuilt/third_party/qemu/linux-x64/share/qemu"
OUT = f"{ROOT}/out/unified-test"
DISK = f"{OUT}/fxfs.blk"
QMP_SOCK = f"{OUT}/qmp.sock"
CTRL_PORT = 18780
WEB_PORT = 18711
UNTRUSTED_PORT = 18712
SSH_PORT = 18222


def ppm_to_png(ppm_path: str, png_path: str) -> tuple[int, int]:
    with open(ppm_path, "rb") as f:
        magic = f.readline().strip()
        assert magic == b"P6", f"expected P6 PPM, got {magic!r}"
        line = f.readline()
        while line.startswith(b"#"):
            line = f.readline()
        w, h = map(int, line.split())
        assert int(f.readline().strip()) == 255
        rgb = f.read(w * h * 3)
    stride = w * 3
    raw = bytearray()
    for y in range(h):
        raw.append(0)
        raw.extend(rgb[y * stride : (y + 1) * stride])

    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)
    png = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(raw), 6))
        + chunk(b"IEND", b"")
    )
    with open(png_path, "wb") as f:
        f.write(png)
    return w, h


def qmp_screendump(png_path: str) -> tuple[int, int]:
    ppm_path = png_path + ".ppm"
    if os.path.exists(ppm_path):
        os.unlink(ppm_path)
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(10)
    s.connect(QMP_SOCK)
    f = s.makefile("rwb", buffering=0)
    _ = f.readline()
    f.write(b'{"execute":"qmp_capabilities"}\n')
    _ = f.readline()
    f.write((json.dumps({"execute": "screendump", "arguments": {"filename": ppm_path}}) + "\n").encode())
    resp = f.readline().decode()
    s.close()
    assert '"return": {}' in resp, f"QMP screendump failed: {resp}"
    w, h = ppm_to_png(ppm_path, png_path)
    os.unlink(ppm_path)
    print(f"  [screenshot] saved {png_path} ({w}x{h})")
    return w, h


def http_raw(method: str, path: str, body: str | None = None, port: int = CTRL_PORT, timeout: float = 20.0) -> tuple[int, str]:
    url = f"http://127.0.0.1:{port}{path}"
    data = body.encode() if body is not None else None
    req = urllib.request.Request(url, data=data, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, r.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", errors="replace")


def http_json(method: str, path: str, body: dict | str | None = None, port: int = CTRL_PORT, timeout: float = 20.0) -> tuple[int, object]:
    payload = json.dumps(body) if isinstance(body, dict) else body
    code, txt = http_raw(method, path, payload, port=port, timeout=timeout)
    return code, json.loads(txt)


def shell_cmd(cmd: str) -> dict:
    code, res = http_json("POST", "/_hirsel/shell", {"cmd": cmd})
    assert code == 200, f"shell `{cmd}` HTTP {code}: {res}"
    return res


def start_qemu(log_path: str) -> subprocess.Popen:
    for p in (log_path, QMP_SOCK):
        if os.path.exists(p):
            os.unlink(p)
    entropy = os.urandom(32).hex()
    qemu_cmd = [
        QEMU,
        "-L", QEMU_SHARE,
        "-machine", "q35,smbios-entry-point-type=32,i8042=off",
        "-cpu", "host,migratable=no,+invtsc",
        "-enable-kvm",
        "-m", "4096M",
        "-smp", "4,threads=2",
        "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
        "-fw_cfg", "name=etc/sercon-port,string=0",
        "-drive", f"file={DISK},format=raw,if=none,id=vdisk,cache=writeback",
        "-object", "iothread,id=iothread0",
        "-device", "virtio-blk-pci,drive=vdisk,iothread=iothread0",
        "-netdev", (
            f"type=user,id=net0,restrict=off,"
            f"hostfwd=tcp:127.0.0.1:{CTRL_PORT}-:7780,"
            f"hostfwd=tcp:127.0.0.1:{WEB_PORT}-:7711,"
            f"hostfwd=tcp:127.0.0.1:{UNTRUSTED_PORT}-:7712,"
            f"hostfwd=tcp:127.0.0.1:{SSH_PORT}-:2222"
        ),
        "-device", "virtio-net-pci,vectors=8,romfile=,netdev=net0,mac=52:54:00:63:5e:7a,addr=0x4",
        "-device", "virtio-gpu-pci,xres=1280,yres=800",
        "-device", "virtio-keyboard-pci",
        "-device", "virtio-mouse-pci",
        "-vga", "none",
        "-display", "none",
        "-parallel", "none",
        "-audiodev", "none,id=snd0",
        "-qmp", f"unix:{QMP_SOCK},server=on,wait=off",
        "-serial", f"file:{log_path}",
        "-kernel", f"{PB_SYS}/linux-x86-boot-shim.bin",
        "-initrd", f"{PB_SYS}/fuchsia.zbi",
        "-append", (
            f"kernel.serial=legacy kernel.entropy-mixin={entropy} "
            "kernel.halt-on-panic=true "
            "kernel.lockup-detector.critical-section-fatal-threshold-ms=0 "
            "kernel.lockup-detector.heartbeat-age-fatal-threshold-ms=0 "
            "zircon.nodename=hirsel-desktop"
        ),
    ]
    if not (os.access("/dev/kvm", os.R_OK | os.W_OK)):
        qemu_cmd = ["sg", "kvm", "-c", " ".join(subprocess.list2cmdline([a]) for a in qemu_cmd)]
    return subprocess.Popen(qemu_cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)


def stop_qemu(proc: subprocess.Popen) -> None:
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=3)


def wait_for_desktop(proc: subprocess.Popen, label: str) -> dict:
    t0 = time.time()
    for _ in range(90):
        if proc.poll() is not None:
            err = proc.stderr.read().decode(errors="replace")
            raise RuntimeError(f"{label}: QEMU exited rc={proc.returncode}:\n{err}")
        try:
            code, st = http_json("GET", "/_hirsel/state", timeout=1.5)
            if code == 200 and isinstance(st, dict) and "focused" in st:
                print(f"[{label}] Hirsel-OS Desktop ready in {time.time() - t0:.1f}s")
                return st
        except Exception:
            pass
        time.sleep(1.0)
    raise RuntimeError(f"{label}: timed out waiting for Hirsel-OS Desktop")


def main() -> None:
    os.makedirs(OUT, exist_ok=True)
    subprocess.run(
        ["python3", f"{ROOT}/scripts/unsparse_fxfs.py", f"{PB_SYS}/fxfs.sparse.blk", DISK],
        check=True,
    )

    # ── BOOT 1 ────────────────────────────────────────────────────────────────
    proc = start_qemu(f"{OUT}/serial-boot1.log")
    try:
        wait_for_desktop(proc, "boot1")
        time.sleep(2.0)

        # 1. Verify built-in system units & `which` provenance + shadowing
        print("\n=== 1. Built-in Units & `which` Provenance + Shadowing ===")
        r_units = shell_cmd("units")
        unit_names = [u["name"] for u in r_units["value"]]
        print("  units:", unit_names)
        for req in ("counter", "mon", "browser", "activity", "wm"):
            assert req in unit_names, f"missing built-in system unit {req}"

        w_ps = shell_cmd("which ps")["value"]
        assert w_ps["kind"] == "builtin" and "shell.rs" in w_ps["source"], w_ps
        w_cnt = shell_cmd("which counter")["value"]
        assert w_cnt["kind"] == "system-unit" and w_cnt["source"] == "/data/units/counter.hirsel", w_cnt
        w_wm = shell_cmd("which wm")["value"]
        assert w_wm["kind"] == "builtin", w_wm
        assert any(s["kind"] == "system-unit" for s in w_wm["shadowed"]), f"expected shadowed wm system-unit: {w_wm}"

        shell_cmd("def counter = echo shadowed")
        w_shadow = shell_cmd("which counter")["value"]
        assert w_shadow["kind"] == "alias" and any(s["kind"] == "system-unit" for s in w_shadow["shadowed"]), w_shadow
        shell_cmd("undef counter")
        print("  PASS: which + shadowing verified")

        # 2. Multi-instance spawning & independent state
        print("\n=== 2. Multi-Instance Spawning (`counter#1`, `counter#2`) ===")
        sp1 = shell_cmd("spawn counter Work")["value"]
        assert sp1["ok"] and sp1["id"] == "counter#1" and sp1["state"]["n"] == 0 and sp1["state"]["title"] == "Work", sp1
        sp2 = shell_cmd("spawn counter Break")["value"]
        assert sp2["ok"] and sp2["id"] == "counter#2" and sp2["state"]["n"] == 0 and sp2["state"]["title"] == "Break", sp2

        ev1 = shell_cmd("send counter#1 inc")["value"]
        ev2 = shell_cmd("send counter#1 inc")["value"]
        assert ev1["ok"] and ev2["ok"] and ev2["state"]["n"] == 2, ev2

        _, all_inst = http_json("GET", "/_hirsel/instances")
        by_id = {i["id"]: i for i in all_inst}
        assert by_id["counter#1"]["state"]["n"] == 2
        assert by_id["counter#2"]["state"]["n"] == 0
        print("  PASS: counter#1 (n=2) & counter#2 (n=0) isolated & independent")

        # 3. Dual Renderer Parity & Live Move (`flatland` -> `figments`) + Browser DOM Renderer
        print("\n=== 3. Dual Renderer Parity & Live Move (`flatland` -> `figments`) ===")
        mv = shell_cmd("move counter#2 figments")["value"]
        assert mv["ok"] and mv["target"] == "figments" and mv["state"]["n"] == 0, mv

        code, ev_http = http_json("POST", "/_hirsel/instances/counter%232/event", {"event": "inc"})
        assert code == 200 and ev_http["ok"] and ev_http["state"]["n"] == 1, ev_http

        c_js, js_body = http_raw("GET", "/assets/hirsel-ui.js", port=WEB_PORT)
        assert c_js == 200 and "window.HirselUI" in js_body, (c_js, js_body[:120])
        c_html, html_body = http_raw("GET", "/app-ui/counter%232", port=WEB_PORT)
        assert c_html == 200 and "counter#2" in html_body and "/assets/hirsel-ui.js" in html_body, (c_html, html_body[:160])
        print("  PASS: Figments DOM renderer + standalone /app-ui/<id> + HTTP event dispatch verified")

        # 4. Multi-Instance `browser` Unit (`ui.surface("browser", ...)`)
        print("\n=== 4. Multi-Instance `browser` Unit ===")
        b1 = shell_cmd("spawn browser http://127.0.0.1:7712/untrusted")["value"]
        b2 = shell_cmd("spawn browser http://127.0.0.1:7712/")["value"]
        assert b1["ok"] and b1["id"] == "browser#1", b1
        assert b2["ok"] and b2["id"] == "browser#2", b2
        assert "surface" in json.dumps(b1["ui_tree"]) and "surface" in json.dumps(b2["ui_tree"])

        b1_go = shell_cmd("send browser#1 go http://127.0.0.1:7712/app/demo")["value"]
        assert b1_go["ok"] and b1_go["state"]["url"] == "http://127.0.0.1:7712/app/demo", b1_go

        wm_st = shell_cmd("wm")["value"]
        pane_ids = [p["id"] for p in wm_st["flatland_panes"]]
        print("  wm flatland_panes:", wm_st["flatland_panes"])
        for pid in ("counter#1", "browser#1", "browser#2"):
            assert pid in pane_ids, f"missing {pid} in wm flatland_panes: {pane_ids}"
        time.sleep(1.5)
        qmp_screendump(f"{OUT}/desktop-panes.png")
        print("  PASS: multi-instance browser panes + Flatland WM layout verified")

        # 5. Live Unit Hot-Reload Preserving Instance State Across Both Renderers
        print("\n=== 5. Hot-Reload `counter` Preserving State Across Both Renderers ===")
        src_cnt = shell_cmd("source counter")["value"]
        assert isinstance(src_cnt, str) and "ui.render" in src_cnt
        patched_cnt = src_cnt.replace('ui.badge(take meta, tone)', 'ui.badge("HOT_V2", "ochre")')
        code, comp_cnt = http_json("POST", "/_hirsel/units/counter/compile", {"source": patched_cnt})
        assert code == 200 and comp_cnt["ok"], comp_cnt

        _, all_inst2 = http_json("GET", "/_hirsel/instances")
        by_id2 = {i["id"]: i for i in all_inst2}
        assert by_id2["counter#1"]["state"]["n"] == 2 and "HOT_V2" in json.dumps(by_id2["counter#1"]["ui_tree"]), by_id2["counter#1"]
        assert by_id2["counter#2"]["state"]["n"] == 1 and "HOT_V2" in json.dumps(by_id2["counter#2"]["ui_tree"]), by_id2["counter#2"]
        print("  PASS: counter#1 (flatland, n=2) & counter#2 (figments, n=1) hot-reloaded with HOT_V2!")

        # 6. Live-Editable `wm` Unit + Non-Brickable Invariant Guard
        print("\n=== 6. Live-Editable `wm` Unit & Non-Brickable Invariant Guard ===")
        src_wm = shell_cmd("source wm")["value"]
        assert isinstance(src_wm, str) and "wm@hirsel" in src_wm

        # 6a. Broken WM #1: overlapping rects
        bad_overlap_wm = r'''
let out_j = "{\"capture_allowed\":true,\"focused\":\"figments\",\"top_badge\":\"bad\",\"figments\":{\"x\":8,\"y\":52,\"w\":600,\"h\":600},\"vm_dev\":{\"x\":100,\"y\":100,\"w\":400,\"h\":400},\"panes\":[{\"id\":\"counter#1\",\"x\":100,\"y\":100,\"w\":200,\"h\":200},{\"id\":\"browser#1\",\"x\":100,\"y\":100,\"w\":200,\"h\":200}]}"
os.emit_json(mut ctx, take out_j)
'''
        _, r_bad1 = http_json("POST", "/_hirsel/units/wm/compile", {"source": bad_overlap_wm})
        assert r_bad1["ok"] is False and r_bad1.get("guard_rejected") is True, r_bad1
        print("  PASS: overlapping WM rejected by guard:", r_bad1["error"])

        # 6b. Broken WM #2: violates SAS lockdown security invariant (`capture_allowed` stays true!)
        bad_sas_wm = src_wm.replace('if sas { "false" } else { "true" }', '"true"')
        _, r_bad2 = http_json("POST", "/_hirsel/units/wm/compile", {"source": bad_sas_wm})
        assert r_bad2["ok"] is False and r_bad2.get("guard_rejected") is True, r_bad2
        print("  PASS: SAS-violating WM rejected by guard:", r_bad2["error"])

        # 6c. Valid customized WM (custom top_badge + 12px gap)
        custom_wm = src_wm.replace("wm@hirsel", "wm@custom-v2").replace("let gap = 8u64", "let gap = 12u64")
        _, r_good = http_json("POST", "/_hirsel/units/wm/compile", {"source": custom_wm})
        assert r_good["ok"] is True and r_good.get("wm_verified") is True, r_good
        wm_st2 = shell_cmd("wm")["value"]
        assert wm_st2["top_badge"] == "wm@custom-v2", wm_st2
        print("  PASS: valid custom WM hot-swapped live (top_badge=wm@custom-v2)!")

        # 7. MCP Tools Verification
        print("\n=== 7. MCP Tools (`os_which`, `os_instance_*`) ===")
        def mcp_call(tool_name: str, arguments: dict) -> dict:
            code, r = http_json("POST", "/_hirsel/mcp", {
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": tool_name, "arguments": arguments},
            })
            assert code == 200 and "result" in r, r
            return json.loads(r["result"]["content"][0]["text"])

        m_which = mcp_call("os_which", {"name": "browser"})
        assert m_which["ok"] and m_which["kind"] == "system-unit", m_which
        m_sp = mcp_call("os_instance_spawn", {"unit": "mon", "target": "figments"})
        assert m_sp["ok"] and m_sp["id"] == "mon#1", m_sp
        m_cl = mcp_call("os_instance_close", {"id": "mon#1"})
        assert m_cl["ok"] and m_cl["closed"] == "mon#1", m_cl
        print("  PASS: MCP tools verified")

        # Give Fxfs flush a brief moment before cold reboot
        time.sleep(1.5)
    finally:
        stop_qemu(proc)

    # ── BOOT 2: Cold-Reboot Persistence on Fxfs ───────────────────────────────
    print("\n=== 8. Cold-Reboot Persistence Verification ===")
    proc2 = start_qemu(f"{OUT}/serial-boot2.log")
    try:
        wait_for_desktop(proc2, "boot2")
        time.sleep(2.0)

        _, all_inst_after = http_json("GET", "/_hirsel/instances")
        by_id_after = {i["id"]: i for i in all_inst_after}
        assert "counter#1" in by_id_after and by_id_after["counter#1"]["state"]["n"] == 2 and by_id_after["counter#1"]["target"] == "flatland", by_id_after
        assert "HOT_V2" in json.dumps(by_id_after["counter#1"]["ui_tree"]), by_id_after["counter#1"]
        assert "counter#2" in by_id_after and by_id_after["counter#2"]["state"]["n"] == 1 and by_id_after["counter#2"]["target"] == "figments", by_id_after
        assert "browser#1" in by_id_after and by_id_after["browser#1"]["state"]["url"] == "http://127.0.0.1:7712/app/demo", by_id_after

        wm_after = shell_cmd("wm")["value"]
        assert wm_after["top_badge"] == "wm@custom-v2", wm_after
        print("  PASS: All instances, states, renderer targets, hot-swapped counter, and custom WM survived cold reboot!")
        qmp_screendump(f"{OUT}/desktop-after-reboot.png")
    finally:
        stop_qemu(proc2)

    print("\nALL UNIFIED UI FRAMEWORK + MULTI-INSTANCE + LIVE WM E2E TESTS PASSED!")


if __name__ == "__main__":
    main()
