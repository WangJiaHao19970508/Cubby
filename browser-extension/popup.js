// Cubby 网页素材抓取 —— 工具栏弹窗
const DEFAULT_PORT = 41596;
const KIND_LABEL = { image: '图片', svg: 'SVG', video: '视频', audio: '音频' };
const SOURCE_LABEL = {
  img: '图片', background: '背景图', svg: '内联 SVG', video: '视频', audio: '音频',
  link: '链接', canvas: '画布', poster: '视频封面', meta: '页面封面', embed: '嵌入', page: '页面',
  'video-frame': '视频当前帧', 'x-post': 'X 视频',
};

const state = {
  tabId: null,
  pageUrl: '',
  items: [],
  selected: new Set(),
  tab: 'all',
  saving: false,
  seq: 0,
};

const $ = (id) => document.getElementById(id);

function setMsg(text) {
  $('msg').textContent = text || '';
}

function previewSrc(item) {
  return item.previewUrl || (['video', 'audio'].includes(item.kind) ? '' : item.dataUrl || item.url || '');
}

function visibleItems() {
  if (state.tab === 'all') return state.items;
  return state.items.filter((item) => item.kind === state.tab);
}

function mergeResults(results) {
  const items = [];
  const seen = new Set();
  (results || []).forEach((entry) => {
    const frameId = Number.isInteger(entry.frameId) ? entry.frameId : 0;
    const list = entry.result;
    if (!Array.isArray(list)) return;
    list.forEach((raw) => {
      if (!raw || typeof raw !== 'object') return;
      let key;
      if (raw.inline && raw.content) key = `svg:${raw.content}`;
      else if (raw.dataUrl) key = `data:${raw.kind}:${String(raw.dataUrl).slice(0, 160)}:${raw.dataUrl.length}`;
      else if (raw.url) key = `${raw.kind}:${raw.url}`;
      else if (raw.post) key = 'x:' + raw.post.status + ':' + raw.post.index;
      else if (raw.videoId) key = `frame:${frameId}:${raw.videoId}`;
      else return;
      if (seen.has(key)) return;
      seen.add(key);
      items.push({ ...raw, frameId, id: `popup-${++state.seq}` });
    });
  });
  return items.slice(0, 400);
}

async function ping() {
  let result = null;
  try {
    result = await chrome.runtime.sendMessage({ type: 'cubby-ping' });
  } catch (error) {
    result = null;
  }
  const conn = $('conn');
  if (result && result.ok) {
    conn.className = 'conn ok';
    const folderName = (result.info && result.info.folder_name) || '下载';
    $('conn-text').textContent = `已连接 Cubby · 保存到收藏夹「${folderName}」`;
    conn.title = (result.info && result.info.folder) || '';
  } else {
    conn.className = 'conn bad';
    $('conn-text').textContent = '未连接 Cubby（请先打开 Cubby 桌面端）';
    conn.title = '';
  }
}

