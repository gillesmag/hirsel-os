// Figments Spatial Workstation on Hirsel-OS (Unixporn Minimalism × Figments "One Sun"):
//   - Self-hosted Host Grotesk + Fragment Mono typography (`/assets/fonts/fonts.css`), verified via `document.fonts`
//   - All 6 curated Figments OKLCH rooms (`/assets/themes.css`) synced whole-OS via `/_hirsel/theme`
//   - Real Figments Canvas engine (`/assets/figments-canvas.js`: A* elbow router + perfect-freehand)
//   - Full-bleed breathing canvas with frosted bottom-center Floating Tool Dock
//   - Top-Right Floating Settings Panel (Network / Wi-Fi / DNS / Caretaker, 6 Rooms, MicroVMs & Hardware)
//   - On-demand Rofi/Quickshell-style Command & Agent Drawer
//   - Chrome 160 HTML-in-Canvas (`<canvas content="drawable" layoutsubtree>` + `ctx.drawElementImage`)

pub const FIGMENTS_INDEX_HTML: &str = r#"<!doctype html>
<html lang="en" data-theme="darkroom">
<head>
<meta charset="utf-8" />
<title>Hirsel-OS // Figments</title>
<link rel="stylesheet" href="/assets/fonts/fonts.css" />
<link rel="stylesheet" href="/assets/themes.css" />
<script src="/assets/figments-canvas.js"></script>
<script src="/assets/hirsel-ui.js"></script>
<style>
  :root {
    --font-ui: "Host Grotesk", ui-sans-serif, system-ui, -apple-system, sans-serif;
    --font-mono: "Fragment Mono", ui-monospace, "JetBrains Mono", monospace;
    --r-xs: 6px;
    --r-sm: 10px;
    --r-md: 14px;
    --r-lg: 20px;
    --t-tap: 120ms;
    --ease-settle: cubic-bezier(0.22, 1, 0.36, 1);
  }
  * { box-sizing: border-box; margin: 0; padding: 0; }
  html, body {
    width: 100%;
    height: 100%;
    overflow: hidden;
    background: var(--ground);
    color: var(--ink);
    font-family: var(--font-ui);
    -webkit-font-smoothing: antialiased;
  }

  /* ── Full-bleed Studio Stage ── */
  .stage {
    position: relative;
    width: 100%;
    height: 100%;
    overflow: hidden;
    background: var(--ground);
  }
  canvas#spatial {
    width: 100%;
    height: 100%;
    display: block;
    cursor: grab;
  }
  canvas#spatial.ink-mode { cursor: crosshair; }
  canvas#spatial:active { cursor: grabbing; }

  /* ── Top-Left Studio Pill & Top-Right Settings Trigger Pill ── */
  .hud-pill, .settings-pill {
    position: absolute;
    top: 14px;
    z-index: 25;
    display: inline-flex;
    align-items: center;
    gap: 8px;
    height: 34px;
    padding: 0 12px;
    border-radius: 999px;
    background: var(--raised-a);
    backdrop-filter: blur(14px);
    border: 1px solid var(--line-strong);
    box-shadow: var(--pop-shadow);
    font-family: var(--font-ui);
    font-size: 12.5px;
    font-weight: 600;
    line-height: 1;
    letter-spacing: -0.01em;
    color: var(--ink);
    user-select: none;
    cursor: pointer;
    transition: border-color var(--t-tap) var(--ease-settle), background var(--t-tap) var(--ease-settle);
  }
  .hud-pill { left: 14px; }
  .settings-pill { right: 14px; }
  .hud-pill:hover, .settings-pill:hover { border-color: var(--line-warm); }
  .settings-pill[aria-expanded="true"] {
    background: var(--cobalt-tint);
    border-color: color-mix(in oklab, var(--cobalt) 45%, transparent);
    color: var(--cobalt);
  }
  .settings-pill svg {
    width: 14px;
    height: 14px;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.75;
    stroke-linecap: round;
    stroke-linejoin: round;
    flex: none;
  }
  .hud-dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--sap);
    flex: none;
  }
  .hud-sep {
    width: 1px;
    height: 12px;
    background: var(--line-strong);
  }
  .hud-meta {
    font-family: var(--font-mono);
    font-size: 10.5px;
    font-weight: 400;
    line-height: 1;
    color: var(--ink-3);
    font-variant-numeric: tabular-nums;
  }

  /* ── Bottom-Left Quiet Telemetry Micro-Pill ── */
  .status-pill {
    position: absolute;
    bottom: 14px;
    left: 14px;
    z-index: 15;
    display: inline-flex;
    align-items: center;
    gap: 7px;
    height: 28px;
    padding: 0 11px;
    border-radius: 999px;
    background: var(--raised-a);
    backdrop-filter: blur(10px);
    border: 1px solid var(--line);
    font-family: var(--font-mono);
    font-size: 10px;
    line-height: 1;
    color: var(--ink-3);
    font-variant-numeric: tabular-nums;
    pointer-events: none;
  }
  .status-pill .live-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--sap);
  }

  /* ── Bottom-Center Frosted Floating Tool Dock (Quickshell × Figments Rail) ── */
  .dock {
    position: absolute;
    bottom: 14px;
    left: 50%;
    transform: translateX(-50%);
    z-index: 30;
    display: inline-flex;
    align-items: center;
    gap: 3px;
    height: 44px;
    padding: 5px 7px;
    border-radius: 16px;
    background: var(--raised-a);
    backdrop-filter: blur(16px);
    border: 1px solid var(--line-strong);
    box-shadow: var(--pop-shadow);
  }
  .dock-sep {
    width: 1px;
    height: 20px;
    margin: 0 4px;
    background: var(--line);
    flex: none;
  }
  .tool-btn {
    appearance: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    height: 32px;
    min-width: 32px;
    padding: 0 10px;
    border: 0;
    border-radius: 10px;
    background: transparent;
    color: var(--ink-2);
    font-family: var(--font-ui);
    font-size: 12px;
    font-weight: 600;
    line-height: 1;
    letter-spacing: -0.005em;
    cursor: pointer;
    white-space: nowrap;
    transition: background var(--t-tap) var(--ease-settle), color var(--t-tap) var(--ease-settle);
  }
  .tool-btn svg {
    width: 15px;
    height: 15px;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.75;
    stroke-linecap: round;
    stroke-linejoin: round;
    flex: none;
  }
  .tool-btn:hover { background: var(--hover); color: var(--ink); }
  .tool-btn[aria-pressed="true"] {
    background: var(--cobalt-tint);
    color: var(--cobalt);
    box-shadow: inset 0 0 0 1px color-mix(in oklab, var(--cobalt) 35%, transparent);
  }
  .tool-btn.icon { width: 32px; padding: 0; }
  .tool-btn.danger:hover { background: var(--vermilion-tint); color: var(--vermilion-ink); }
  .zoom-val {
    font-family: var(--font-mono);
    font-size: 10.5px;
    line-height: 1;
    color: var(--ink-2);
    min-width: 38px;
    text-align: center;
    font-variant-numeric: tabular-nums;
    user-select: none;
  }
  @media (max-width: 920px) {
    .status-pill { display: none; }
  }
  @media (max-width: 820px) {
    .tool-btn .lbl { display: none; }
    .tool-btn { padding: 0 7px; }
  }

  /* ── Room Swatch Dot + Floating 6-Room Menu ── */
  .room-swatch {
    position: relative;
    width: 15px;
    height: 15px;
    border-radius: 50%;
    flex: none;
    background: var(--swatch-ground, var(--ground));
    box-shadow: inset 0 0 0 1px color-mix(in oklab, var(--ink) 26%, transparent);
  }
  .room-swatch::after {
    content: "";
    position: absolute;
    inset: 4px;
    border-radius: 50%;
    background: var(--swatch-accent, var(--cobalt));
  }
  .room-menu {
    position: absolute;
    bottom: 66px;
    left: 50%;
    transform: translateX(-50%);
    z-index: 45;
    min-width: 196px;
    padding: 6px;
    border-radius: 14px;
    background: var(--raised);
    border: 1px solid var(--line-strong);
    box-shadow: var(--pop-shadow);
    display: none;
    gap: 2px;
  }
  .room-menu.open { display: grid; }
  .room-menu .rm-head {
    padding: 5px 9px 4px;
    font-size: 10.5px;
    font-weight: 600;
    color: var(--ink-3);
    letter-spacing: 0.02em;
  }
  .room-opt {
    appearance: none;
    display: flex;
    align-items: center;
    gap: 9px;
    height: 32px;
    padding: 0 9px;
    border: 0;
    border-radius: 8px;
    background: transparent;
    color: var(--ink);
    font-family: var(--font-ui);
    font-size: 12.5px;
    font-weight: 500;
    line-height: 1;
    cursor: pointer;
    text-align: left;
  }
  .room-opt:hover { background: var(--hover); }
  .room-opt[aria-checked="true"] { background: var(--cobalt-tint); color: var(--cobalt); font-weight: 600; }
  .room-opt .tag {
    margin-left: auto;
    font-family: var(--font-mono);
    font-size: 9.5px;
    color: var(--ink-3);
  }

  /* ── Shared Floating Sheet (Top-Right Settings Panel & Command/Agent Drawer) ── */
  .sheet {
    position: absolute;
    top: 56px;
    right: 14px;
    max-height: calc(100% - 128px);
    width: 344px;
    z-index: 40;
    display: none;
    flex-direction: column;
    gap: 10px;
    padding: 14px;
    border-radius: 16px;
    background: var(--raised-a);
    backdrop-filter: blur(20px);
    border: 1px solid var(--line-strong);
    box-shadow: var(--pop-shadow);
    overflow-y: auto;
  }
  .sheet.open { display: flex; }
  .sheet-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding-bottom: 8px;
    border-bottom: 1px solid var(--line);
  }
  .sheet-head h2 {
    font-size: 13.5px;
    font-weight: 600;
    line-height: 1;
    letter-spacing: -0.015em;
  }
  .tabs {
    display: grid;
    grid-template-columns: repeat(3, 1fr);
    gap: 4px;
    padding: 3px;
    border-radius: 10px;
    background: var(--sunk);
    border: 1px solid var(--line);
  }
  .tab-btn {
    appearance: none;
    height: 28px;
    border: 0;
    border-radius: 7px;
    background: transparent;
    color: var(--ink-2);
    font-family: var(--font-ui);
    font-size: 11.5px;
    font-weight: 600;
    line-height: 1;
    cursor: pointer;
  }
  .tab-btn[aria-selected="true"] {
    background: var(--raised);
    color: var(--ink);
    box-shadow: 0 1px 3px var(--shade-contact);
  }
  .tab-pane { display: none; flex-direction: column; gap: 10px; }
  .tab-pane.active { display: flex; }

  .panel {
    padding: 11px 12px;
    border-radius: 12px;
    background: var(--paper);
    border: 1px solid var(--line);
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .panel-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }
  .panel h3 {
    font-size: 11px;
    font-weight: 600;
    line-height: 1;
    color: var(--ink-3);
    letter-spacing: 0.02em;
  }
  .kv {
    display: flex;
    align-items: center;
    justify-content: space-between;
    font-size: 11.5px;
    color: var(--ink-2);
  }
  .kv code {
    font-family: var(--font-mono);
    font-size: 10.5px;
    color: var(--ink);
  }
  .field-lbl {
    font-size: 10.5px;
    font-weight: 600;
    color: var(--ink-3);
    margin-bottom: -4px;
  }
  input, select, textarea {
    width: 100%;
    height: 32px;
    padding: 0 10px;
    border-radius: 8px;
    border: 1px solid var(--line-strong);
    background: var(--sunk);
    color: var(--ink);
    font-family: var(--font-mono);
    font-size: 11px;
    outline: none;
  }
  textarea {
    height: 152px;
    padding: 8px 10px;
    resize: vertical;
    line-height: 1.42;
    tab-size: 4;
  }
  input:focus, select:focus, textarea:focus { border-color: var(--cobalt); }
  .btn {
    appearance: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    height: 31px;
    padding: 0 12px;
    border-radius: 8px;
    border: 1px solid var(--line-strong);
    background: var(--raised);
    color: var(--ink);
    font-family: var(--font-ui);
    font-size: 12px;
    font-weight: 600;
    line-height: 1;
    cursor: pointer;
  }
  .btn:hover { background: var(--hover); }
  .btn.primary { background: var(--cobalt); color: var(--on-cobalt); border-color: transparent; }
  .btn.primary:hover { background: var(--cobalt-hi); }
  .btn.sm { height: 26px; padding: 0 9px; font-size: 11px; }
  .btn.danger { color: var(--vermilion-ink); border-color: color-mix(in oklab, var(--vermilion-ink) 40%, transparent); }

  /* Crisp iOS/Quickshell Switch */
  .switch {
    position: relative;
    width: 34px;
    height: 20px;
    border-radius: 999px;
    border: 1px solid var(--line-strong);
    background: var(--sunk);
    cursor: pointer;
    flex: none;
    transition: background var(--t-tap) var(--ease-settle);
  }
  .switch::after {
    content: "";
    position: absolute;
    top: 2px;
    left: 2px;
    width: 14px;
    height: 14px;
    border-radius: 50%;
    background: var(--ink-2);
    transition: transform var(--t-tap) var(--ease-settle), background var(--t-tap);
  }
  .switch[aria-checked="true"] { background: var(--cobalt); border-color: transparent; }
  .switch[aria-checked="true"]::after { transform: translateX(14px); background: var(--on-cobalt); }

  .room-grid {
    display: grid;
    grid-template-columns: repeat(2, 1fr);
    gap: 6px;
  }
  .room-card {
    appearance: none;
    display: flex;
    align-items: center;
    gap: 9px;
    padding: 9px 10px;
    border-radius: 10px;
    border: 1px solid var(--line);
    background: var(--paper);
    color: var(--ink);
    font-family: var(--font-ui);
    font-size: 12px;
    font-weight: 600;
    line-height: 1;
    cursor: pointer;
  }
  .room-card:hover { border-color: var(--line-warm); }
  .room-card[aria-checked="true"] {
    background: var(--cobalt-tint);
    border-color: color-mix(in oklab, var(--cobalt) 45%, transparent);
    color: var(--cobalt);
  }
  .chip-list { display: flex; flex-wrap: wrap; gap: 5px; }
  .chip {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 3px 8px;
    border-radius: 999px;
    background: var(--sunk);
    border: 1px solid var(--line);
    font-family: var(--font-mono);
    font-size: 10px;
    color: var(--ink-2);
  }
  .muted-note {
    font-size: 11px;
    line-height: 1.45;
    color: var(--ink-3);
  }
  pre {
    font-family: var(--font-mono);
    font-size: 10px;
    line-height: 1.45;
    white-space: pre-wrap;
    word-break: break-word;
    color: var(--ink-2);
  }
  .kbd-row {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    font-size: 10.5px;
    color: var(--ink-3);
    padding-top: 2px;
  }
  kbd {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    padding: 2px 5px;
    border-radius: 5px;
    border: 1px solid var(--line-strong);
    background: var(--paper);
    color: var(--ink-2);
    font-family: var(--font-mono);
    font-size: 9.5px;
    line-height: 1;
  }

  /* ── Authentic Figments HTML-in-Canvas Cards (One Sun Material) ── */
  .hic-card {
    width: 268px;
    padding: 13px 15px;
    border-radius: 14px;
    background: var(--paper);
    border: 1px solid var(--studio-cobalt-stroke, var(--line-strong));
    color: var(--ink);
    font-family: var(--font-ui);
    box-shadow: inset 0 1px 0 var(--rim), 0 10px 24px var(--shade-cast);
  }
  .hic-card .top {
    display: flex;
    align-items: center;
    gap: 8px;
    margin-bottom: 7px;
  }
  .hic-card .dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    flex: none;
    background: var(--studio-cobalt-stroke, var(--cobalt));
  }
  .hic-card .h {
    font-family: var(--font-ui);
    font-weight: 600;
    font-size: 13px;
    line-height: 1.15;
    letter-spacing: -0.015em;
    color: var(--ink);
    flex: 1;
    min-width: 0;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .hic-card .rev {
    font-family: var(--font-mono);
    font-size: 9.5px;
    line-height: 1;
    color: var(--ink-3);
    font-variant-numeric: tabular-nums;
  }
  .hic-card .s {
    font-family: var(--font-mono);
    font-size: 10.5px;
    color: var(--ink-2);
    line-height: 1.48;
    word-break: break-word;
  }
  .hic-card .foot {
    display: flex;
    align-items: center;
    margin-top: 9px;
  }
  .hic-card .pill {
    display: inline-flex;
    align-items: center;
    height: 18px;
    padding: 0 8px;
    border-radius: 999px;
    font-family: var(--font-mono);
    font-size: 9.2px;
    font-weight: 400;
    line-height: 1;
    letter-spacing: 0.02em;
    background: var(--studio-cobalt-fill);
    color: var(--studio-cobalt-ink);
  }
  .hic-card.iris, .hic-card.purple { border-color: color-mix(in oklab, var(--studio-iris-stroke) 42%, var(--line)); }
  .hic-card.iris .dot, .hic-card.purple .dot { background: var(--studio-iris-stroke); }
  .hic-card.iris .pill, .hic-card.purple .pill { background: var(--studio-iris-fill); color: var(--studio-iris-ink); }

  .hic-card.sap, .hic-card.green { border-color: color-mix(in oklab, var(--studio-sap-stroke) 42%, var(--line)); }
  .hic-card.sap .dot, .hic-card.green .dot { background: var(--studio-sap-stroke); }
  .hic-card.sap .pill, .hic-card.green .pill { background: var(--studio-sap-fill); color: var(--studio-sap-ink); }

  .hic-card.vermilion, .hic-card.red { border-color: color-mix(in oklab, var(--studio-vermilion-stroke) 42%, var(--line)); }
  .hic-card.vermilion .dot, .hic-card.red .dot { background: var(--studio-vermilion-stroke); }
  .hic-card.vermilion .pill, .hic-card.red .pill { background: var(--studio-vermilion-fill); color: var(--studio-vermilion-ink); }

  .hic-card.ochre, .hic-card.amber { border-color: color-mix(in oklab, var(--studio-ochre-stroke) 42%, var(--line)); }
  .hic-card.ochre .dot, .hic-card.amber .dot { background: var(--studio-ochre-stroke); }
  .hic-card.ochre .pill, .hic-card.amber .pill { background: var(--studio-ochre-fill); color: var(--studio-ochre-ink); }

  /* ── Unified Hirsel `ui@1` Interactive App Instances Layer on Figments Canvas ── */
  #ui-instances-layer {
    position: absolute;
    inset: 0;
    pointer-events: none;
    z-index: 18;
    overflow: hidden;
  }
  .hui-win {
    position: absolute;
    pointer-events: auto;
    display: flex;
    flex-direction: column;
    background: var(--paper);
    border: 1px solid var(--line-strong);
    border-radius: 12px;
    box-shadow: var(--pop-shadow);
    overflow: hidden;
    min-width: 260px;
  }
  .hui-win-head {
    display: flex;
    align-items: center;
    gap: 8px;
    height: 30px;
    padding: 0 8px 0 10px;
    background: var(--raised);
    border-bottom: 1px solid var(--line);
    cursor: grab;
    user-select: none;
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--ink);
  }
  .hui-win-head:active { cursor: grabbing; }
  .hui-win-dot { width: 7px; height: 7px; border-radius: 50%; background: var(--sap); flex: none; }
  .hui-win-title { flex: 1; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .hui-win-act {
    height: 20px;
    padding: 0 7px;
    border-radius: 6px;
    border: 1px solid var(--line-strong);
    background: var(--paper);
    color: var(--ink-2);
    font-family: var(--font-mono);
    font-size: 10px;
    cursor: pointer;
  }
  .hui-win-act:hover { color: var(--ink); border-color: var(--cobalt); }
  .hui-win-act.close { color: var(--vermilion); border-color: color-mix(in oklab, var(--vermilion) 45%, transparent); }
  .hui-win-body { padding: 10px; flex: 1; overflow: auto; display: flex; flex-direction: column; }
</style>
</head>
<body>
  <div class="stage">
    <canvas id="spatial" content="drawable" layoutsubtree></canvas>
    <div id="ui-instances-layer"></div>

    <!-- Top-Left Quiet Studio HUD Pill -->
    <button class="hud-pill" onclick="toggleDrawer()" title="Toggle Command & Agent Drawer (/)">
      <span class="hud-dot"></span>
      <span>Figments</span>
      <span class="hud-sep"></span>
      <span class="hud-meta" id="hud-meta">chromium 160 · darkroom</span>
    </button>

    <!-- Top-Right Settings Trigger Pill (Network / Wi-Fi / Rooms / System) -->
    <button class="settings-pill" id="settings-btn" aria-expanded="false" onclick="toggleSettings()" title="System & Network Settings (,)">
      <svg viewBox="0 0 24 24"><path d="M5 12.55a11 11 0 0 1 14.08 0"/><path d="M1.42 9a16 16 0 0 1 21.16 0"/><path d="M8.53 16.11a6 6 0 0 1 6.95 0"/><circle cx="12" cy="20" r="1"/></svg>
      <span class="hud-sep"></span>
      <svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9c.26.6.85 1 1.51 1H21a2 2 0 1 1 0 4h-.09c-.66 0-1.25.4-1.51 1z"/></svg>
      <span>Settings</span>
    </button>

    <!-- Bottom-Left Quiet Telemetry Micro-Pill -->
    <div class="status-pill" id="status-pill">
      <span class="live-dot"></span>
      <span id="status-txt">initializing…</span>
    </div>

    <!-- 6-Room Swatch Popover Menu -->
    <div class="room-menu" id="room-menu" role="menu">
      <div class="rm-head">Room</div>
      <button class="room-opt" data-room="darkroom" onclick="setThemeRoom('darkroom')">
        <span class="room-swatch" style="--swatch-ground:#120f0c;--swatch-accent:#6393fd"></span>Darkroom<span class="tag">dark</span>
      </button>
      <button class="room-opt" data-room="paper" onclick="setThemeRoom('paper')">
        <span class="room-swatch" style="--swatch-ground:#f4eee6;--swatch-accent:#1f43d9"></span>Paper<span class="tag">light</span>
      </button>
      <button class="room-opt" data-room="folio" onclick="setThemeRoom('folio')">
        <span class="room-swatch" style="--swatch-ground:#ece2d2;--swatch-accent:#b2532a"></span>Folio<span class="tag">warm</span>
      </button>
      <button class="room-opt" data-room="gallery" onclick="setThemeRoom('gallery')">
        <span class="room-swatch" style="--swatch-ground:#f3f5f8;--swatch-accent:#1b7e78"></span>Gallery<span class="tag">cool</span>
      </button>
      <button class="room-opt" data-room="blueprint" onclick="setThemeRoom('blueprint')">
        <span class="room-swatch" style="--swatch-ground:#141f34;--swatch-accent:#63c6de"></span>Blueprint<span class="tag">draft</span>
      </button>
      <button class="room-opt" data-room="conservatory" onclick="setThemeRoom('conservatory')">
        <span class="room-swatch" style="--swatch-ground:#111c16;--swatch-accent:#74c97b"></span>Conservatory<span class="tag">sage</span>
      </button>
    </div>

    <!-- Bottom-Center Frosted Floating Tool Dock -->
    <div class="dock" role="toolbar" aria-label="Figments Tool Rail">
      <button id="tool-select" class="tool-btn" aria-pressed="true" onclick="setTool('select')" title="Select & Pan">
        <svg viewBox="0 0 24 24"><path d="M5 3l14 9-6 1.5L10.5 20z"/></svg>
        <span class="lbl">Select</span>
      </button>
      <button id="tool-ink" class="tool-btn" aria-pressed="false" onclick="setTool('ink')" title="Freehand Ink">
        <svg viewBox="0 0 24 24"><path d="M12 19l7-7 3 3-7 7-3-3z"/><path d="M18 13l-1.5-7.5L2 2l3.5 14.5L13 18l5-5z"/><path d="M2 2l7.586 7.586"/></svg>
        <span class="lbl">Ink</span>
      </button>
      <button class="tool-btn" onclick="addNote()" title="Add Spatial Note">
        <svg viewBox="0 0 24 24"><rect x="4" y="4" width="16" height="16" rx="3"/><path d="M12 8v8M8 12h8"/></svg>
        <span class="lbl">Note</span>
      </button>

      <div class="dock-sep"></div>

      <button class="tool-btn" onclick="runAgent()" title="Run Pure-Hirsel Autonomous Agent">
        <svg viewBox="0 0 24 24"><path d="M12 3l2.2 5.8L20 11l-5.8 2.2L12 19l-2.2-5.8L4 11l5.8-2.2z"/></svg>
        <span class="lbl">Agent</span>
      </button>
      <button class="tool-btn danger" onclick="stageEffect()" title="Stage Protected Outbox Ceremony (F5)">
        <svg viewBox="0 0 24 24"><path d="M12 3l8 4v6c0 5-3.5 7.5-8 9-4.5-1.5-8-4-8-9V7l8-4z"/></svg>
        <span class="lbl">Outbox</span>
      </button>
      <button class="tool-btn" onclick="cmd('TOGGLE_DEV')" title="Toggle System Shell (F2)">
        <svg viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="16" rx="3"/><path d="M7 10l3 2.5L7 15M12 15h5"/></svg>
      </button>
      <button class="tool-btn" onclick="cmd('TOGGLE_ACTIVITY')" title="Toggle Activity Manager (F7)">
        <svg viewBox="0 0 24 24"><path d="M3 12h4l2.5-6 4 12 2.5-6h5"/></svg>
      </button>
      <button class="tool-btn" onclick="cmd('TOGGLE_WEB')" title="Toggle Isolated Web #2 (F3)">
        <svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3a14 14 0 0 1 0 18M12 3a14 14 0 0 0 0 18"/></svg>
      </button>

      <div class="dock-sep"></div>

      <button class="tool-btn icon" onclick="toggleRoomMenu()" title="Switch Curated Room">
        <span class="room-swatch" id="dock-swatch"></span>
      </button>
      <button class="tool-btn icon" onclick="zoomBy(-10)" title="Zoom Out">
        <svg viewBox="0 0 24 24"><path d="M6 12h12"/></svg>
      </button>
      <span class="zoom-val" id="zoom-val">100%</span>
      <button class="tool-btn icon" onclick="zoomBy(10)" title="Zoom In">
        <svg viewBox="0 0 24 24"><path d="M12 6v12M6 12h12"/></svg>
      </button>

      <div class="dock-sep"></div>

      <button id="drawer-btn" class="tool-btn icon" aria-pressed="false" onclick="toggleDrawer()" title="Command & Inspector Drawer (/)">
        <svg viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="16" rx="3"/><path d="M15 4v16"/></svg>
      </button>
    </div>

    <!-- Top-Right Floating Settings Panel (Network / Wi-Fi / Rooms / System) -->
    <aside class="sheet" id="settings-sheet" aria-label="System Settings">
      <div class="sheet-head">
        <h2>Settings</h2>
        <button class="tool-btn icon" onclick="toggleSettings(false)" title="Close">
          <svg viewBox="0 0 24 24"><path d="M18 6L6 18M6 6l12 12"/></svg>
        </button>
      </div>

      <div class="tabs" role="tablist">
        <button class="tab-btn" role="tab" aria-selected="true" data-tab="net" onclick="setSettingsTab('net')">Network</button>
        <button class="tab-btn" role="tab" aria-selected="false" data-tab="rooms" onclick="setSettingsTab('rooms')">Rooms</button>
        <button class="tab-btn" role="tab" aria-selected="false" data-tab="sys" onclick="setSettingsTab('sys')">System</button>
      </div>

      <!-- Network & Wi-Fi Tab -->
      <div class="tab-pane active" id="tab-net">
        <div class="panel">
          <div class="panel-row">
            <h3>Host &amp; Egress</h3>
            <button class="btn sm" id="caretaker-btn" onclick="toggleCaretaker()">Active</button>
          </div>
          <div class="kv"><span>Ethernet</span><code id="net-eth">virtio-net · up</code></div>
          <div class="kv"><span>vm-dev Subnet</span><code id="net-vm">10.0.3.2/24 -> FIDL</code></div>
          <div class="kv"><span>Egress Gateway</span><code id="net-gw">egress_gw.cm (99 TLS)</code></div>
        </div>

        <div class="panel">
          <div class="panel-row">
            <h3>Wi-Fi (WLAN)</h3>
            <button class="switch" id="wifi-toggle" role="switch" aria-checked="true" onclick="toggleWifi()" title="Toggle Wi-Fi Radio"></button>
          </div>
          <div class="muted-note" id="wifi-hw-note">Driver ready for bare-metal WLAN NIC · config persisted on Fxfs.</div>
          <div class="field-lbl">Network SSID</div>
          <input id="wifi-ssid" placeholder="e.g. Studio-5G" />
          <div class="field-lbl">Security</div>
          <select id="wifi-sec">
            <option value="WPA3-SAE">WPA3-SAE (Recommended)</option>
            <option value="WPA2-PSK">WPA2-PSK</option>
            <option value="Open">Open</option>
          </select>
          <div class="field-lbl">Passphrase (write-only)</div>
          <input id="wifi-pass" type="password" placeholder="Enter passphrase…" />
          <div class="panel-row">
            <button class="btn primary" style="flex:1" onclick="saveNetworkSettings()">Save Wi-Fi &amp; Network</button>
          </div>
          <div class="chip-list" id="wifi-saved"></div>
        </div>

        <div class="panel">
          <h3>IP &amp; DNS</h3>
          <div class="panel-row">
            <span style="font-size:11.5px;color:var(--ink-2)">Addressing</span>
            <select id="net-mode" style="width:120px;height:28px">
              <option value="dhcp">DHCP</option>
              <option value="static">Static</option>
            </select>
          </div>
          <div class="field-lbl">Primary / Secondary DNS</div>
          <div class="panel-row">
            <input id="dns-1" value="1.1.1.1" placeholder="1.1.1.1" />
            <input id="dns-2" value="9.9.9.9" placeholder="9.9.9.9" />
          </div>
          <div class="muted-note" id="settings-save-msg"></div>
        </div>
      </div>

      <!-- 6 Curated OKLCH Rooms & Display Scale Tab -->
      <div class="tab-pane" id="tab-rooms">
        <div class="panel">
          <div class="panel-row">
            <h3>Display &amp; UI Scale</h3>
            <code id="scale-readout" style="font-size:10.5px;color:var(--ink-2)">125%</code>
          </div>
          <div class="muted-note">Rescales the entire Flatland compositor, Top Bar, and Chromium UI live (persisted on Fxfs).</div>
          <div style="display:grid;grid-template-columns:repeat(5,1fr);gap:5px">
            <button class="btn sm scale-opt" data-scale="100" onclick="setUiScale(100)">100%</button>
            <button class="btn sm scale-opt" data-scale="125" onclick="setUiScale(125)">125%</button>
            <button class="btn sm scale-opt" data-scale="150" onclick="setUiScale(150)">150%</button>
            <button class="btn sm scale-opt" data-scale="175" onclick="setUiScale(175)">175%</button>
            <button class="btn sm scale-opt" data-scale="200" onclick="setUiScale(200)">200%</button>
          </div>
        </div>
        <div class="panel">
          <h3>Curated Rooms (Whole-OS Sync)</h3>
          <div class="muted-note">Updates Flatland compositor, top bar islands, vm-dev terminal, and Figments together.</div>
          <div class="room-grid">
            <button class="room-card" data-room="darkroom" onclick="setThemeRoom('darkroom')">
              <span class="room-swatch" style="--swatch-ground:#120f0c;--swatch-accent:#6393fd"></span>Darkroom
            </button>
            <button class="room-card" data-room="paper" onclick="setThemeRoom('paper')">
              <span class="room-swatch" style="--swatch-ground:#f4eee6;--swatch-accent:#1f43d9"></span>Paper
            </button>
            <button class="room-card" data-room="folio" onclick="setThemeRoom('folio')">
              <span class="room-swatch" style="--swatch-ground:#ece2d2;--swatch-accent:#b2532a"></span>Folio
            </button>
            <button class="room-card" data-room="gallery" onclick="setThemeRoom('gallery')">
              <span class="room-swatch" style="--swatch-ground:#f3f5f8;--swatch-accent:#1b7e78"></span>Gallery
            </button>
            <button class="room-card" data-room="blueprint" onclick="setThemeRoom('blueprint')">
              <span class="room-swatch" style="--swatch-ground:#141f34;--swatch-accent:#63c6de"></span>Blueprint
            </button>
            <button class="room-card" data-room="conservatory" onclick="setThemeRoom('conservatory')">
              <span class="room-swatch" style="--swatch-ground:#111c16;--swatch-accent:#74c97b"></span>Conservatory
            </button>
          </div>
        </div>
      </div>

      <!-- System, MicroVMs & Vault Tab -->
      <div class="tab-pane" id="tab-sys">
        <div class="panel">
          <div class="panel-row">
            <h3>Linux MicroVMs (AMD-SVM)</h3>
            <button class="btn sm" onclick="spawnExtraVm()">+ Spawn VM</button>
          </div>
          <div id="sys-vms" class="muted-note">Loading…</div>
        </div>
        <div class="panel">
          <div class="panel-row">
            <h3>Sealed Egress Vault</h3>
            <button class="btn sm danger" onclick="cmd('TOGGLE_SAS')">SAS Vault (F6)</button>
          </div>
          <div id="sys-secrets" class="muted-note">Loading…</div>
        </div>
        <div class="panel">
          <h3>Hardware &amp; Kernel</h3>
          <div class="kv"><span>Kernel</span><code>Zircon + AMD-SVM</code></div>
          <div class="kv"><span>Compositor</span><code>Flatland + sysmem2</code></div>
          <div class="kv"><span>Storage</span><code>Fxfs (/data)</code></div>
        </div>
      </div>
    </aside>

    <!-- On-Demand Slide-Over Command & Inspector Drawer -->
    <aside class="sheet" id="drawer" aria-label="Command and Inspector">
      <div class="sheet-head">
        <h2>Command &amp; Inspector</h2>
        <button class="tool-btn icon" onclick="toggleDrawer(false)" title="Close">
          <svg viewBox="0 0 24 24"><path d="M18 6L6 18M6 6l12 12"/></svg>
        </button>
      </div>
      <div class="panel">
        <h3>Autonomous Pure-Hirsel Agent</h3>
        <input id="agent-in" value="Audit Zircon + Linux vm-dev and stage report" />
        <button class="btn primary" onclick="runAgent()">Execute Verified Loop</button>
        <pre id="agent-out">Idle · zero ambient capabilities.</pre>
      </div>
      <div class="panel">
        <div class="panel-row">
          <h3>Live App Internals (Inline Hirsel)</h3>
          <code id="app-rev-badge" style="font-size:10px;color:var(--ink-3)">rev 1</code>
        </div>
        <div class="panel-row">
          <select id="app-select" onchange="loadSelectedApp()" style="flex:1"></select>
          <button class="btn sm" onclick="refreshAppsList()">Refresh</button>
        </div>
        <textarea id="app-source" spellcheck="false" placeholder="Select an app to view/edit its running Hirsel code…"></textarea>
        <div class="panel-row">
          <button class="btn primary sm" id="app-save-btn" style="flex:1" onclick="saveSelectedApp()">Check &amp; Hot-Swap</button>
          <button class="btn sm" onclick="runSelectedApp()">Run</button>
          <button class="btn sm" id="app-rollback-btn" onclick="rollbackSelectedApp()">Rollback</button>
        </div>
        <div class="panel-row">
          <input id="app-ai-prompt" placeholder="Ask Codex / Antigravity / Claude to edit this app…" style="flex:1" />
          <button class="btn sm" onclick="aiEditSelectedApp()">Edit w/ AI</button>
        </div>
        <pre id="app-out">Ready · select `activity`, `applet_monitor`, `shell`, `os`, or `hirsel-wm`.</pre>
      </div>
      <div class="panel">
        <div class="panel-row">
          <h3>Native OS ACP Layer (Codex · Antigravity · Claude)</h3>
          <button class="btn sm" onclick="refreshAcpProviders()">Refresh</button>
        </div>
        <div class="panel-row">
          <select id="acp-provider" style="flex:1">
            <option value="codex">codex (vm-codex)</option>
            <option value="antigravity">antigravity (vm-antigravity)</option>
            <option value="claude-code">claude-code (vm-claude)</option>
          </select>
          <button class="btn sm" onclick="acpBootSelected()">Boot VM</button>
          <button class="btn sm" onclick="acpStopSelected()">Stop VM</button>
        </div>
        <div class="panel-row">
          <input id="acp-prompt" placeholder="Ask OS Token Broker (tier: balanced)…" style="flex:1" />
          <button class="btn primary sm" onclick="acpAsk()">Ask</button>
        </div>
        <pre id="acp-out">ACP Bus ready · ws://:7780/_hirsel/acp · MCP /_hirsel/mcp</pre>
      </div>
      <div class="panel">
        <div class="panel-row">
          <h3>Hirsel REPL &amp; Dynamic Runnable Units</h3>
          <button class="btn sm" onclick="refreshUnits()">Refresh</button>
        </div>
        <div class="panel-row">
          <input id="repl-in" placeholder="fn sq(x: u64) -> u64 { x * x } or :unit mytool" style="flex:1" />
          <button class="btn primary sm" onclick="replEval()">Eval</button>
        </div>
        <div class="panel-row">
          <input id="unit-name" placeholder="unit name (e.g. memcheck)" style="flex:1" />
          <button class="btn sm" onclick="replSaveUnit()">Compile Unit</button>
          <button class="btn sm" onclick="replClear()">Clear</button>
        </div>
        <div class="panel-row">
          <select id="unit-select" style="flex:1"></select>
          <input id="unit-args" placeholder="args…" style="width:90px" />
          <button class="btn primary sm" onclick="runSelectedUnit()">Run (0ms)</button>
        </div>
        <pre id="repl-out">REPL ready · define `fn`s, `let`s, then Compile Unit to run from hirsel-sh.</pre>
      </div>
      <div class="panel">
        <h3>Run Hirsel Script (os@1 Library)</h3>
        <input id="script-in" value='os.print_u64(mut ctx, "RAM MiB", os.mem_used_mb(ctx)); os.wm_open(mut ctx, "activity")' />
        <div class="panel-row">
          <button class="btn primary sm" style="flex:1" onclick="runHirselScript()">Compile &amp; Eval</button>
          <button class="btn sm" onclick="inspectTree()">Inspect OS Tree</button>
        </div>
        <pre id="script-out">OS-resident Hirsel compiler + evaluator ready.</pre>
      </div>
      <div class="panel">
        <h3>js@1 Codemode Sandbox</h3>
        <input id="js-in" value="return [os.apps().length, os.windows().length, os.activity().processes.length]" />
        <button class="btn" onclick="runCodemode()">Evaluate in Zero-Ambient Job</button>
        <pre id="js-out">Ready.</pre>
      </div>
      <div class="panel">
        <h3>Isolated Web #2 Origin</h3>
        <input id="web-url" value="http://127.0.0.1:7712/untrusted" />
        <button class="btn" onclick="navWeb()">Open in Fresh Context</button>
      </div>
      <div class="panel">
        <h3>Live Workstation State</h3>
        <pre id="wm-state">Connecting…</pre>
      </div>
      <div class="kbd-row">
        <span><kbd>F1</kbd> Figments</span>
        <span><kbd>F2</kbd> Shell</span>
        <span><kbd>F7</kbd> Activity</span>
        <span><kbd>F3</kbd> Web</span>
        <span><kbd>F4</kbd> Room</span>
        <span><kbd>F5</kbd> Outbox</span>
        <span><kbd>F6</kbd> SAS</span>
        <span><kbd>,</kbd> Settings</span>
        <span><kbd>/</kbd> Drawer</span>
      </div>
    </aside>
  </div>

<script>
const HIRSEL_TOKEN = "__HIRSEL_TOKEN__";
function apiPost(url, body) {
  return fetch(url, { method: 'POST', headers: { 'X-Hirsel-Token': HIRSEL_TOKEN }, body });
}
const canvas = document.getElementById('spatial');
const ctx = canvas.getContext('2d');
const hasDrawElement = !!(ctx && typeof ctx.drawElementImage === 'function');
const hasRequestPaint = !!(canvas && typeof canvas.requestPaint === 'function');
const FC = window.FigmentsCanvas || null;
const chromeMatch = navigator.userAgent.match(/Chrome\/([\d.]+)/);
const chromeVer = chromeMatch ? chromeMatch[1] : '160';

let drawElementWorked = false;
let drawElementErr = '';
let paintEvents = 0;
let reportedDiag = false;
let hostGroteskLoaded = false;
let fragmentMonoLoaded = false;
let activeTool = 'select';
let activeTheme = 'darkroom';
let wifiEnabled = true;
let lastSettingsSeq = 0;
let boardSnap = { rev: 0, camera: { cx: 0, cy: 0, zoom_pct: 100 }, cards: [], edges: [] };
let inkStrokes = [];
let activeInk = null;
let lastWm = null;
const domCards = new Map();
let dragCard = null, dragOx = 0, dragOy = 0;
let panActive = false, panSx = 0, panSy = 0, panCx0 = 0, panCy0 = 0;

function setTool(t) {
  activeTool = t;
  document.getElementById('tool-select').setAttribute('aria-pressed', String(t === 'select'));
  document.getElementById('tool-ink').setAttribute('aria-pressed', String(t === 'ink'));
  canvas.classList.toggle('ink-mode', t === 'ink');
}

function toggleDrawer(force) {
  const dr = document.getElementById('drawer');
  const open = typeof force === 'boolean' ? (dr.classList.toggle('open', force), force) : dr.classList.toggle('open');
  document.getElementById('drawer-btn').setAttribute('aria-pressed', String(open));
  if (open) {
    toggleSettings(false);
    refreshAppsList();
    refreshAcpProviders();
    refreshUnits();
  }
}

function toggleSettings(force) {
  const sh = document.getElementById('settings-sheet');
  const open = typeof force === 'boolean' ? (sh.classList.toggle('open', force), force) : sh.classList.toggle('open');
  document.getElementById('settings-btn').setAttribute('aria-expanded', String(open));
  if (open) {
    toggleDrawer(false);
    refreshSettingsData();
  }
}

function setSettingsTab(tab) {
  document.querySelectorAll('.tab-btn').forEach((b) => b.setAttribute('aria-selected', String(b.dataset.tab === tab)));
  document.querySelectorAll('.tab-pane').forEach((p) => p.classList.toggle('active', p.id === 'tab-' + tab));
  if (tab === 'sys' || tab === 'net') refreshSettingsData();
}

function toggleWifi() {
  wifiEnabled = !wifiEnabled;
  document.getElementById('wifi-toggle').setAttribute('aria-checked', String(wifiEnabled));
  saveNetworkSettings();
}

async function toggleCaretaker() {
  const act = lastWm && lastWm.agent_conn ? 'REVOKE' : 'RESTORE';
  await cmd(act);
  refreshSettingsData();
}

async function refreshSettingsData() {
  try {
    const [sres, nres, vres, secres] = await Promise.all([
      fetch('/_hirsel/settings'),
      fetch('/_hirsel/network'),
      fetch('/_hirsel/vms'),
      fetch('/_hirsel/secrets'),
    ]);
    const st = await sres.json();
    const net = await nres.json();
    const vms = await vres.json();
    const secs = await secres.json();

    wifiEnabled = st.wifi_enabled !== false;
    document.getElementById('wifi-toggle').setAttribute('aria-checked', String(wifiEnabled));
    applyScaleButtons(st.ui_scale_pct || 125, st.phys_w, st.phys_h);
    if (document.activeElement !== document.getElementById('wifi-ssid') && st.wifi_ssid) {
      document.getElementById('wifi-ssid').value = st.wifi_ssid;
    }
    if (st.wifi_security) document.getElementById('wifi-sec').value = st.wifi_security;
    if (st.net_mode) document.getElementById('net-mode').value = st.net_mode;
    if (st.dns_primary && document.activeElement !== document.getElementById('dns-1')) document.getElementById('dns-1').value = st.dns_primary;
    if (st.dns_secondary && document.activeElement !== document.getElementById('dns-2')) document.getElementById('dns-2').value = st.dns_secondary;

    const saved = Array.isArray(st.wifi_saved) ? st.wifi_saved : [];
    document.getElementById('wifi-saved').innerHTML = saved.length
      ? saved.map((s) => `<span class="chip">${escapeHtml(s)}</span>`).join('')
      : '<span class="muted-note">No saved Wi-Fi networks yet.</span>';

    document.getElementById('net-eth').textContent = net.ethernet || 'virtio-net · up';
    document.getElementById('net-vm').textContent = net.vm_subnet || '10.0.3.2/24 -> FIDL';
    document.getElementById('net-gw').textContent = `egress_gw.cm (${net.tls_roots || 99} TLS)`;
    document.getElementById('wifi-hw-note').textContent = net.wlan_note || 'Driver ready for bare-metal WLAN NIC · config persisted on Fxfs.';
    const cbtn = document.getElementById('caretaker-btn');
    const active = lastWm ? lastWm.agent_conn : true;
    cbtn.textContent = active ? 'Egress: Active' : 'Egress: Revoked';
    cbtn.className = active ? 'btn sm' : 'btn sm danger';

    const vmList = Array.isArray(vms.vms) ? vms.vms : [];
    document.getElementById('sys-vms').innerHTML = vmList
      .map((v) => `<div class="kv"><span>${escapeHtml(v.name)}</span><code>${v.ready ? 'ready' : 'booting'} · 64M</code></div>`)
      .join('');

    const secList = Array.isArray(secs.secrets) ? secs.secrets : [];
    document.getElementById('sys-secrets').innerHTML = secList
      .map((s) => `<div class="kv"><span>${escapeHtml(s.host)}</span><code>${s.live ? 'live key' : 'demo'} (${s.len}B)</code></div>`)
      .join('');
  } catch (_) {}
}

async function saveNetworkSettings() {
  const payload = {
    wifi_enabled: wifiEnabled,
    wifi_ssid: document.getElementById('wifi-ssid').value.trim(),
    wifi_security: document.getElementById('wifi-sec').value,
    wifi_passphrase: document.getElementById('wifi-pass').value,
    net_mode: document.getElementById('net-mode').value,
    dns_primary: document.getElementById('dns-1').value.trim() || '1.1.1.1',
    dns_secondary: document.getElementById('dns-2').value.trim() || '9.9.9.9',
  };
  const r = await apiPost('/_hirsel/settings', JSON.stringify(payload));
  if (r.ok) {
    document.getElementById('wifi-pass').value = '';
    document.getElementById('settings-save-msg').textContent = 'Saved to Fxfs /data/settings.json.';
    refreshSettingsData();
  }
}

async function spawnExtraVm() {
  const name = 'vm-' + (Math.floor(Math.random() * 90) + 10);
  await apiPost('/_hirsel/vms', JSON.stringify({ op: 'spawn', name }));
  refreshSettingsData();
}

function toggleRoomMenu() {
  document.getElementById('room-menu').classList.toggle('open');
}

function applyThemeLocal(room) {
  activeTheme = room;
  document.documentElement.setAttribute('data-theme', room);
  document.querySelectorAll('.room-opt, .room-card').forEach((btn) => {
    btn.setAttribute('aria-checked', String(btn.dataset.room === room));
  });
}

function applyScaleButtons(pct, pw, ph) {
  const cur = Number(pct) || 125;
  const el = document.getElementById('scale-readout');
  if (el) {
    const lw = pw ? Math.round(pw * 100 / cur) : 0;
    const lh = ph ? Math.round(ph * 100 / cur) : 0;
    el.textContent = pw && ph ? `${cur}% · ${pw}x${ph} (${lw}x${lh})` : `${cur}%`;
  }
  document.querySelectorAll('.scale-opt').forEach((btn) => {
    const active = Number(btn.dataset.scale) === cur;
    btn.className = active ? 'btn sm primary scale-opt' : 'btn sm scale-opt';
  });
}

async function setUiScale(pct) {
  applyScaleButtons(pct);
  const r = await apiPost('/_hirsel/settings', JSON.stringify({ ui_scale_pct: pct }));
  if (r.ok && r.ui_scale_pct) {
    applyScaleButtons(r.ui_scale_pct, r.phys_w, r.phys_h);
  }
}

async function setThemeRoom(room) {
  applyThemeLocal(room);
  document.getElementById('room-menu').classList.remove('open');
  await apiPost('/_hirsel/theme', JSON.stringify({ theme: room })).catch(() => {});
  triggerPaint();
}

window.addEventListener('keydown', (e) => {
  // Window Manager split-resize shortcuts work even when Figments Chromium holds focus:
  //   Alt/Option + ArrowLeft/Right/Up/Down (or H/J/K/L or [ / ] or 0 to reset)
  //   Ctrl + Shift + ArrowLeft/Right/Up/Down (or 0 to reset)
  if ((e.altKey && !e.ctrlKey && !e.metaKey) || (e.ctrlKey && e.shiftKey && !e.metaKey)) {
    let splitCmd = null;
    if (e.code === 'ArrowLeft' || e.code === 'BracketLeft' || (e.altKey && !e.ctrlKey && e.code === 'KeyH')) splitCmd = 'SPLIT_X_LEFT';
    else if (e.code === 'ArrowRight' || e.code === 'BracketRight' || (e.altKey && !e.ctrlKey && e.code === 'KeyL')) splitCmd = 'SPLIT_X_RIGHT';
    else if (e.code === 'ArrowUp' || (e.altKey && !e.ctrlKey && e.code === 'KeyK')) splitCmd = 'SPLIT_Y_UP';
    else if (e.code === 'ArrowDown' || (e.altKey && !e.ctrlKey && e.code === 'KeyJ')) splitCmd = 'SPLIT_Y_DOWN';
    else if (e.code === 'Digit0') splitCmd = 'SPLIT_RESET';
    if (splitCmd) {
      e.preventDefault();
      apiPost('/_hirsel/wm/split', JSON.stringify({ cmd: splitCmd })).catch(() => {});
      return;
    }
  }
  if (document.activeElement.tagName === 'INPUT' || document.activeElement.tagName === 'SELECT' || document.activeElement.tagName === 'TEXTAREA') return;
  if (e.key === '/') {
    e.preventDefault();
    toggleDrawer();
  } else if (e.key === ',') {
    e.preventDefault();
    toggleSettings();
  } else if (e.key === 'Escape') {
    document.getElementById('room-menu').classList.remove('open');
    toggleSettings(false);
    toggleDrawer(false);
  }
});

async function ensureFontsLoaded() {
  if (!document.fonts) return;
  try {
    await Promise.all([
      document.fonts.load('600 13px "Host Grotesk"'),
      document.fonts.load('400 12px "Fragment Mono"'),
      document.fonts.ready,
    ]);
    hostGroteskLoaded = document.fonts.check('600 13px "Host Grotesk"');
    fragmentMonoLoaded = document.fonts.check('400 12px "Fragment Mono"');
    triggerPaint();
    reportDiagNow();
  } catch (_) {}
}
ensureFontsLoaded();

function updateHud() {
  const z = boardSnap.camera.zoom_pct || 100;
  document.getElementById('zoom-val').textContent = z + '%';
  document.getElementById('hud-meta').textContent = `chromium ${chromeVer} · ${activeTheme}`;
  document.getElementById('status-txt').textContent = drawElementWorked
    ? `rev ${boardSnap.rev} · ${boardSnap.cards.length} cards · ${inkStrokes.length} ink`
    : `awaiting paint ${drawElementErr}`;
}
updateHud();

function reportDiagNow() {
  apiPost('/_hirsel/client-diag', JSON.stringify({
    chromeVer,
    hasDrawElement,
    hasRequestPaint,
    drawElementWorked,
    drawElementErr,
    figmentsEngineLoaded: !!(FC && typeof FC.routeElbow === 'function' && typeof FC.getStroke === 'function'),
    hostGroteskLoaded,
    fragmentMonoLoaded,
    paintEvents,
    boardRev: boardSnap.rev,
    boardCards: boardSnap.cards.length,
    boardEdges: boardSnap.edges.length,
    inkStrokes: inkStrokes.length
  })).catch(() => {});
}

function escapeHtml(s) {
  return String(s).replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;');
}

function syncBoardDom() {
  const activeIds = new Set();
  const cw = Math.max(320, canvas.width || 640);
  const compactW = cw < 580 ? Math.max(204, Math.floor((cw - 64) / 2)) : 284;
  for (const c of boardSnap.cards) {
    activeIds.add(c.id);
    let el = domCards.get(c.id);
    if (!el) {
      el = document.createElement('div');
      el.id = 'hic-' + c.id;
      el.setAttribute('drawable', '');
      canvas.appendChild(el);
      domCards.set(c.id, el);
    }
    el.className = 'hic-card ' + (c.tone || 'cobalt');
    el.style.width = compactW + 'px';
    let bodyTxt = c.body || '';
    if (c.id === 'wm' && lastWm) {
      bodyTxt = `focus ${lastWm.focused} · powerbox ${lastWm.powerbox_transfers} · ${activeTheme}`;
    } else if (c.id === 'outbox' && lastWm) {
      bodyTxt = `outbox ${lastWm.outbox.status} · ok ${lastWm.approved} · bank $${(lastWm.bank_spent_micros/1e6).toFixed(2)}/$${(lastWm.bank_limit_micros/1e6).toFixed(2)}`;
    }
    el.innerHTML =
      `<div class="top"><span class="dot"></span><span class="h">${escapeHtml(c.title)}</span><span class="rev">r${c.rev}</span></div>` +
      `<div class="s">${escapeHtml(bodyTxt)}</div>` +
      `<div class="foot"><span class="pill">${escapeHtml(c.kind || 'figment')}</span></div>`;
  }
  for (const [id, el] of domCards.entries()) {
    if (!activeIds.has(id)) {
      el.remove();
      domCards.delete(id);
    }
  }
}

function cardScreenPos(c, idx, cw) {
  const zoom = (boardSnap.camera.zoom_pct || 100) / 100;
  const cx = boardSnap.camera.cx || 0;
  const cy = boardSnap.camera.cy || 0;
  if (cw < 580) {
    const pad = 22, gap = 22;
    const cardW = Math.max(204, Math.floor((cw - pad * 2 - gap) / 2));
    const col = idx % 2;
    const row = Math.floor(idx / 2);
    return { x: pad + col * (cardW + gap) - cx, y: 74 + row * 142 - cy, w: cardW, h: 108 };
  }
  const colShift = cw > 900 ? Math.round((cw - 650) * 0.34) : 44;
  return {
    x: colShift + (c.x - cx) * zoom * 1.22,
    y: 74 + (c.y - cy) * zoom * 1.08,
    w: (c.w || 268) * zoom,
    h: (c.h || 110) * zoom,
  };
}

function drawStrokeOutline(pts, color) {
  if (!pts || pts.length < 2) return;
  const outline = FC && typeof FC.getStroke === 'function'
    ? FC.getStroke(pts, { size: 5, thinning: 0.48, smoothing: 0.55, streamline: 0.5, last: true })
    : pts;
  if (!outline || outline.length < 2) return;
  ctx.fillStyle = color;
  ctx.beginPath();
  ctx.moveTo(outline[0][0], outline[0][1]);
  for (let i = 1; i < outline.length; i++) ctx.lineTo(outline[i][0], outline[i][1]);
  ctx.closePath();
  ctx.fill();
}

function drawRoundedPill(x, y, w, h, r) {
  ctx.beginPath();
  ctx.moveTo(x + r, y);
  ctx.lineTo(x + w - r, y);
  ctx.quadraticCurveTo(x + w, y, x + w, y + r);
  ctx.lineTo(x + w, y + h - r);
  ctx.quadraticCurveTo(x + w, y + h, x + w - r, y + h);
  ctx.lineTo(x + r, y + h);
  ctx.quadraticCurveTo(x, y + h, x, y + h - r);
  ctx.lineTo(x, y + r);
  ctx.quadraticCurveTo(x, y, x + r, y);
  ctx.closePath();
}

function drawSpatial() {
  const rect = canvas.getBoundingClientRect();
  const rw = Math.max(300, Math.floor(rect.width));
  const rh = Math.max(240, Math.floor(rect.height));
  if (canvas.width !== rw || canvas.height !== rh) {
    canvas.width = rw;
    canvas.height = rh;
  }
  syncBoardDom();
  ctx.clearRect(0, 0, canvas.width, canvas.height);

  const cs = getComputedStyle(document.documentElement);
  const dotCol = cs.getPropertyValue('--dot').trim() || 'rgba(230,224,210,0.12)';
  const lineCol = cs.getPropertyValue('--line-strong').trim() || 'rgba(160,155,148,0.28)';
  const paperCol = cs.getPropertyValue('--paper').trim() || '#1b1815';
  const inkCol = cs.getPropertyValue('--ink-3').trim() || '#8e877f';
  const accentCol = cs.getPropertyValue('--cobalt').trim() || '#6393fd';

  const step = 26;
  const ox = -((boardSnap.camera.cx || 0) % step);
  const oy = -((boardSnap.camera.cy || 0) % step);
  ctx.fillStyle = dotCol;
  for (let gx = ox; gx < canvas.width; gx += step) {
    for (let gy = oy; gy < canvas.height; gy += step) {
      ctx.fillRect(gx, gy, 1.4, 1.4);
    }
  }

  const posById = new Map();
  const obstacles = [];
  boardSnap.cards.forEach((c, idx) => {
    const p = cardScreenPos(c, idx, canvas.width);
    posById.set(c.id, p);
    obstacles.push({ id: c.id, x: p.x, y: p.y, w: p.w, h: p.h });
  });

  ctx.lineWidth = 1.5;
  ctx.lineJoin = 'round';
  ctx.lineCap = 'round';
  for (const e of boardSnap.edges) {
    const a = posById.get(e.from);
    const b = posById.get(e.to);
    if (!a || !b) continue;
    let pts = null;
    if (FC && typeof FC.routeElbow === 'function' && typeof FC.autoAnchor === 'function') {
      try {
        const sA = FC.autoAnchor(a, { x: b.x + b.w / 2, y: b.y + b.h / 2 });
        const eA = FC.autoAnchor(b, { x: a.x + a.w / 2, y: a.y + a.h / 2 });
        const routed = FC.routeElbow({
          start: { point: sA.point, side: sA.side, rect: a, id: e.from },
          end: { point: eA.point, side: eA.side, rect: b, id: e.to },
          obstacles,
        });
        if (routed && Array.isArray(routed.points) && routed.points.length >= 2) {
          pts = routed.points;
        }
      } catch (_) {}
    }
    if (!pts) {
      const mx = (a.x + a.w / 2 + b.x + b.w / 2) / 2;
      pts = [
        { x: a.x + a.w / 2, y: a.y + a.h / 2 },
        { x: mx, y: a.y + a.h / 2 },
        { x: mx, y: b.y + b.h / 2 },
        { x: b.x + b.w / 2, y: b.y + b.h / 2 },
      ];
    }
    ctx.strokeStyle = lineCol;
    ctx.beginPath();
    ctx.moveTo(pts[0].x, pts[0].y);
    for (let i = 1; i < pts.length; i++) ctx.lineTo(pts[i].x, pts[i].y);
    ctx.stroke();

    const last = pts[pts.length - 1];
    ctx.fillStyle = accentCol;
    ctx.beginPath();
    ctx.arc(last.x, last.y, 2.5, 0, Math.PI * 2);
    ctx.fill();

    if (e.label && pts.length >= 2) {
      let bestLen = -1, lx = pts[0].x, ly = pts[0].y;
      for (let i = 0; i < pts.length - 1; i++) {
        const segLen = Math.hypot(pts[i + 1].x - pts[i].x, pts[i + 1].y - pts[i].y);
        if (segLen > bestLen) {
          bestLen = segLen;
          lx = (pts[i].x + pts[i + 1].x) * 0.5;
          ly = (pts[i].y + pts[i + 1].y) * 0.5;
        }
      }
      if (bestLen > 30) {
        ctx.font = '400 10px "Fragment Mono", ui-monospace, monospace';
        const tw = ctx.measureText(e.label).width;
        const pw = tw + 14, ph = 18;
        drawRoundedPill(lx - pw / 2, ly - ph / 2, pw, ph, 9);
        ctx.fillStyle = paperCol;
        ctx.fill();
        ctx.strokeStyle = lineCol;
        ctx.lineWidth = 1;
        ctx.stroke();
        ctx.fillStyle = inkCol;
        ctx.textAlign = 'center';
        ctx.textBaseline = 'middle';
        ctx.fillText(e.label, lx, ly + 0.5);
        ctx.textAlign = 'start';
        ctx.textBaseline = 'alphabetic';
        ctx.lineWidth = 1.5;
      }
    }
  }

  for (const s of inkStrokes) {
    drawStrokeOutline(s.points, s.color || '#ebb353');
  }
  if (activeInk) drawStrokeOutline(activeInk.points, activeInk.color);

  for (const c of boardSnap.cards) {
    const p = posById.get(c.id);
    const el = domCards.get(c.id);
    if (hasDrawElement && el) {
      try {
        const tr = ctx.drawElementImage(el, Math.round(p.x), Math.round(p.y));
        if (tr && typeof tr.toString === 'function') {
          el.style.transform = tr.toString();
        }
        if (!drawElementWorked) {
          drawElementWorked = true;
          drawElementErr = '';
          updateHud();
          reportDiagNow();
        }
      } catch (err) {
        drawElementErr = String(err && err.message ? err.message : err);
      }
    }
  }

  updateHud();
  if (!reportedDiag && boardSnap.cards.length > 0 && drawElementWorked) {
    reportedDiag = true;
    reportDiagNow();
  }
}

function triggerPaint() {
  if (hasRequestPaint) {
    try { canvas.requestPaint(); } catch (_) {}
  }
  drawSpatial();
}

canvas.addEventListener('paint', () => {
  paintEvents++;
  drawSpatial();
});
if (typeof ResizeObserver !== 'undefined') new ResizeObserver(() => triggerPaint()).observe(canvas);

canvas.addEventListener('pointerdown', (e) => {
  document.getElementById('room-menu').classList.remove('open');
  const r = canvas.getBoundingClientRect();
  const mx = e.clientX - r.left, my = e.clientY - r.top;
  if (activeTool === 'ink') {
    activeInk = { color: '#ebb353', points: [[mx, my, 0.5]] };
    triggerPaint();
    return;
  }
  for (let i = boardSnap.cards.length - 1; i >= 0; i--) {
    const c = boardSnap.cards[i];
    const p = cardScreenPos(c, i, canvas.width);
    if (mx >= p.x && mx <= p.x + p.w && my >= p.y && my <= p.y + p.h) {
      dragCard = c; dragOx = mx - p.x; dragOy = my - p.y; return;
    }
  }
  panActive = true; panSx = mx; panSy = my;
  panCx0 = boardSnap.camera.cx || 0; panCy0 = boardSnap.camera.cy || 0;
});
window.addEventListener('pointermove', (e) => {
  const r = canvas.getBoundingClientRect();
  const mx = e.clientX - r.left, my = e.clientY - r.top;
  if (activeInk) {
    activeInk.points.push([mx, my, e.pressure || 0.5]);
    triggerPaint();
  } else if (dragCard) {
    dragCard.x = Math.max(0, Math.round(mx - dragOx + (boardSnap.camera.cx || 0)));
    dragCard.y = Math.max(0, Math.round(my - dragOy + (boardSnap.camera.cy || 0)));
    triggerPaint();
  } else if (panActive) {
    boardSnap.camera.cx = Math.max(0, Math.round(panCx0 - (mx - panSx)));
    boardSnap.camera.cy = Math.max(0, Math.round(panCy0 - (my - panSy)));
    triggerPaint();
  }
});
window.addEventListener('pointerup', () => {
  if (activeInk) {
    const finished = activeInk;
    activeInk = null;
    if (finished.points.length >= 2) {
      inkStrokes.push(finished);
      apiPost('/_hirsel/ink', JSON.stringify(finished));
      triggerPaint();
    }
  }
  if (dragCard) {
    const c = dragCard; dragCard = null;
    apiPost('/_hirsel/board', JSON.stringify({ op: 'move', id: c.id, x: c.x, y: c.y }));
  }
  if (panActive) {
    panActive = false;
    apiPost('/_hirsel/board', JSON.stringify({ op: 'camera', cx: boardSnap.camera.cx, cy: boardSnap.camera.cy, zoom_pct: boardSnap.camera.zoom_pct }));
  }
});
canvas.addEventListener('wheel', (e) => {
  e.preventDefault();
  zoomBy(e.deltaY < 0 ? 10 : -10);
}, { passive: false });

async function zoomBy(delta) {
  const next = Math.max(50, Math.min(200, (boardSnap.camera.zoom_pct || 100) + delta));
  const r = await apiPost('/_hirsel/board', JSON.stringify({ op: 'camera', cx: boardSnap.camera.cx || 0, cy: boardSnap.camera.cy || 0, zoom_pct: next }));
  boardSnap = await r.json();
  triggerPaint();
}

async function addNote() {
  const id = 'note-' + (boardSnap.cards.length + 1);
  const r = await apiPost('/_hirsel/board', JSON.stringify({ op: 'put', id, kind: 'note', tone: 'ochre', title: 'Spatial Note #' + boardSnap.cards.length, body: 'Persisted via pure-Hirsel hirsel-board on Fxfs', x: 24, y: 300 }));
  boardSnap = await r.json();
  triggerPaint();
}

async function pollState() {
  try {
    const [res, bres, ires, tres, sres] = await Promise.all([
      fetch('/_hirsel/state'),
      fetch('/_hirsel/board'),
      fetch('/_hirsel/ink'),
      fetch('/_hirsel/theme'),
      fetch('/_hirsel/settings'),
    ]);
    lastWm = await res.json();
    boardSnap = await bres.json();
    const inkJson = await ires.json();
    if (Array.isArray(inkJson.strokes)) inkStrokes = inkJson.strokes;
    const themeJson = await tres.json();
    if (themeJson && themeJson.theme && themeJson.theme !== activeTheme) {
      applyThemeLocal(themeJson.theme);
    }
    const setJson = await sres.json();
    if (setJson && typeof setJson.settings_open_seq === 'number' && setJson.settings_open_seq !== lastSettingsSeq) {
      const firstPoll = lastSettingsSeq === 0;
      lastSettingsSeq = setJson.settings_open_seq;
      if (!firstPoll || setJson.settings_open_seq > 0) {
        toggleSettings();
      }
    }
    document.getElementById('wm-state').textContent = JSON.stringify({
      theme: activeTheme,
      focused: lastWm.focused,
      powerbox: lastWm.powerbox_transfers,
      cards: boardSnap.cards.length,
      edges: boardSnap.edges.length,
      ink: inkStrokes.length,
    }, null, 2);
    triggerPaint();
  } catch (e) {
    document.getElementById('wm-state').textContent = 'Poll error: ' + e;
  }
}
setInterval(pollState, 1000);
pollState();

async function cmd(c) { await apiPost('/_hirsel/cmd', c); pollState(); }
async function stageEffect() { await apiPost('/_hirsel/stage', ''); pollState(); }
async function runHirselScript() {
  const src = document.getElementById('script-in').value.replace(/;\s*/g, '\n');
  document.getElementById('script-out').textContent = 'Compiling & evaluating Hirsel…';
  const r = await apiPost('/_hirsel/hirsel', JSON.stringify({ source: src }));
  document.getElementById('script-out').textContent = JSON.stringify(await r.json(), null, 2);
  pollState();
}
async function refreshAppsList() {
  try {
    const r = await fetch('/_hirsel/apps');
    const data = await r.json();
    const sel = document.getElementById('app-select');
    const prev = sel.value || 'activity';
    const list = Array.isArray(data.apps) ? data.apps : [];
    sel.innerHTML = list
      .map((a) => `<option value="${escapeHtml(a.name)}">${escapeHtml(a.name)} · ${a.editable ? 'live' : 'read-only'} (r${a.rev})</option>`)
      .join('');
    if (list.some((a) => a.name === prev)) sel.value = prev;
    await loadSelectedApp();
  } catch (e) {
    document.getElementById('app-out').textContent = 'Error loading apps: ' + e;
  }
}
async function loadSelectedApp() {
  const name = document.getElementById('app-select').value;
  if (!name) return;
  try {
    const r = await fetch('/_hirsel/apps/' + encodeURIComponent(name));
    const app = await r.json();
    document.getElementById('app-source').value = app.source || '';
    document.getElementById('app-source').readOnly = !app.editable;
    document.getElementById('app-save-btn').disabled = !app.editable;
    document.getElementById('app-rollback-btn').disabled = !app.editable;
    document.getElementById('app-rev-badge').textContent = `rev ${app.rev} · ${app.editable ? 'editable' : 'verified read-only'}`;
    document.getElementById('app-out').textContent = app.last_error
      ? 'Error: ' + app.last_error
      : (app.last_logs && app.last_logs.length ? app.last_logs.join('\n') : `${app.title} (${app.kind})`);
  } catch (e) {
    document.getElementById('app-out').textContent = 'Load failed: ' + e;
  }
}
async function saveSelectedApp() {
  const name = document.getElementById('app-select').value;
  const source = document.getElementById('app-source').value;
  document.getElementById('app-out').textContent = 'Type-checking & hot-swapping…';
  const r = await apiPost('/_hirsel/apps/' + encodeURIComponent(name) + '/source', JSON.stringify({ source, note: 'inline edit' }));
  const res = await r.json();
  document.getElementById('app-out').textContent = JSON.stringify(res, null, 2);
  if (res.ok) await refreshAppsList();
  pollState();
}
async function runSelectedApp() {
  const name = document.getElementById('app-select').value;
  const r = await apiPost('/_hirsel/apps/' + encodeURIComponent(name) + '/run', '');
  document.getElementById('app-out').textContent = JSON.stringify(await r.json(), null, 2);
  pollState();
}
async function rollbackSelectedApp() {
  const name = document.getElementById('app-select').value;
  const r = await apiPost('/_hirsel/apps/' + encodeURIComponent(name) + '/rollback', '');
  document.getElementById('app-out').textContent = JSON.stringify(await r.json(), null, 2);
  await refreshAppsList();
  pollState();
}
async function aiEditSelectedApp() {
  const name = document.getElementById('app-select').value;
  const instr = document.getElementById('app-ai-prompt').value.trim();
  if (!instr) return;
  const curSrc = document.getElementById('app-source').value;
  document.getElementById('app-out').textContent = 'Requesting code-tier completion from OS ACP TokenBroker…';
  const r = await apiPost('/_hirsel/acp/complete', JSON.stringify({
    caller: 'figments-editor',
    tier: 'code',
    system: 'Return ONLY valid Hirsel source code using the os@1 library (no markdown fences).',
    prompt: `Edit Hirsel app "${name}" per instruction: ${instr}\n\nCurrent source:\n${curSrc}`,
  }));
  const res = await r.json();
  if (res.ok && res.text) {
    document.getElementById('app-source').value = res.text.trim();
    document.getElementById('app-out').textContent = `Drafted by ${res.provider} (${res.model}, ${res.backend}). Click "Check & Hot-Swap" to apply.`;
  } else {
    document.getElementById('app-out').textContent = JSON.stringify(res, null, 2);
  }
}
async function refreshAcpProviders() {
  try {
    const r = await fetch('/_hirsel/acp/providers');
    const j = await r.json();
    const lines = (j.providers || []).map((p) => `${p.id}: vm=${p.vm_state} backend=${p.active_backend} key=${p.sealed_key_live} reqs=${p.usage ? p.usage.requests : 0}`);
    lines.push(`mode=${j.approval_mode} hypervisor=${j.hypervisor_supported} mcp=/_hirsel/mcp`);
    document.getElementById('acp-out').textContent = lines.join('\n');
  } catch (e) {
    document.getElementById('acp-out').textContent = 'ACP unavailable: ' + e;
  }
}
async function acpBootSelected() {
  const p = document.getElementById('acp-provider').value;
  const r = await apiPost('/_hirsel/acp/providers/' + encodeURIComponent(p) + '/boot', '{}');
  document.getElementById('acp-out').textContent = JSON.stringify(await r.json(), null, 2);
}
async function acpStopSelected() {
  const p = document.getElementById('acp-provider').value;
  const r = await apiPost('/_hirsel/acp/providers/' + encodeURIComponent(p) + '/stop', '{}');
  document.getElementById('acp-out').textContent = JSON.stringify(await r.json(), null, 2);
}
async function acpAsk() {
  const prompt = document.getElementById('acp-prompt').value.trim();
  if (!prompt) return;
  document.getElementById('acp-out').textContent = 'Streaming from OS TokenBroker…';
  const r = await apiPost('/_hirsel/acp/complete', JSON.stringify({ caller: 'figments-drawer', tier: 'balanced', prompt }));
  document.getElementById('acp-out').textContent = JSON.stringify(await r.json(), null, 2);
}
async function refreshUnits() {
  try {
    const r = await fetch('/_hirsel/units');
    const j = await r.json();
    const list = j.units || [];
    const sel = document.getElementById('unit-select');
    sel.innerHTML = list.length
      ? list.map((u) => `<option value="${escapeHtml(u.name)}">${escapeHtml(u.name)} (r${u.rev} · ${u.ir_fns} fns · ${u.runs} runs)</option>`).join('')
      : '<option value="">(no compiled units yet)</option>';
  } catch (e) {
    document.getElementById('repl-out').textContent = 'Units error: ' + e;
  }
}
async function replEval() {
  const line = document.getElementById('repl-in').value.trim();
  if (!line) return;
  const r = await apiPost('/_hirsel/repl', JSON.stringify({ line }));
  const j = await r.json();
  document.getElementById('repl-out').textContent = JSON.stringify(j, null, 2);
  if (j.ok) document.getElementById('repl-in').value = '';
  refreshUnits();
}
async function replSaveUnit() {
  const name = document.getElementById('unit-name').value.trim() || 'repl_unit';
  const r = await apiPost('/_hirsel/repl', JSON.stringify({ line: ':unit ' + name }));
  document.getElementById('repl-out').textContent = JSON.stringify(await r.json(), null, 2);
  refreshUnits();
}
async function replClear() {
  const r = await apiPost('/_hirsel/repl', JSON.stringify({ line: ':clear' }));
  document.getElementById('repl-out').textContent = JSON.stringify(await r.json(), null, 2);
}
async function runSelectedUnit() {
  const name = document.getElementById('unit-select').value;
  if (!name) return;
  const rawArgs = document.getElementById('unit-args').value.trim();
  const args = rawArgs ? rawArgs.split(/\s+/) : [];
  const r = await apiPost('/_hirsel/units/' + encodeURIComponent(name) + '/run', JSON.stringify({ args }));
  document.getElementById('repl-out').textContent = JSON.stringify(await r.json(), null, 2);
  refreshUnits();
  pollState();
}
async function inspectTree() {
  const r = await fetch('/_hirsel/tree');
  const tree = await r.json();
  document.getElementById('script-out').textContent = JSON.stringify({
    display: tree.display,
    security: tree.security,
    windows: (tree.windows || []).map((w) => ({ id: w.id, focused: w.focused, bounds: w.bounds })),
    visible_elements: (tree.visible_elements || []).length,
    apps: Object.keys(tree.apps || {}),
  }, null, 2);
}
function publishUiTree() {
  try {
    const els = [];
    const pushDom = (id, selector, role, label) => {
      const node = document.querySelector(selector);
      if (!node) return;
      const r = node.getBoundingClientRect();
      if (r.width <= 0 || r.height <= 0) return;
      els.push({ id, role, label, x: Math.round(r.left), y: Math.round(r.top), w: Math.round(r.width), h: Math.round(r.height) });
    };
    pushDom('figments-hud', '.hud-pill', 'button', 'Figments Studio');
    pushDom('figments-settings-btn', '#settings-btn', 'button', 'Settings');
    pushDom('figments-dock', '.dock', 'toolbar', 'Figments Tool Rail');
    const settingsOpen = document.getElementById('settings-sheet').classList.contains('open');
    const drawerOpen = document.getElementById('drawer').classList.contains('open');
    if (settingsOpen) pushDom('figments-settings-sheet', '#settings-sheet', 'dialog', 'Settings Panel');
    if (drawerOpen) pushDom('figments-drawer', '#drawer', 'dialog', 'Command & Inspector Drawer');
    boardSnap.cards.forEach((c, idx) => {
      const p = cardScreenPos(c, idx, canvas.width || 640);
      els.push({
        id: 'card-' + c.id,
        role: 'card',
        label: c.title,
        x: Math.round(p.x),
        y: Math.round(p.y),
        w: Math.round(p.w),
        h: Math.round(p.h),
        state: { kind: c.kind, tone: c.tone, rev: c.rev },
      });
    });
    apiPost('/_hirsel/ui-tree', JSON.stringify({
      active_tool: activeTool,
      settings_open: settingsOpen,
      drawer_open: drawerOpen,
      zoom_pct: boardSnap.camera.zoom_pct || 100,
      elements: els,
    })).catch(() => {});
  } catch (_) {}
}
setInterval(publishUiTree, 1500);
setTimeout(publishUiTree, 600);
async function runCodemode() {
  const r = await apiPost('/_hirsel/codemode', document.getElementById('js-in').value);
  document.getElementById('js-out').textContent = JSON.stringify(await r.json(), null, 2);
}
async function runAgent() {
  document.getElementById('agent-out').textContent = 'Running pure-Hirsel agent loop…';
  const r = await apiPost('/_hirsel/agent-run', document.getElementById('agent-in').value);
  document.getElementById('agent-out').textContent = JSON.stringify(await r.json(), null, 2);
  pollState();
}
async function navWeb() {
  await apiPost('/_hirsel/web-navigate', JSON.stringify({ url: document.getElementById('web-url').value }));
  pollState();
}

// ── Unified Hirsel `ui@1` Figments Canvas Instance Layer ──
const _huiState = { revById: {}, posById: {}, instances: [] };
async function syncUiInstances() {
  if (!window.HirselUI) return;
  try {
    const res = await fetch('/_hirsel/instances');
    if (!res.ok) return;
    const list = await res.json();
    if (!Array.isArray(list)) return;
    _huiState.instances = list;
    const figList = list.filter(i => i.target === 'figments');
    const layer = document.getElementById('ui-instances-layer');
    if (!layer) return;
    const activeIds = new Set(figList.map(i => i.id));
    Array.from(layer.children).forEach(el => {
      if (!activeIds.has(el.dataset.instId)) {
        delete _huiState.revById[el.dataset.instId];
        el.remove();
      }
    });
    for (const inst of figList) {
      let win = layer.querySelector('[data-inst-id="' + CSS.escape(inst.id) + '"]');
      if (!win) {
        win = document.createElement('div');
        win.className = 'hui-win';
        win.dataset.instId = inst.id;
        const pos = _huiState.posById[inst.id] || { x: inst.x || 60, y: inst.y || 64 };
        win.style.left = pos.x + 'px';
        win.style.top = pos.y + 'px';
        win.style.width = (inst.w || 360) + 'px';
        if (inst.unit === 'browser') win.style.height = (inst.h || 380) + 'px';

        const head = document.createElement('div');
        head.className = 'hui-win-head';
        head.innerHTML = '<span class="hui-win-dot"></span><span class="hui-win-title"></span>';
        head.querySelector('.hui-win-title').textContent = inst.id + ' · ' + inst.unit;

        const btnPop = document.createElement('button');
        btnPop.className = 'hui-win-act';
        btnPop.textContent = '-> Flatland';
        btnPop.onclick = async (e) => {
          e.stopPropagation();
          await apiPost('/_hirsel/instances/' + encodeURIComponent(inst.id) + '/move', JSON.stringify({ target: 'flatland' }));
          syncUiInstances();
        };

        const btnClose = document.createElement('button');
        btnClose.className = 'hui-win-act close';
        btnClose.textContent = '×';
        btnClose.onclick = async (e) => {
          e.stopPropagation();
          await apiPost('/_hirsel/instances/' + encodeURIComponent(inst.id) + '/close', '{}');
          syncUiInstances();
        };

        head.appendChild(btnPop);
        head.appendChild(btnClose);

        // Double-click title bar toggles fullscreen on floating Figments windows
        head.addEventListener('dblclick', (e) => {
          if (e.target.tagName === 'BUTTON') return;
          e.preventDefault();
          if (win.dataset.fs === '1') {
            win.dataset.fs = '0';
            const saved = _huiState.savedById && _huiState.savedById[inst.id];
            if (saved) {
              win.style.left = saved.left;
              win.style.top = saved.top;
              win.style.width = saved.width;
              win.style.height = saved.height;
            }
          } else {
            _huiState.savedById = _huiState.savedById || {};
            _huiState.savedById[inst.id] = {
              left: win.style.left,
              top: win.style.top,
              width: win.style.width,
              height: win.style.height,
            };
            win.dataset.fs = '1';
            win.style.left = '12px';
            win.style.top = '58px';
            win.style.width = 'calc(100% - 24px)';
            win.style.height = 'calc(100% - 70px)';
          }
        });

        // Simple drag on title bar
        head.addEventListener('pointerdown', (e) => {
          if (e.target.tagName === 'BUTTON' || win.dataset.fs === '1') return;
          e.preventDefault();
          const startX = e.clientX, startY = e.clientY;
          const origL = parseInt(win.style.left || '60', 10);
          const origT = parseInt(win.style.top || '64', 10);
          const onMove = (ev) => {
            const nx = Math.max(8, origL + (ev.clientX - startX));
            const ny = Math.max(54, origT + (ev.clientY - startY));
            win.style.left = nx + 'px';
            win.style.top = ny + 'px';
            _huiState.posById[inst.id] = { x: nx, y: ny };
          };
          const onUp = () => {
            window.removeEventListener('pointermove', onMove);
            window.removeEventListener('pointerup', onUp);
          };
          window.addEventListener('pointermove', onMove);
          window.addEventListener('pointerup', onUp);
        });

        const body = document.createElement('div');
        body.className = 'hui-win-body';
        win.appendChild(head);
        win.appendChild(body);
        layer.appendChild(win);
      }

      if (_huiState.revById[inst.id] !== inst.rev) {
        _huiState.revById[inst.id] = inst.rev;
        const body = win.querySelector('.hui-win-body');
        body.innerHTML = '';
        if (inst.ui_tree) {
          body.appendChild(window.HirselUI.renderNode(inst.ui_tree, inst.id, _huiState.instances, async (ev, field, value) => {
            const r = await apiPost(
              '/_hirsel/instances/' + encodeURIComponent(inst.id) + '/event',
              JSON.stringify({ event: ev, field: field || '', value: value == null ? '' : String(value) })
            );
            if (r.ok) {
              syncUiInstances();
            }
          }));
        }
      }
    }
  } catch (_) {}
}
setInterval(syncUiInstances, 900);
setTimeout(syncUiInstances, 450);
</script>
</body>
</html>
"#;

pub const UNTRUSTED_WEB_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<title>Isolated Web Context #2</title>
<link rel="stylesheet" href="/assets/fonts/fonts.css" />
<style>
  * { box-sizing: border-box; margin: 0; padding: 0; }
  body {
    padding: 18px;
    background: #17130e;
    color: #efe7db;
    font-family: "Host Grotesk", ui-sans-serif, system-ui, -apple-system, sans-serif;
    line-height: 1.5;
    -webkit-font-smoothing: antialiased;
  }
  .pill {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    height: 26px;
    padding: 0 11px;
    border-radius: 999px;
    background: #332410;
    border: 1px solid rgba(235, 179, 83, 0.35);
    color: #f4c26a;
    font-size: 11.5px;
    font-weight: 600;
    line-height: 1;
    margin-bottom: 12px;
  }
  .dot { width: 7px; height: 7px; border-radius: 50%; background: #ebb353; }
  .card {
    background: #201a14;
    border: 1px solid rgba(239, 231, 219, 0.1);
    border-radius: 12px;
    padding: 14px;
  }
  .orig {
    font-family: "Fragment Mono", ui-monospace, monospace;
    font-size: 11px;
    color: #b9b3ab;
    margin-bottom: 10px;
  }
  p { font-size: 12.5px; color: #cbc3b8; margin-bottom: 12px; }
  code { font-family: "Fragment Mono", ui-monospace, monospace; font-size: 11px; }
  button {
    display: inline-flex;
    align-items: center;
    height: 30px;
    background: #3d2a08;
    color: #f4c26a;
    border: 1px solid rgba(235, 179, 83, 0.45);
    border-radius: 8px;
    padding: 0 12px;
    font-family: "Host Grotesk", ui-sans-serif, sans-serif;
    font-size: 12px;
    font-weight: 600;
    line-height: 1;
    cursor: pointer;
  }
  button:hover { background: #4d360d; }
  pre {
    margin-top: 10px;
    padding: 10px;
    background: #120f0c;
    border: 1px solid rgba(239, 231, 219, 0.08);
    border-radius: 8px;
    font-family: "Fragment Mono", ui-monospace, monospace;
    font-size: 10.5px;
    color: #b9b3ab;
    white-space: pre-wrap;
    word-break: break-word;
  }
</style>
</head>
<body>
  <div class="pill"><span class="dot"></span>Isolated Chromium Context #2 · :7712</div>
  <div class="card">
    <div class="orig" id="orig"></div>
    <p>Separate <code>fuchsia.web.Context</code> with zero <code>/_hirsel/*</code> routes and an unforgeable compositor-owned Origin Bar above this viewport.</p>
    <button onclick="trySteal()">Test Focus Isolation</button>
    <pre id="out">Waiting…</pre>
  </div>
  <script>
    document.getElementById('orig').textContent = location.origin + location.pathname;
    document.getElementById('out').textContent = 'UA: ' + navigator.userAgent;
    async function trySteal() {
      const r = await fetch('/_untrusted/spoof-focus', { method: 'POST', body: 'web_untrusted' });
      const st = await r.json();
      document.getElementById('out').textContent =
        'Sent CLIENT_FOCUS web_untrusted\n' +
        'hirsel-wm authoritative focus: ' + st.focused + '\n' +
        'capture_allowed: ' + st.capture_allowed;
    }
  </script>
</body>
</html>
"#;

/// Unified Hirsel `ui@1` Browser / Figments DOM Renderer (`/assets/hirsel-ui.js`).
/// Walks the exact same declarative `UiNode` JSON tree that `flatland_ui.rs` renders natively.
pub const HIRSEL_UI_JS: &str = r#"(function () {
  function injectStyle() {
    if (document.getElementById('hirsel-ui-css')) return;
    const st = document.createElement('style');
    st.id = 'hirsel-ui-css';
    st.textContent = `
      .hui-vstack { display: flex; flex-direction: column; width: 100%; }
      .hui-hstack { display: flex; flex-direction: row; align-items: center; width: 100%; }
      .hui-scroll { display: flex; flex-direction: column; overflow: auto; flex: 1; gap: 8px; }
      .hui-card {
        background: var(--paper);
        border: 1px solid var(--line-strong);
        border-radius: 10px;
        overflow: hidden;
        width: 100%;
      }
      .hui-card-head {
        display: flex; align-items: center; gap: 8px;
        padding: 9px 12px;
        border-bottom: 1px solid var(--line);
        font-family: var(--font-ui); font-size: 13.5px; font-weight: 700; color: var(--ink);
      }
      .hui-card-dot { width: 8px; height: 8px; border-radius: 50%; flex: none; background: var(--cobalt); }
      .hui-card-body { padding: 10px 12px; }
      .hui-box { border: 1px solid var(--line); border-radius: 10px; background: var(--raised); width: 100%; }
      .hui-text { font-family: var(--font-ui); font-size: 12.5px; color: var(--ink); line-height: 1.4; }
      .hui-text.title { font-size: 17px; font-weight: 700; letter-spacing: -0.02em; }
      .hui-text.mono { font-family: var(--font-mono); font-size: 11.5px; }
      .hui-text.muted, .hui-text.ink2 { color: var(--ink-2); }
      .hui-text.cobalt { color: var(--cobalt); }
      .hui-text.sap { color: var(--sap); }
      .hui-text.vermilion, .hui-text.danger { color: var(--vermilion); }
      .hui-text.ochre { color: var(--ochre); }
      .hui-badge {
        display: inline-flex; align-items: center; height: 22px; padding: 0 9px;
        border-radius: 999px; font-family: var(--font-mono); font-size: 10.5px; font-weight: 600;
        border: 1px solid var(--cobalt); background: var(--cobalt-tint); color: var(--cobalt);
        width: fit-content; max-width: 100%; overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
      }
      .hui-badge.sap, .hui-badge.ok { border-color: var(--sap); background: var(--sap-tint); color: var(--sap); }
      .hui-badge.vermilion, .hui-badge.danger { border-color: var(--vermilion); background: var(--vermilion-tint); color: var(--vermilion); }
      .hui-badge.ochre, .hui-badge.warn { border-color: var(--ochre); background: var(--ochre-tint); color: var(--ochre); }
      .hui-meter { display: flex; flex-direction: column; gap: 5px; width: 100%; }
      .hui-meter-top { display: flex; justify-content: space-between; font-size: 11.5px; color: var(--ink-2); }
      .hui-meter-pct { font-family: var(--font-mono); font-size: 11px; color: var(--sap); }
      .hui-meter-track { height: 9px; border-radius: 999px; background: var(--sunk); border: 1px solid var(--line); overflow: hidden; }
      .hui-meter-fill { height: 100%; border-radius: 999px; background: var(--sap); transition: width 120ms ease; }
      .hui-divider { height: 1px; background: var(--line); width: 100%; margin: 2px 0; }
      .hui-spacer { flex: 1; min-height: 8px; min-width: 8px; }
      .hui-btn {
        height: 30px; padding: 0 11px; border-radius: 8px;
        border: 1px solid var(--line-strong); background: var(--raised); color: var(--ink);
        font-family: var(--font-ui); font-size: 12px; font-weight: 600; cursor: pointer;
        flex: 1; white-space: nowrap;
      }
      .hui-btn:hover { filter: brightness(1.08); }
      .hui-btn.primary, .hui-btn.cobalt { background: var(--cobalt); border-color: var(--cobalt); color: var(--ground); }
      .hui-btn.danger, .hui-btn.vermilion { background: var(--vermilion-tint); border-color: var(--vermilion); color: var(--vermilion); }
      .hui-btn.sap { background: var(--sap-tint); border-color: var(--sap); color: var(--sap); }
      .hui-input {
        height: 30px; padding: 0 9px; border-radius: 8px;
        border: 1px solid var(--line-strong); background: var(--sunk); color: var(--ink);
        font-family: var(--font-mono); font-size: 11.5px; flex: 3; min-width: 80px;
      }
      .hui-input:focus { outline: none; border-color: var(--cobalt); }
      .hui-toggle { display: inline-flex; align-items: center; gap: 8px; font-size: 12px; color: var(--ink); cursor: pointer; }
      .hui-slider { display: flex; flex-direction: column; gap: 4px; width: 100%; font-size: 11.5px; color: var(--ink-2); }
      .hui-table { width: 100%; border-collapse: collapse; font-size: 11.5px; background: var(--sunk); border: 1px solid var(--line); border-radius: 8px; overflow: hidden; }
      .hui-table th { text-align: left; padding: 5px 8px; color: var(--ink-3); border-bottom: 1px solid var(--line); font-weight: 600; }
      .hui-table td { padding: 5px 8px; font-family: var(--font-mono); color: var(--ink); border-bottom: 1px solid color-mix(in oklab, var(--line) 45%, transparent); }
      .hui-surface { width: 100%; flex: 1; min-height: 220px; border: 1px solid var(--cobalt); border-radius: 8px; background: var(--sunk); overflow: hidden; display: flex; flex-direction: column; }
      .hui-surface-bar { padding: 4px 8px; font-family: var(--font-mono); font-size: 10px; color: var(--ink-2); border-bottom: 1px solid var(--line); }
      .hui-surface iframe { width: 100%; flex: 1; border: 0; background: #111; }
    `;
    document.head.appendChild(st);
  }

  function toneColor(tone) {
    if (tone === 'sap' || tone === 'ok') return 'var(--sap)';
    if (tone === 'vermilion' || tone === 'danger') return 'var(--vermilion)';
    if (tone === 'ochre' || tone === 'warn') return 'var(--ochre)';
    return 'var(--cobalt)';
  }

  const draftsByInst = {};

  function renderNode(node, instId, allInstances, onEvent, depth) {
    injectStyle();
    depth = depth || 0;
    if (!node || depth > 8) return document.createTextNode('');
    const t = node.t || '';
    if (t === 'text') {
      const el = document.createElement('div');
      el.className = 'hui-text ' + (node.style || 'ink');
      el.textContent = node.text || '';
      return el;
    }
    if (t === 'badge') {
      const el = document.createElement('span');
      el.className = 'hui-badge ' + (node.tone || 'cobalt');
      el.textContent = node.label || '';
      return el;
    }
    if (t === 'meter') {
      const wrap = document.createElement('div');
      wrap.className = 'hui-meter';
      const pct = Math.max(0, Math.min(100, Number(node.pct || 0)));
      const col = toneColor(node.tone || 'sap');
      const top = document.createElement('div');
      top.className = 'hui-meter-top';
      const lbl = document.createElement('span');
      lbl.textContent = node.label || '';
      const val = document.createElement('span');
      val.className = 'hui-meter-pct';
      val.style.color = col;
      val.textContent = pct + '%';
      top.appendChild(lbl);
      top.appendChild(val);
      const track = document.createElement('div');
      track.className = 'hui-meter-track';
      const fill = document.createElement('div');
      fill.className = 'hui-meter-fill';
      fill.style.width = pct + '%';
      fill.style.background = col;
      track.appendChild(fill);
      wrap.appendChild(top);
      wrap.appendChild(track);
      return wrap;
    }
    if (t === 'divider') {
      const el = document.createElement('div');
      el.className = 'hui-divider';
      return el;
    }
    if (t === 'spacer') {
      const el = document.createElement('div');
      el.className = 'hui-spacer';
      return el;
    }
    if (t === 'button') {
      const btn = document.createElement('button');
      btn.className = 'hui-btn ' + (node.tone || 'default');
      btn.textContent = node.label || 'Button';
      btn.onclick = () => {
        const d = draftsByInst[instId] || {};
        const firstVal = Object.values(d)[0] || '';
        onEvent(node.action || '', '', firstVal);
      };
      return btn;
    }
    if (t === 'input') {
      const inp = document.createElement('input');
      inp.className = 'hui-input';
      inp.type = 'text';
      inp.placeholder = node.placeholder || '';
      const field = node.field || 'input';
      draftsByInst[instId] = draftsByInst[instId] || {};
      inp.value = draftsByInst[instId][field] != null ? draftsByInst[instId][field] : (node.value || '');
      draftsByInst[instId][field] = inp.value;
      inp.oninput = () => { draftsByInst[instId][field] = inp.value; };
      inp.onkeydown = (e) => {
        if (e.key === 'Enter') {
          e.preventDefault();
          onEvent(node.action || 'submit', field, inp.value);
        }
      };
      return inp;
    }
    if (t === 'toggle') {
      const lbl = document.createElement('label');
      lbl.className = 'hui-toggle';
      const cb = document.createElement('input');
      cb.type = 'checkbox';
      cb.checked = !!node.checked;
      cb.onchange = () => onEvent(node.action || 'toggle', '', cb.checked ? 'true' : 'false');
      const sp = document.createElement('span');
      sp.textContent = node.label || '';
      lbl.appendChild(cb);
      lbl.appendChild(sp);
      return lbl;
    }
    if (t === 'slider') {
      const wrap = document.createElement('div');
      wrap.className = 'hui-slider';
      const lbl = document.createElement('span');
      lbl.textContent = (node.label || '') + ': ' + (node.value || 0);
      const rng = document.createElement('input');
      rng.type = 'range';
      rng.min = String(node.min || 0);
      rng.max = String(node.max || 100);
      rng.value = String(node.value || 0);
      rng.onchange = () => onEvent(node.action || 'slide', '', rng.value);
      wrap.appendChild(lbl);
      wrap.appendChild(rng);
      return wrap;
    }
    if (t === 'table') {
      const tbl = document.createElement('table');
      tbl.className = 'hui-table';
      const thead = document.createElement('thead');
      const hr = document.createElement('tr');
      (node.headers || []).forEach(h => {
        const th = document.createElement('th');
        th.textContent = String(h);
        hr.appendChild(th);
      });
      thead.appendChild(hr);
      tbl.appendChild(thead);
      const tbody = document.createElement('tbody');
      (node.rows || []).forEach(row => {
        const tr = document.createElement('tr');
        (row || []).forEach(cell => {
          const td = document.createElement('td');
          td.textContent = String(cell);
          tr.appendChild(td);
        });
        tbody.appendChild(tr);
      });
      tbl.appendChild(tbody);
      return tbl;
    }
    if (t === 'surface') {
      const wrap = document.createElement('div');
      wrap.className = 'hui-surface';
      const bar = document.createElement('div');
      bar.className = 'hui-surface-bar';
      bar.textContent = '● ' + (node.kind || 'browser') + ' surface · ' + (node.url || '');
      const ifr = document.createElement('iframe');
      ifr.src = node.url || 'about:blank';
      ifr.setAttribute('sandbox', 'allow-scripts allow-forms allow-same-origin');
      wrap.appendChild(bar);
      wrap.appendChild(ifr);
      return wrap;
    }
    if (t === 'mount') {
      const target = (allInstances || []).find(i => i.id === node.id);
      if (target && target.ui_tree) {
        return renderNode(target.ui_tree, target.id, allInstances, onEvent, depth + 1);
      }
      const el = document.createElement('div');
      el.className = 'hui-text muted';
      el.textContent = '(unmounted: ' + (node.id || '') + ')';
      return el;
    }
    if (t === 'box') {
      const el = document.createElement('div');
      el.className = 'hui-box';
      el.style.padding = (node.pad != null ? node.pad : 10) + 'px';
      if (node.child) el.appendChild(renderNode(node.child, instId, allInstances, onEvent, depth + 1));
      return el;
    }
    if (t === 'card') {
      const el = document.createElement('div');
      el.className = 'hui-card';
      const head = document.createElement('div');
      head.className = 'hui-card-head';
      const dot = document.createElement('span');
      dot.className = 'hui-card-dot';
      dot.style.background = toneColor(node.tone || 'cobalt');
      const title = document.createElement('span');
      title.textContent = node.title || '';
      head.appendChild(dot);
      head.appendChild(title);
      const body = document.createElement('div');
      body.className = 'hui-card-body';
      if (node.child) body.appendChild(renderNode(node.child, instId, allInstances, onEvent, depth + 1));
      el.appendChild(head);
      el.appendChild(body);
      return el;
    }
    if (t === 'vstack' || t === 'hstack' || t === 'scroll') {
      const el = document.createElement('div');
      el.className = t === 'hstack' ? 'hui-hstack' : (t === 'scroll' ? 'hui-scroll' : 'hui-vstack');
      if (node.gap != null) el.style.gap = node.gap + 'px';
      (node.children || []).forEach(ch => {
        el.appendChild(renderNode(ch, instId, allInstances, onEvent, depth + 1));
      });
      return el;
    }
    return document.createTextNode('');
  }

  window.HirselUI = { renderNode };
})();
"#;

/// Render a standalone browser page (`/app-ui/<id>`) that mounts a single Hirsel `ui@1` instance
/// using the exact same `hirsel-ui.js` DOM renderer and OKLCH `themes.css`.
pub fn render_standalone_instance_html(instance_id: &str, theme: &str) -> String {
    let safe_id = instance_id.replace('"', "&quot;").replace('<', "&lt;");
    let safe_theme = theme.replace('"', "");
    format!(
        r#"<!doctype html>
<html lang="en" data-theme="{safe_theme}">
<head>
<meta charset="utf-8" />
<title>Hirsel UI // {safe_id}</title>
<link rel="stylesheet" href="/assets/fonts/fonts.css" />
<link rel="stylesheet" href="/assets/themes.css" />
<script src="/assets/hirsel-ui.js"></script>
<style>
  :root {{
    --font-ui: "Host Grotesk", ui-sans-serif, system-ui, sans-serif;
    --font-mono: "Fragment Mono", ui-monospace, monospace;
  }}
  * {{ box-sizing: border-box; margin: 0; padding: 0; }}
  html, body {{ width: 100%; height: 100%; background: var(--ground); color: var(--ink); font-family: var(--font-ui); }}
  #root {{ max-width: 760px; margin: 18px auto; padding: 0 14px; display: flex; flex-direction: column; gap: 10px; }}
  .meta {{ font-family: var(--font-mono); font-size: 11px; color: var(--ink-3); display: flex; justify-content: space-between; }}
</style>
</head>
<body>
  <div id="root">
    <div class="meta"><span>{safe_id} · browser DOM renderer</span><span id="rev">loading…</span></div>
    <div id="mount"></div>
  </div>
  <script>
    const INST_ID = {inst_json};
    let lastRev = -1;
    async function refresh() {{
      const r = await fetch('/_hirsel/instances');
      if (!r.ok) return;
      const all = await r.json();
      const inst = all.find(i => i.id === INST_ID);
      const mount = document.getElementById('mount');
      if (!inst) {{
        document.getElementById('rev').textContent = 'closed';
        mount.textContent = 'Instance closed.';
        return;
      }}
      if (inst.rev === lastRev) return;
      lastRev = inst.rev;
      document.getElementById('rev').textContent = inst.unit + ' · rev ' + inst.rev + ' · ' + inst.target;
      mount.innerHTML = '';
      if (inst.ui_tree) {{
        mount.appendChild(window.HirselUI.renderNode(inst.ui_tree, inst.id, all, async (ev, field, value) => {{
          await fetch('/_hirsel/instances/' + encodeURIComponent(inst.id) + '/event', {{
            method: 'POST',
            headers: {{ 'Content-Type': 'application/json' }},
            body: JSON.stringify({{ event: ev, field: field || '', value: value == null ? '' : String(value) }})
          }});
          refresh();
        }}));
      }}
    }}
    setInterval(refresh, 900);
    refresh();
  </script>
</body>
</html>"#,
        inst_json = serde_json::to_string(instance_id).unwrap_or_else(|_| "\"\"".to_string())
    )
}

