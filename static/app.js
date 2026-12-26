const $ = (selector) => document.querySelector(selector);
const $$ = (selector) => [...document.querySelectorAll(selector)];
let csrfToken = '';
let currentUser = null;
let setupMode = false;
let performanceTimer = null;
let servers = [];
let selectedConsole = '';
let selectedFiles = '';
let selectedBored = '';
let selectedMods = '';
let selectedOptimizer = '';
let currentDir = '';
let currentFile = '';
let selectedModKind = 'plugin';
let selectedProfile = { name: 'balanced', view: 8, sim: 6 };
let pendingPlayerAction = 'whitelist add';
let consoleTimer;
let toastTimer;
let monacoEditor = null;
let monacoLoadPromise = null;
let editorWordWrap = true;

function esc(value) {
  return String(value ?? '').replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
}
function toast(message, bad = false) {
  const el = $('#toast');
  el.textContent = message;
  el.classList.toggle('bad', bad);
  el.classList.add('show');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => el.classList.remove('show'), 3400);
}
function showLogin(message = '') {
  $('#login-screen').classList.remove('hidden');
  $('#login-error').textContent = message;
  $('#login-title').textContent = setupMode ? 'Set up your panel.' : 'Welcome back.';
  $('#login-description').textContent = setupMode ? 'Create the first administrator account. Use a unique password with at least 12 characters.' : 'Sign in with your BlockHarbor account.';
  $('#auth-submit').textContent = setupMode ? 'Create administrator →' : 'Sign in →';
  $('#auth-password').autocomplete = setupMode ? 'new-password' : 'current-password';
}
function hideLogin() { $('#login-screen').classList.add('hidden'); }
async function api(path, options = {}) {
  const headers = new Headers(options.headers || {});
  const method = (options.method || 'GET').toUpperCase();
  if (csrfToken && !['GET','HEAD','OPTIONS'].includes(method)) headers.set('X-CSRF-Token', csrfToken);
  headers.set('X-Requested-With', 'BlockHarbor');
  const isForm = options.body instanceof FormData;
  if (options.body && !isForm && !headers.has('Content-Type')) headers.set('Content-Type', 'application/json');
  const response = await fetch(`/api${path}`, {...options, headers, credentials:'same-origin'});
  let data = {};
  try { data = await response.json(); } catch (_) {}
  if (response.status === 401) {
    csrfToken = '';
    if (!path.startsWith('/auth/login') && !path.startsWith('/auth/setup') && !path.startsWith('/auth/status')) showLogin('Your session expired. Sign in again.');
    throw new Error(data.error || 'Authentication required');
  }
  if (!response.ok) throw new Error(data.error || `Request failed (${response.status})`);
  return data;
}

const themeLabels = {catppuccin:'Catppuccin Mocha', nord:'Nord', dark:'Plain dark'};
function applyTheme(theme) {
  const safe = Object.hasOwn(themeLabels, theme) ? theme : 'catppuccin';
  document.documentElement.dataset.theme = safe;
  updateMonacoTheme();
  localStorage.setItem('blockharbor-theme', safe);
  $$('[data-theme-choice]').forEach(button => button.classList.toggle('selected', button.dataset.themeChoice === safe));
  return safe;
}
function showThemeOnboarding() {
  const modal = $('#theme-onboarding');
  modal.classList.remove('hidden');
  const saved = localStorage.getItem('blockharbor-theme');
  if (saved && Object.hasOwn(themeLabels, saved)) {
    applyTheme(saved);
    $('#theme-continue').disabled = false;
    return;
  }
  $('#theme-continue').disabled = true;
}
function hideThemeOnboarding() { $('#theme-onboarding').classList.add('hidden'); }
const savedTheme = localStorage.getItem('blockharbor-theme');
if (savedTheme) applyTheme(savedTheme);
$$('[data-theme-choice]').forEach(button => button.addEventListener('click', () => {
  applyTheme(button.dataset.themeChoice);
  $('#theme-continue').disabled = false;
}));
$('#theme-continue').addEventListener('click', hideThemeOnboarding);

function goto(view) {
  $$('.page').forEach(page => page.classList.toggle('active', page.id === `view-${view}`));
  $$('.nav-item').forEach(button => button.classList.toggle('active', button.dataset.view === view));
  const labels = {overview:'Overview',servers:'Servers',create:'Create server',console:'Console',bored:'Bored2Join',mods:'Mods & plugins',updates:'Update center',optimizer:'Optimizer',doctor:'BlockHarbor Doctor',files:'File manager',backups:'Backups',migration:'Import & migrate',settings:'Settings'};
  $('#page-name').textContent = labels[view] || view;
  if (view === 'console') { fillServerSelects(); pollConsole(); }
  if (view === 'files') { fillServerSelects(); if (selectedFiles) loadFiles(); }
  if (view === 'backups') renderBackups();
  if (view === 'doctor') runDoctor();
  if (view === 'bored') fillServerSelects();
  if (view === 'mods') fillServerSelects();
  if (view === 'updates') loadUpdates();
  if (view === 'optimizer') { fillServerSelects(); syncOptimizer(); refreshPerformance(); clearInterval(performanceTimer); performanceTimer = setInterval(() => { if ($('#view-optimizer').classList.contains('active')) refreshPerformance(false); }, 5000); }
  if (view === 'settings') loadSettings();
}
$$('[data-view]').forEach(button => button.addEventListener('click', () => goto(button.dataset.view)));
$$('[data-goto]').forEach(button => button.addEventListener('click', () => goto(button.dataset.goto)));
document.addEventListener('click', event => {
  const target = event.target.closest('[data-goto]');
  if (target && !target.closest('.nav')) goto(target.dataset.goto);
});

function fmtBytes(bytes) {
  if (!Number.isFinite(Number(bytes))) return '—';
  const units = ['B','KiB','MiB','GiB','TiB']; let n = Number(bytes), i = 0;
  while (n >= 1024 && i < units.length - 1) { n /= 1024; i++; }
  return `${n.toFixed(i === 0 ? 0 : 1)} ${units[i]}`;
}
function fmtUptime(seconds) {
  if (seconds == null) return 'Not running';
  const d = Math.floor(seconds / 86400), h = Math.floor((seconds % 86400) / 3600), m = Math.floor((seconds % 3600) / 60);
  return d ? `${d}d ${h}h ${m}m` : h ? `${h}h ${m}m` : `${m}m`;
}
function serverCard(server) {
  const online = server.status === 'online';
  const native = server.is_native;
  const software = server.software || 'Minecraft server';
  const memoryText = online
    ? `RAM ${fmtBytes(server.current_rss_bytes)}${server.peak_rss_bytes ? ` · peak ${fmtBytes(server.peak_rss_bytes)}` : ''}${server.configured_heap_mib ? ` · Xmx ${server.configured_heap_mib} MiB` : ''}`
    : (server.peak_rss_bytes ? `Last run peak ${fmtBytes(server.peak_rss_bytes)}${server.configured_heap_mib ? ` · Xmx ${server.configured_heap_mib} MiB` : ''}` : (server.configured_heap_mib ? `Xmx ${server.configured_heap_mib} MiB` : 'Memory metrics appear after first launch'));
  return `<article class="server-card">
    <div class="server-card-top"><div class="server-ident"><div class="server-icon">${native ? '⌘' : '▣'}</div><div class="server-info"><strong>${esc(server.name)}</strong><small>${esc(software)}${server.auto_allocate ? ' · Allocate on' : ''}</small></div></div><span class="status ${online?'online':'offline'}">${online?'Online':'Offline'}</span></div>
    <div class="server-card-bottom"><div class="server-card-runtime"><span class="server-runtime">${online ? `PID ${server.pid} · ${fmtUptime(server.uptime_seconds)}` : 'Ready to launch'}</span><span class="server-memory">${esc(memoryText)}</span></div><div class="server-actions">
      ${online ? `<button class="mini-button stop" data-act="stop" data-id="${esc(server.id)}">Stop</button><button class="mini-button" data-act="restart" data-id="${esc(server.id)}">Restart</button>` : `<button class="mini-button start" data-act="start" data-id="${esc(server.id)}">▶ Start</button>`}
      <button class="mini-button" data-act="backup" data-id="${esc(server.id)}">Backup</button>
    </div></div>
    <div class="server-shortcuts"><button data-open-tool="bored" data-id="${esc(server.id)}">Bored2Join</button><button data-open-tool="mods" data-id="${esc(server.id)}">Mods</button><button data-open-tool="optimizer" data-id="${esc(server.id)}">Optimize</button></div>
  </article>`;
}
function renderServers() {
  const markup = servers.map(serverCard).join('');
  $('#overview-servers').innerHTML = markup;
  $('#all-servers').innerHTML = markup || `<div class="empty-state"><div class="empty-icon">▣</div><h3>No servers registered</h3><p>Create a server or import an existing directory to get started.</p><div class="empty-actions"><button class="button primary" data-goto="create">Create server</button><button class="button secondary" data-goto="migration">Import existing</button></div></div>`;
  $('#empty-state').classList.toggle('hidden', servers.length > 0);
  $('#server-nav-count').textContent = servers.length;
  fillServerSelects();
}
function fillServerSelects() {
  const options = `<option value="">Select a server</option>` + servers.map(s => `<option value="${esc(s.id)}">${esc(s.name)}${s.is_native ? ' · native' : ''}</option>`).join('');
  for (const [selector, value] of [['#console-server',selectedConsole],['#files-server',selectedFiles],['#bored-server',selectedBored],['#mods-server',selectedMods],['#opt-server',selectedOptimizer]]) {
    const el = $(selector); if (!el) continue;
    el.innerHTML = options;
    if (servers.some(s => s.id === value)) el.value = value;
  }
}
async function refreshOverview() {
  const data = await api('/overview');
  $('#stat-total').textContent = data.server_count;
  $('#stat-online').textContent = data.running_count;
  const cpu = Math.max(0, Math.min(100, Number(data.cpu_percent) || 0));
  const ram = Math.max(0, Math.min(100, Number(data.memory_percent) || 0));
  $('#stat-cpu').textContent = cpu.toFixed(0); $('#cpu-meter').style.width = `${cpu}%`;
  $('#stat-ram').textContent = ram.toFixed(0); $('#ram-meter').style.width = `${ram}%`;
  $('#ram-detail').textContent = `${fmtBytes(data.memory_used)} of ${fmtBytes(data.memory_total)}`;
}
async function refreshServers() {
  servers = await api('/servers');
  renderServers();
  await refreshOverview();
  if (selectedOptimizer) syncOptimizer();
}

