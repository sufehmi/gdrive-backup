/* gDrive-Backup frontend (no bundler: uses Tauri's global IPC bridge). */

const T = window.__TAURI__;
const invoke = T.core.invoke;
const listen = T.event.listen;

const $ = (id) => document.getElementById(id);
const sources = [];

// ---------------------------------------------------------------- utilities
function fmtBytes(n) {
  if (!n) return '0 B';
  const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
  const i = Math.min(Math.floor(Math.log(n) / Math.log(1024)), units.length - 1);
  return `${(n / Math.pow(1024, i)).toFixed(i === 0 ? 0 : 1)} ${units[i]}`;
}
function fmtEta(sec) {
  if (sec === null || sec === undefined || !isFinite(sec)) return '—';
  if (sec < 60) return `${Math.round(sec)}s`;
  if (sec < 3600) return `${Math.round(sec / 60)}m`;
  return `${(sec / 3600).toFixed(1)}h`;
}
function esc(s) {
  return String(s ?? '').replace(/[&<>"']/g, (c) => (
    { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]
  ));
}
function toast(el, text, isError = false) {
  el.textContent = text;
  el.style.color = isError ? 'var(--err)' : 'var(--muted)';
}

// -------------------------------------------------------------------- tabs
document.querySelectorAll('.tab').forEach((btn) => {
  btn.addEventListener('click', () => {
    document.querySelectorAll('.tab').forEach((b) => b.classList.toggle('active', b === btn));
    document.querySelectorAll('.panel').forEach((p) => p.classList.remove('active'));
    $(`tab-${btn.dataset.tab}`).classList.add('active');
    if (btn.dataset.tab === 'history') renderHistory();
  });
});

// ------------------------------------------------------------------ config
function renderSources() {
  const box = $('sources-editor');
  box.innerHTML = '';
  sources.forEach((path, i) => {
    const row = document.createElement('div');
    row.className = 'source-row';
    row.innerHTML = `<input type="text" data-index="${i}" value="${esc(path)}" />
      <button class="ghost" data-remove="${i}">✕</button>`;
    box.appendChild(row);
  });
  $('source-list').innerHTML = sources.length
    ? sources.map((s) => `<li>${esc(s)}</li>`).join('')
    : '<li class="muted">No source folders configured yet</li>';
  box.querySelectorAll('button[data-remove]').forEach((b) => {
    b.addEventListener('click', () => {
      sources.splice(Number(b.dataset.remove), 1);
      renderSources();
    });
  });
}

function collectConfig(base) {
  const cfg = base;
  cfg.google.client_id = $('client-id').value.trim();
  cfg.backup.sources = Array.from(
    document.querySelectorAll('#sources-editor input[type=text]'),
  ).map((i) => i.value.trim()).filter((v) => v.length > 0);
  cfg.backup.destination_folder_path = $('dest-path').value.trim() || '/gDrive-Backup/';
  cfg.backup.exclude_globs = $('exclude-globs').value
    .split('\n').map((l) => l.trim()).filter((l) => l.length > 0);
  cfg.backup.follow_symlinks = $('follow-symlinks').checked;
  cfg.backup.max_file_size_mb = Number($('max-size').value || 0);
  cfg.backup.include_all = $('include-all').checked;
  cfg.backup.upload_concurrency = Math.min(8, Math.max(1, Number($('concurrency').value || 2)));
  cfg.backup.min_upload_interval_ms = Number($('min-interval').value || 0);
  cfg.app.auto_install_updates = $('auto-update').checked;
  cfg.schedule.enabled = $('sched-enabled').checked;
  cfg.schedule.frequency = $('sched-frequency').value;
  cfg.schedule.at = $('sched-at').value || '02:00';
  cfg.schedule.weekday = $('sched-weekday').value;
  cfg.schedule.run_on_start = $('sched-on-start').checked;
  cfg.schedule.only_if_idle = false;
  return cfg;
}

let loadedConfig = null;

