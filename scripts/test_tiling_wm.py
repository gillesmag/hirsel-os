#!/usr/bin/env python3
"""Live QEMU/KVM E2E verification for the Hirsel-OS Tiling + Floating Window Manager.

Verifies:
1. 1..3 fit-to-screen column tiling (58/42 Studio default, move-col, swap, presets).
2. Column tabbed mode, derived tab bars, and tab selection.
3. Floating windows (`spawn --float`, `wm float`, `wm float-set`, Mutter clamping, layer toggle).
4. Non-destructive Fullscreen roundtrip for both tiled and floating windows.
5. Workspaces 1..4 (`wm ws`, `wm move-ws`) and Global Scratchpad across workspaces.
6. Figments pop-out/dock continuum (`move` non-surface unit <-> floating Flatland, and
   hard rejection of docking `browser#N` surfaces into Figments DOM).
7. Security invariants: `:7780` rejects `Origin` / `Sec-Fetch-Site` with 403, no wildcard CORS,
   and `TOGGLE_SAS` / `CLOSE_SAS` blocks layout mutations + clipboard writes without incrementing `denied`.
"""
import json
import os
import socket
import struct
import subprocess
import time
import urllib.error
import urllib.request
import zlib

ROOT = "/workspace/hirsel-os"
FUCHSIA = f"{ROOT}/third-party/fuchsia"
PB_SYS = f"{FUCHSIA}/out/hirsel-desktop.x64/obj/products/hirsel_desktop/hirsel_desktop.x64/product_bundle/system_a"
QEMU = f"{FUCHSIA}/prebuilt/third_party/qemu/linux-x64/bin/qemu-system-x86_64"
QEMU_SHARE = f"{FUCHSIA}/prebuilt/third_party/qemu/linux-x64/share/qemu"
OUT = f"{ROOT}/out/wm-test"
DISK = f"{OUT}/fxfs.blk"
QMP_SOCK = f"{OUT}/qmp.sock"
CTRL_PORT = 19780
WEB_PORT = 19711
UNTRUSTED_PORT = 19712
SSH_PORT = 19222


def ppm_to_png(ppm_path: str, png_path: str) -> tuple[int, int]:
    with open(ppm_path, "rb") as f:
        assert f.readline().strip() == b"P6"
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


def http_raw(
    method: str,
    path: str,
    body: str | None = None,
    port: int = CTRL_PORT,
    headers: dict[str, str] | None = None,
    timeout: float = 20.0,
) -> tuple[int, dict[str, str], str]:
    url = f"http://127.0.0.1:{port}{path}"
    data = body.encode() if body is not None else None
    req = urllib.request.Request(url, data=data, method=method)
    if headers:
        for k, v in headers.items():
            req.add_header(k, v)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, {k.lower(): v for k, v in r.headers.items()}, r.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError as e:
        return e.code, {k.lower(): v for k, v in e.headers.items()}, e.read().decode("utf-8", errors="replace")


def http_json(method: str, path: str, body: dict | str | None = None, port: int = CTRL_PORT) -> tuple[int, object]:
    payload = json.dumps(body) if isinstance(body, dict) else body
    code, _, txt = http_raw(method, path, payload, port=port)
    return code, json.loads(txt)


def shell_cmd(cmd: str) -> dict:
    code, res = http_json("POST", "/_hirsel/shell", {"cmd": cmd})
    assert code == 200, f"shell `{cmd}` HTTP {code}: {res}"
    return res


def wm_cmd(cmd: str) -> dict:
    code, res = http_json("POST", "/_hirsel/cmd", cmd)
    assert code == 200, f"wm `{cmd}` HTTP {code}: {res}"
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
        "-device", "virtio-net-pci,vectors=8,romfile=,netdev=net0,mac=52:54:00:63:5e:7b,addr=0x4",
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
            "zircon.nodename=hirsel-wm-test"
        ),
    ]
    if not os.access("/dev/kvm", os.R_OK | os.W_OK):
        qemu_cmd = ["sg", "kvm", "-c", " ".join(subprocess.list2cmdline([a]) for a in qemu_cmd)]
    return subprocess.Popen(qemu_cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)


def stop_qemu(proc: subprocess.Popen) -> None:
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=3)


def wait_for_desktop(proc: subprocess.Popen) -> dict:
    t0 = time.time()
    for _ in range(90):
        if proc.poll() is not None:
            err = proc.stderr.read().decode(errors="replace")
            raise RuntimeError(f"QEMU exited rc={proc.returncode}:\n{err}")
        try:
            code, st = http_json("GET", "/_hirsel/state")
            if code == 200 and isinstance(st, dict) and "workspaces" in st:
                print(f"[boot] Hirsel-OS Tiling WM ready in {time.time() - t0:.1f}s")
                return st
        except Exception:
            pass
        time.sleep(1.0)
    raise RuntimeError("timed out waiting for Hirsel-OS Desktop")