async function runServerAction(action, id) {
  const server = servers.find(s => s.id === id);
  if (action === 'stop' && !confirm(`Stop ${server?.name || 'this server'} gracefully?`)) return;
  if (action === 'restart' && !confirm(`Restart ${server?.name || 'this server'}?`)) return;
  try {
    const result = await api(`/servers/${encodeURIComponent(id)}/${action}`, {method:'POST'});
    toast(action === 'backup' ? `Backup created: ${result.filename}` : `${server?.name || 'Server'} ${action} completed`);
    await refreshServers();
    if ($('#view-backups').classList.contains('active')) await renderBackups();
  } catch (error) { toast(error.message, true); }
}
document.addEventListener('click', event => {
  const button = event.target.closest('[data-act]');
  if (button) runServerAction(button.dataset.act, button.dataset.id);
  const open = event.target.closest('[data-open-tool]');
  if (open) {
    const {openTool, id} = open.dataset;
    if (openTool === 'bored') selectedBored = id;
    if (openTool === 'mods') selectedMods = id;
    if (openTool === 'optimizer') selectedOptimizer = id;
    goto(openTool);
    fillServerSelects();
    if (openTool === 'optimizer') syncOptimizer();
  }
});

// Version-aware server creation. Java is expected to be installed by the operator.
const softwareSelect = $('#create-software');
const automaticSoftware = ['Paper','Purpur','Folia','Fabric','Forge','NeoForge','Quilt'];
const automaticNativeSoftware = ['Pumpkin','Soulshale','FerrumC','Temper','Coral'];
const nativeSoftware = ['Pumpkin','Calcite','BeichenMC','Soulshale','gritmc','Coral','Infrarust','Temper','Spinel','Steel MC','PicoLimbo','KittyMC','Oxide','PKMC','FerrumC','Hyperion','Cactus','Valence','Bamboo','MCHPRS','Feather'];
let versionLoadId = 0;
function updateCreateSoftware() {
  const native = nativeSoftware.includes(softwareSelect.value);
  $('#version-options').classList.remove('hidden');
  const autoNative = automaticNativeSoftware.includes(softwareSelect.value);
  $('#upload-options').classList.toggle('hidden', !native || autoNative);
  $('#java-options').classList.toggle('hidden', native);
  $('#create-eula').required = true;
  $('#server-upload').required = native && !autoNative;
  $('#create-allocate').disabled = native;
  if (native) $('#create-allocate').checked = false;
  updateReleaseInfo();
  $('#software-hint').textContent = native && autoNative
    ? `${softwareSelect.value} has an automatic Linux release downloader. Choose a supported Minecraft version; BlockHarbor fetches the latest matching official release.`
    : native ? 'This experimental native project does not have a verified automatic Linux downloader yet. Upload its official executable.'
    : `${softwareSelect.value} downloads from its official project API. Pick a Minecraft release below and BlockHarbor selects the newest stable build for it.`;
}
async function loadGameVersions() {
  const select = $('#create-game-version');
  try {
    const data = await api('/catalog/game-versions');
    select.innerHTML = data.versions.map(version => `<option value="${esc(version.id)}">${esc(version.id)}</option>`).join('');
    if (data.latest) select.value = data.latest;
    await updateReleaseInfo();
  } catch (error) {
    select.innerHTML = '<option value="">Could not load versions</option>';
    $('#create-release-status').textContent = error.message;
  }
}
async function updateReleaseInfo() {
  const requestId = ++versionLoadId;
  const software = softwareSelect.value;
  const version = $('#create-game-version').value;
  const state = $('#create-release-status');
  if (!version) return;
  if (nativeSoftware.includes(software) && !automaticNativeSoftware.includes(software)) { state.textContent = `${software} currently requires an official native binary upload for Minecraft ${version}.`; return; }
  if (!automaticSoftware.includes(software) && !automaticNativeSoftware.includes(software)) return;
  state.textContent = 'Checking the latest stable release…';
  try {
    const data = await api(`/catalog/software-release?${new URLSearchParams({software,game_version:version})}`);
    if (requestId !== versionLoadId) return;
    state.innerHTML = `<strong>${esc(data.release)}</strong><span> · Minecraft ${esc(version)}${data.java_major ? ` · Java ${esc(data.java_major)} recommended` : ' · Native Linux binary'}</span><small>Newest compatible official release${data.native ? ' · no Java required' : ''}</small>`;
  } catch (error) {
    if (requestId !== versionLoadId) return;
    state.textContent = error.message;
  }
}
softwareSelect.addEventListener('change', updateCreateSoftware);
$('#create-game-version').addEventListener('change', updateReleaseInfo);
$('#server-upload').addEventListener('change', event => {
  const file = event.target.files[0];
  $('#upload-filename').textContent = file ? `${file.name} · ${fmtBytes(file.size)}` : 'No file selected';
});
$('#create-form').addEventListener('submit', async event => {
  event.preventDefault();
  const software = softwareSelect.value;
  const native = nativeSoftware.includes(software);
  const button = $('#create-submit'), result = $('#create-result');
  const autoNative = automaticNativeSoftware.includes(software);
  button.disabled = true; button.textContent = native && !autoNative ? 'Uploading server binary…' : 'Resolving release and installing…'; result.classList.add('hidden');
  try {
    let created;
    if (native && !autoNative) {
      const file = $('#server-upload').files[0];
      if (!file) throw new Error('Choose the official native server binary first.');
      const data = new FormData();
      data.append('name', $('#create-name').value.trim());
      data.append('software', software);
      data.append('game_version', $('#create-game-version').value);
      data.append('java', 'java');
      data.append('memory_mib', $('#create-memory').value || '4096');
      data.append('eula_accepted', String($('#create-eula').checked));
      data.append('auto_allocate', 'false');
      data.append('upload', file, file.name);
      created = await api('/servers/create', {method:'POST', body:data});
    } else {
      created = await api('/servers/create-download', {method:'POST', body:JSON.stringify({
        name:$('#create-name').value.trim(), software, game_version:$('#create-game-version').value,
        java:$('#create-java').value.trim() || 'java', memory_mib:Number($('#create-memory').value || 4096),
        eula_accepted:$('#create-eula').checked, auto_allocate:$('#create-allocate').checked
      })});
    }
    result.textContent = `${created.message} Review the server configuration before making it public.`;
    result.classList.remove('hidden','error');
    $('#create-form').reset(); $('#server-upload').value = ''; $('#upload-filename').textContent = 'No file selected';
    updateCreateSoftware(); await refreshServers(); toast('Server created'); goto('servers');
  } catch (error) { result.textContent = error.message; result.classList.remove('hidden'); result.classList.add('error'); }
  finally { button.disabled = false; button.innerHTML = 'Create server <span>→</span>'; }
});
// Console
$('#console-server').addEventListener('change', event => { selectedConsole = event.target.value; pollConsole(); });
async function pollConsole() {
  clearTimeout(consoleTimer);
  const server = servers.find(s => s.id === selectedConsole);
  $('#console-title').textContent = server ? server.name : 'No server selected';
  $('#command-input').disabled = !server || server.status !== 'online';
  $('#send-command').disabled = !server || server.status !== 'online';
  if (!server) { $('#console-output').textContent = 'Select a server to view its console output.'; return; }
  try {
    const lines = await api(`/servers/${encodeURIComponent(selectedConsole)}/logs`);
    $('#console-output').textContent = lines.map(line => `[${line.time}] ${line.text}`).join('\n') || 'No output yet. Start the server to see its console.';
    $('#console-output').scrollTop = $('#console-output').scrollHeight;
  } catch (error) { $('#console-output').textContent = error.message; }
  consoleTimer = setTimeout(pollConsole, 2500);
}
$('#clear-console').addEventListener('click', () => { $('#console-output').textContent = 'Console view cleared. New output will appear on the next refresh.'; });
$('#command-form').addEventListener('submit', async event => {
  event.preventDefault(); const command = $('#command-input').value.trim();
  if (!command || !selectedConsole) return;
  try { await api(`/servers/${encodeURIComponent(selectedConsole)}/command`, {method:'POST', body:JSON.stringify({command})}); $('#command-input').value=''; }
  catch (error) { toast(error.message, true); }
});

