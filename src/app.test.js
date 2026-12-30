// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const { invoke, listen } = vi.hoisted(() => ({ invoke: vi.fn(), listen: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen }));

const archive = {
  id: 'a1', name: 'pack.zip', version: 'ZIP', format: 'ZIP', sourceLabel: 'pack.zip', sourceType: 'remote',
  totalSize: 100, rangeSupported: true, bytesUsed: 10, warning: null,
  entries: [
    { path: 'docs/readme.txt', kind: 'file', size: 1, method: 'Stored' },
    { path: 'video.mp4', kind: 'file', size: 2, method: 'Stored' }
  ]
};

const $ = selector => document.querySelector(selector);
const text = selector => [...document.querySelectorAll(selector)].map(node => node.textContent.trim());
const click = selector => $(selector).click();
const settle = () => new Promise(resolve => setTimeout(resolve, 0));
// The three-dot button opens a menu now; Settings is one item in it.
const openSettingsPanel = () => {
  click('[data-action="header-menu"]');
  [...document.querySelectorAll('.context-menu .menu-item')].find(item => item.textContent.includes('Settings')).click();
};
const rightClick = selector => $(selector).dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true }));
function type(selector, value) {
  const input = $(selector);
  input.value = value;
  input.dispatchEvent(new Event('input', { bubbles: true }));
}

let replies;
let listeners;

// Each test loads a fresh app, so the previous one's handlers must be removed.
async function boot() {
  await import('./app.js');
  await vi.waitFor(() => expect($('.import-view')).not.toBeNull());
}

async function openArchive() {
  type('#archive-url', 'https://example.com/pack.zip');
  click('.import-button');
  await vi.waitFor(() => expect($('.tree-file')).not.toBeNull());
}

beforeEach(() => {
  vi.resetModules();
  listeners = [];
  const add = document.addEventListener.bind(document);
  vi.spyOn(document, 'addEventListener').mockImplementation((...args) => { listeners.push(args); add(...args); });
  vi.stubGlobal('CSS', { escape: value => String(value) });
  document.body.innerHTML = '<main id="app"></main><div id="toast-region"></div>';
  replies = {
    get_settings: () => ({ chunkMib: 4, speedLimitMbps: 0, theme: 'dark', proxies: [] }),
    get_ui_state: () => ({ libraryExpanded: [] }),
    get_library: () => [],
    import_archive: () => structuredClone(archive)
  };
  invoke.mockReset();
  invoke.mockImplementation(async (command, args) => replies[command](args));
  listen.mockReset();
  listen.mockResolvedValue(() => {});
});