function render() {
  const visible = visibleItems();
  const counts = { all: state.items.length, image: 0, svg: 0, video: 0, audio: 0 };
  state.items.forEach((item) => { if (counts[item.kind] !== undefined) counts[item.kind] += 1; });
  const tabs = [
    ['all', '全部'], ['image', '图片'], ['svg', 'SVG'], ['video', '视频'], ['audio', '音频'],
  ];
  const tabsEl = $('tabs');
  tabsEl.replaceChildren();
  tabs.forEach(([key, label]) => {
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'tab' + (state.tab === key ? ' on' : '');
    button.dataset.tab = key;
    button.textContent = `${label} ${counts[key] || 0}`;
    tabsEl.appendChild(button);
  });

  const listEl = $('list');
  listEl.replaceChildren();
  if (!visible.length) {
    const empty = document.createElement('div');
    empty.className = 'empty';
    empty.textContent = state.items.length ? '这个分类下没有素材' : '这个页面上没有找到可保存的图片、SVG、音频或视频';
    listEl.appendChild(empty);
  }
  visible.forEach((item) => {
    const row = document.createElement('div');
    row.className = 'row' + (state.selected.has(item.id) ? ' on' : '') + (item._status ? ' ' + item._status : '');
    row.dataset.id = item.id;
    row.title = item._error || item.url || item.name || '双击直接保存这一项';
    const check = document.createElement('input');
    check.type = 'checkbox';
    check.checked = state.selected.has(item.id);
    const thumb = document.createElement('div');
    thumb.className = 'thumb';
    const source = previewSrc(item);
    if (source && /^(https?:|data:)/i.test(source)) {
      const img = document.createElement('img');
      img.loading = 'lazy';
      img.referrerPolicy = 'no-referrer';
      img.alt = '';
      img.src = source;
      img.addEventListener('error', () => {
        img.remove();
        thumb.textContent = item.kind === 'audio' ? '♪' : item.kind === 'video' ? '▶' : item.kind === 'svg' ? '◇' : '🖼';
      });
      thumb.appendChild(img);
    } else {
      thumb.textContent = item.kind === 'audio' ? '♪' : item.kind === 'video' ? '▶' : item.kind === 'svg' ? '◇' : '🖼';
    }
    const info = document.createElement('div');
    info.className = 'info';
    const name = document.createElement('div');
    name.className = 'name';
    name.textContent = item.name || '未命名';
    const meta = document.createElement('div');
    meta.className = 'meta';
    const dims = item.width ? ` · ${item.width}×${item.height || '?'}` : '';
    const status = item._status === 'queued' ? ' · 已提交' : item._status === 'ok' ? ' · ✓ 已保存' : item._status === 'fail' ? ' · ✗ 失败' : '';
    meta.textContent = `${KIND_LABEL[item.kind] || item.kind} · ${SOURCE_LABEL[item.source] || item.source || ''}${dims}${status}`;
    info.append(name, meta);
    row.append(check, thumb, info);
    listEl.appendChild(row);
  });

  const selectedCount = state.items.filter((item) => state.selected.has(item.id)).length;
  $('sel').textContent = `已选 ${selectedCount} / ${state.items.length}`;
  $('all').checked = visible.length > 0 && visible.every((item) => state.selected.has(item.id));
  $('save').disabled = state.saving || selectedCount === 0;
  $('save').textContent = state.saving ? '正在保存…' : `保存所选（${selectedCount}）`;
}

async function scan() {
  state.items = [];
  state.selected = new Set();
  state.tab = 'all';
  render();
  setMsg('正在扫描当前页面…');
  let tab = null;
  try {
    const tabs = await chrome.tabs.query({ active: true, currentWindow: true });
    tab = tabs && tabs[0] ? tabs[0] : null;
  } catch (error) {
    tab = null;
  }
  if (!tab || !Number.isInteger(tab.id)) {
    setMsg('没有找到当前标签页');
    return;
  }
  state.tabId = tab.id;
  state.pageUrl = tab.url || '';
  if (!/^(https?|file|ftp):/i.test(state.pageUrl)) {
    setMsg('当前页面不支持扫描（浏览器内置页面 / 扩展商店页面）');
    return;
  }
  const grab = async () => chrome.scripting.executeScript({
    target: { tabId: tab.id, allFrames: true },
    func: () => (window.__cubbyScanMedia ? window.__cubbyScanMedia() : null),
  });
  let results = null;
  try {
    results = await grab();
  } catch (error) {
    results = null;
  }
  let items = mergeResults(results);
  if (!items.length) {
    try {
      await chrome.scripting.executeScript({ target: { tabId: tab.id, allFrames: true }, files: ['content.js'] });
      results = await grab();
      items = mergeResults(results);
    } catch (error) {
      setMsg('无法扫描这个页面：' + (error && error.message ? error.message : error));
      return;
    }
  }
  state.items = items;
  state.selected = new Set(items.map((item) => item.id));
  render();
  setMsg(items.length ? `共找到 ${items.length} 项素材，勾选后点「保存所选」` : '这个页面上没有找到可保存的图片、SVG、音频或视频');
}

async function saveOne(item) {
  if (!item || state.saving) return;
  setMsg(`正在保存：${item.name || ''}`);
  let result = null;
  try {
    result = await chrome.runtime.sendMessage({ type: 'cubby-capture-one', item, tabId: state.tabId });
  } catch (error) {
    result = { ok: false, error: String(error && error.message ? error.message : error) };
  }
  if (result && result.ok) item._status = result.queued ? 'queued' : 'ok';
  else {
    item._status = 'fail';
    item._error = (result && result.error) || '未知错误';
  }
  render();
  if (result && result.ok) {
    setMsg(result.note ? `${result.note}：${result.name}` : (result.dedup ? `已有相同文件：${result.name}` : `已保存到「下载」：${result.name}`));
  }
  else setMsg('保存失败：' + ((result && result.error) || '未知错误'));
  ping();
}