// Bored2Join: remote console helpers for owners who do not want to join the world.
$('#bored-server').addEventListener('change', event => { selectedBored = event.target.value; $('#bored-output').textContent = 'Server selected. Choose an action.'; });
async function boredCommand(command) {
  if (!selectedBored) return toast('Select a server first.', true);
  try {
    await api(`/servers/${encodeURIComponent(selectedBored)}/bored2join`, {method:'POST', body:JSON.stringify({command})});
    $('#bored-output').textContent = `Sent: ${command}\nCheck the Console page for the server response.`;
    toast('Command sent');
  } catch (error) { $('#bored-output').textContent = error.message; toast(error.message, true); }
}
function validPlayerName(name) { return /^[A-Za-z0-9_]{1,16}$/.test(name); }
$$('[data-player-action]').forEach(button => button.addEventListener('click', () => {
  pendingPlayerAction = button.dataset.playerAction;
  $$('.action-tile[data-player-action]').forEach(tile => tile.classList.toggle('selected', tile === button));
  $('#bored-player-submit').textContent = `Run: ${pendingPlayerAction}`;
}));
$('#bored-player-submit').addEventListener('click', () => {
  const player = $('#bored-player').value.trim();
  if (!validPlayerName(player)) return toast('Enter a valid Java username (1–16 letters, numbers or underscores).', true);
  const reason = $('#bored-reason').value.trim().replace(/[\r\n]/g, ' ').slice(0,100);
  let command = `${pendingPlayerAction} ${player}`;
  if (['kick','ban'].some(action => pendingPlayerAction === action) && reason) command += ` ${reason}`;
  boredCommand(command);
});
$$('[data-world-command]').forEach(button => button.addEventListener('click', () => boredCommand(button.dataset.worldCommand)));
$('#bored-announce').addEventListener('click', () => {
  const message = $('#bored-announcement').value.trim().replace(/[\r\n]/g, ' ').slice(0,240);
  if (!message) return toast('Write an announcement first.', true);
  boredCommand(`say ${message}`);
});
$('#bored-list').addEventListener('click', async () => {
  if (!selectedBored) return toast('Select a server first.', true);
  const output = $('#bored-output');
  output.textContent = 'Requesting the online player list…';
  try {
    const before = await api(`/servers/${encodeURIComponent(selectedBored)}/logs`);
    const beforeKeys = new Set(before.map(line => `${line.time}|${line.text}`));
    await api(`/servers/${encodeURIComponent(selectedBored)}/bored2join`, {method:'POST', body:JSON.stringify({command:'list'})});
    let found = '';
    for (let attempt = 0; attempt < 8; attempt++) {
      await new Promise(resolve => setTimeout(resolve, 400));
      const lines = await api(`/servers/${encodeURIComponent(selectedBored)}/logs`);
      const response = [...lines].reverse().find(line => !beforeKeys.has(`${line.time}|${line.text}`) && /There are \d+ of a max of \d+ players online:/i.test(line.text));
      if (response) { found = response.text; break; }
    }
    if (!found) { output.textContent = 'The server has not returned a player list yet. Check the Console tab for the response.'; return; }
    const count = found.match(/There are (\d+) of a max of (\d+) players online:/i);
    const players = found.slice(found.lastIndexOf(':') + 1).trim();
    output.textContent = count
      ? `${count[1]} / ${count[2]} players online${players ? `\n\n${players.split(',').map(name => name.trim()).filter(Boolean).join('\n')}` : '\n\nNobody is online.'}`
      : found;
  } catch (error) { output.textContent = error.message; toast(error.message, true); }
});

