import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

const state = {
  tabs: [
    { id: 'library', type: 'library', title: 'Library' },
    { id: 'new-1', type: 'new', title: 'New tab' }
  ],
  activeId: 'new-1',
  settings: { chunkMib: 4, speedLimitMbps: 0, theme: 'dark', proxies: [] },
  downloads: [],
  queuePaused: false,
  selections: new Map(),
  filters: new Map(),
  collapsed: new Map(),
  libraryExpanded: new Set(),
  importDrafts: new Map(),
  settingsOpen: false,
  settingsDraft: null
};

const treePatchTimers = new Map();

const $ = (selector, root = document) => root.querySelector(selector);
const esc = (value = '') => String(value).replace(/[&<>'"]/g, char => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', "'": '&#39;', '"': '&quot;' })[char]);
const id = () => crypto.randomUUID();

function bytes(value) {
  const number = Number(value || 0);
  if (number < 1024) return `${number} B`;
  const unit = ['KB', 'MB', 'GB', 'TB'];
  const power = Math.min(Math.floor(Math.log(number) / Math.log(1024)) - 1, unit.length - 1);
  return `${(number / (1024 ** (power + 1))).toFixed(number / (1024 ** (power + 1)) >= 10 ? 0 : 1)} ${unit[power]}`;
}

function icon(name) {
  const paths = {
    archive: '<path d="M5 3.8h10l1 2.3v12.1H4V6.1L5 3.8Z"/><path d="M8 8h4M8 11h4M8 14h3"/>',
    library: '<path d="M4 5.5h5l1.5 1.8H20v11.2H4z"/><path d="M7 11h10M7 14h7"/>',
    plus: '<path d="M12 5v14M5 12h14"/>',
    link: '<path d="M10.2 13.8a4 4 0 0 0 5.7.1l2-2a4 4 0 0 0-5.7-5.7l-1.1 1.1"/><path d="M13.8 10.2a4 4 0 0 0-5.7-.1l-2 2a4 4 0 0 0 5.7 5.7l1.1-1.1"/>',
    folder: '<path d="M3.7 6.8h6l1.8 2H20v9.5H3.7z"/>',
    file: '<path d="M6 3.5h7l4 4v13H6z"/><path d="M13 3.8v4h4M8.7 12h5.5M8.7 15h5.5"/>',
    download: '<path d="M12 3v11M8 10.5l4 4 4-4M5 18.5h14"/>',
    search: '<circle cx="10.8" cy="10.8" r="5.7"/><path d="m15.2 15.2 4 4"/>',
    close: '<path d="m7 7 10 10M17 7 7 17"/>',
    gear: '<circle cx="12" cy="12" r="3.1"/><path d="M19 12a7.6 7.6 0 0 0-.1-1.2l2-1.5-2-3.5-2.4 1A7.6 7.6 0 0 0 14.4 5L14 2h-4l-.4 3a7.5 7.5 0 0 0-2.1 1.2l-2.4-1-2 3.5 2 1.5A7.6 7.6 0 0 0 5 12c0 .4 0 .8.1 1.2l-2 1.5 2 3.5 2.4-1A7.6 7.6 0 0 0 9.6 19l.4 3h4l.4-3a7.5 7.5 0 0 0 2.1-1.2l2.4 1 2-3.5-2-1.5c.1-.4.1-.8.1-1.2Z"/>',
    dots: '<circle cx="12" cy="5" r="1" fill="currentColor"/><circle cx="12" cy="12" r="1" fill="currentColor"/><circle cx="12" cy="19" r="1" fill="currentColor"/>',
    chevron: '<path d="m9 5 7 7-7 7"/>',
    check: '<path d="m5 12 4.2 4.2L19 6.5"/>',
    sun: '<circle cx="12" cy="12" r="3.4"/><path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4"/>',
    moon: '<path d="M20.5 14.5A8.7 8.7 0 0 1 9.5 3.5 8.7 8.7 0 1 0 20.5 14.5Z"/>',
    warning: '<path d="M10.3 4.2 2.7 18a1.3 1.3 0 0 0 1.1 2h16.4a1.3 1.3 0 0 0 1.1-2L13.7 4.2a2 2 0 0 0-3.4 0Z"/><path d="M12 9v4M12 16.5v.1"/>',
    trash: '<path d="M5 7h14"/><path d="M9.5 7V4.6h5V7"/><path d="M6.6 7l.7 12.4h9.4l.7-12.4"/><path d="M10 10.5v5.5M14 10.5v5.5"/>',
    'new-tab': '<rect x="4" y="4" width="16" height="16" rx="3.5"/><path d="M12 8.3v7.4M8.3 12h7.4"/>',
    info: '<circle cx="12" cy="12" r="9"/><path d="M12 10.5v5M12 7.8v.1"/>',
    spinner: '<path d="M20 12a8 8 0 1 1-2.3-5.7"/>',
    pause: '<rect x="6.2" y="5" width="3.6" height="14" rx="1"/><rect x="14.2" y="5" width="3.6" height="14" rx="1"/>',
    play: '<path d="M8.2 5.5v13l10.6-6.5z"/>'
  };
  return `<svg class="icon icon-${name}" viewBox="0 0 24 24" aria-hidden="true">${paths[name] || paths.file}</svg>`;
}

function activeTab() { return state.tabs.find(tab => tab.id === state.activeId) || state.tabs.find(tab => tab.type === 'new') || state.tabs[0]; }
function archiveTab(id) { return state.tabs.find(tab => tab.id === id && tab.type === 'archive'); }
function folderTree(entries) {
  const root = { folders: new Map(), files: [], totalSize: 0, fileCount: 0 };
  for (const entry of entries.filter(item => item.kind === 'file')) {
    const parts = entry.path.split('/').filter(Boolean);
    const size = Number(entry.size || 0);
    let node = root;
    node.totalSize += size;
    node.fileCount += 1;
    parts.slice(0, -1).forEach(part => {
      if (!node.folders.has(part)) node.folders.set(part, { folders: new Map(), files: [], totalSize: 0, fileCount: 0 });
      node = node.folders.get(part);
      node.totalSize += size;
      node.fileCount += 1;
    });
    node.files.push(entry);
  }
  return root;
}
function descendantPaths(node) {
  return [
    ...node.files.map(file => file.path),
    ...[...node.folders.values()].flatMap(descendantPaths)
  ];
}

const NO_PROXY_HTML = '<div class="no-proxy">Direct connection. Add HTTP(S) or SOCKS5 proxies to route queued files round-robin.</div>';
const libKey = (group, path) => JSON.stringify([group, path]);

function folderNodeAtPath(root, path = '') {
  let node = root;
  for (const part of String(path).split('/').filter(Boolean)) {
    node = node?.folders.get(part);
    if (!node) return null;
  }
  return node;
}

function sharedFetchSize(files, selected) {
  const blocks = new Map();
  files.filter(file => file.blockSize && selected.has(file.path)).forEach(file => blocks.set(file.block, Number(file.blockSize)));
  return [...blocks.values()].reduce((sum, size) => sum + size, 0);
}

function selectionSummary(files, selected) {
  const size = [...selected].reduce((sum, path) => sum + (files.find(file => file.path === path)?.size || 0), 0);
  const fetch = sharedFetchSize(files, selected);
  return `${selected.size} selected · ${bytes(size)}${fetch ? ` · fetches ${bytes(fetch)} of solid data` : ''}`;
}

function tabBar() {
  return `<nav class="tabs" aria-label="Open tabs">
    <div class="window-brand"><div class="brand-mark">A</div><span>ARKHIVE</span></div>
    <div class="tab-scroller">${state.tabs.map(tab => `<button class="tab ${tab.id === state.activeId ? 'active' : ''}" data-tab="${esc(tab.id)}">
      ${tab.type === 'library' ? icon('library') : tab.type === 'new' ? icon('plus') : icon('archive')}
      <span>${esc(tab.title)}</span>${tab.type !== 'library' ? `<i class="tab-close" data-close-tab="${esc(tab.id)}">${icon('close')}</i>` : ''}
    </button>`).join('')}</div>
    <button class="tab-add" data-action="new-tab" title="Open new tab">${icon('plus')}</button>
    <button class="header-menu" data-action="header-menu" title="ArkHive menu">${icon('dots')}</button>
  </nav>`;
}