async function loadConfig() {
  const cfg = await invoke('get_config');
  loadedConfig = cfg;
  sources.length = 0;
  (cfg.backup.sources || []).forEach((s) => sources.push(s));
  $('client-id').value = cfg.google.client_id || '';
  $('dest-path').value = cfg.backup.destination_folder_path || '/gDrive-Backup/';
  $('exclude-globs').value = (cfg.backup.exclude_globs || []).join('\n');
  $('follow-symlinks').checked = !!cfg.backup.follow_symlinks;
  $('max-size').value = cfg.backup.max_file_size_mb || 0;
  $('include-all').checked = !!cfg.backup.include_all;
  $('concurrency').value = cfg.backup.upload_concurrency || 2;
  $('min-interval').value = cfg.backup.min_upload_interval_ms || 0;
  $('auto-update').checked = !!cfg.app.auto_install_updates;
  $('sched-enabled').checked = !!cfg.schedule.enabled;
  $('sched-frequency').value = cfg.schedule.frequency || 'daily';
  $('sched-at').value = cfg.schedule.at || '02:00';
  $('sched-weekday').value = cfg.schedule.weekday || 'sunday';
  $('sched-on-start').checked = !!cfg.schedule.run_on_start;
  $('app-version').textContent = cfg.app.version;
  $('destination').textContent = cfg.backup.destination_folder_path;
  renderSources();
  const desc = await invoke('schedule_description', { config: cfg });
  const next = await invoke('next_run_info', { config: cfg });
  $('schedule').textContent = next ? `${desc} — next run ${new Date(next).toLocaleString()}` : desc;
}

$('btn-save').addEventListener('click', async () => {
  try {
    const secret = $('client-secret').value.trim();
    if (secret) {
      await invoke('set_client_secret', { secret });
      $('client-secret').value = '';
    }
    const cfg = collectConfig(loadedConfig);
    await invoke('save_config', { config: cfg });
    sources.length = 0;
    cfg.backup.sources.forEach((s) => sources.push(s));
    await loadConfig();
    toast($('save-state'), 'Saved.');
    toast($('message'), 'Settings saved; the next run uses these values.');
  } catch (e) {
    toast($('save-state'), String(e), true);
  }
});

$('btn-add-source').addEventListener('click', async () => {
  try {
    const picked = await invoke('pick_folder');
    if (picked) {
      sources.push(picked);
      renderSources();
    }
  } catch (e) {
    toast($('message'), String(e), true);
  }
});
$('btn-remove-source').addEventListener('click', () => {
  sources.pop();
  renderSources();
});

// -------------------------------------------------------------------- auth
async function refreshAuth() {
  const st = await invoke('auth_status');
  $('account-state').textContent = st.signed_in
    ? `Signed in · scope ${st.scope.split('/').pop()}`
    : 'Not signed in';
  return st;
}

$('btn-signin').addEventListener('click', async () => {
  try {
    const secret = $('client-secret').value.trim();
    if (secret) {
      await invoke('set_client_secret', { secret });
      $('client-secret').value = '';
    }
    const cfg = collectConfig(loadedConfig);
    await invoke('save_config', { config: cfg });
    toast($('message'), 'Opening your browser for Google sign-in…');
    const email = await invoke('sign_in');
    toast($('message'), `Signed in as ${email}`);
    await refreshAuth();
  } catch (e) {
    toast($('message'), String(e), true);
  }
});
$('btn-signout').addEventListener('click', async () => {
  try {
    await invoke('sign_out');
    await refreshAuth();
    toast($('message'), 'Signed out; stored tokens were removed from the keychain.');
  } catch (e) {
    toast($('message'), String(e), true);
  }
});

// ------------------------------------------------------------------ backup
function renderProgress(p) {
  if (!p) return;
  $('status-pill').textContent = p.status;
  $('status-pill').className = 'pill';
  if (/Uploading|Scanning|Verifying|Waiting/i.test(p.status)) $('status-pill').classList.add('running');
  if (p.status === 'Done') $('status-pill').classList.add('done');
  if (p.status === 'Error') $('status-pill').classList.add('error');
  $('current-file').textContent = p.current_file || p.status;
  const pct = p.bytes_total > 0 ? Math.min(100, (p.bytes_done / p.bytes_total) * 100) : 0;
  $('bar-fill').style.width = `${pct}%`;
  $('percent').textContent = `${pct.toFixed(1)}%`;
  $('files-counter').textContent = `${p.files_done} / ${p.files_total} files`;
  $('bytes-counter').textContent = `${fmtBytes(p.bytes_done)} / ${fmtBytes(p.bytes_total)}`;
  $('speed').textContent = p.speed_bps ? `${fmtBytes(p.speed_bps)}/s` : '—';
  $('eta').textContent = `ETA ${fmtEta(p.eta_seconds)}`;
  if (p.message) $('message').textContent = p.message;
  const running = /Uploading|Scanning|Verifying|Waiting/i.test(p.status);
  $('btn-cancel').disabled = !running;
  $('btn-pause').disabled = !running;
  $('btn-pause').textContent = p.status === 'Paused' ? 'Resume' : 'Pause';
}