// Modrinth + CurseForge discovery, compatibility filters and installation tracking.
$('#mods-server').addEventListener('change', event => {
  selectedMods = event.target.value;
  const server = servers.find(item => item.id === selectedMods);
  const pumpkinOption = $('#mods-provider option[value="pumpkin"]');
  const pumpkinServer = server?.software === 'Pumpkin';
  pumpkinOption.hidden = !pumpkinServer;
  $('#mods-provider option[value="modrinth"]').hidden = pumpkinServer;
  $('#mods-provider option[value="curseforge"]').hidden = pumpkinServer;
  if (pumpkinServer) { $('#mods-provider').value = 'pumpkin'; selectedModKind = 'plugin'; $$('[data-mod-kind]').forEach(button => { button.classList.toggle('active', button.dataset.modKind === 'plugin'); button.disabled = button.dataset.modKind === 'mod'; }); }
  else { if ($('#mods-provider').value === 'pumpkin') $('#mods-provider').value = 'modrinth'; $$('[data-mod-kind]').forEach(button => button.disabled = false); }
  if (server?.minecraft_version) $('#mod-game-version').value = server.minecraft_version;
  $('#mod-loader').disabled = pumpkinServer;
  $('#mod-game-version').disabled = pumpkinServer;
  $('#view-mods .subtitle').textContent = pumpkinServer ? 'Browse Pumpkin Market and install WebAssembly plugins directly into your Pumpkin server.' : 'Search Modrinth or CurseForge, filter by loader and Minecraft version, then install directly.';
  $('#mods-provider').dispatchEvent(new Event('change'));
});
$('#mods-provider').addEventListener('change', () => {
  const provider = $('#mods-provider').value;
  $('#mods-provider-row').innerHTML = provider === 'modrinth'
    ? '<span class="provider-dot"></span><span>Searching <strong>Modrinth</strong> · Public API · version compatibility filters</span><a href="https://modrinth.com/" target="_blank" rel="noopener">Open Modrinth ↗</a>'
    : provider === 'curseforge' ? '<span class="provider-dot"></span><span>Searching <strong>CurseForge</strong> · Personal API key required</span><a href="https://www.curseforge.com/minecraft" target="_blank" rel="noopener">Open CurseForge ↗</a>'
    : '<span class="provider-dot"></span><span>Searching <strong>Pumpkin Market</strong> · WASM plugins for Pumpkin only</span><a href="https://market.pumpkinmc.org/" target="_blank" rel="noopener">Open Pumpkin Market ↗</a>';
});
$$('[data-mod-kind]').forEach(button => button.addEventListener('click', () => {
  selectedModKind = button.dataset.modKind;
  $$('[data-mod-kind]').forEach(item => item.classList.toggle('active', item === button));
  $('#mod-loader').value = selectedModKind === 'plugin' ? 'paper' : 'fabric';
}));
$('#mod-search-form').addEventListener('submit', async event => {
  event.preventDefault();
  const q = $('#mod-query').value.trim();
  const provider = $('#mods-provider').value;
  if (provider === 'pumpkin' && !selectedMods) return toast('Select a Pumpkin server first.', true);
  const params = new URLSearchParams({q, kind:selectedModKind, loader:$('#mod-loader').value, game_version:$('#mod-game-version').value.trim()});
  $('#mod-results').innerHTML = `<div class="empty-inline">Searching ${provider === 'modrinth' ? 'Modrinth' : provider === 'curseforge' ? 'CurseForge' : 'Pumpkin Market'}…</div>`;
  try {
    const data = provider === 'pumpkin'
      ? await api(`/servers/${encodeURIComponent(selectedMods)}/pumpkin-market?${new URLSearchParams({q})}`)
      : await api(`/catalog/${provider}?${params}`);
    if (!data.results.length) { $('#mod-results').innerHTML = '<div class="empty-inline">No matching projects. Try another search or adjust the game version and loader.</div>'; return; }
    if (provider === 'pumpkin') {
      const server = servers.find(item => item.id === selectedMods);
      if (server?.software !== 'Pumpkin') throw new Error('Pumpkin Market is only available for Pumpkin servers.');
      $('#mod-results').innerHTML = data.results.map(hit => `<article class="mod-result"><div class="mod-art">${hit.preview_url ? `<img src="${esc(hit.preview_url)}" alt="" loading="lazy">` : '<span>🎃</span>'}</div><div class="mod-description"><strong>${esc(hit.name)}</strong><p>${esc(hit.category || 'Pumpkin WASM plugin')} · by ${esc(hit.author)}</p><small>${Number(hit.downloads).toLocaleString()} downloads · ${esc(hit.version || 'Latest version')} · ${esc(hit.type || 'free')}${Number(hit.price || 0) > 0 ? ` · $${Number(hit.price).toFixed(2)}` : ''}</small></div><button class="button secondary small" data-pumpkin-install="${esc(hit.public_id)}">Install WASM</button></article>`).join('');
    } else if (provider === 'modrinth') {
      $('#mod-results').innerHTML = data.results.map(hit => `<article class="mod-result">
        <div class="mod-art">${hit.icon_url ? `<img src="${esc(hit.icon_url)}" alt="" loading="lazy">` : '<span>⬡</span>'}</div>
        <div class="mod-description"><strong>${esc(hit.title)}</strong><p>${esc(hit.description)}</p><small>${Number(hit.downloads).toLocaleString()} downloads · ${esc(hit.slug)}</small></div>
        <button class="button secondary small" data-mod-install data-project="${esc(hit.project_id)}" data-version="${esc(hit.latest_version)}" ${hit.latest_version ? '' : 'disabled'}>${hit.latest_version ? 'Install' : 'No release'}</button>
      </article>`).join('');
    } else {
      $('#mod-results').innerHTML = data.results.map(hit => `<article class="mod-result" data-cf-card="${esc(hit.mod_id)}">
        <div class="mod-art">${hit.logo ? `<img src="${esc(hit.logo)}" alt="" loading="lazy">` : '<span>⬡</span>'}</div>
        <div class="mod-description"><strong>${esc(hit.name)}</strong><p>${esc(hit.summary)}</p><small>${Number(hit.downloads).toLocaleString()} downloads · ${esc(hit.slug)}</small></div>
        <button class="button secondary small" data-cf-files="${esc(hit.mod_id)}">Choose file</button>
      </article>`).join('');
    }
  } catch (error) { $('#mod-results').innerHTML = `<div class="empty-inline error-text">${esc(error.message)}</div>`; }
});
$('#mod-results').addEventListener('click', async event => {
  const pumpkinInstall = event.target.closest('[data-pumpkin-install]');
  if (pumpkinInstall) {
    if (!selectedMods) return toast('Select a Pumpkin server first.', true);
    pumpkinInstall.disabled = true; pumpkinInstall.textContent = 'Installing…';
    try { const result = await api(`/servers/${encodeURIComponent(selectedMods)}/pumpkin-market/install`, {method:'POST',body:JSON.stringify({public_id:pumpkinInstall.dataset.pumpkinInstall})}); toast(`${result.filename} installed`); pumpkinInstall.textContent = 'Installed'; }
    catch (error) { toast(error.message,true); pumpkinInstall.disabled = false; pumpkinInstall.textContent = 'Install WASM'; }
    return;
  }
  const cfFilesButton = event.target.closest('[data-cf-files]');
  if (cfFilesButton) {
    const card = cfFilesButton.closest('.mod-result');
    const modId = cfFilesButton.dataset.cfFiles;
    cfFilesButton.disabled = true; cfFilesButton.textContent = 'Loading…';
    try {
      const params = new URLSearchParams({game_version:$('#mod-game-version').value.trim(),kind:selectedModKind,loader:$('#mod-loader').value});
      const data = await api(`/catalog/curseforge/${encodeURIComponent(modId)}/files?${params}`);
      if (!data.files.length) throw new Error('No available files match that Minecraft version.');
      const options = data.files.map(file => `<option value="${esc(file.file_id)}" data-filename="${esc(file.filename)}">${esc(file.name)} · ${esc(file.filename)}</option>`).join('');
      card.insertAdjacentHTML('beforeend', `<div class="cf-file-picker"><select class="select-control" data-cf-file-choice>${options}</select><button class="button primary small" data-cf-install="${esc(modId)}">Install selected</button></div>`);
      cfFilesButton.remove();
    } catch (error) { toast(error.message, true); cfFilesButton.disabled = false; cfFilesButton.textContent = 'Choose file'; }
    return;
  }
  const cfInstall = event.target.closest('[data-cf-install]');
  if (cfInstall) {
    if (!selectedMods) return toast('Select a server first.', true);
    const server = servers.find(s => s.id === selectedMods);
    if (!server || server.is_native) return toast('Mods and plugins require a Java server.', true);
    const select = cfInstall.parentElement.querySelector('[data-cf-file-choice]');
    cfInstall.disabled = true; cfInstall.textContent = 'Installing…';
    try {
      const result = await api(`/servers/${encodeURIComponent(selectedMods)}/mods/curseforge/install`, {method:'POST', body:JSON.stringify({mod_id:Number(cfInstall.dataset.cfInstall),file_id:Number(select.value),kind:selectedModKind,loader:$('#mod-loader').value,game_version:$('#mod-game-version').value.trim()})});
      toast(`${result.filename} installed`); cfInstall.textContent = 'Installed';
    } catch (error) { toast(error.message, true); cfInstall.disabled = false; cfInstall.textContent = 'Install selected'; }
    return;
  }
  const button = event.target.closest('[data-mod-install]'); if (!button) return;
  if (!selectedMods) return toast('Select a server first.', true);
  const server = servers.find(s => s.id === selectedMods);
  if (!server || server.is_native) return toast('Modrinth JAR installation is only available for Java servers.', true);
  const payload = {project_id:button.dataset.project,version_id:button.dataset.version,kind:selectedModKind,loader:$('#mod-loader').value,game_version:$('#mod-game-version').value.trim(),replace_existing:false};
  button.disabled = true; button.textContent = 'Installing…';
  try { const result = await api(`/servers/${encodeURIComponent(selectedMods)}/mods/install`, {method:'POST',body:JSON.stringify(payload)}); toast(`${result.filename} installed`); button.textContent = 'Installed'; }
  catch (error) { toast(error.message, true); button.disabled = false; button.textContent = 'Install'; }
});
$('#check-mod-updates').addEventListener('click', async () => {
  if (!selectedMods) return toast('Select a server first.', true);
  $('#mod-updates').classList.remove('hidden');
  $('#mod-updates').innerHTML = '<div class="empty-inline">Checking tracked packages for updates…</div>';
  const outputs = [];
  const selectedServer = servers.find(server => server.id === selectedMods);
  const providers = selectedServer?.software === 'Pumpkin'
    ? [['Pumpkin Market','pumpkin-market/updates']]
    : [['Modrinth','mods/updates'],['CurseForge','mods/curseforge/updates']];
  for (const [provider, endpoint] of providers) {
    try {
      const data = await api(`/servers/${encodeURIComponent(selectedMods)}/${endpoint}`);
      outputs.push(...(data.updates || []).map(update => ({...update, provider})));
    } catch (error) { if (provider === 'CurseForge' && error.message.includes('API key')) continue; else toast(`${provider}: ${error.message}`, true); }
  }
  if (!outputs.length) { $('#mod-updates').innerHTML = '<div class="empty-inline">No tracked updates found. Only installs made through BlockHarbor are tracked.</div>'; return; }
  $('#mod-updates').innerHTML = '<h3>Available updates</h3>' + outputs.map(update => `<article class="update-row"><div><strong>${esc(update.project_id || update.mod_id)} · ${esc(update.provider)}</strong><small>${esc(update.current_filename)} → ${esc(update.latest_filename || 'new file')} · ${esc(update.latest_version_number || update.latest_version || 'new release')}</small></div>${update.provider === 'Pumpkin Market' ? `<button class="button secondary small" data-pumpkin-update="${esc(update.public_id)}" data-current="${esc(update.current_filename)}">Update</button>` : update.provider === 'Modrinth' ? `<button class="button secondary small" data-update-mod data-project="${esc(update.project_id)}" data-version="${esc(update.latest_version_id)}" data-current="${esc(update.current_filename)}" data-kind="${esc(update.kind)}" data-loader="${esc(update.loader)}" data-game="${esc(update.game_version)}">Update</button>` : `<button class="button secondary small" data-cf-update data-mod="${esc(update.mod_id)}" data-file="${esc(update.latest_file_id)}" data-current="${esc(update.current_filename)}" data-kind="${esc(update.kind)}" data-loader="${esc(update.loader)}" data-game="${esc(update.game_version)}">Update</button>`}</article>`).join('');
});
$('#mod-updates').addEventListener('click', async event => {
  const pumpkinButton = event.target.closest('[data-pumpkin-update]');
  if (pumpkinButton) {
    pumpkinButton.disabled = true; pumpkinButton.textContent = 'Updating…';
    try { const result = await api(`/servers/${encodeURIComponent(selectedMods)}/pumpkin-market/update`, {method:'POST',body:JSON.stringify({public_id:pumpkinButton.dataset.pumpkinUpdate,replace_existing:true,existing_filename:pumpkinButton.dataset.current})}); toast(`${result.filename} updated`); pumpkinButton.textContent='Updated'; }
    catch (error) { toast(error.message,true); pumpkinButton.disabled=false; pumpkinButton.textContent='Update'; }
    return;
  }
  const button = event.target.closest('[data-update-mod]');
  if (button) {
    const payload = {project_id:button.dataset.project,version_id:button.dataset.version,existing_filename:button.dataset.current,kind:button.dataset.kind,loader:button.dataset.loader,game_version:button.dataset.game,replace_existing:true};
    button.disabled = true; button.textContent = 'Updating…';
    try { const result = await api(`/servers/${encodeURIComponent(selectedMods)}/mods/install`, {method:'POST',body:JSON.stringify(payload)}); toast(`${result.filename} updated`); button.textContent = 'Updated'; }
    catch (error) { toast(error.message, true); button.disabled = false; button.textContent = 'Update'; }
    return;
  }
  const cfButton = event.target.closest('[data-cf-update]');
  if (cfButton) {
    const modId = cfButton.dataset.mod; const currentName = cfButton.dataset.current; const kind = cfButton.dataset.kind;
    cfButton.disabled = true; cfButton.textContent = 'Updating…';
    try { const result = await api(`/servers/${encodeURIComponent(selectedMods)}/mods/curseforge/install`, {method:'POST',body:JSON.stringify({mod_id:Number(modId),file_id:Number(cfButton.dataset.file),kind,loader:cfButton.dataset.loader,game_version:cfButton.dataset.game,replace_existing:true,existing_filename:currentName})}); toast(`${result.filename} updated`); cfButton.textContent='Updated'; }
    catch (error) { toast(error.message, true); cfButton.disabled=false; cfButton.textContent='Update'; }
  }
});

