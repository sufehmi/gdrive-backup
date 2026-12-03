/* gDrive-Backup frontend (no bundler: uses Tauri's global IPC bridge). */

const T = window.__TAURI__;
const invoke = T.core.invoke;
const listen = T.event.listen;

const $ = (id) => document.getElementById(id);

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
function describeSource(backup) {
  if (backup.source_mode === 'folder') {
    return backup.source_folder_name
      ? `Drive folder “${backup.source_folder_name}” (id ${backup.source_folder_id})`
      : `Drive folder ${backup.source_folder_id}`;
  }
  return 'All of My Drive';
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

// ------------------------------------------------------------------ help links
// The webview cannot navigate to an external https:// link on its own, so
// every help link is handed to the backend, which opens the system browser.
document.querySelectorAll('a[href^="https://"]').forEach((link) => {
  link.addEventListener('click', async (event) => {
    event.preventDefault();
    try {
      await invoke('open_help_link', { url: link.href });
    } catch (e) {
      toast($('message'), String(e), true);
    }
  });
});

// ------------------------------------------------------------------ config
function collectConfig(base) {
  const cfg = base;
  cfg.google.client_id = $('client-id').value.trim();
  cfg.backup.source_mode = $('source-mode').value;
  cfg.backup.source_folder_id = $('source-folder-id').value.trim();
  cfg.backup.source_folder_name = $('source-folder-name').value.trim();
  cfg.backup.include_shared_with_me = $('include-shared').checked;
  cfg.backup.follow_shortcuts = $('follow-shortcuts').checked;
  cfg.backup.destination_dir = $('dest-path').value.trim();
  cfg.backup.exclude_globs = $('exclude-globs').value
    .split('\n').map((l) => l.trim()).filter((l) => l.length > 0);
  cfg.backup.max_file_size_mb = Number($('max-size').value || 0);
  cfg.backup.workspace_export = $('workspace-export').value;
  cfg.backup.download_concurrency = Math.min(8, Math.max(1, Number($('concurrency').value || 2)));
  cfg.backup.min_download_interval_ms = Number($('min-interval').value || 0);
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
  $('client-id').value = cfg.google.client_id || '';
  $('source-mode').value = cfg.backup.source_mode || 'my_drive';
  $('source-folder-id').value = cfg.backup.source_folder_id || '';
  $('source-folder-name').value = cfg.backup.source_folder_name || '';
  $('include-shared').checked = !!cfg.backup.include_shared_with_me;
  $('follow-shortcuts').checked = !!cfg.backup.follow_shortcuts;
  $('dest-path').value = cfg.backup.destination_dir || '';
  $('exclude-globs').value = (cfg.backup.exclude_globs || []).join('\n');
  $('max-size').value = cfg.backup.max_file_size_mb || 0;
  $('workspace-export').value = cfg.backup.workspace_export || 'binary';
  $('concurrency').value = cfg.backup.download_concurrency || 2;
  $('min-interval').value = cfg.backup.min_download_interval_ms || 0;
  $('auto-update').checked = !!cfg.app.auto_install_updates;
  $('sched-enabled').checked = !!cfg.schedule.enabled;
  $('sched-frequency').value = cfg.schedule.frequency || 'daily';
  $('sched-at').value = cfg.schedule.at || '02:00';
  $('sched-weekday').value = cfg.schedule.weekday || 'sunday';
  $('sched-on-start').checked = !!cfg.schedule.run_on_start;
  $('app-version').textContent = await invoke('app_version');
  $('source').textContent = describeSource(cfg.backup);
  $('destination').textContent = cfg.backup.destination_dir || '(not chosen yet)';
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
    await loadConfig();
    toast($('save-state'), 'Saved.');
    toast($('message'), 'Settings saved; the next run uses these values.');
  } catch (e) {
    toast($('save-state'), String(e), true);
  }
});

$('btn-pick-dest').addEventListener('click', async () => {
  try {
    const picked = await invoke('pick_folder');
    if (picked) {
      $('dest-path').value = picked;
      await invoke('validate_destination', { path: picked });
      toast($('dest-state'), 'Folder is writable.');
    }
  } catch (e) {
    toast($('dest-state'), String(e), true);
  }
});

// -------------------------------------------------------------------- auth
// Auth feedback is shown in *both* the Settings tab (where the button lives)
// and the Backup tab, so an error is never hidden on an inactive tab.
function authNote(text, isError = false) {
  toast($('auth-message'), text, isError);
  if (isError) toast($('message'), text, true);
}