$('btn-start').addEventListener('click', async () => {
  try {
    await invoke('start_backup');
  } catch (e) {
    toast($('message'), String(e), true);
  }
});
$('btn-cancel').addEventListener('click', async () => {
  await invoke('cancel_backup');
});
$('btn-pause').addEventListener('click', async () => {
  const label = $('btn-pause').textContent.trim();
  if (label === 'Resume') {
    await invoke('resume_backup');
  } else {
    await invoke('pause_backup');
  }
});
$('btn-open-dest').addEventListener('click', async () => {
  try {
    await invoke('open_destination');
  } catch (e) {
    toast($('message'), String(e), true);
  }
});

await listen('backup-progress', (ev) => renderProgress(ev.payload));
await listen('backup-error', (ev) => toast($('message'), ev.payload, true));
await listen('backup-finished', () => renderHistory());

// ----------------------------------------------------------------- history
async function renderHistory() {
  const items = await invoke('get_history');
  const tbody = $('history-table').querySelector('tbody');
  tbody.innerHTML = '';
  $('history-empty').style.display = items.length ? 'none' : 'block';
  items.forEach((h) => {
    const tr = document.createElement('tr');
    tr.innerHTML = `
      <td>${esc(new Date(h.started_at).toLocaleString())}</td>
      <td>${esc(new Date(h.finished_at).toLocaleString())}</td>
      <td>${h.files}</td>
      <td>${fmtBytes(h.bytes)}</td>
      <td class="${h.status === 'Done' ? 'ok' : 'err'}">${esc(h.status)}</td>
      <td>${esc(h.message)}</td>`;
    tbody.appendChild(tr);
  });
}

// ----------------------------------------------------------------- updates
$('btn-check-update').addEventListener('click', async () => {
  try {
    toast($('update-message'), 'Checking for a new version…');
    const res = await invoke('check_updates');
    if (res.status === 'update_available') {
      $('btn-apply-update').disabled = false;
      toast($('update-message'), `Version ${res.latest_version} is available (installed ${res.current_version}).`);
    } else if (res.status === 'up_to_date') {
      toast($('update-message'), `Already up to date (${res.latest_version}).`);
    } else {
      toast($('update-message'), res.message || res.status, true);
    }
  } catch (e) {
    toast($('update-message'), String(e), true);
  }
});
$('btn-apply-update').addEventListener('click', async () => {
  try {
    toast($('update-message'), 'Downloading and installing the update…');
    const res = await invoke('apply_update');
    toast($('update-message'), res.message || res.status, res.status === 'error');
    $('btn-apply-update').disabled = true;
  } catch (e) {
    toast($('update-message'), String(e), true);
  }
});

/**
 * "Automatically install updates": when enabled, a newer version is installed
 * right after the check (the helper keeps a .bak of the old binary).
 */
async function maybeAutoUpdate() {
  if (!loadedConfig || !loadedConfig.app.auto_install_updates) return;
  try {
    const res = await invoke('check_updates');
    if (res.status === 'update_available') {
      toast($('update-message'), `Installing version ${res.latest_version} automatically…`);
      const applied = await invoke('apply_update');
      toast($('update-message'), applied.message || applied.status, applied.status === 'error');
    }
  } catch (e) {
    toast($('update-message'), String(e), true);
  }
}

// -------------------------------------------------------------------- init
(async () => {
  try {
    await loadConfig();
    await refreshAuth();
    renderProgress(await invoke('get_progress'));
    await renderHistory();
  } catch (e) {
    toast($('message'), `Initialisation failed: ${e}`, true);
  }
})();