// Unified update center: server binaries plus the BlockHarbor application.
async function loadUpdates() {
  const app = $('#app-update-details');
  const list = $('#server-update-list');
  $('#app-update-status').textContent = 'Checking…';
  app.textContent = 'Checking GitHub releases…';
  list.innerHTML = '<div class="empty-inline">Checking registered server software…</div>';
  try {
    const data = await api('/updates/check');
    const release = data.blockharbor || {};
    if (release.latest_version) {
      const latest = String(release.latest_version).replace(/^v/, '');
      const current = String(release.current_version || '').replace(/^v/, '');
      const newer = latest !== current;
      $('#app-update-status').textContent = newer ? 'Update available' : 'Up to date';
      app.innerHTML = `<strong>${esc(current)}</strong> ${newer ? `→ <strong>${esc(latest)}</strong><p class="muted">A newer BlockHarbor release is available.</p>` : '<p class="muted">You are running the latest published release.</p>'}<a href="${esc(release.url || '#')}" target="_blank" rel="noopener">Release notes ↗</a>`;
      $('#app-update-stage-area').classList.toggle('hidden', !newer || currentUser?.role !== 'admin');
    } else {
      $('#app-update-status').textContent = 'Unavailable';
      app.textContent = release.message || 'Could not check BlockHarbor releases.';
      $('#app-update-stage-area').classList.add('hidden');
    }
    const rows = data.servers || [];
    if (!rows.length) list.innerHTML = '<div class="empty-inline">No servers registered.</div>';
    else list.innerHTML = rows.map(server => `<article class="update-row"><div><strong>${esc(server.name)} · ${esc(server.software)}</strong><small>${esc(server.current_version || 'Unknown build')} → ${esc(server.latest_version || server.reason || 'No release found')} · Minecraft ${esc(server.minecraft_version || '?')}</small></div>${server.available && server.can_update ? `<button class="button secondary small" data-server-update="${esc(server.id)}">Update software</button>` : server.available ? `<span class="tag tag-blue">${esc(server.reason || 'Stop server first')}</span>` : `<span class="tag">${esc(server.reason || 'No update')}</span>`}<button class="button secondary small" data-check-server-mods="${esc(server.id)}">Check mods/plugins</button></article>`).join('');
  } catch (error) {
    $('#app-update-status').textContent = 'Check failed'; app.textContent = error.message; list.innerHTML = `<div class="empty-inline error-text">${esc(error.message)}</div>`;
  }
}
$('#check-all-updates').addEventListener('click', loadUpdates);
$('#stage-app-update').addEventListener('click', async () => {
  const button = $('#stage-app-update'); button.disabled = true; button.textContent = 'Downloading…';
  try {
    const result = await api('/updates/blockharbor/stage', {method:'POST',body:'{}'});
    $('#app-update-command').textContent = `${result.message}\n\n${result.command}`;
    $('#app-update-command').classList.remove('hidden');
    button.textContent = 'Update staged'; toast(`BlockHarbor ${result.version} staged`);
  } catch (error) { toast(error.message,true); button.disabled = false; button.textContent = 'Download and stage update'; }
});
$('#server-update-list').addEventListener('click', async event => {
  const modButton = event.target.closest('[data-check-server-mods]');
  if (modButton) { selectedMods = modButton.dataset.checkServerMods; $('#mods-server').value = selectedMods; $('#mods-server').dispatchEvent(new Event('change')); goto('mods'); $('#check-mod-updates').click(); return; }
  const button = event.target.closest('[data-server-update]'); if (!button) return;
  const server = servers.find(item => item.id === button.dataset.serverUpdate);
  if (!confirm(`Update ${server?.name || 'this server'}? BlockHarbor will create a backup first. The server must be stopped.`)) return;
  button.disabled = true; button.textContent = 'Updating…';
  try { const result = await api(`/servers/${encodeURIComponent(button.dataset.serverUpdate)}/update`, {method:'POST',body:'{}'}); toast(result.message); await refreshServers(); await loadUpdates(); }
  catch (error) { toast(error.message,true); button.disabled = false; button.textContent = 'Update'; }
});

// BlockHarbor Allocate and optimization presets.
$('#opt-server').addEventListener('change', event => { selectedOptimizer = event.target.value; syncOptimizer(); });
function syncOptimizer() {
  const server = servers.find(s => s.id === selectedOptimizer);
  $('#allocate-toggle').disabled = !server || server.is_native;
  $('#allocate-toggle').checked = Boolean(server?.auto_allocate);
  $('#opt-gc-flags').disabled = !server || server.is_native;
  $('#apply-optimization').disabled = !server || server.is_native;
}
$('#allocate-toggle').addEventListener('change', async event => {
  if (!selectedOptimizer) return;
  try {
    const result = await api(`/servers/${encodeURIComponent(selectedOptimizer)}/allocate`, {method:'POST',body:JSON.stringify({enabled:event.target.checked})});
    toast(result.message);
    await refreshServers();
  } catch (error) { event.target.checked = !event.target.checked; toast(error.message, true); }
});
$$('[data-profile]').forEach(button => button.addEventListener('click', () => {
  selectedProfile = {name:button.dataset.profile,view:Number(button.dataset.view),sim:Number(button.dataset.sim)};
  $$('.profile-card').forEach(card => card.classList.toggle('selected', card === button));
}));
$('#apply-optimization').addEventListener('click', async () => {
  if (!selectedOptimizer) return toast('Select a server first.', true);
  try {
    const result = await api(`/servers/${encodeURIComponent(selectedOptimizer)}/optimize`, {method:'POST',body:JSON.stringify({profile:selectedProfile.name,view_distance:selectedProfile.view,simulation_distance:selectedProfile.sim,add_gc_flags:$('#opt-gc-flags').checked})});
    $('#opt-result').textContent = result.message; $('#opt-result').classList.remove('hidden','error'); toast('Optimization profile saved');
  } catch (error) { $('#opt-result').textContent = error.message; $('#opt-result').classList.remove('hidden'); $('#opt-result').classList.add('error'); }
});
$('#run-spark').addEventListener('click', () => {
  if (!selectedOptimizer) { selectedOptimizer = $('#opt-server').value; }
  if (!selectedOptimizer) return toast('Select a server in the optimizer first.', true);
  const server = servers.find(s => s.id === selectedOptimizer);
  if (server?.status !== 'online') return toast('Start the server first.', true);
  api(`/servers/${encodeURIComponent(selectedOptimizer)}/command`, {method:'POST',body:JSON.stringify({command:'spark profiler start --timeout 120'})})
    .then(() => toast('Spark profiler command sent')).catch(error => toast(error.message, true));
});
async function sendOptimizerCommand(command, success) {
  if (!selectedOptimizer) selectedOptimizer = $('#opt-server').value;
  if (!selectedOptimizer) return toast('Select a server in the optimizer first.', true);
  const server = servers.find(item => item.id === selectedOptimizer);
  if (server?.status !== 'online') return toast('Start the server first.', true);
  try { await api(`/servers/${encodeURIComponent(selectedOptimizer)}/command`, {method:'POST',body:JSON.stringify({command})}); toast(success); }
  catch (error) { toast(error.message, true); }
}
$('#run-spark-report').addEventListener('click', () => sendOptimizerCommand('spark healthreport', 'Spark health report requested; check the server console for its link.'));
$('#run-mobcaps').addEventListener('click', () => sendOptimizerCommand('paper mobcaps', 'Paper mob-cap report requested; check the server console.'));
$('#run-chunkinfo').addEventListener('click', () => sendOptimizerCommand('paper chunkinfo', 'Paper chunk report requested; check the server console.'));

// Read-only health and optimization diagnostics.
$('#run-diagnostics').addEventListener('click', async () => {
  if (!selectedOptimizer) selectedOptimizer = $('#opt-server').value;
  if (!selectedOptimizer) return toast('Select a server first.', true);
  const output = $('#diagnostics-results');
  const button = $('#run-diagnostics');
  button.disabled = true; button.textContent = 'Checking…';
  output.innerHTML = '<div class="empty-inline">Inspecting server settings and host memory…</div>';
  try {
    const data = await api(`/servers/${encodeURIComponent(selectedOptimizer)}/diagnostics`);
    const memory = data.current_rss_bytes
      ? `Current process RAM: ${fmtBytes(data.current_rss_bytes)}${data.peak_rss_bytes ? ` · peak: ${fmtBytes(data.peak_rss_bytes)}` : ''}`
      : (data.peak_rss_bytes ? `Last observed process peak: ${fmtBytes(data.peak_rss_bytes)}` : 'No process memory sample yet; launch the server to collect one.');
    output.innerHTML = `<div class="diagnostics-summary"><strong>${esc(data.server)}</strong><span>${esc(memory)}</span></div>` + data.checks.map(check => `<article class="diagnostic-item diagnostic-${esc(check.level)}"><span class="diagnostic-indicator"></span><div><strong>${esc(check.title)}</strong><p>${esc(check.detail)}</p></div></article>`).join('');
  } catch (error) {
    output.innerHTML = `<div class="empty-inline error-text">${esc(error.message)}</div>`;
  } finally { button.disabled = false; button.textContent = 'Run diagnostics ↗'; }
});