async function saveSelected() {
  if (state.saving) return;
  const targets = state.items.filter((item) => state.selected.has(item.id));
  if (!targets.length) { setMsg('先勾选要保存的素材'); return; }
  state.saving = true;
  render();
  let ok = 0, queued = 0;
  let dedup = 0;
  let fail = 0;
  let firstError = '';
  for (let index = 0; index < targets.length; index += 1) {
    const item = targets[index];
    setMsg(`正在保存 ${index + 1}/${targets.length}：${item.name || ''}`);
    let result = null;
    try {
      result = await chrome.runtime.sendMessage({ type: 'cubby-capture-one', item, tabId: state.tabId });
    } catch (error) {
      result = { ok: false, error: String(error && error.message ? error.message : error) };
    }
    if (result && result.ok) {
      item._status = result.queued ? 'queued' : 'ok';
      if (result.queued) queued += 1; else ok += 1;
      if (result.dedup) dedup += 1;
    } else {
      item._status = 'fail';
      fail += 1;
      item._error = (result && result.error) || '未知错误';
      if (!firstError) firstError = item._error;
    }
    render();
  }
  state.saving = false;
  render();
  const parts = [];
  if (queued) parts.push('已提交 ' + queued + ' 项到 Cubby 任务进度');
  if (ok) parts.push(`成功 ${ok} 项${dedup ? `（其中 ${dedup} 项已存在，未重复保存）` : ''}`);
  if (fail) parts.push(`失败 ${fail} 项：${firstError}`);
  setMsg(parts.join('，'));
  ping();
}

document.addEventListener('DOMContentLoaded', async () => {
  let stored = { port: DEFAULT_PORT, hoverButton: true };
  try {
    stored = await chrome.storage.local.get({ port: DEFAULT_PORT, hoverButton: true });
  } catch (error) { /* ignore */ }
  $('port').value = stored.port;
  $('hover').checked = stored.hoverButton !== false;

  $('tabs').addEventListener('click', (event) => {
    const button = event.target.closest('.tab');
    if (!button) return;
    state.tab = button.dataset.tab || 'all';
    render();
  });
  $('all').addEventListener('change', () => {
    const visible = visibleItems();
    if ($('all').checked) visible.forEach((item) => state.selected.add(item.id));
    else visible.forEach((item) => state.selected.delete(item.id));
    render();
  });
  $('list').addEventListener('click', (event) => {
    const row = event.target.closest('.row');
    if (!row) return;
    const id = row.dataset.id;
    if (!id) return;
    if (state.selected.has(id)) state.selected.delete(id);
    else state.selected.add(id);
    render();
  });
  $('list').addEventListener('dblclick', (event) => {
    const row = event.target.closest('.row');
    if (!row) return;
    const item = state.items.find((entry) => entry.id === row.dataset.id);
    if (item) saveOne(item);
  });
  $('save').addEventListener('click', saveSelected);
  $('rescan').addEventListener('click', scan);
  $('panel').addEventListener('click', async () => {
    if (!Number.isInteger(state.tabId)) { setMsg('没有找到当前标签页'); return; }
    try {
      await chrome.tabs.sendMessage(state.tabId, { type: 'cubby-open-panel' }, { frameId: 0 });
      window.close();
    } catch (error) {
      try {
        await chrome.scripting.executeScript({ target: { tabId: state.tabId, allFrames: true }, files: ['content.js'] });
        await chrome.tabs.sendMessage(state.tabId, { type: 'cubby-open-panel' }, { frameId: 0 });
        window.close();
      } catch (inner) {
        setMsg('这个页面不支持抓取（浏览器内置页面 / 扩展商店页面）');
      }
    }
  });
  $('save-port').addEventListener('click', async () => {
    const value = Number($('port').value);
    if (!Number.isInteger(value) || value < 1024 || value > 65535) {
      setMsg('端口要在 1024–65535 之间');
      return;
    }
    await chrome.storage.local.set({ port: value });
    try { await chrome.runtime.sendMessage({ type: 'cubby-reset-port' }); } catch (error) { /* ignore */ }
    await ping();
    setMsg(`端口已设为 ${value}`);
  });
  $('hover').addEventListener('change', async () => {
    await chrome.storage.local.set({ hoverButton: $('hover').checked });
  });

  render();
  await ping();
  scan();
});
