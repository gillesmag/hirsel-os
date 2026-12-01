(function () {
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
      bar.textContent = '● isolated ' + (node.kind || 'browser') + ' surface (Flatland native only)';
      const note = document.createElement('div');
      note.className = 'hui-text muted';
      note.style.padding = '12px';
      note.textContent = 'Browser panes stay in an isolated Flatland WebEngine context: ' + (node.url || 'about:blank');
      wrap.appendChild(bar);
      wrap.appendChild(note);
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