// BlockHarbor Doctor: read-only panel/host checks plus all registered server reports.
function doctorCheckMarkup(check) {
  const level = ['good','info','warn','danger'].includes(check.level) ? check.level : 'info';
  return `<article class="diagnostic-item diagnostic-${level}"><span class="diagnostic-indicator"></span><div><strong>${esc(check.title)}</strong><p>${esc(check.detail)}</p></div></article>`;
}
async function runDoctor() {
  const button = $('#run-doctor');
  const panel = $('#doctor-panel-results');
  const serverRoot = $('#doctor-server-results');
  if (!button || !panel || !serverRoot) return;
  button.disabled = true; button.textContent = 'Scanning…';
  $('#doctor-status').textContent = 'Running checks';
  panel.innerHTML = '<div class="empty-inline">Checking panel security, storage and host health…</div>';
  serverRoot.innerHTML = '<div class="empty-inline">Scanning registered server configurations…</div>';
  try {
    const panelData = await api('/doctor/summary');
    const serverData = await Promise.all(servers.map(async server => {
      try { return {server, report: await api(`/servers/${encodeURIComponent(server.id)}/diagnostics`)}; }
      catch (error) { return {server, error: error.message}; }
    }));
    const allChecks = [...(panelData.checks || []), ...serverData.flatMap(item => item.report?.checks || [])];
    const count = level => allChecks.filter(check => check.level === level).length;
    $('#doctor-summary').innerHTML = `<article class="doctor-stat"><small>Healthy checks</small><strong class="good-text">${count('good')}</strong></article><article class="doctor-stat"><small>Warnings</small><strong class="warn-text">${count('warn')}</strong></article><article class="doctor-stat"><small>Critical</small><strong class="danger-text">${count('danger')}</strong></article><article class="doctor-stat"><small>Servers scanned</small><strong>${serverData.length}</strong></article>`;
    const status = count('danger') ? 'Action needed' : count('warn') ? 'Review warnings' : 'Looks healthy';
    $('#doctor-status').textContent = status;
    $('#doctor-status').className = `tag ${count('danger') ? 'tag-red' : count('warn') ? 'tag-amber' : 'tag-green'}`;
    panel.innerHTML = `<div class="diagnostics-summary"><strong>BlockHarbor ${esc(panelData.version)}</strong><span>${Number(panelData.servers || 0)} server(s) · ${Number(panelData.running || 0)} running · ${Number(panelData.backup_count || 0)} backup(s) · ${fmtBytes(panelData.backup_bytes || 0)} stored</span></div>` + (panelData.checks || []).map(doctorCheckMarkup).join('');
    if (!serverData.length) {
      serverRoot.innerHTML = '<div class="empty-inline">No servers registered yet. Create or import a server to enable per-server diagnostics.</div>';
    } else {
      serverRoot.innerHTML = serverData.map(item => {
        if (item.error) return `<details class="doctor-server-card"><summary><strong>${esc(item.server.name)}</strong><span class="tag tag-red">Scan failed</span></summary><p>${esc(item.error)}</p></details>`;
        const checks = item.report.checks || [];
        const critical = checks.filter(check => check.level === 'danger').length;
        const warnings = checks.filter(check => check.level === 'warn').length;
        const state = critical ? 'Critical' : warnings ? 'Warnings' : 'Checked';
        const tag = critical ? 'tag-red' : warnings ? 'tag-amber' : 'tag-green';
        return `<details class="doctor-server-card"><summary><strong>${esc(item.server.name)}</strong><span>${checks.length} checks</span><span class="tag ${tag}">${state}</span></summary><div class="doctor-server-checks">${checks.map(doctorCheckMarkup).join('')}</div></details>`;
      }).join('');
    }
  } catch (error) {
    panel.innerHTML = `<div class="empty-inline error-text">${esc(error.message)}</div>`;
    $('#doctor-status').textContent = 'Scan failed';
  } finally {
    button.disabled = false; button.textContent = 'Run full diagnosis ↻';
  }
}
$('#run-doctor').addEventListener('click', runDoctor);

// File manager with a lazily loaded Monaco editor and a plain-text fallback.
const MONACO_BASE = 'https://cdn.jsdelivr.net/npm/monaco-editor@0.52.2/min/';
function loadMonaco() {
  if (window.monaco && window.monaco.editor) return Promise.resolve(window.monaco);
  if (monacoLoadPromise) return monacoLoadPromise;
  window.MonacoEnvironment = {
    getWorkerUrl: function () {
      const workerScript = "self.MonacoEnvironment = { baseUrl: '" + MONACO_BASE + "' }; importScripts('" + MONACO_BASE + "vs/base/worker/workerMain.js');";
      return 'data:text/javascript;charset=utf-8,' + encodeURIComponent(workerScript);
    }
  };
  monacoLoadPromise = new Promise((resolve, reject) => {
    const script = document.createElement('script');
    script.src = MONACO_BASE + 'vs/loader.js';
    script.async = true;
    script.crossOrigin = 'anonymous';
    script.dataset.monacoLoader = 'true';
    script.onload = () => {
      if (!window.require || !window.require.config) return reject(new Error('Monaco loader did not initialize.'));
      window.require.config({ paths: { vs: MONACO_BASE + 'vs' } });
      window.require(['vs/editor/editor.main'], () => {
        if (window.monaco && window.monaco.editor) resolve(window.monaco);
        else reject(new Error('Monaco editor did not initialize.'));
      }, reject);
    };
    script.onerror = () => reject(new Error('Could not load Monaco from jsDelivr.'));
    document.head.appendChild(script);
  });
  return monacoLoadPromise;
}

function updateMonacoTheme() {
  if (!window.monaco) return;
  const styles = getComputedStyle(document.documentElement);
  const color = (name, fallback) => styles.getPropertyValue(name).trim() || fallback;
  window.monaco.editor.defineTheme('blockharbor', {
    base: 'vs-dark',
    inherit: true,
    rules: [],
    colors: {
      'editor.background': color('--bg', '#11111b'),
      'editor.foreground': color('--text', '#cdd6f4'),
      'editorLineNumber.foreground': color('--muted-2', '#7f87a6'),
      'editorCursor.foreground': color('--accent', '#89b4fa'),
      'editor.selectionBackground': color('--accent-soft', '#263c5b'),
      'editor.lineHighlightBackground': color('--panel', '#1e1e2e')
    }
  });
  if (monacoEditor) window.monaco.editor.setTheme('blockharbor');
}

function detectEditorLanguage(path) {
  const name = String(path || '').split('/').pop().toLowerCase();
  if (name === 'server.properties' || name === 'bukkit.yml' || name === 'spigot.yml' || name === 'paper-global.yml' || name === 'paper-world-defaults.yml') return 'properties';
  if (name === 'dockerfile' || name === 'containerfile') return 'dockerfile';
  const ext = name.includes('.') ? name.split('.').pop() : '';
  const languages = {
    properties:'properties', json:'json', json5:'json', jsonc:'json', yml:'yaml', yaml:'yaml', toml:'toml',
    java:'java', js:'javascript', mjs:'javascript', cjs:'javascript', jsx:'javascript', ts:'typescript', tsx:'typescript',
    html:'html', htm:'html', css:'css', scss:'scss', less:'less', md:'markdown', markdown:'markdown',
    sh:'shell', bash:'shell', zsh:'shell', fish:'shell', rs:'rust', xml:'xml', xhtml:'xml', sql:'sql',
    py:'python', go:'go', php:'php', rb:'ruby', lua:'lua', ini:'ini', cfg:'ini', conf:'ini', log:'plaintext', txt:'plaintext'
  };
  return languages[ext] || 'plaintext';
}

async function ensureMonacoEditor() {
  if (monacoEditor) return true;
  try {
    await loadMonaco();
    updateMonacoTheme();
    monacoEditor = window.monaco.editor.create($('#monaco-host'), {
      value: '', language: 'plaintext', theme: 'blockharbor',
      automaticLayout: true, minimap: { enabled: true },
      fontSize: 13, lineHeight: 21, fontFamily: 'ui-monospace, SFMono-Regular, Consolas, monospace',
      tabSize: 2, insertSpaces: true, wordWrap: editorWordWrap ? 'on' : 'off',
      scrollBeyondLastLine: false, smoothScrolling: true,
      bracketPairColorization: { enabled: true }, guides: { indentation: true, bracketPairs: true },
      renderWhitespace: 'selection', padding: { top: 12, bottom: 12 }, glyphMargin: false
    });
    $('#monaco-host').classList.remove('hidden');
    $('#file-editor').classList.add('hidden');
    monacoEditor.onDidChangeModelContent(() => {
      if (currentFile) $('#editor-status').textContent = 'Unsaved changes · Ctrl+S to save';
    });
    monacoEditor.addCommand(window.monaco.KeyMod.CtrlCmd | window.monaco.KeyCode.KeyS, saveCurrentFile);
    updateMonacoTheme();
    return true;
  } catch (error) {
    monacoLoadPromise = null;
    $('#monaco-host').classList.add('hidden');
    $('#file-editor').classList.remove('hidden');
    $('#editor-status').textContent = 'Monaco could not load; using the basic editor instead. Check CDN access and refresh to retry.';
    return false;
  }
}

function clearFileEditor() {
  currentFile = '';
  $('#file-editor').value = '';
  $('#file-editor').disabled = true;
  $('#editor-name').textContent = 'No file selected';
  $('#save-file').disabled = true;
  $('#editor-status').textContent = 'Text files up to 1 MiB';
  if (monacoEditor) monacoEditor.setValue('');
}

