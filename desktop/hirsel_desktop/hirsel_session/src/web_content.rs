// Embedded HTML templates for the Figments workstation (:7711), isolated Untrusted Web (:7712),
// and standalone `/app-ui/<id>` instance viewer.
// Full HTML documents live in `assets/figments-index.html` and `assets/untrusted-web.html`.

pub const FIGMENTS_INDEX_HTML: &str = include_str!("../assets/figments-index.html");

pub const UNTRUSTED_WEB_HTML: &str = include_str!("../assets/untrusted-web.html");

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