async function refreshAuth() {
  try {
    const st = await invoke('auth_status');
    $('account-state').textContent = st.signed_in
      ? `Signed in · scope ${st.scope.split('/').pop()}`
      : 'Not signed in';
    $('btn-signout').disabled = !st.signed_in;
    return st;
  } catch (e) {
    $('account-state').textContent = 'Account status unavailable';
    authNote(`Cannot read the account status: ${e}`, true);
    throw e;
  }
}

function resetAuthLink() {
  $('auth-link-wrap').hidden = true;
  $('btn-copy-auth-url').hidden = true;
  $('auth-link').href = '#';
}

$('btn-signin').addEventListener('click', async () => {
  const button = $('btn-signin');
  const label = button.textContent;
  button.disabled = true;
  resetAuthLink();
  authNote('Preparing Google sign-in…');
  try {
    const secret = $('client-secret').value.trim();
    if (secret) {
      await invoke('set_client_secret', { secret });
      $('client-secret').value = '';
    }
    const cfg = collectConfig(loadedConfig);
    await invoke('save_config', { config: cfg });
    // The command opens the system browser and then waits for the loopback
    // callback, so the button stays disabled until the flow finishes.
    authNote('Opening your browser for Google sign-in…');
    const email = await invoke('sign_in');
    authNote(`Signed in as ${email || 'your Google account'}.`);
    toast($('message'), `Signed in as ${email}`);
    await refreshAuth();
  } catch (e) {
    // The sign-in link (if any) stays visible so the user can retry by hand.
    authNote(String(e), true);
  } finally {
    button.disabled = false;
    button.textContent = label;
  }
});
$('btn-signout').addEventListener('click', async () => {
  try {
    resetAuthLink();
    await invoke('sign_out');
    await refreshAuth();
    authNote('Signed out; stored tokens were removed from the keychain.');
    toast($('message'), 'Signed out.');
  } catch (e) {
    authNote(String(e), true);
  }
});

// The backend publishes the OAuth URL as soon as it exists. Show it even
// when the browser could not be launched, so sign-in is always reachable.
await listen('auth-browser-opened', (ev) => {
  const url = String(ev.payload || '');
  if (!url) return;
  $('auth-link').href = url;
  $('auth-link-wrap').hidden = false;
  $('btn-copy-auth-url').hidden = false;
  authNote('Finish the login in your browser. Waiting for Google to redirect back…');
});

// The account can change outside this window (the scheduler signs in again,
// the token is refreshed): keep the header in sync.
await listen('auth-changed', () => {
  refreshAuth().catch(() => {});
});

$('btn-copy-auth-url').addEventListener('click', async () => {
  const url = $('auth-link').href;
  if (!url || url === '#') return;
  try {
    await navigator.clipboard.writeText(url);
    authNote('Sign-in link copied to the clipboard.');
  } catch {
    // Clipboard permission may be denied in the webview; fall back to a
    // selection that the user can copy with Ctrl+C / Cmd+C.
    const range = document.createRange();
    range.selectNodeContents($('auth-link'));
    const sel = window.getSelection();
    sel.removeAllRanges();
    sel.addRange(range);
    authNote('Select and copy the highlighted sign-in link.');
  }
});

// ------------------------------------------------------------------ backup
function renderProgress(p) {
  if (!p) return;
  $('status-pill').textContent = p.status;
  $('status-pill').className = 'pill';
  if (/Downloading|Listing|Verifying|Waiting/i.test(p.status)) $('status-pill').classList.add('running');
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
  const running = /Downloading|Listing|Verifying|Waiting/i.test(p.status);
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
$('btn-open-folder').addEventListener('click', async () => {
  try {
    await invoke('open_backup_folder');
  } catch (e) {
    toast($('message'), String(e), true);
  }
});
$('btn-open-source').addEventListener('click', async () => {
  try {
    await invoke('open_source_in_drive');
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
    toast($('update-message'), 'Starting the update — the application will restart automatically…');
    const res = await invoke('apply_update');
    toast($('update-message'), res.message || res.status, res.status === 'error');
    $('btn-apply-update').disabled = true;
  } catch (e) {
    toast($('update-message'), String(e), true);
  }
});

/**
 * The update helper runs detached: the application exits before the download
 * finishes, so the outcome is only known on the next start. Read it from the
 * helper's status file and report it.
 */
async function showLastUpdateStatus() {
  try {
    const res = await invoke('last_update_status');
    if (!res || !res.status) return;
    if (res.status === 'updated') {
      toast($('update-message'), `Updated to version ${res.latest_version}.`);
    } else if (res.status === 'error') {
      toast($('update-message'), `The last update failed: ${res.message || 'unknown error'}`, true);
    }
  } catch (e) {
    // No status file yet — nothing to report.
  }
}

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
    await showLastUpdateStatus();
  } catch (e) {
    toast($('message'), `Initialisation failed: ${e}`, true);
  }
})();