$('#files-server').addEventListener('change', event => {
  selectedFiles = event.target.value;
  currentDir = '';
  clearFileEditor();
  loadFiles();
});
$('#file-refresh').addEventListener('click', loadFiles);
$('#file-upload').addEventListener('click', () => {
  if (!selectedFiles) return toast('Select a server first.', true);
  $('#file-upload-input').click();
});
$('#file-upload-input').addEventListener('change', async event => {
  const files = Array.from(event.target.files || []);
  if (!files.length || !selectedFiles) return;
  const button = $('#file-upload');
  button.disabled = true;
  button.textContent = 'Uploading…';
  try {
    for (const file of files) {
      const form = new FormData();
      form.append('directory', currentDir);
      form.append('file', file, file.name);
      await api('/servers/' + encodeURIComponent(selectedFiles) + '/files/upload', {method:'POST', body:form});
    }
    toast(files.length === 1 ? 'File uploaded' : files.length + ' files uploaded');
    await loadFiles();
  } catch (error) {
    toast(error.message, true);
    await loadFiles();
  } finally {
    button.disabled = false;
    button.textContent = 'Upload files';
    event.target.value = '';
  }
});
$('#file-refresh').addEventListener('click', loadFiles);

async function downloadServerFile(path) {
  const headers = new Headers({'X-Requested-With':'BlockHarbor'});
  if (csrfToken) headers.set('X-CSRF-Token', csrfToken);
  const response = await fetch('/api/servers/' + encodeURIComponent(selectedFiles) + '/file/download?path=' + encodeURIComponent(path), {headers, credentials:'same-origin'});
  if (!response.ok) {
    let message = 'Download failed (' + response.status + ')';
    try { const data = await response.json(); message = data.error || message; } catch (_) {}
    throw new Error(message);
  }
  const blob = await response.blob();
  const url = URL.createObjectURL(blob);
  const link = document.createElement('a');
  link.href = url;
  link.download = path.split('/').pop() || 'download';
  document.body.appendChild(link);
  link.click();
  link.remove();
  URL.revokeObjectURL(url);
}

async function loadFiles() {
  if (!selectedFiles) return;
  try {
    const data = await api('/servers/' + encodeURIComponent(selectedFiles) + '/files?path=' + encodeURIComponent(currentDir));
    $('#file-breadcrumb').textContent = '/' + currentDir;
    const rows = [];
    if (currentDir) rows.push('<button class="file-row file-parent" data-file-up><span class="file-type">↰</span> .. <small>Parent</small></button>');
    for (const entry of data.entries) {
      const dir = entry.kind === 'directory';
      const path = currentDir ? currentDir + '/' + entry.name : entry.name;
      rows.push('<div class="file-entry"><button class="file-row" data-file-name="' + esc(entry.name) + '" data-file-kind="' + (dir ? 'directory' : 'file') + '"><span class="file-type">' + (dir ? '▰' : '▤') + '</span><span class="file-entry-name">' + esc(entry.name) + '</span><small>' + (dir ? 'Folder' : fmtBytes(entry.size)) + '</small></button><span class="file-actions">' + (dir ? '' : '<button class="file-action" data-file-download="' + esc(entry.name) + '" title="Download" aria-label="Download ' + esc(entry.name) + '">↓</button>') + '<button class="file-action" data-file-rename="' + esc(entry.name) + '" title="Rename" aria-label="Rename ' + esc(entry.name) + '">Rename</button></span></div>');
    }
    $('#file-list').innerHTML = rows.join('') || '<div class="empty-inline">This folder is empty.</div>';
  } catch (error) { $('#file-list').textContent = error.message; }
}

$('#file-list').addEventListener('click', async event => {
  const downloadButton = event.target.closest('[data-file-download]');
  if (downloadButton) {
    const path = currentDir ? currentDir + '/' + downloadButton.dataset.fileDownload : downloadButton.dataset.fileDownload;
    try { await downloadServerFile(path); } catch (error) { toast(error.message, true); }
    return;
  }
  const renameButton = event.target.closest('[data-file-rename]');
  if (renameButton) {
    const oldName = renameButton.dataset.fileRename;
    const nextName = prompt('Rename "' + oldName + '" to:', oldName);
    if (nextName == null || !nextName.trim() || nextName.trim() === oldName) return;
    const path = currentDir ? currentDir + '/' + oldName : oldName;
    try {
      await api('/servers/' + encodeURIComponent(selectedFiles) + '/files/rename', {method:'POST', body:JSON.stringify({path, new_name:nextName.trim()})});
      if (currentFile === path) clearFileEditor();
      toast('Renamed successfully');
      await loadFiles();
    } catch (error) { toast(error.message, true); }
    return;
  }
  const row = event.target.closest('[data-file-name], [data-file-up]');
  if (!row) return;
  if (row.hasAttribute('data-file-up')) {
    currentDir = currentDir.split('/').slice(0, -1).join('/');
    clearFileEditor();
    return loadFiles();
  }
  const name = row.dataset.fileName;
  const path = currentDir ? currentDir + '/' + name : name;
  if (row.dataset.fileKind === 'directory') {
    currentDir = path;
    clearFileEditor();
    return loadFiles();
  }
  try {
    const file = await api('/servers/' + encodeURIComponent(selectedFiles) + '/file?path=' + encodeURIComponent(path));
    currentFile = path;
    $('#editor-name').textContent = path;
    $('#save-file').disabled = false;
    const language = detectEditorLanguage(path);
    $('#editor-language').value = language;
    const loaded = await ensureMonacoEditor();
    if (loaded && monacoEditor) {
      window.monaco.editor.setModelLanguage(monacoEditor.getModel(), language);
      monacoEditor.setValue(file.content);
      $('#monaco-host').classList.remove('hidden');
      $('#file-editor').classList.add('hidden');
      requestAnimationFrame(() => monacoEditor && monacoEditor.layout());
    } else {
      $('#monaco-host').classList.add('hidden');
      $('#file-editor').classList.remove('hidden');
      $('#file-editor').disabled = false;
      $('#file-editor').value = file.content;
    }
    $('#editor-status').textContent = language + ' · Unsaved changes stay in your browser until you save.' + (loaded ? '' : ' · Monaco unavailable; using the basic editor');
  } catch (error) { toast(error.message, true); }
});

$('#editor-language').addEventListener('change', event => {
  if (monacoEditor && window.monaco) window.monaco.editor.setModelLanguage(monacoEditor.getModel(), event.target.value);
  $('#editor-status').textContent = event.target.value + ' · Language mode changed';
});
$('#editor-wrap').addEventListener('click', () => {
  editorWordWrap = !editorWordWrap;
  if (monacoEditor) monacoEditor.updateOptions({ wordWrap: editorWordWrap ? 'on' : 'off' });
  $('#editor-wrap').textContent = editorWordWrap ? 'Wrap on' : 'Wrap off';
  $('#editor-wrap').setAttribute('aria-pressed', String(editorWordWrap));
});
$('#file-editor').addEventListener('input', () => {
  if (currentFile) $('#editor-status').textContent = 'Unsaved changes · Ctrl+S to save';
});
$('#file-editor').addEventListener('keydown', event => {
  if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === 's') {
    event.preventDefault();
    saveCurrentFile();
  }
});

async function saveCurrentFile() {
  if (!currentFile || !selectedFiles) return;
  const content = monacoEditor && !$('#monaco-host').classList.contains('hidden') ? monacoEditor.getValue() : $('#file-editor').value;
  const button = $('#save-file');
  button.disabled = true;
  button.textContent = 'Saving…';
  try {
    await api('/servers/' + encodeURIComponent(selectedFiles) + '/file', { method: 'PUT', body: JSON.stringify({ path: currentFile, content }) });
    $('#editor-status').textContent = 'Saved successfully.';
    toast('File saved');
  } catch (error) {
    toast(error.message, true);
  } finally {
    button.disabled = !currentFile;
    button.textContent = 'Save changes';
  }
}
$('#save-file').addEventListener('click', saveCurrentFile);
// Live process telemetry; values are measured from the managed process and console output.
async function refreshPerformance(requestTps = true) {
  if (!selectedOptimizer) selectedOptimizer = $('#opt-server').value;
  if (!selectedOptimizer) return;
  const server = servers.find(s => s.id === selectedOptimizer);
  if (!server) return;
  if (requestTps && server.status === 'online') {
    try { await api(`/servers/${encodeURIComponent(selectedOptimizer)}/command`, {method:'POST',body:JSON.stringify({command:'tps'})}); } catch (_) {}
    try { await api(`/servers/${encodeURIComponent(selectedOptimizer)}/command`, {method:'POST',body:JSON.stringify({command:'mspt'})}); } catch (_) {}
    await new Promise(resolve => setTimeout(resolve, 900));
  }
  try {
    const data = await api(`/servers/${encodeURIComponent(selectedOptimizer)}/performance`);
    const metrics = [
      ['Process CPU', `${Number(data.cpu_percent || 0).toFixed(0)}%`, 'of one logical CPU core'],
      ['Process RAM', fmtBytes(data.rss_bytes || 0), `peak ${fmtBytes(data.peak_rss_bytes || 0)}`],
      ['TPS (1m)', data.tps_1m == null ? '—' : Number(data.tps_1m).toFixed(1), 'Paper/Spigot console telemetry'],
      ['MSPT', data.mspt == null ? '—' : `${Number(data.mspt).toFixed(2)} ms`, `${Number(data.lag_warnings || 0)} lag warnings this run`]
    ];
    metrics.push(['Host CPU', `${Number(data.host_cpu_percent || 0).toFixed(0)}%`, 'whole machine']);
    metrics.push(['Host RAM', fmtBytes(data.host_memory_used || 0), `of ${fmtBytes(data.host_memory_total || 0)} total`]);
    $('#live-performance').innerHTML = metrics.map(([title,value,detail]) => `<div class="metric-card"><small>${esc(title)}</small><strong>${esc(value)}</strong><span>${esc(detail)}</span></div>`).join('');
    if (data.recommended_java) $('#live-performance').insertAdjacentHTML('beforeend', `<div class="metric-note">Minecraft ${esc(data.minecraft_version || '')} metadata recommends Java ${esc(data.recommended_java)}. Verify your installed runtime with <code>java -version</code>.</div>`);
  } catch (error) { $('#live-performance').innerHTML = `<div class="empty-inline">${esc(error.message)}</div>`; }
}
$('#refresh-performance').addEventListener('click', () => refreshPerformance(true));