afterEach(() => {
  listeners.forEach(args => document.removeEventListener(...args));
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe('library', () => {
  it('lists downloaded files, including nested ones', async () => {
    replies.get_library = () => [
      { id: 'r1', archiveName: 'pack.zip', path: 'docs/readme.txt', size: 10, downloaded: 10, status: 'complete' },
      { id: 'r2', archiveName: 'pack.zip', path: 'video.mp4', size: 10, downloaded: 0, status: 'failed', error: '<b>boom</b>' }
    ];
    await boot();
    click('[data-tab="library"]');
    expect(text('.library-file-line span')).toEqual(['readme.txt', 'video.mp4']);
    expect($('.library-tree').innerHTML).toContain('&lt;b&gt;boom&lt;/b&gt;');
  });
});

describe('archive view', () => {
  it('keeps the filter input while typing and matches without case', async () => {
    await boot();
    await openArchive();
    const input = $('[data-filter]');
    type('[data-filter]', 'READ');
    expect($('[data-filter]')).toBe(input);
    expect(input.value).toBe('READ');
    expect(text('.tree-file span')).toEqual(['readme.txt']);
  });

  it('keeps a folder collapsed after the page is redrawn', async () => {
    await boot();
    await openArchive();
    click('[data-folder-toggle="docs"]');
    click('[data-action="select-all"]');
    expect($('.tree-folder').classList.contains('collapsed')).toBe(true);
    expect($('.download-button b').textContent).toBe('2');
  });

  it('shows the result in the tab that started indexing', async () => {
    let finish;
    replies.import_archive = () => new Promise(resolve => { finish = resolve; });
    await boot();
    type('#archive-url', 'https://example.com/pack.zip');
    click('.import-button');
    click('[data-tab="library"]');
    finish(structuredClone(archive));
    await settle();
    expect(text('.tab > span')).toEqual(['Library', 'pack.zip']);
    expect($('.library-view')).not.toBeNull();
  });

  it('labels a local archive as local', async () => {
    replies.select_local_archive = () => '/tmp/pack.zip';
    replies.import_local_archive = () => ({ ...structuredClone(archive), sourceType: 'local' });
    await boot();
    click('[data-action="local-import"]');
    await vi.waitFor(() => expect($('[data-footer-status]')?.textContent).toBe('Local archive'));
  });
});

describe('settings', () => {
  it('discards edits on Cancel', async () => {
    await boot();
    openSettingsPanel();
    click('.theme-switch [data-theme="light"]');
    type('[name="chunkMib"]', '32');
    click('footer [data-action="close-settings"]');
    expect(document.documentElement.dataset.theme).toBe('dark');
    openSettingsPanel();
    expect($('[name="chunkMib"]').value).toBe('4');
  });
});

describe('7z', () => {
  const solid = {
    ...archive, format: '7z', version: '7Z',
    entries: [
      { path: 'a.txt', kind: 'file', size: 1, method: 'LZMA2', block: 0, blockSize: 2048 },
      { path: 'b.txt', kind: 'file', size: 1, method: 'LZMA2', block: 0, blockSize: 2048 },
      { path: 'c.txt', kind: 'file', size: 1, method: 'LZMA2', block: 1, blockSize: 2048 }
    ]
  };

  it('shows the fetch cost of solid entries and counts a shared block once', async () => {
    replies.import_archive = () => structuredClone(solid);
    await boot();
    await openArchive();
    expect($('.solid-cost').textContent).toBe('2.0 KB block');
    for (const path of ['a.txt', 'b.txt']) click(`[data-file-select="${path}"]`);
    expect($('.selection-summary > span').textContent).toContain('fetches 2.0 KB of solid data');
    click('[data-file-select="c.txt"]');
    expect($('.selection-summary > span').textContent).toContain('fetches 4.0 KB of solid data');
  });
});

describe('library persistence', () => {
  it('shows the format badge and clears stored data', async () => {
    replies.get_library = () => [{ id: 'r1', archiveName: 'pack.7z', format: '7z', path: 'a.txt', size: 1, downloaded: 1, status: 'complete' }];
    replies.clear_library = () => [];
    await boot();
    click('[data-tab="library"]');
    expect($('.archive-root .format-chip').textContent).toBe('7z');
    openSettingsPanel();
    click('[data-action="clear-library"]');
    await vi.waitFor(() => expect($('.library-empty')).not.toBeNull());
  });

  it('saves the persistence toggle', async () => {
    let saved;
    replies.save_settings = ({ settings }) => { saved = settings; return settings; };
    await boot();
    openSettingsPanel();
    $('[name="persistLibrary"]').click();
    click('#settings-form [type="submit"]');
    await vi.waitFor(() => expect(saved?.persistLibrary).toBe(false));
  });
});

describe('library keeps its shape while progress streams in', () => {
  const record = { id: 'r1', archiveName: 'pack.zip', path: 'docs/readme.txt', size: 10, downloaded: 0, status: 'downloading' };

  function toggle(details) {
    // jsdom does not implement the toggle event; the browser fires it on every open change.
    details.open = !details.open;
    details.dispatchEvent(new Event('toggle'));
  }

  it('patches the one record row instead of re-rendering, keeping folders expanded', async () => {
    replies.get_library = () => [structuredClone(record)];
    const handlers = {};
    listen.mockImplementation(async (name, handler) => { handlers[name] = handler; return () => {}; });
    await boot();
    click('[data-tab="library"]');
    const details = $('.library-branch details');
    toggle(details);
    const row = $('[data-record="r1"]');
    handlers['download-progress']({ payload: { ...record, downloaded: 5 } });
    await settle();
    expect($('[data-record="r1"]')).toBe(row);
    expect($('.library-branch details')).toBe(details);
    expect(details.open).toBe(true);
    expect($('.download-meta').textContent).toContain('5 B / 10 B');
    expect($('[data-lib-stat="transferred"]').textContent).toBe('5 B');
    expect($('[data-lib-headline]').textContent).toContain('1 downloading');
  });

  it('starts collapsed and remembers expanded folders and groups across tab switches', async () => {
    replies.get_library = () => [
      { id: 'r1', ...record, downloaded: 10, status: 'complete' },
      { id: 'r2', archiveName: 'pack.zip', path: 'docs/guide.txt', size: 10, downloaded: 10, status: 'complete' }
    ];
    await boot();
    click('[data-tab="library"]');
    expect($('.archive-root > details').open).toBe(false);
    expect($('.library-branch details').open).toBe(false);
    const group = $('.archive-root > details');
    const branch = $('.library-branch details');
    toggle(group);
    toggle(branch);
    click('.tab-add');
    click('[data-tab="library"]');
    expect($('.archive-root > details').open).toBe(true);
    expect($('.library-branch details').open).toBe(true);
    toggle($('.archive-root > details'));
    click('.tab-add');
    click('[data-tab="library"]');
    expect($('.archive-root > details').open).toBe(false);
    expect($('.library-branch details').open).toBe(true);
  });
});

describe('settings proxy rows update in place', () => {
  it('adds and removes rows without rebuilding the panel and keeps typed values', async () => {
    let saved;
    replies.save_settings = ({ settings }) => { saved = settings; return settings; };
    await boot();
    openSettingsPanel();
    const backdrop = $('[data-settings-backdrop]');
    click('[data-action="add-proxy"]');
    expect(document.querySelectorAll('.proxy-row').length).toBe(1);
    expect(document.activeElement).toBe($('.proxy-url'));
    type('[data-proxy-url]', 'http://proxy:8080');
    click('[data-action="add-proxy"]');
    expect(document.querySelectorAll('.proxy-row').length).toBe(2);
    expect($('[data-settings-backdrop]')).toBe(backdrop);
    const rows = document.querySelectorAll('.proxy-row');
    rows[1].querySelector('[data-remove-proxy]').click();
    expect(document.querySelectorAll('.proxy-row').length).toBe(1);
    expect($('.proxy-url').value).toBe('http://proxy:8080');
    expect($('[data-settings-backdrop]')).toBe(backdrop);
    $('.proxy-row [data-remove-proxy]').click();
    expect($('.no-proxy')).not.toBeNull();
    click('#settings-form [type="submit"]');
    await vi.waitFor(() => expect(saved?.proxies).toEqual([]));
  });
});

describe('archive selection updates without a rebuild', () => {
  it('syncs checkboxes, button count and summary in place', async () => {
    await boot();
    await openArchive();
    const tree = $('[data-file-tree]');
    click('[data-file-select="video.mp4"]');
    expect($('[data-file-tree]')).toBe(tree);
    expect($('.download-button b').textContent).toBe('1');
    expect($('[data-selection-summary]').textContent).toContain('1 selected');
    click('[data-folder-select="docs"]');
    expect($('[data-file-tree]')).toBe(tree);
    expect($('.download-button b').textContent).toBe('2');
    expect($('[data-folder-select="docs"]').indeterminate).toBe(false);
    click('[data-folder-select="docs"]');
    expect($('.download-button b').textContent).toBe('1');
    expect($('[data-selection-summary]').textContent).toContain('1 selected');
    click('[data-action="select-all"]');
    expect($('[data-file-tree]')).toBe(tree);
    expect($('.download-button b').textContent).toBe('2');
    click('[data-action="clear-selection"]');
    expect($('.download-button').disabled).toBe(true);
  });
});

describe('right-click context menus', () => {
  const record = { id: 'r1', archiveId: 'a1', archiveName: 'pack.zip', path: 'docs/readme.txt', size: 10, downloaded: 10, status: 'complete' };

  it('suppresses the webview browser menu everywhere, showing nothing on empty space', async () => {
    await boot();
    const event = new MouseEvent('contextmenu', { bubbles: true, cancelable: true });
    $('.import-view').dispatchEvent(event);
    expect(event.defaultPrevented).toBe(true);
    expect($('.context-menu')).toBeNull();
  });

  it('opens, reveals and removes a downloaded file', async () => {
    const calls = [];
    replies.get_library = () => [structuredClone(record)];
    replies.open_library_file = ({ request }) => { calls.push(['open', request.recordId]); return null; };
    replies.reveal_library_file = ({ request }) => { calls.push(['reveal', request.recordId]); return null; };
    replies.remove_library_records = ({ request }) => { calls.push(['remove', request.ids]); return []; };
    await boot();
    click('[data-tab="library"]');
    rightClick('[data-record="r1"]');
    expect(text('.context-menu .menu-item span')).toEqual(['Open', 'Show in folder', 'Remove from list']);
    click('.context-menu .menu-item');
    expect(calls).toEqual([['open', 'r1']]);
    rightClick('[data-record="r1"]');
    click('[data-menu-item="1"]');
    expect(calls).toEqual([['open', 'r1'], ['reveal', 'r1']]);
    rightClick('[data-record="r1"]');
    click('[data-menu-item="3"]');
    await vi.waitFor(() => expect(calls).toEqual([['open', 'r1'], ['reveal', 'r1'], ['remove', ['r1']]]));
    expect($('.library-empty')).not.toBeNull();
  });

  it('reopens an archive from the library root in a new tab', async () => {
    replies.get_library = () => [structuredClone(record)];
    replies.reopen_archive = () => structuredClone(archive);
    await boot();
    click('[data-tab="library"]');
    rightClick('.archive-root > details > summary');
    expect(text('.context-menu .menu-item span')).toEqual(['Open in new tab', 'Open folder', 'Remove from list']);
    click('.context-menu .menu-item');
    await vi.waitFor(() => expect($('.archive-view')).not.toBeNull());
    expect(text('.tab > span')).toEqual(['Library', 'New tab', 'pack.zip']);
    expect(text('.tree-file span')).toEqual(['readme.txt', 'video.mp4']);
  });

  it('offers opening and emptying a library subfolder', async () => {
    const calls = [];
    replies.get_library = () => [
      structuredClone(record),
      { id: 'r2', archiveId: 'a1', archiveName: 'pack.zip', path: 'docs/guide.txt', size: 10, downloaded: 10, status: 'complete' }
    ];
    replies.open_library_folder = ({ request }) => { calls.push(['open-folder', request.group, request.path]); return null; };
    replies.remove_library_records = ({ request }) => { calls.push(['remove', request.ids]); return []; };
    await boot();
    click('[data-tab="library"]');
    rightClick('.library-branch > details > summary');
    expect(text('.context-menu .menu-item span')).toEqual(['Open in new tab', 'Open folder', 'Remove from list']);
    click('[data-menu-item="1"]');
    expect(calls).toEqual([['open-folder', 'pack.zip', 'docs']]);
    rightClick('.library-branch > details > summary');
    click('[data-menu-item="3"]');
    await vi.waitFor(() => expect(calls).toEqual([['open-folder', 'pack.zip', 'docs'], ['remove', ['r1', 'r2']]]));
  });
});

describe('library folders persist their expansion across restarts', () => {
  const records = [
    { id: 'r1', archiveId: 'a1', archiveName: 'pack.zip', path: 'docs/readme.txt', size: 10, downloaded: 10, status: 'complete' }
  ];
  const rootKey = JSON.stringify(['pack.zip', '']);
  const branchKey = JSON.stringify(['pack.zip', 'docs']);

  function toggle(details) {
    details.open = !details.open;
    details.dispatchEvent(new Event('toggle'));
  }

  it('saves what the user expands', async () => {
    let saved;
    replies.get_library = () => records.map(record => ({ ...record }));
    replies.save_ui_state = ({ ui }) => { saved = ui; return null; };
    await boot();
    click('[data-tab="library"]');
    expect($('.archive-root > details').open).toBe(false);
    toggle($('.archive-root > details'));
    await vi.waitFor(() => expect(saved?.libraryExpanded).toEqual([rootKey]));
  });

  it('restores expansion saved before the app was closed', async () => {
    replies.get_library = () => records.map(record => ({ ...record }));
    replies.get_ui_state = () => ({ libraryExpanded: [rootKey, branchKey] });
    await boot();
    click('[data-tab="library"]');
    expect($('.archive-root > details').open).toBe(true);
    expect($('.library-branch details').open).toBe(true);
  });
});

describe('three-dot header menu', () => {
  it('picks a downloads folder and saves it immediately', async () => {
    let saved;
    replies.select_download_folder = () => 'E:\\ExternalStorage';
    replies.save_settings = ({ settings }) => { saved = settings; return settings; };
    await boot();
    click('[data-action="header-menu"]');
    expect(text('.context-menu .menu-item span')).toEqual(['Downloads location…', 'Open downloads folder', 'Settings']);
    click('.context-menu .menu-item');
    await vi.waitFor(() => expect(saved?.downloadRoot).toBe('E:\\ExternalStorage'));
    expect($('#toast-region').textContent).toContain('E:\\ExternalStorage');
  });

  it('opens the downloads folder on demand', async () => {
    const calls = [];
    replies.open_downloads_folder = () => { calls.push('open'); return null; };
    await boot();
    click('[data-action="header-menu"]');
    click('[data-menu-item="1"]');
    await vi.waitFor(() => expect(calls).toEqual(['open']));
  });

  it('lets the settings panel change the downloads location', async () => {
    let saved;
    replies.select_download_folder = () => 'D:\\Archives';
    replies.save_settings = ({ settings }) => { saved = settings; return settings; };
    await boot();
    openSettingsPanel();
    expect($('.location-path').textContent).toBe('Default downloads folder');
    click('[data-action="pick-download-folder"]');
    await vi.waitFor(() => expect($('.location-path').textContent).toBe('D:\\Archives'));
    click('#settings-form [type="submit"]');
    await vi.waitFor(() => expect(saved?.downloadRoot).toBe('D:\\Archives'));
  });
});

describe('archive view quick actions from the context menu', () => {
  it('downloads a single file and a whole folder', async () => {
    const queued = [];
    replies.queue_downloads = ({ request }) => { queued.push(request.paths); return request.paths.map(() => ({})); };
    await boot();
    await openArchive();
    rightClick('[data-file-select="video.mp4"]');
    expect(text('.context-menu .menu-item span')).toEqual(['Download this file']);
    click('.context-menu .menu-item');
    await vi.waitFor(() => expect(queued).toEqual([['video.mp4']]));
    rightClick('.tree-folder > .folder-row');
    expect(text('.context-menu .menu-item span')).toEqual(['Download folder']);
    click('.context-menu .menu-item');
    await vi.waitFor(() => expect(queued).toEqual([['video.mp4'], ['docs/readme.txt']]));
  });
});