function extractInitialName(input = '') {
  const trimmed = String(input).trim();
  if (!trimmed) return 'Remote archive';
  let url = trimmed;
  if (/^curl(\.exe)?\s+/i.test(trimmed)) {
    const match = trimmed.match(/--url(?:=|\s+)(?:"([^"]+)"|'([^']+)'|(\S+))/i)
      || trimmed.match(/https?:\/\/[^\s'"]+/i);
    if (match) url = match[1] || match[2] || match[3] || match[0];
  }
  const clean = url.split('#')[0].split('?')[0];
  const last = clean.split('/').filter(Boolean).pop() || 'Remote archive';
  try {
    return decodeURIComponent(last) || last;
  } catch {
    return last;
  }
}

function indexPhaseLabel(phase) {
  switch (phase) {
    case 'connecting': return 'Connecting to server…';
    case 'header': return 'Reading archive headers…';
    case 'indexing': return 'Indexing archive contents…';
    case 'done': return 'Index complete';
    default: return 'Indexing…';
  }
}

function archiveSubtitle(tab) {
  const info = tab.archive;
  const filesCount = info.entries.filter(entry => entry.kind === 'file').length;
  const sizePart = info.totalSize ? `${bytes(info.totalSize)} · ` : '';
  return `${info.sourceLabel} · ${sizePart}${filesCount.toLocaleString()} files${tab.indexing ? ' found' : ''}`;
}

function archiveFooterUsageHtml(tab) {
  const info = tab.archive;
  if (info.sourceType === 'local') {
    return `${icon('info')} Metadata was read through byte ranges only. Files stream directly from Rust when queued.`;
  }
  const used = Number(info.bytesUsed ?? tab.indexProgress?.bytesUsed ?? 0);
  return tab.indexing
    ? `${icon('info')} Internet used during indexing: <strong>${bytes(used)}</strong> <span class="usage-live">(live)</span>`
    : `${icon('info')} Internet used during indexing: <strong>${bytes(used)}</strong>`;
}

function archiveProgressHtml(tab) {
  if (!tab.indexing) return '';
  const prog = tab.indexProgress || { phase: 'connecting', progress: null, bytesUsed: 0, entriesFound: 0 };
  const determinate = typeof prog.progress === 'number';
  const pct = determinate ? Math.max(0, Math.min(100, Math.round(prog.progress))) : null;
  const filesCount = tab.archive.entries.filter(entry => entry.kind === 'file').length;
  return `<div class="index-progress-card" data-index-progress="${esc(tab.id)}">
    <div class="index-progress-head">
      <span class="index-progress-status">${icon('spinner')}<b data-index-phase>${esc(indexPhaseLabel(prog.phase))}</b></span>
      <span class="index-progress-meta"><span data-index-count>${filesCount.toLocaleString()} files</span><span data-index-pct>${determinate ? `${pct}%` : 'Working…'}</span></span>
    </div>
    <div class="index-progress-track${determinate ? '' : ' indeterminate'}"><i data-index-bar style="width:${determinate ? pct : 35}%"></i></div>
  </div>`;
}

function importView(tab) {
  const draft = state.importDrafts.get(tab.id) || { input: '', headers: '' };
  return `<section class="import-view view-enter" data-view="${esc(tab.id)}">
    <div class="import-hero">
      <div class="hero-orbit orbit-a"></div><div class="hero-orbit orbit-b"></div>
      <div class="hero-emblem">${icon('archive')}</div>
      <div class="eyebrow"><span></span> Range-first archive browser</div>
      <h1>Open a universe<br><em>without the wait.</em></h1>
      <p>Index remote ZIP, ZIP64, RAR5, and 7z archives from their headers. Nothing is fetched until you choose a file.</p>
    </div>
    <form class="import-card" id="import-form">
      <label for="archive-url">Archive link or cURL command</label>
      <div class="url-entry">
        <span>${icon('link')}</span><textarea id="archive-url" rows="2" required placeholder="https://example.com/collection.zip&#10;or paste a complete cURL command">${esc(draft.input)}</textarea>
        <button class="import-button" type="submit">Index archive ${icon('chevron')}</button>
      </div>
      <details class="headers-details">
        <summary>Custom request headers <span>cookies, referer, authorization</span></summary>
        <textarea id="custom-headers" spellcheck="false" placeholder="Authorization: Bearer …&#10;Referer: https://example.com/">${esc(draft.headers)}</textarea>
      </details>
      <div class="import-divider"><span>or</span></div>
      <button type="button" class="local-import" data-action="local-import">${icon('folder')} Import an archive from this device</button>
      <p class="trust-note">${icon('info')} ArkHive checks the server with a real <code>Range: bytes=0-0</code> request before indexing.</p>
    </form>
    <div class="feature-pills"><span>${icon('download')} Selective downloads</span><span>${icon('archive')} ZIP · ZIP64 · RAR5 · 7z</span><span>${icon('check')} Rust-only file streams</span></div>
  </section>`;
}

// --- Download progress inside an open archive's tree --------------------------

function archiveProgressData(archiveId) {
  const records = new Map();
  const aggregates = new Map();
  state.downloads.forEach(record => {
    if (record.archiveId !== archiveId) return;
    records.set(record.path, record);
    const parts = record.path.split('/').filter(Boolean);
    for (let i = 1; i < parts.length; i++) {
      const prefix = parts.slice(0, i).join('/');
      const agg = aggregates.get(prefix) || { done: 0, total: 0 };
      const size = Number(record.size || 0);
      agg.total += size;
      if (record.status !== 'failed' && record.status !== 'cancelled') {
        agg.done += Math.min(Number(record.downloaded || 0), size);
      }
      aggregates.set(prefix, agg);
    }
  });
  return { records, aggregates };
}

function fileProgressHtml(record) {
  if (!record) return '';
  const percent = record.size ? Math.min(100, Math.round(record.downloaded / record.size * 100)) : 0;
  if (record.status === 'complete') return `<i class="tree-done" title="Downloaded">${icon('check')}</i>`;
  if (record.status === 'failed') return `<i class="tree-failed" title="${esc(record.error || 'Failed')}">${icon('warning')}</i>`;
  if (record.status === 'cancelled') return `<i class="tree-failed" title="Cancelled">${icon('close')}</i>`;
  return `<div class="tree-progress" data-file-bar><i style="width:${percent}%"></i></div>`;
}

function folderProgressHtml(agg) {
  if (!agg || !agg.total) return '';
  const percent = Math.min(100, Math.round(agg.done / agg.total * 100));
  return `<div class="tree-progress${agg.done >= agg.total ? ' done' : ''}" data-file-bar><i style="width:${percent}%"></i></div>`;
}

// Patches the one file row and its ancestor folder rows in place: progress
// events arrive per fetched chunk, and a tree rebuild would drop scroll and
// collapse state (the regression the render-state fix once addressed).
function patchTreeProgress(record) {
  const tab = state.tabs.find(item => item.type === 'archive' && item.archive && item.archive.id === record.archiveId);
  if (!tab || state.activeId !== tab.id) return;
  const tree = document.querySelector(`[data-file-tree="${CSS.escape(tab.id)}"]`);
  if (!tree) return;
  const fileRow = tree.querySelector(`.tree-file[data-path="${CSS.escape(record.path)}"]`);
  if (fileRow) {
    const slot = fileRow.querySelector('[data-file-progress]');
    if (slot) slot.innerHTML = fileProgressHtml(record);
  }
  const { aggregates } = archiveProgressData(record.archiveId);
  const parts = record.path.split('/').filter(Boolean);
  for (let i = 1; i < parts.length; i++) {
    const prefix = parts.slice(0, i).join('/');
    const folderRow = tree.querySelector(`.folder-row[data-folder="${CSS.escape(prefix)}"]`);
    const slot = folderRow?.querySelector('[data-file-progress]');
    if (slot) slot.innerHTML = folderProgressHtml(aggregates.get(prefix));
  }
}

function patchArchiveTreeBars() {
  const tab = activeTab();
  if (tab?.type !== 'archive' || !tab.archive) return;
  const tree = document.querySelector(`[data-file-tree="${CSS.escape(tab.id)}"]`);
  if (!tree) return;
  tree.innerHTML = archiveTreeHtml(tab);
  tree.querySelectorAll('[data-partial="true"]').forEach(box => box.indeterminate = true);
  syncArchiveSelectionDom(tab.id);
}

function archiveNode(node, context, path = '', depth = 0) {
  const { selected, filter, collapsed, records, aggregates } = context;
  const needle = (filter || '').toLowerCase();
  const blocks = [];
  [...node.folders.entries()].sort(([a], [b]) => a.localeCompare(b)).forEach(([name, child]) => {
    const relative = path ? `${path}/${name}` : name;
    const childPaths = descendantPaths(child);
    const visible = !needle || childPaths.some(item => item.toLowerCase().includes(needle));
    if (!visible) return;
    const checked = childPaths.length && childPaths.every(item => selected.has(item));
    const partial = !checked && childPaths.some(item => selected.has(item));
    const isCollapsed = collapsed?.has(relative);
    blocks.push(`<li class="tree-folder${isCollapsed ? ' collapsed' : ''}" style="--depth:${depth}"><div class="tree-row folder-row" data-folder="${esc(relative)}">
      <button class="folder-toggle" type="button" data-folder-toggle="${esc(relative)}" aria-expanded="${!isCollapsed}" aria-label="${isCollapsed ? 'Expand' : 'Collapse'} ${esc(name)}">${icon('chevron')}</button>
      <input type="checkbox" data-folder-select="${esc(relative)}" ${checked ? 'checked' : ''} ${partial ? 'data-partial="true"' : ''}/>
      ${icon('folder')}<span>${esc(name)}</span><i data-file-progress>${folderProgressHtml(aggregates?.get(relative))}</i><small>${bytes(child.totalSize)}</small><em title="${child.fileCount.toLocaleString()} ${child.fileCount === 1 ? 'file' : 'files'}">${child.fileCount.toLocaleString()}</em>
    </div><ul>${archiveNode(child, context, relative, depth + 1)}</ul></li>`);
  });
  node.files.sort((a, b) => a.path.localeCompare(b.path)).forEach(file => {
    if (needle && !file.path.toLowerCase().includes(needle)) return;
    blocks.push(`<li class="tree-file" style="--depth:${depth}" data-path="${esc(file.path)}"><label class="tree-row"><input type="checkbox" data-file-select="${esc(file.path)}" ${selected.has(file.path) ? 'checked' : ''}/>${icon('file')}<span title="${esc(file.path)}">${esc(file.path.split('/').pop())}</span><i data-file-progress>${fileProgressHtml(records?.get(file.path))}</i><small>${bytes(file.size)}</small><em ${file.blockSize ? `class="solid-cost" title="In a solid block: extracting it fetches ${bytes(file.blockSize)}">${bytes(file.blockSize)} block` : `>${esc(file.method)}`}></em></label></li>`);
  });
  return blocks.join('');
}

function archiveTreeHtml(tab) {
  const selected = state.selections.get(tab.id) || new Set();
  const filter = state.filters.get(tab.id) || '';
  const collapsed = state.collapsed.get(tab.id) || new Set();
  const { records, aggregates } = archiveProgressData(tab.archive.id);
  const html = archiveNode(folderTree(tab.archive.entries), { selected, filter, collapsed, records, aggregates });
  if (html) return html;
  if (tab.indexing) return `<li class="empty-tree indexing-empty">${icon('spinner')} Scanning archive headers…</li>`;
  return '<li class="empty-tree">No matching files</li>';
}

function archiveView(tab) {
  const info = tab.archive;
  const selected = state.selections.get(tab.id) || new Set();
  const filter = state.filters.get(tab.id) || '';
  const files = info.entries.filter(entry => entry.kind === 'file');
  const total = files.reduce((sum, entry) => sum + Number(entry.size), 0);
  const footerStatus = tab.indexing ? 'Indexing…' : info.sourceType === 'local' ? 'Local archive' : info.rangeSupported ? 'Range verified' : 'Local archive';
  const chipLabel = info.version || (tab.indexing ? 'INDEXING' : 'ARCHIVE');
  return `<section class="archive-view view-enter" data-view="${esc(tab.id)}">
    <header class="archive-head">
      <div class="archive-heading"><div class="archive-icon">${icon('archive')}</div><div><div class="archive-title-line"><h1 data-archive-name="${esc(tab.id)}">${esc(info.name)}</h1><span class="format-chip" data-archive-chip="${esc(tab.id)}">${esc(chipLabel)}</span></div><p data-archive-subtitle="${esc(tab.id)}">${esc(archiveSubtitle(tab))}</p></div></div>
      <div class="archive-actions"><button class="secondary-button" data-action="clear-selection" data-archive-tab="${esc(tab.id)}" ${tab.indexing ? 'disabled' : ''}>Clear</button><button class="download-button" data-action="queue-selection" data-archive-tab="${esc(tab.id)}" ${!tab.indexing && selected.size ? '' : 'disabled'}>${icon('download')} Download <b>${selected.size || ''}</b></button></div>
    </header>
    ${info.warning ? `<aside class="archive-warning">${icon('warning')}<span>${esc(info.warning)}</span></aside>` : ''}
    ${archiveProgressHtml(tab)}
    <div class="explorer-toolbar"><div class="search-box">${icon('search')}<input data-filter="${esc(tab.id)}" value="${esc(filter)}" placeholder="Filter ${files.length.toLocaleString()} files"/></div><div class="selection-summary"><button data-action="select-all" data-archive-tab="${esc(tab.id)}" ${tab.indexing ? 'disabled' : ''}>Select all</button><span data-selection-summary="${esc(tab.id)}">${selected.size ? selectionSummary(files, selected) : `${bytes(total)} unpacked`}</span></div></div>
    <div class="explorer-shell"><div class="explorer-label"><span>ARCHIVE CONTENTS</span><span>SIZE</span></div><ul class="file-tree" data-file-tree="${esc(tab.id)}">${archiveTreeHtml(tab)}</ul></div>
    <footer class="archive-footer"><span class="internet-usage" data-index-usage="${esc(tab.id)}">${archiveFooterUsageHtml(tab)}</span><span data-footer-status="${esc(tab.id)}">${footerStatus}</span></footer>
  </section>`;
}

function libraryStatus(record) {
  return record.status === 'complete' ? 'done' : record.status === 'failed' ? 'failed' : record.status === 'cancelled' ? 'cancelled' : record.status === 'downloading' ? 'active' : 'queued';
}
function libraryMetaHtml(record) {
  const percent = record.size ? Math.min(100, Math.round(record.downloaded / record.size * 100)) : 0;
  const attempts = Number(record.attempts || 0);
  const label = record.status === 'downloading' ? `${bytes(record.downloaded)} / ${bytes(record.size)}` : record.status === 'complete' ? bytes(record.size) : record.status === 'failed' ? esc(record.error || 'Failed') : record.status === 'cancelled' ? 'Cancelled' : attempts ? `Restarting — attempt ${attempts + 1} of 3` : 'Queued';
  return `<span>${label}</span>${record.status === 'downloading' ? `<div class="mini-progress"><i style="width:${percent}%"></i></div>` : ''}`;
}
function libraryTree(node = { folders: new Map(), records: [] }, group = '', path = '') {
  if (node === undefined) return '';
  const output = [];
  [...node.folders.entries()].sort(([a], [b]) => a.localeCompare(b)).forEach(([name, child]) => {
    const relative = path ? `${path}/${name}` : name;
    const key = libKey(group, relative);
    output.push(`<li class="library-branch"><details data-lib-details="${esc(key)}"${state.libraryExpanded.has(key) ? ' open' : ''}><summary>${icon('chevron')}${icon('folder')}<span>${esc(name)}</span></summary><ul>${libraryTree(child, group, relative)}</ul></details></li>`);
  });
  node.records.forEach(record => {
    output.push(`<li class="library-file" data-record="${esc(record.id)}"><div class="library-file-line">${icon('file')}<span title="${esc(record.path)}">${esc(record.path.split('/').pop())}</span><i class="status-dot ${libraryStatus(record)}"></i></div><div class="download-meta">${libraryMetaHtml(record)}</div></li>`);
  });
  return output.join('');
}
function makeLibraryNode(records) {
  const root = { folders: new Map(), records: [] };
  records.forEach(record => {
    let node = root;
    record.path.split('/').filter(Boolean).slice(0, -1).forEach(part => { if (!node.folders.has(part)) node.folders.set(part, { folders: new Map(), records: [] }); node = node.folders.get(part); });
    node.records.push(record);
  });
  return root;
}
function libraryStats() {
  return {
    active: state.downloads.filter(record => record.status === 'downloading').length,
    queued: state.downloads.filter(record => record.status === 'queued').length,
    complete: state.downloads.filter(record => record.status === 'complete').length,
    transferred: state.downloads.reduce((sum, item) => sum + Number(item.downloaded || 0), 0)
  };
}
function libraryHeadline(stats = libraryStats()) {
  if (!state.downloads.length) return 'Selected archive files land here in a sequential queue.';
  const pace = state.queuePaused && (stats.active || stats.queued) ? `Paused · ${stats.queued} waiting · the current file finishes` : stats.active ? `${stats.active} downloading` : stats.queued ? `${stats.queued} in queue` : 'All clear';
  return `${pace} · ${stats.complete} completed`;
}
function libraryTreeHtml() {
  const grouped = new Map();
  state.downloads.forEach(record => { if (!grouped.has(record.archiveName)) grouped.set(record.archiveName, []); grouped.get(record.archiveName).push(record); });
  if (!grouped.size) return `<div class="library-empty"><div>${icon('library')}</div><h2>The library is quiet.</h2><p>Browse an archive and select exactly what you need.</p><button class="download-button" data-action="new-tab">${icon('plus')} Open archive</button></div>`;
  return `<ul class="library-tree">${[...grouped.entries()].map(([name, records]) => {
    const key = libKey(name, '');
    return `<li class="archive-root"><details data-lib-details="${esc(key)}"${state.libraryExpanded.has(key) ? ' open' : ''}><summary>${icon('chevron')}${icon('archive')}<b>${esc(name)}</b>${records[0].format ? `<span class="format-chip">${esc(records[0].format)}</span>` : ''}<small>${records.length}</small></summary><ul>${libraryTree(makeLibraryNode(records), name)}</ul></details></li>`;
  }).join('')}</ul>`;
}
function libraryView() {
  const stats = libraryStats();
  return `<section class="library-view view-enter"><header class="library-head"><div><div class="eyebrow"><span></span> Download workspace</div><h1>Your <em>Library</em></h1><p data-lib-headline>${esc(libraryHeadline(stats))}</p></div><button class="secondary-button" data-action="new-tab">${icon('plus')} New archive</button></header>
    <section class="queue-overview"><div><span>QUEUE</span><strong data-lib-stat="queue">${stats.active + stats.queued}</strong><small>active & waiting</small></div><div><span>COMPLETE</span><strong data-lib-stat="complete">${stats.complete}</strong><small>files ready</small></div><div><span>TRANSFERRED</span><strong data-lib-stat="transferred">${bytes(stats.transferred)}</strong><small>${state.settings.persistLibrary === false ? 'this session' : 'in your library'}</small></div><div class="queue-mode" data-queue-mode>${queueModeHtml(stats)}</div></section>
    <section class="library-tree-shell" data-library-shell><div class="library-tree-title"><span>EXPLORER</span><span>${state.downloads.length} items</span></div>${libraryTreeHtml()}</section>
  </section>`;
}

function proxyRowHtml(proxy) {
  return `<div class="proxy-row" data-proxy-row="${esc(proxy.id)}"><input type="checkbox" data-proxy-enabled="${esc(proxy.id)}" ${proxy.enabled ? 'checked' : ''}/><input class="proxy-url" data-proxy-url="${esc(proxy.id)}" value="${esc(proxy.url)}" placeholder="http://proxy:8080"/><button type="button" class="remove-proxy" data-remove-proxy="${esc(proxy.id)}">${icon('close')}</button></div>`;
}

function settingsPanel() {
  if (!state.settingsOpen) return '';
  const draft = state.settingsDraft || state.settings;
  const proxies = draft.proxies || [];
  return `<div class="modal-backdrop" data-settings-backdrop><section class="settings-panel" role="dialog" aria-modal="true" aria-labelledby="settings-title"><header><div><span class="eyebrow"><span></span> ArkHive preferences</span><h2 id="settings-title">Transfer controls</h2></div><button class="icon-button" type="button" data-action="close-settings">${icon('close')}</button></header><form id="settings-form"><section><label class="settings-label">Appearance</label><div class="theme-switch"><button type="button" data-theme="light" class="${draft.theme === 'light' ? 'selected' : ''}">${icon('sun')} Light</button><button type="button" data-theme="dark" class="${draft.theme === 'dark' ? 'selected' : ''}">${icon('moon')} Dark</button></div></section><section class="settings-grid"><label>Range chunk size <div class="number-input"><input name="chunkMib" type="number" min="1" max="64" value="${draft.chunkMib}"/><span>MiB</span></div><small>Each file range is requested in these parts.</small></label><label>Speed ceiling <div class="number-input"><input name="speedLimitMbps" type="number" min="0" max="10000" value="${draft.speedLimitMbps}"/><span>MB/s</span></div><small>Use 0 to leave throughput unlimited.</small></label></section><section class="proxy-section"><div class="proxy-head"><div><label class="settings-label">Smart proxy routing</label><p>Active proxies rotate per queued file.</p></div><button class="secondary-button compact" type="button" data-action="add-proxy">${icon('plus')} Add proxy</button></div><div class="proxy-list">${proxies.length ? proxies.map(proxy => proxyRowHtml(proxy)).join('') : NO_PROXY_HTML}</div></section><section class="location-section"><label class="settings-label">Downloads location</label><div class="location-row"><span class="location-path" title="${esc(draft.downloadRoot || 'Default downloads folder')}">${esc(draft.downloadRoot || 'Default downloads folder')}</span><button type="button" class="secondary-button compact" data-action="pick-download-folder">Change…</button></div><small>Every file is written inside this folder — temporary fragments included. It can point at any drive, including external storage.</small></section><section class="library-settings"><label class="settings-label">Library data</label><label class="persist-toggle"><input type="checkbox" name="persistLibrary" ${draft.persistLibrary === false ? '' : 'checked'}/> Keep my library after closing ArkHive</label><p>Saves download history, the queue and archive indexes, including their links. Custom headers are never saved. Turning this off deletes the saved copy.</p><button type="button" class="secondary-button compact" data-action="clear-library">Clear library data</button></section><footer><button type="button" class="secondary-button" data-action="close-settings">Cancel</button><button type="submit" class="download-button">Save settings</button></footer></form></section></div>`;
}

function render() {
  closeContextMenu();
  document.documentElement.dataset.theme = (state.settingsOpen && state.settingsDraft ? state.settingsDraft.theme : state.settings.theme) || 'dark';
  const tab = activeTab();
  const content = tab?.type === 'library' ? libraryView() : tab?.type === 'archive' ? archiveView(tab) : importView(tab || state.tabs[1]);
  $('#app').innerHTML = `${tabBar()}<div class="app-content">${content}</div>${settingsPanel()}`;
  document.querySelectorAll('[data-partial="true"]').forEach(box => box.indeterminate = true);
}

function renderSettingsOverlay() {
  document.querySelector('[data-settings-backdrop]')?.remove();
  if (state.settingsOpen) $('#app').insertAdjacentHTML('beforeend', settingsPanel());
}

function closeSettings() {
  state.settingsOpen = false;
  state.settingsDraft = null;
  document.documentElement.dataset.theme = state.settings.theme || 'dark';
  document.querySelector('[data-settings-backdrop]')?.remove();
}

function toast(message, tone = 'normal') {
  const element = document.createElement('div'); element.className = `toast ${tone}`; element.textContent = message;
  $('#toast-region').append(element); requestAnimationFrame(() => element.classList.add('show'));
  setTimeout(() => { element.classList.remove('show'); setTimeout(() => element.remove(), 250); }, 4200);
}

// --- Context menus ----------------------------------------------------------
// The webview's own right-click menu (Back, Reload, Print…) is never wanted:
// it is suppressed everywhere and ArkHive's menu replaces it where it helps.
// The menu layer lives outside #app so full re-renders cannot cut it down.

const contextMenu = { open: false, items: [] };
let uiStateSaveTimer = null;

function contextMenuHtml() {
  return contextMenu.items.map((item, index) => item === 'sep'
    ? '<hr class="menu-sep"/>'
    : `<button type="button" class="menu-item${item.danger ? ' danger' : ''}" data-menu-item="${index}" role="menuitem">${icon(item.icon)}<span>${esc(item.label)}</span></button>`).join('');
}

function menuLayer() {
  let layer = document.getElementById('context-menu-layer');
  if (!layer) { layer = document.createElement('div'); layer.id = 'context-menu-layer'; document.body.append(layer); }
  return layer;
}

function closeContextMenu() {
  contextMenu.open = false;
  contextMenu.items = [];
  document.getElementById('context-menu-layer')?.replaceChildren();
}

function showContextMenu(x, y, items) {
  if (!items.length) return;
  contextMenu.open = true;
  contextMenu.items = items;
  const layer = menuLayer();
  layer.innerHTML = `<div class="context-menu" role="menu" aria-label="ArkHive menu">${contextMenuHtml()}</div>`;
  const menu = layer.firstElementChild;
  const size = menu.getBoundingClientRect();
  const left = Math.max(8, Math.min(x, (window.innerWidth || 1200) - size.width - 8));
  const top = Math.max(8, Math.min(y, (window.innerHeight || 800) - size.height - 8));
  menu.style.left = `${left}px`;
  menu.style.top = `${top}px`;
}

function archiveIdFor(group) {
  return state.downloads.find(record => record.archiveName === group)?.archiveId || null;
}

function contextMenuItemsFor(target) {
  // A downloaded file row in the Library.
  const recordRow = target.closest('[data-record]');
  if (recordRow) {
    const recordId = recordRow.dataset.record;
    const record = state.downloads.find(item => item.id === recordId);
    const items = [
      { icon: 'file', label: 'Open', run: () => openLibraryFile(recordId) },
      { icon: 'folder', label: 'Show in folder', run: () => revealLibraryFile(recordId) }
    ];
    if (record && (record.status === 'queued' || record.status === 'downloading')) {
      items.push('sep', { icon: 'close', label: 'Cancel download', danger: true, run: () => cancelDownloads([recordId]) });
    } else if (record && (record.status === 'failed' || record.status === 'cancelled')) {
      items.push('sep', { icon: 'download', label: 'Retry download', run: () => retryDownloads([recordId]) });
    }
    items.push('sep', { icon: 'trash', label: 'Remove from list', danger: true, run: () => removeLibraryRecords([recordId]) });
    return items;
  }
  // A folder — or the archive root itself — in the Library tree.
  const details = target.closest('details[data-lib-details]');
  if (details) {
    let group = '', path = '';
    try { [group, path = ''] = JSON.parse(details.dataset.libDetails || '[""]'); } catch { return []; }
    if (!group) return [];
    const isRoot = !path;
    return [
      { icon: 'new-tab', label: 'Open in new tab', run: () => openArchiveInNewTab(archiveIdFor(group)) },
      { icon: 'folder', label: 'Open folder', run: () => openLibraryFolder(group, path) },
      'sep',
      isRoot
        ? { icon: 'trash', label: 'Remove from list', danger: true, run: () => removeArchiveGroup(group) }
        : { icon: 'trash', label: 'Remove from list', danger: true, run: () => removeRecordsUnder(group, path) }
    ];
  }
  // Quick actions inside an open archive's file tree.
  const tab = activeTab();
  if (tab?.type === 'archive' && tab.archive) {
    const fileRow = target.closest('.tree-file');
    const filePath = fileRow?.querySelector('[data-file-select]')?.dataset.fileSelect;
    if (filePath) return [{ icon: 'download', label: 'Download this file', run: () => queuePaths(tab.id, [filePath]) }];
    const folderRow = target.closest('.tree-folder');
    const folderPath = folderRow?.querySelector(':scope > .folder-row')?.dataset.folder;
    if (folderPath) {
      const node = folderNodeAtPath(folderTree(tab.archive.entries), folderPath);
      return [{ icon: 'download', label: 'Download folder', run: () => queuePaths(tab.id, node ? descendantPaths(node) : []) }];
    }
  }
  return [];
}

async function openLibraryFile(recordId) {
  try { await invoke('open_library_file', { request: { recordId } }); }
  catch (error) { toast(String(error), 'error'); }
}
async function revealLibraryFile(recordId) {
  try { await invoke('reveal_library_file', { request: { recordId } }); }
  catch (error) { toast(String(error), 'error'); }
}
async function openLibraryFolder(group, path) {
  try { await invoke('open_library_folder', { request: { group, path } }); }
  catch (error) { toast(String(error), 'error'); }
}
async function openDownloadsFolder() {
  try { await invoke('open_downloads_folder'); }
  catch (error) { toast(String(error), 'error'); }
}
async function removeLibraryRecords(ids) {
  if (!ids.length) return;
  try {
    state.downloads = await invoke('remove_library_records', { request: { ids } });
    patchLibraryView();
    toast(ids.length === 1 ? 'Removed from the library.' : `Removed ${ids.length} files from the library.`, 'success');
  } catch (error) { toast(String(error), 'error'); }
}
async function cancelDownloads(ids) {
  if (!ids.length) return;
  try {
    state.downloads = await invoke('cancel_downloads', { request: { ids } });
    patchLibraryView();
    toast(ids.length === 1 ? 'Download cancelled.' : `Cancelled ${ids.length} downloads.`, 'normal');
  } catch (error) { toast(String(error), 'error'); }
}
async function retryDownloads(ids) {
  if (!ids.length) return;
  try {
    state.downloads = await invoke('retry_downloads', { request: { ids } });
    patchLibraryView();
    toast(ids.length === 1 ? 'Download queued again.' : `Retrying ${ids.length} files.`, 'success');
  } catch (error) { toast(String(error), 'error'); }
}
async function togglePause() {
  try {
    state.queuePaused = await invoke(state.queuePaused ? 'resume_queue' : 'pause_queue');
    patchLibraryView();
    toast(state.queuePaused ? 'Queue paused — the current file finishes.' : 'Queue resumed.', 'normal');
  } catch (error) { toast(String(error), 'error'); }
}
function removeArchiveGroup(group) {
  removeLibraryRecords(state.downloads.filter(record => record.archiveName === group).map(record => record.id));
}
function removeRecordsUnder(group, prefix) {
  const ids = state.downloads
    .filter(record => record.archiveName === group && record.path.startsWith(`${prefix}/`))
    .map(record => record.id);
  if (ids.length) removeLibraryRecords(ids); else toast('There is nothing under this folder to remove.', 'normal');
}
async function openArchiveInNewTab(archiveId) {
  if (!archiveId) { toast('This archive was saved without its link, so it cannot be reopened.', 'error'); return; }
  try {
    const archive = await invoke('reopen_archive', { request: { archiveId } });
    const tab = { id: id(), type: 'archive', title: archive.name, archive };
    state.tabs.push(tab);
    state.activeId = tab.id;
    state.selections.set(tab.id, new Set());
    state.filters.set(tab.id, '');
    state.collapsed.set(tab.id, new Set());
    state.importDrafts.delete(tab.id);
    render();
    toast(`${archive.name} opened in a new tab.`, 'success');
  } catch (error) { toast(String(error), 'error'); }
}
async function queuePaths(tabId, paths) {
  if (!paths.length) { toast('Nothing to download here.', 'normal'); return; }
  const tab = archiveTab(tabId);
  if (!tab?.archive) return;
  try {
    const items = await invoke('queue_downloads', { request: { archiveId: tab.archive.id, paths } });
    await refreshLibrary();
    if (items.length) toast(`${items.length} ${items.length === 1 ? 'file' : 'files'} added to the sequential queue.`, 'success');
    else toast('Already in your library.', 'normal');
  } catch (error) { toast(String(error), 'error'); }
}

// Debounced: expanding or collapsing several folders writes the UI state once.
function scheduleUiStateSave() {
  if (uiStateSaveTimer) clearTimeout(uiStateSaveTimer);
  uiStateSaveTimer = setTimeout(async () => {
    uiStateSaveTimer = null;
    try { await invoke('save_ui_state', { ui: { libraryExpanded: [...state.libraryExpanded] } }); } catch { /* browser preview fallback */ }
  }, 400);
}

async function pickDownloadFolder() {
  try {
    const path = await invoke('select_download_folder');
    if (!path) return;
    state.settings = await invoke('save_settings', { settings: { ...state.settings, downloadRoot: path } });
    toast(`Downloads will now go to ${path}.`, 'success');
  } catch (error) { toast(String(error), 'error'); }
}

function openSettings() {
  state.settingsDraft = structuredClone(state.settings);
  state.settingsOpen = true;
  renderSettingsOverlay();
}

function queueModeHtml(stats = libraryStats()) {
  const paused = state.queuePaused;
  return `${icon(paused ? 'play' : 'download')}<p><b>${paused ? 'Paused' : 'Sequential mode'}</b><br>${paused ? 'the current file finishes' : 'One file at a time'}</p><button type="button" class="secondary-button compact" data-action="toggle-pause" ${stats.active + stats.queued ? '' : 'disabled'}>${icon(paused ? 'play' : 'pause')}<span>${paused ? 'Resume' : 'Pause'}</span></button>`;
}

function patchLibraryStats() {
  const stats = libraryStats();
  const headline = document.querySelector('[data-lib-headline]');
  if (headline) headline.textContent = libraryHeadline(stats);
  const queue = document.querySelector('[data-lib-stat="queue"]');
  if (queue) queue.textContent = stats.active + stats.queued;
  const complete = document.querySelector('[data-lib-stat="complete"]');
  if (complete) complete.textContent = stats.complete;
  const transferred = document.querySelector('[data-lib-stat="transferred"]');
  if (transferred) transferred.textContent = bytes(stats.transferred);
  const queueMode = document.querySelector('[data-queue-mode]');
  if (queueMode) queueMode.innerHTML = queueModeHtml(stats);
}
function patchLibraryRecord(record) {
  const row = document.querySelector(`[data-record="${CSS.escape(record.id)}"]`);
  if (!row) return false;
  const dot = row.querySelector('.status-dot');
  if (dot) dot.className = `status-dot ${libraryStatus(record)}`;
  const meta = row.querySelector('.download-meta');
  if (meta) meta.innerHTML = libraryMetaHtml(record);
  patchLibraryStats();
  return true;
}
function patchLibraryView() {
  patchLibraryStats();
  const shell = document.querySelector('[data-library-shell]');
  if (shell) shell.innerHTML = libraryTreeHtml();
}
async function refreshLibrary() {
  state.downloads = await invoke('get_library');
  patchLibraryView();
  patchArchiveTreeBars();
}
function newTab() { const tab = { id: id(), type: 'new', title: 'New tab' }; state.tabs.push(tab); state.activeId = tab.id; render(); }
function closeTab(tabId) {
  if (tabId === 'library') return;
  const timer = treePatchTimers.get(tabId);
  if (timer) { clearTimeout(timer); treePatchTimers.delete(tabId); }
  const index = state.tabs.findIndex(tab => tab.id === tabId);
  state.tabs.splice(index, 1);
  state.selections.delete(tabId);
  state.filters.delete(tabId);
  state.collapsed.delete(tabId);
  state.importDrafts.delete(tabId);
  state.activeId = state.tabs[Math.max(0, index - 1)]?.id || 'library';
  render();
}

function clearTreeTimer(tabId) {
  const timer = treePatchTimers.get(tabId);
  if (timer) {
    clearTimeout(timer);
    treePatchTimers.delete(tabId);
  }
}

function patchArchiveProgressDom(tab, flushTree = false) {
  const tabSpan = document.querySelector(`.tab[data-tab="${CSS.escape(tab.id)}"] > span`);
  if (tabSpan) tabSpan.textContent = tab.title;
  if (state.activeId !== tab.id) return;

  const titleEl = document.querySelector(`[data-archive-name="${CSS.escape(tab.id)}"]`);
  if (titleEl) titleEl.textContent = tab.archive.name;
  const chipEl = document.querySelector(`[data-archive-chip="${CSS.escape(tab.id)}"]`);
  if (chipEl) chipEl.textContent = tab.archive.version || (tab.indexing ? 'INDEXING' : 'ARCHIVE');
  const subtitleEl = document.querySelector(`[data-archive-subtitle="${CSS.escape(tab.id)}"]`);
  if (subtitleEl) subtitleEl.textContent = archiveSubtitle(tab);
  const usageEl = document.querySelector(`[data-index-usage="${CSS.escape(tab.id)}"]`);
  if (usageEl) usageEl.innerHTML = archiveFooterUsageHtml(tab);
  const filterInput = document.querySelector(`[data-filter="${CSS.escape(tab.id)}"]`);
  const filesCount = tab.archive.entries.filter(entry => entry.kind === 'file').length;
  if (filterInput) filterInput.placeholder = `Filter ${filesCount.toLocaleString()} files`;

  const card = document.querySelector(`[data-index-progress="${CSS.escape(tab.id)}"]`);
  if (card && tab.indexProgress) {
    const prog = tab.indexProgress;
    const determinate = typeof prog.progress === 'number';
    const pct = determinate ? Math.max(0, Math.min(100, Math.round(prog.progress))) : null;
    const phaseEl = card.querySelector('[data-index-phase]');
    if (phaseEl) phaseEl.textContent = indexPhaseLabel(prog.phase);
    const countEl = card.querySelector('[data-index-count]');
    if (countEl) countEl.textContent = `${filesCount.toLocaleString()} files`;
    const pctEl = card.querySelector('[data-index-pct]');
    if (pctEl) pctEl.textContent = determinate ? `${pct}%` : 'Working…';
    const track = card.querySelector('.index-progress-track');
    const bar = card.querySelector('[data-index-bar]');
    if (track) track.classList.toggle('indeterminate', !determinate);
    if (bar) bar.style.width = `${determinate ? pct : 35}%`;
  }

  const updateTree = () => {
    treePatchTimers.delete(tab.id);
    if (state.activeId !== tab.id) return;
    const tree = document.querySelector(`[data-file-tree="${CSS.escape(tab.id)}"]`);
    if (!tree) return;
    tree.innerHTML = archiveTreeHtml(tab);
    syncArchiveSelectionDom(tab.id);
  };

  if (flushTree) {
    clearTreeTimer(tab.id);
    updateTree();
  } else if (!treePatchTimers.has(tab.id)) {
    treePatchTimers.set(tab.id, setTimeout(updateTree, 150));
  }
}

// Recomputes checked/indeterminate straight from state and walks the tree once,
// so selection changes update checkboxes, the download button and the summary
// without rebuilding the DOM (which would drop focus, scroll and collapse state).
function syncSelectionChecks(node, path, selected, folderBoxes, fileBoxes) {
  let picked = 0, total = 0;
  for (const file of node.files) {
    total += 1;
    const isPicked = selected.has(file.path);
    if (isPicked) picked += 1;
    const box = fileBoxes.get(file.path);
    if (box) box.checked = isPicked;
  }
  for (const [name, child] of node.folders) {
    const childPath = path ? `${path}/${name}` : name;
    const counted = syncSelectionChecks(child, childPath, selected, folderBoxes, fileBoxes);
    picked += counted.picked;
    total += counted.total;
    const box = folderBoxes.get(childPath);
    if (box) {
      const checked = counted.total > 0 && counted.picked === counted.total;
      const partial = !checked && counted.picked > 0;
      box.checked = checked;
      box.indeterminate = partial;
      if (partial) box.setAttribute('data-partial', 'true'); else box.removeAttribute('data-partial');
    }
  }
  return { picked, total };
}

function syncArchiveSelectionDom(tabId) {
  const tab = archiveTab(tabId);
  if (!tab?.archive) return;
  const selected = state.selections.get(tabId) || new Set();
  const tree = document.querySelector(`[data-file-tree="${CSS.escape(tabId)}"]`);
  if (tree) {
    const folderBoxes = new Map();
    tree.querySelectorAll('[data-folder-select]').forEach(box => folderBoxes.set(box.dataset.folderSelect, box));
    const fileBoxes = new Map();
    tree.querySelectorAll('[data-file-select]').forEach(box => fileBoxes.set(box.dataset.fileSelect, box));
    syncSelectionChecks(folderTree(tab.archive.entries), '', selected, folderBoxes, fileBoxes);
  }
  const button = document.querySelector(`[data-action="queue-selection"][data-archive-tab="${CSS.escape(tabId)}"]`);
  if (button) {
    const count = button.querySelector('b');
    if (count) count.textContent = selected.size ? String(selected.size) : '';
    button.disabled = tab.indexing || !selected.size;
  }
  const summary = document.querySelector(`[data-selection-summary="${CSS.escape(tabId)}"]`);
  if (summary) {
    const files = tab.archive.entries.filter(entry => entry.kind === 'file');
    const total = files.reduce((sum, entry) => sum + Number(entry.size), 0);
    summary.textContent = selected.size ? selectionSummary(files, selected) : `${bytes(total)} unpacked`;
  }
}

function handleIndexProgress(payload) {
  const tab = state.tabs.find(item => item.indexRequestId && item.indexRequestId === payload.requestId);
  if (!tab || !tab.archive) return;

  const prev = tab.indexProgress || { phase: 'connecting', progress: null, bytesUsed: 0, entriesFound: 0 };
  tab.indexProgress = {
    phase: payload.phase || prev.phase,
    bytesUsed: Number(payload.bytesUsed ?? prev.bytesUsed),
    progress: typeof payload.progress === 'number' ? payload.progress : prev.progress,
    entriesFound: Number(payload.entriesFound ?? prev.entriesFound)
  };
  tab.archive.bytesUsed = tab.indexProgress.bytesUsed;
  if (payload.totalSize) tab.archive.totalSize = payload.totalSize;
  if (payload.format) tab.archive.format = payload.format;
  if (payload.version) tab.archive.version = payload.version;
  if (payload.name) {
    tab.archive.name = payload.name;
    tab.title = payload.name;
  }
  const hasNewEntries = Array.isArray(payload.newEntries) && payload.newEntries.length > 0;
  if (hasNewEntries) {
    tab.archive.entries.push(...payload.newEntries);
  }
  patchArchiveProgressDom(tab, payload.phase === 'done');
}

async function importRemote() {
  const tab = activeTab();
  if (!tab || tab.indexing) return;
  const input = $('#archive-url')?.value || '';
  const headers = $('#custom-headers')?.value || '';
  if (!input.trim()) return;

  const requestId = id();
  const initialName = extractInitialName(input);
  state.importDrafts.set(tab.id, { input, headers });
  tab.type = 'archive';
  tab.indexing = true;
  tab.indexRequestId = requestId;
  tab.title = initialName;
  tab.archive = {
    id: null,
    name: initialName,
    sourceLabel: initialName,
    sourceType: 'remote',
    format: '',
    version: 'INDEXING',
    totalSize: 0,
    rangeSupported: false,
    entries: [],
    warning: null,
    bytesUsed: 0
  };
  tab.indexProgress = {
    phase: 'connecting',
    bytesUsed: 0,
    progress: null,
    entriesFound: 0
  };
  state.selections.set(tab.id, new Set());
  state.filters.set(tab.id, '');
  state.collapsed.set(tab.id, new Set());
  render();

  try {
    const archive = await invoke('import_archive', { request: { input, headers, requestId } });
    clearTreeTimer(tab.id);
    if (state.tabs.includes(tab) && tab.indexRequestId === requestId) {
      tab.indexing = false;
      tab.archive = archive;
      tab.title = archive.name;
      delete tab.indexProgress;
      delete tab.indexRequestId;
      state.importDrafts.delete(tab.id);
      if (state.activeId === tab.id) {
        render();
      } else {
        patchArchiveProgressDom(tab);
      }
      const fileCount = archive.entries.filter(entry => entry.kind === 'file').length;
      toast(`${fileCount.toLocaleString()} files indexed — ${bytes(archive.bytesUsed)} used.`, 'success');
    }
  } catch (error) {
    clearTreeTimer(tab.id);
    if (state.tabs.includes(tab) && tab.indexRequestId === requestId) {
      tab.type = 'new';
      tab.title = 'New tab';
      tab.indexing = false;
      delete tab.archive;
      delete tab.indexProgress;
      delete tab.indexRequestId;
      render();
      toast(String(error), 'error');
    }
  }
}

async function importLocal() {
  const tab = activeTab();
  if (!tab || tab.indexing) return;
  try {
    const path = await invoke('select_local_archive'); if (!path) return;
    tab.indexing = true;
    try {
      const archive = await invoke('import_local_archive', { path });
      if (state.tabs.includes(tab)) {
        tab.type = 'archive'; tab.title = archive.name; tab.archive = archive; tab.indexing = false;
        state.selections.set(tab.id, new Set()); state.filters.set(tab.id, ''); state.collapsed.set(tab.id, new Set()); state.importDrafts.delete(tab.id);
      }
      render();
      toast(`Local archive indexed: ${archive.name}`, 'success');
    } catch (error) {
      tab.indexing = false;
      render();
      toast(String(error), 'error');
    }
  } catch (error) { toast(String(error), 'error'); }
}
async function queueSelection(tabId) {
  await queuePaths(tabId, [...(state.selections.get(tabId) || [])]);
}
async function clearLibrary() {
  try { state.downloads = await invoke('clear_library'); patchLibraryView(); toast('Library data cleared.', 'success'); } catch (error) { toast(String(error), 'error'); }
}
async function saveSettings(form) {
  const base = state.settingsDraft || state.settings;
  const next = { ...base, chunkMib: Number(new FormData(form).get('chunkMib')), speedLimitMbps: Number(new FormData(form).get('speedLimitMbps')) };
  try { state.settings = await invoke('save_settings', { settings: next }); closeSettings(); toast('Transfer settings saved.', 'success'); } catch (error) { toast(String(error), 'error'); }
}

document.addEventListener('submit', event => {
  if (event.target.id === 'import-form') { event.preventDefault(); importRemote(); }
  if (event.target.id === 'settings-form') { event.preventDefault(); saveSettings(event.target); }
});
document.addEventListener('input', event => {
  if (event.target.id === 'archive-url' || event.target.id === 'custom-headers') {
    const tab = activeTab();
    if (tab?.type === 'new') {
      const draft = state.importDrafts.get(tab.id) || { input: '', headers: '' };
      draft[event.target.id === 'archive-url' ? 'input' : 'headers'] = event.target.value;
      state.importDrafts.set(tab.id, draft);
    }
  }
  if (event.target.matches('#settings-form [name="chunkMib"]') && state.settingsDraft) state.settingsDraft.chunkMib = Number(event.target.value);
  if (event.target.matches('#settings-form [name="speedLimitMbps"]') && state.settingsDraft) state.settingsDraft.speedLimitMbps = Number(event.target.value);
  if (event.target.matches('[data-filter]')) {
    const tabId = event.target.dataset.filter;
    state.filters.set(tabId, event.target.value);
    const tab = archiveTab(tabId);
    const tree = tab ? document.querySelector(`[data-file-tree="${CSS.escape(tabId)}"]`) : null;
    if (tree) {
      tree.innerHTML = archiveTreeHtml(tab);
      tree.querySelectorAll('[data-partial="true"]').forEach(box => box.indeterminate = true);
    }
  }
  if (event.target.matches('[data-proxy-url]') && state.settingsDraft) {
    const proxy = state.settingsDraft.proxies.find(item => item.id === event.target.dataset.proxyUrl);
    if (proxy) proxy.url = event.target.value;
  }
});
document.addEventListener('change', event => {
  if (event.target.matches('[name="persistLibrary"]') && state.settingsDraft) state.settingsDraft.persistLibrary = event.target.checked;
  if (event.target.matches('[data-file-select]')) { const tab = activeTab(); if (!tab?.archive) return; const set = state.selections.get(tab.id) || new Set(); event.target.checked ? set.add(event.target.dataset.fileSelect) : set.delete(event.target.dataset.fileSelect); state.selections.set(tab.id, set); syncArchiveSelectionDom(tab.id); }
  if (event.target.matches('[data-folder-select]')) { const tab = activeTab(); if (!tab?.archive) return; const node = folderNodeAtPath(folderTree(tab.archive.entries), event.target.dataset.folderSelect); const set = state.selections.get(tab.id) || new Set(); (node ? descendantPaths(node) : []).forEach(path => event.target.checked ? set.add(path) : set.delete(path)); state.selections.set(tab.id, set); syncArchiveSelectionDom(tab.id); }
  if (event.target.matches('[data-proxy-enabled]') && state.settingsDraft) {
    const proxy = state.settingsDraft.proxies.find(item => item.id === event.target.dataset.proxyEnabled);
    if (proxy) proxy.enabled = event.target.checked;
  }
});
// `toggle` does not bubble, so capture it at the document level. Library folders
// start collapsed; the ones the user expands are remembered here instead of in
// the DOM (which re-renders used to wipe) and persist across app restarts.
document.addEventListener('toggle', event => {
  const details = event.target;
  if (!(details instanceof HTMLDetailsElement) || !details.dataset.libDetails) return;
  const key = details.dataset.libDetails;
  if (details.open) state.libraryExpanded.add(key); else state.libraryExpanded.delete(key);
  scheduleUiStateSave();
}, true);
document.addEventListener('click', event => {
  if (!(event.target instanceof Element)) return;
  const menuItem = event.target.closest('[data-menu-item]');
  if (menuItem) {
    const item = contextMenu.items[Number(menuItem.dataset.menuItem)];
    closeContextMenu();
    if (typeof item?.run === 'function') item.run();
    return;
  }
  if (contextMenu.open) { closeContextMenu(); return; }
  if (event.target.matches('[data-settings-backdrop]')) { closeSettings(); return; }
  if (event.target.closest('[data-folder-select]')) return;
  const target = event.target.closest('[data-action], [data-tab], [data-close-tab], [data-folder-toggle], [data-folder], [data-theme], [data-remove-proxy]'); if (!target) return;
  if (target.closest('button, a')) event.preventDefault();
  if (target.dataset.tab) { state.activeId = target.dataset.tab; render(); return; }
  if (target.dataset.closeTab) { closeTab(target.dataset.closeTab); return; }
  const folder = target.dataset.folderToggle || target.dataset.folder;
  if (folder) {
    const tab = activeTab();
    if (tab?.type === 'archive') {
      const collapsed = state.collapsed.get(tab.id) || new Set();
      const row = target.closest('.tree-folder');
      const isCollapsed = row?.classList.toggle('collapsed');
      const toggleBtn = row?.querySelector(':scope > .folder-row > .folder-toggle');
      if (toggleBtn) {
        toggleBtn.setAttribute('aria-expanded', String(!isCollapsed));
        const name = folder.split('/').pop() || folder;
        toggleBtn.setAttribute('aria-label', `${isCollapsed ? 'Expand' : 'Collapse'} ${name}`);
      }
      if (isCollapsed) collapsed.add(folder); else collapsed.delete(folder);
      state.collapsed.set(tab.id, collapsed);
    }
    return;
  }
  if (target.dataset.theme && state.settingsDraft) {
    state.settingsDraft.theme = target.dataset.theme;
    document.documentElement.dataset.theme = state.settingsDraft.theme;
    document.querySelectorAll('[data-theme]').forEach(button => button.classList.toggle('selected', button.dataset.theme === state.settingsDraft.theme));
    return;
  }
  if (target.dataset.removeProxy && state.settingsDraft) {
    const removedId = target.dataset.removeProxy;
    state.settingsDraft.proxies = state.settingsDraft.proxies.filter(item => item.id !== removedId);
    const row = document.querySelector(`[data-proxy-row="${CSS.escape(removedId)}"]`);
    if (row) {
      row.remove();
      const list = document.querySelector('[data-settings-backdrop] .proxy-list');
      if (list && !state.settingsDraft.proxies.length) list.innerHTML = NO_PROXY_HTML;
    } else {
      renderSettingsOverlay();
    }
    return;
  }
  switch (target.dataset.action) {
    case 'new-tab': newTab(); break;
    case 'header-menu': {
      const button = document.querySelector('.header-menu');
      const rect = button?.getBoundingClientRect();
      const anchorRight = rect?.right ?? (window.innerWidth || 1200);
      showContextMenu(Math.max(8, anchorRight - 224), (rect?.bottom || 60) + 6, [
        { icon: 'folder', label: 'Downloads location…', run: pickDownloadFolder },
        { icon: 'archive', label: 'Open downloads folder', run: openDownloadsFolder },
        'sep',
        { icon: 'gear', label: 'Settings', run: openSettings }
      ]);
      break;
    }
    case 'pick-download-folder': {
      if (!state.settingsDraft) break;
      invoke('select_download_folder')
        .then(path => { if (path) { state.settingsDraft.downloadRoot = path; renderSettingsOverlay(); } })
        .catch(error => toast(String(error), 'error'));
      break;
    }
    case 'settings': openSettings(); break;
    case 'close-settings': closeSettings(); break;
    case 'clear-library': clearLibrary(); break;
    case 'toggle-pause': togglePause(); break;
    case 'local-import': importLocal(); break;
    case 'select-all': { const tab = archiveTab(target.dataset.archiveTab); if (!tab?.archive) break; state.selections.set(tab.id, new Set(tab.archive.entries.filter(entry => entry.kind === 'file').map(entry => entry.path))); syncArchiveSelectionDom(tab.id); break; }
    case 'clear-selection': state.selections.set(target.dataset.archiveTab, new Set()); syncArchiveSelectionDom(target.dataset.archiveTab); break;
    case 'queue-selection': queueSelection(target.dataset.archiveTab); break;
    case 'add-proxy':
      if (state.settingsDraft) {
        const proxy = { id: id(), url: '', enabled: true };
        state.settingsDraft.proxies.push(proxy);
        const list = document.querySelector('[data-settings-backdrop] .proxy-list');
        if (list) {
          list.querySelector('.no-proxy')?.remove();
          list.insertAdjacentHTML('beforeend', proxyRowHtml(proxy));
          list.querySelector(`[data-proxy-row="${CSS.escape(proxy.id)}"] .proxy-url`)?.focus();
        } else {
          renderSettingsOverlay();
        }
      }
      break;
  }
});

// The webview's browser menu is replaced by ArkHive's own context menus:
// one place for every "depending on where clicked and when and how" action.
document.addEventListener('contextmenu', event => {
  if (!(event.target instanceof Element)) return;
  event.preventDefault();
  showContextMenu(event.clientX || 0, event.clientY || 0, contextMenuItemsFor(event.target));
});
document.addEventListener('keydown', event => {
  if (event.key === 'Escape') closeContextMenu();
});

async function boot() {
  try { state.settings = await invoke('get_settings'); } catch { /* browser preview fallback */ }
  try { state.queuePaused = Boolean((await invoke('get_queue_state')).paused); } catch { /* browser preview fallback */ }
  try { const ui = await invoke('get_ui_state'); state.libraryExpanded = new Set(ui?.libraryExpanded || []); } catch { /* browser preview fallback */ }
  try { await refreshLibrary(); } catch { /* browser preview fallback */ }
  try { await listen('download-progress', event => {
    const item = event.payload;
    const index = state.downloads.findIndex(record => record.id === item.id);
    if (index >= 0) state.downloads[index] = item; else state.downloads.push(item);
    // Progress fires per fetched chunk, so only patch the affected row and the
    // counters — a full render here reset folders and replayed animations.
    if (!patchLibraryRecord(item)) patchLibraryView();
    patchTreeProgress(item);
  }); } catch { /* browser preview fallback */ }
  try { await listen('index-progress', event => handleIndexProgress(event.payload)); } catch { /* browser preview fallback */ }
  render();
}
boot();