async function loadSettings() {
  const isAdmin = currentUser?.role === 'admin';
  $('#user-management').classList.toggle('hidden', !isAdmin);
  $('#audit-panel').classList.toggle('hidden', !isAdmin);
  $('#curseforge-key-form').classList.toggle('hidden', !isAdmin);
  if (!isAdmin) { $('#curseforge-key-status').textContent = 'Ask an administrator to configure the CurseForge integration.'; return; }
  try {
    const status = await api('/providers/curseforge');
    $('#curseforge-key-status').textContent = status.configured ? 'CurseForge API key is configured on this host.' : 'Not configured. Create a key in the CurseForge for Studios developer console.';
  } catch (error) { $('#curseforge-key-status').textContent = error.message; }
  try {
    const data = await api('/users');
    $('#user-list').innerHTML = data.users.map(user => `<div class="user-row"><div><strong>${esc(user.username)}</strong><small>${esc(user.role)} · added ${new Date(user.created_at).toLocaleDateString()}</small></div>${user.username === currentUser.username ? '<span class="tag tag-blue">You</span>' : `<button class="mini-button stop" data-delete-user="${esc(user.username)}">Remove</button>`}</div>`).join('');
  } catch (error) { $('#user-list').textContent = error.message; }
  await loadAudit();
}
async function loadAudit() {
  const output = $('#audit-output');
  if (!output || currentUser?.role !== 'admin') return;
  try {
    const data = await api('/audit');
    output.textContent = data.events.length ? data.events.map(event => `${event.time || ''}  ${event.event || 'event'}  actor=${event.actor || '?'}  ${event.detail || ''}`).join('\n') : 'No audit events recorded yet.';
  } catch (error) { output.textContent = error.message; }
}
$('#load-audit').addEventListener('click', loadAudit);
$('#curseforge-key-form').addEventListener('submit', async event => {
  event.preventDefault();
  const key = $('#curseforge-api-key').value.trim();
  if (!key) return toast('Paste your CurseForge API key first.', true);
  try { await api('/providers/curseforge',{method:'PUT',body:JSON.stringify({api_key:key})}); $('#curseforge-api-key').value=''; $('#curseforge-key-status').textContent='CurseForge API key saved securely on this host.'; toast('CurseForge connected'); }
  catch (error) { toast(error.message,true); }
});
$('#password-form').addEventListener('submit', async event => {
  event.preventDefault();
  try { await api('/account/password',{method:'POST',body:JSON.stringify({current_password:$('#password-current').value,new_password:$('#password-new').value})}); $('#password-current').value=''; $('#password-new').value=''; $('#password-result').textContent='Password changed. Other sessions may need to sign in again.'; toast('Password changed'); }
  catch (error) { $('#password-result').textContent=error.message; }
});
$('#user-create-form').addEventListener('submit', async event => {
  event.preventDefault();
  try { const data = await api('/users',{method:'POST',body:JSON.stringify({username:$('#new-username').value.trim(),password:$('#new-user-password').value,role:$('#new-user-role').value})}); toast(`Created ${data.username}`); $('#user-create-form').reset(); await loadSettings(); }
  catch (error) { toast(error.message,true); }
});
$('#user-list').addEventListener('click', async event => {
  const button = event.target.closest('[data-delete-user]'); if (!button) return;
  const username = button.dataset.deleteUser;
  if (!confirm(`Remove ${username} and revoke their sessions?`)) return;
  try { await api(`/users/${encodeURIComponent(username)}`,{method:'DELETE'}); toast(`Removed ${username}`); await loadSettings(); }
  catch (error) { toast(error.message,true); }
});

// Copy-based import from Crafty or another server manager.
$('#import-form').addEventListener('submit', async event => {
  event.preventDefault(); const button = $('#import-submit'), result = $('#import-result');
  const args = $('#import-args').value.split(/\r?\n/).map(s=>s.trim()).filter(Boolean);
  const body = {name:$('#import-name').value.trim(),source:$('#import-source').value.trim(),java:$('#import-java').value.trim(),args};
  if (!args.length) { result.textContent='Startup arguments are required.'; result.classList.remove('hidden'); result.classList.add('error'); return; }
  button.disabled=true; button.textContent='Copying server files…'; result.classList.add('hidden');
  try {
    const data = await api('/servers/import-crafty',{method:'POST',body:JSON.stringify(body)});
    result.textContent = `${data.message} The original folder was not changed.`; result.classList.remove('hidden','error');
    await refreshServers(); toast('Server imported');
  } catch (error) { result.textContent=error.message; result.classList.remove('hidden'); result.classList.add('error'); }
  finally { button.disabled=false; button.textContent='Copy server into BlockHarbor →'; }
});

async function renderBackups() {
  const root = $('#backup-servers');
  if (!servers.length) { root.innerHTML = '<div class="empty-state"><h3>No servers to back up</h3><p>Create or import a server first.</p></div>'; return; }
  root.innerHTML = '<div class="empty-inline">Loading backup inventory…</div>';
  const groups = await Promise.all(servers.map(async server => {
    try {
      const data = await api(`/servers/${encodeURIComponent(server.id)}/backups`);
      const backups = data.backups || [];
      return `<section class="backup-group"><div class="backup-row"><div><strong>${esc(server.name)}</strong><small>${esc(server.software || 'Minecraft server')} · ${backups.length} backup(s)</small></div><button class="button secondary" data-act="backup" data-id="${esc(server.id)}">Create backup ↗</button></div>${backups.length ? backups.map(item => `<article class="backup-file"><div><strong>${esc(item.filename)}</strong><small>${fmtBytes(item.size_bytes)} · ${item.modified ? new Date(item.modified * 1000).toLocaleString() : 'Date unavailable'}</small></div><a class="button secondary small" href="/api/servers/${encodeURIComponent(server.id)}/backups/${encodeURIComponent(item.filename)}">Download</a></article>`).join('') : '<div class="empty-inline">No backups yet. Create one before updates or experiments.</div>'}</section>`;
    } catch (error) { return `<section class="backup-group"><div class="backup-row"><strong>${esc(server.name)}</strong><span class="error-text">${esc(error.message)}</span></div></section>`; }
  }));
  root.innerHTML = groups.join('');
}

// First-run administrator creation and browser-cookie sessions.
$('#login-form').addEventListener('submit', async event => {
  event.preventDefault();
  const username = $('#auth-username').value.trim();
  const password = $('#auth-password').value;
  $('#auth-submit').disabled = true;
  try {
    const endpoint = setupMode ? '/api/auth/setup' : '/api/auth/login';
    const response = await fetch(endpoint, {method:'POST',credentials:'same-origin',headers:{'Content-Type':'application/json'},body:JSON.stringify({username,password})});
    const data = await response.json().catch(() => ({}));
    if (!response.ok) throw new Error(data.error || 'Sign-in failed.');
    csrfToken = data.csrf_token || '';
    $('#auth-password').value = '';
    const me = await api('/auth/me');
    currentUser = {username:me.username,role:me.role};
    hideLogin(); await refreshServers(); loadGameVersions().catch(() => {}); loadSettings().catch(() => {});
    if (!localStorage.getItem('blockharbor-theme')) showThemeOnboarding();
  } catch (error) { $('#login-error').textContent = error.message; }
  finally { $('#auth-submit').disabled = false; }
});
$('#logout').addEventListener('click', async () => {
  try { await api('/auth/logout',{method:'POST'}); } catch (_) {}
  csrfToken=''; currentUser=null; clearTimeout(consoleTimer); clearInterval(performanceTimer); setupMode=false;
  $('#auth-username').value=''; $('#auth-password').value=''; showLogin('You have been signed out.');
});

async function boot() {
  try {
    const statusResponse = await fetch('/api/auth/status',{credentials:'same-origin'});
    const status = await statusResponse.json();
    setupMode = Boolean(status.setup_required);
    if (setupMode) return showLogin();
    try {
      const meResponse = await fetch('/api/auth/me',{credentials:'same-origin'});
      if (!meResponse.ok) return showLogin();
      const me = await meResponse.json();
      csrfToken = me.csrf_token || '';
      currentUser = {username:me.username,role:me.role};
      hideLogin(); await refreshServers();
      if (!localStorage.getItem('blockharbor-theme')) showThemeOnboarding();
      loadSettings().catch(() => {});
      loadGameVersions().catch(() => {});
    } catch (_) { showLogin('Sign in to continue.'); }
  } catch (_) { showLogin('BlockHarbor could not be reached. Refresh the page.'); }
  setInterval(async () => {
    if ($('#login-screen').classList.contains('hidden')) {
      try { await refreshOverview(); } catch (_) {}
    }
  }, 5000);
}
boot();