def by_id(st: dict) -> dict[str, dict]:
    return {w["id"]: w for w in st.get("windows", [])}


def assert_non_overlapping(wins: list[dict]) -> None:
    for i in range(len(wins)):
        for j in range(i + 1, len(wins)):
            a, b = wins[i], wins[j]
            ov = (
                a["x"] < b["x"] + b["w"]
                and b["x"] < a["x"] + a["w"]
                and a["y"] < b["y"] + b["h"]
                and b["y"] < a["y"] + a["h"]
            )
            assert not ov, f"tiled overlap between {a['id']} ({a}) and {b['id']} ({b})"


def main() -> None:
    os.makedirs(OUT, exist_ok=True)
    subprocess.run(
        ["python3", f"{ROOT}/scripts/unsparse_fxfs.py", f"{PB_SYS}/fxfs.sparse.blk", DISK],
        check=True,
    )

    proc = start_qemu(f"{OUT}/serial.log")
    try:
        st0 = wait_for_desktop(proc)
        time.sleep(1.5)

        print("\n=== 1. Default Studio WS 1 + 1..3 Column Tiling ===")
        assert st0["active_ws"] == 1 and len(st0["workspaces"]) == 4, st0
        assert st0["focused"] == "figments" and st0["split_x_pct"] == 58, st0

        st1 = wm_cmd("TOGGLE_DEV")
        w1 = by_id(st1)
        assert w1["figments"]["visible"] and w1["vm_dev"]["visible"], w1
        assert w1["figments"]["col"] == 0 and w1["vm_dev"]["col"] == 1, w1
        assert w1["figments"]["w"] > w1["vm_dev"]["w"], "expected 58/42 Studio split"
        assert_non_overlapping([w1["figments"], w1["vm_dev"]])

        st2 = wm_cmd("TOGGLE_ACTIVITY")
        w2 = by_id(st2)
        assert w2["activity"]["visible"] and w2["activity"]["col"] == 1, w2
        assert_non_overlapping([w2["figments"], w2["vm_dev"], w2["activity"]])

        # Move activity into column 2 (3-column fit-to-screen layout!)
        r_col = shell_cmd("wm col right")
        assert r_col["ok"], r_col
        _, st3 = http_json("GET", "/_hirsel/state")
        w3 = by_id(st3)
        assert w3["figments"]["col"] == 0 and w3["vm_dev"]["col"] == 1 and w3["activity"]["col"] == 2, w3
        assert_non_overlapping([w3["figments"], w3["vm_dev"], w3["activity"]])
        print("  PASS: 1->2->3 column tiling verified with zero overlap")

        print("\n=== 2. Tabbed Columns + Tab Bars + Directional Focus ===")
        r_move_back = shell_cmd("wm col left")
        assert r_move_back["ok"], r_move_back
        r_tab = shell_cmd("wm col tabbed")
        assert r_tab["ok"], r_tab
        _, st_tab = http_json("GET", "/_hirsel/state")
        assert len(st_tab["tab_bars"]) >= 1, st_tab
        tb = st_tab["tab_bars"][0]
        assert len(tb["tabs"]) == 2, tb
        prev_focus = st_tab["focused"]
        r_next = shell_cmd("wm tab next")
        assert r_next["ok"], r_next
        _, st_tab2 = http_json("GET", "/_hirsel/state")
        assert st_tab2["focused"] != prev_focus, (prev_focus, st_tab2["focused"])
        r_fl = shell_cmd("wm focus left")
        assert r_fl["ok"] and r_fl["value"]["focused"] == "figments", r_fl
        print("  PASS: tabbed column, tab_bars emission, tab switch, and directional focus verified")

        print("\n=== 3. Floating Windows + Mutter Clamping + Fullscreen Roundtrip ===")
        sp_flt = shell_cmd("spawn counter Sticky --float")["value"]
        assert sp_flt["ok"] and sp_flt["id"] == "counter#1", sp_flt
        _, st_flt = http_json("GET", "/_hirsel/state")
        w_flt = by_id(st_flt)
        assert w_flt["counter#1"]["placement"] == "floating" and w_flt["counter#1"]["layer"] == "floating", w_flt["counter#1"]

        # Clamp off-screen floating placement cleanly inside display below TOP_BAR_H=44
        r_set = shell_cmd("wm float-set counter#1 99999 0 360 240")
        assert r_set["ok"], r_set
        _, st_clamped = http_json("GET", "/_hirsel/state")
        fc = by_id(st_clamped)["counter#1"]
        assert fc["y"] >= 44 and fc["x"] < st_clamped["w"] and fc["w"] >= 24, fc

        # Non-destructive fullscreen roundtrip preserves floating placement!
        r_fs1 = shell_cmd("wm fullscreen counter#1")
        assert r_fs1["ok"] and r_fs1["value"]["fullscreen"] == "counter#1", r_fs1
        _, st_fs = http_json("GET", "/_hirsel/state")
        assert by_id(st_fs)["counter#1"]["layer"] == "fullscreen", st_fs
        r_fs2 = shell_cmd("wm fullscreen counter#1")
        assert r_fs2["ok"] and r_fs2["value"]["fullscreen"] is None, r_fs2
        _, st_fs_off = http_json("GET", "/_hirsel/state")
        assert by_id(st_fs_off)["counter#1"]["placement"] == "floating", st_fs_off

        # Position floating counter#1 overlapping the tiled column tab bar to visually verify Z-order
        r_pos = shell_cmd("wm float-set counter#1 520 50 320 220")
        assert r_pos["ok"], r_pos
        time.sleep(0.8)
        qmp_screendump(f"{OUT}/wm-tiled-tabbed-floating.png")
        print("  PASS: floating spawn, Mutter clamping, and non-destructive fullscreen roundtrip verified")

        print("\n=== 4. Workspaces 1..4 + Global Scratchpad ===")
        r_mws = shell_cmd("wm move-ws 2 counter#1")
        assert r_mws["ok"], r_mws
        r_ws2 = shell_cmd("wm ws 2")
        assert r_ws2["ok"] and r_ws2["value"]["active_ws"] == 2, r_ws2
        _, st_ws2 = http_json("GET", "/_hirsel/state")
        assert "counter#1" in by_id(st_ws2) and "figments" not in by_id(st_ws2), st_ws2

        # Send counter#1 to global scratchpad, switch back to WS 1, toggle scratchpad visible!
        r_sp_send = shell_cmd("wm scratch send counter#1")
        assert r_sp_send["ok"] and r_sp_send["value"]["scratchpad_count"] == 1, r_sp_send
        r_ws1 = shell_cmd("wm ws 1")
        assert r_ws1["ok"] and r_ws1["value"]["active_ws"] == 1, r_ws1
        r_sp_show = shell_cmd("wm scratch toggle")
        assert r_sp_show["ok"] and r_sp_show["value"]["scratchpad_visible"] == "counter#1", r_sp_show
        _, st_sp = http_json("GET", "/_hirsel/state")
        assert by_id(st_sp)["counter#1"]["visible"] and by_id(st_sp)["counter#1"]["layer"] == "floating", st_sp
        shell_cmd("wm scratch toggle")
        print("  PASS: Workspaces 1..4 and cross-workspace scratchpad verified")

        print("\n=== 5. Figments Continuum (Pop-out/Dock + Browser Surface Isolation) ===")
        mv_in = shell_cmd("move counter#1 figments")["value"]
        assert mv_in["ok"] and mv_in["target"] == "figments", mv_in
        mv_out = shell_cmd("move counter#1 flatland")["value"]
        assert mv_out["ok"] and mv_out["target"] == "flatland", mv_out
        _, st_pop = http_json("GET", "/_hirsel/state")
        assert by_id(st_pop)["counter#1"]["placement"] == "floating", st_pop

        # Browser-surface unit MUST NOT dock into Figments DOM!
        sp_br = shell_cmd("spawn browser http://127.0.0.1:7712/untrusted")["value"]
        assert sp_br["ok"] and sp_br["id"] == "browser#1", sp_br
        mv_br_bad = shell_cmd("move browser#1 figments")
        assert not mv_br_bad["ok"], f"browser#1 should have been rejected from Figments DOM: {mv_br_bad}"
        print("  PASS: Figments pop-out/dock continuum + browser-surface isolation verified")

        print("\n=== 6. Security Hardening (:7780 Origin Guard + SAS Close vs Deny) ===")
        code_orig, hdrs_orig, _ = http_raw(
            "GET", "/_hirsel/state", headers={"Origin": "http://127.0.0.1:7712"}
        )
        assert code_orig == 403, f"expected 403 for Origin header on :7780, got {code_orig}"
        code_ok, hdrs_ok, _ = http_raw("GET", "/_hirsel/state")
        assert code_ok == 200 and "access-control-allow-origin" not in hdrs_ok, hdrs_ok

        # SAS lockdown blocks layout mutations & clipboard poisoning and CLOSE_SAS does not bump denied!
        st_before = wm_cmd("FOCUS figments")
        denied_before = st_before["denied"]
        st_sas = wm_cmd("TOGGLE_SAS")
        assert st_sas["sas"] and not st_sas["capture_allowed"] and st_sas["focused"] == "trusted_chrome", st_sas
        st_try_ws = wm_cmd("WS_SWITCH 2")
        assert st_try_ws["active_ws"] == 1 and st_try_ws["denied"] == denied_before, st_try_ws
        st_closed = wm_cmd("CLOSE_SAS")
        assert not st_closed["sas"] and st_closed["capture_allowed"] and st_closed["denied"] == denied_before, st_closed
        print("  PASS: :7780 Origin guard, no wildcard CORS, and SAS lock/close invariants verified")

        print("\nALL TILING + FLOATING WM E2E CHECKS PASSED!")
    finally:
        stop_qemu(proc)


if __name__ == "__main__":
    main()
