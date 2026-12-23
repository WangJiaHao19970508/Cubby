// Cubby 网页素材抓取 —— 后台 Service Worker
// 负责：右键菜单、把抓取请求 POST 给本机 Cubby（127.0.0.1:41596）、读取 cookie。

const DEFAULT_PORT = 41596;
const PORT_TRIES = 10;

let preferredPort = DEFAULT_PORT;
let activePort = null;
let serverInfo = null;

async function loadPort() {
  try {
    const saved = await chrome.storage.local.get({ port: DEFAULT_PORT });
    const value = Number(saved.port);
    preferredPort = Number.isInteger(value) && value > 0 && value < 65536 ? value : DEFAULT_PORT;
  } catch (error) {
    preferredPort = DEFAULT_PORT;
  }
  return preferredPort;
}

chrome.storage.onChanged.addListener((changes, area) => {
  if (area === 'local' && changes.port) {
    const value = Number(changes.port.newValue);
    preferredPort = Number.isInteger(value) && value > 0 && value < 65536 ? value : DEFAULT_PORT;
    activePort = null;
    serverInfo = null;
  }
});

async function pingPort(port, timeoutMs = 800) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    const response = await fetch(`http://127.0.0.1:${port}/api/ping`, {
      method: 'GET',
      cache: 'no-store',
      signal: controller.signal,
    });
    if (!response.ok) return null;
    const data = await response.json();
    return data && data.ok ? data : null;
  } catch (error) {
    return null;
  } finally {
    clearTimeout(timer);
  }
}

async function resolvePort() {
  if (activePort) return activePort;
  await loadPort();
  for (let offset = 0; offset < PORT_TRIES; offset += 1) {
    const port = preferredPort + offset;
    if (port > 65535) break;
    const info = await pingPort(port);
    if (info) {
      activePort = port;
      serverInfo = info;
      return port;
    }
  }
  activePort = null;
  serverInfo = null;
  return null;
}

async function activeTab() {
  try {
    const tabs = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
    return tabs && tabs[0] ? tabs[0] : null;
  } catch (error) {
    return null;
  }
}

async function cookieHeader(url) {
  try {
    const cookies = await chrome.cookies.getAll({ url });
    if (!cookies || !cookies.length) return '';
    return cookies.map((cookie) => `${cookie.name}=${cookie.value}`).join('; ');
  } catch (error) {
    return '';
  }
}

function guessKindFromUrl(raw) {
  if (!raw) return 'auto';
  let path = String(raw);
  try { path = new URL(raw).pathname; } catch (error) { path = path.split(/[?#]/)[0]; }
  const lower = path.toLowerCase();
  const ext = lower.includes('.') ? lower.slice(lower.lastIndexOf('.') + 1) : '';
  if (ext === 'svg') return 'svg';
  if (['png', 'jpg', 'jpeg', 'gif', 'webp', 'bmp', 'avif', 'apng', 'ico', 'tif', 'tiff'].includes(ext)) return 'image';
  if (['mp4', 'webm', 'mov', 'm4v', 'mkv', 'avi', 'ogv', 'flv', 'ts', '3gp'].includes(ext)) return 'video';
  if (['mp3', 'wav', 'ogg', 'oga', 'flac', 'm4a', 'aac', 'opus', 'wma', 'weba'].includes(ext)) return 'audio';
  return 'auto';
}

function nameFromUrl(raw, fallback) {
  try {
    const path = raw.startsWith('blob:') ? raw : new URL(raw).pathname;
    const segment = path.split('/').filter(Boolean).pop() || '';
    let decoded = segment;
    try { decoded = decodeURIComponent(segment); } catch (error) { decoded = segment; }
    return decoded.trim() || fallback;
  } catch (error) {
    return fallback;
  }
}

async function postJson(path, payload) {
  const port = await resolvePort();
  if (!port) return { ok: false, error: '未连接 Cubby：请先打开 Cubby 桌面端' };
  try {
    const response = await fetch(`http://127.0.0.1:${port}${path}`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload),
    });
    const data = await response.json().catch(() => null);
    if (!data) {
      activePort = null;
      return { ok: false, error: `Cubby 返回异常（HTTP ${response.status}）` };
    }
    return data;
  } catch (error) {
    activePort = null;
    return { ok: false, error: '连接 Cubby 失败：' + (error && error.message ? error.message : error) };
  }
}

async function blobToDataUrlInFrame(tabId, frameId, url) {
  try {
    const response = await chrome.tabs.sendMessage(tabId, { type: 'cubby-blob', url }, { frameId: Number.isInteger(frameId) ? frameId : 0 });
    if (response && response.ok) return response;
    return { ok: false, error: (response && response.error) || '无法读取网页里的 blob 媒体' };
  } catch (error) {
    return { ok: false, error: '无法读取网页里的 blob 媒体（页面可能已刷新）' };
  }
}

function frameNameOf(name) {
  let base = String(name || '').trim();
  if (!base) base = 'video';
  if (/\.png$/i.test(base)) return base;
  base = base.replace(/\.(mp4|webm|mov|m4v|mkv|avi|ogv|flv|3gp|m3u8|mpd)$/i, '');
  return base + '_当前帧.png';
}

// 抓视频的「当前帧」存成 PNG。
// 内容脚本先试 canvas.drawImage（拿到原始分辨率的整帧）；跨域视频没开 CORS 时
// canvas 被污染读不了像素，内容脚本会把播放器矩形报回来 —— 这里改用
// captureVisibleTab 截当前可见标签页，再让内容脚本按矩形裁下来。
// 两条路都走不通就如实报错（DRM 只给黑帧 / 视频不在可视区域）。
async function captureVideoFrameItem(item, tabId) {
  let tab = tabId;
  if (!tab) {
    const current = await activeTab();
    tab = current ? current.id : null;
  }
  if (!tab) return { ok: false, error: '无法定位到视频所在的标签页' };
  const frameId = Number.isInteger(item.frameId) ? item.frameId : 0;
  let frame = null;
  try {
    frame = await chrome.tabs.sendMessage(tab, { type: 'cubby-video-frame', videoId: item.videoId || '' }, { frameId });
  } catch (error) {
    frame = null;
  }
  if (!frame) return { ok: false, error: '页面已刷新，找不到这个视频了' };
  if (!frame.ok && frame.tainted && frame.rect) {
    // captureVisibleTab 有频率限制（每秒 2 次），批量抓多张时等一下再试。
    let shot = '';
    for (let attempt = 0; attempt < 3 && !shot; attempt += 1) {
      try {
        const info = await chrome.tabs.get(tab);
        if (!info.active) break;
        const candidate = await chrome.tabs.captureVisibleTab(info.windowId, { format: 'png' });
        const current = await chrome.tabs.get(tab);
        if (!current.active || current.windowId !== info.windowId) break;
        shot = candidate;
      } catch (error) {
        shot = '';
        if (attempt < 2) await new Promise((resolve) => setTimeout(resolve, 560));
      }
    }
    await chrome.tabs.sendMessage(tab, { type: 'cubby-restore-ui' }, { frameId }).catch(() => {});
    if (shot) {
      try {
        const cropped = await chrome.tabs.sendMessage(tab, { type: 'cubby-crop-frame', dataUrl: shot, rect: frame.rect }, { frameId: 0 });
        if (cropped && cropped.ok) frame = cropped;
        else frame = { ok: false, error: (cropped && cropped.error) || '截取视频画面失败' };
      } catch (error) {
        frame = { ok: false, error: '截取视频画面失败' };
      }
    } else {
      frame = { ok: false, error: '请保持播放器可见，点一次浏览器工具栏的 Cubby 图标授权当前标签页，再点存帧' };
    }
  }
  if (!frame || !frame.ok) return { ok: false, error: (frame && frame.error) || '抓不到这个视频的当前帧' };
  return await postJson('/api/item/addFromBase64', {
    data: frame.dataUrl,
    name: frameNameOf(item.name),
    kind: 'image',
    mime: 'image/png',
    pageUrl: item.pageUrl || '',
  });
}

async function captureItem(item, tabId) {
  if (!item) return { ok: false, error: '没有可保存的内容' };
  if (item.post) {
    const { status, index } = item.post;
    if (typeof status !== 'string' || !/^[1-9]\d{0,19}$/.test(status) ||
        !Number.isInteger(index) || index < 1 || index > 4) return { ok: false, error: '无效的 X 视频' };
    const result = await postJson('/api/item/addFromX', { status, index });
    if (!result.ok && /未知接口|404/.test(result.error || '')) return { ok: false, error: '请将 Cubby 桌面版更新至 0.1.335 或以上' };
    return result;
  }
  const name = item.name || '';
  const kind = item.kind || 'auto';

  // 0) 流媒体 / 加密视频：不抓视频本体，只抓当前帧（用户 2026-12-19）。
  if (item.frameOnly) {
    const frame = await captureVideoFrameItem(item, tabId);
    if (frame && frame.ok && item.blobFallback) return { ...frame, note: '这个视频是分段流，已改存当前帧' };
    return frame;
  }

  // 1) 内联 SVG / 文本
  if (item.inline && item.content) {
    return await postJson('/api/item/addFromText', {
      content: item.content,
      name,
      kind: kind === 'auto' ? 'svg' : kind,
      mime: item.mime || 'image/svg+xml',
    });
  }

  // 2) base64 / data URL
  let data = item.dataUrl || '';
  let url = item.url || '';

  // 3) blob: 交给页面里的内容脚本读成 dataURL
  if (url.startsWith('blob:') || data.startsWith('blob:')) {
    const blobUrl = url.startsWith('blob:') ? url : data;
    let tab = tabId;
    if (!tab) {
      const current = await activeTab();
      tab = current ? current.id : null;
    }
    if (!tab) return { ok: false, error: '无法定位到视频所在的标签页' };
    const result = await blobToDataUrlInFrame(tab, item.frameId, blobUrl);
    if (!result.ok) {
      // blob 读不出字节 = MSE 流（分段喂给 MediaSource）：不报错，改抓当前帧。
      if (!item.fileOnly && item.videoId && kind === 'video') {
        const frame = await captureVideoFrameItem(item, tabId);
        if (frame && frame.ok) return { ...frame, note: '这个视频是分段流，已改存当前帧' };
      }
      return result;
    }
    data = result.dataUrl;
    url = '';
  }

  if (data || url.startsWith('data:')) {
    return await postJson('/api/item/addFromBase64', {
      data: data || url,
      name,
      kind: kind === 'auto' ? '' : kind,
      mime: item.mime || '',
    });
  }

  if (!url) return { ok: false, error: '这一项没有可保存的地址' };
  if (!/^https?:\/\//i.test(url)) return { ok: false, error: '只支持 http / https 链接' };

  const payload = {
    url,
    name,
    kind: kind === 'auto' ? '' : kind,
    referer: item.referer || item.pageUrl || '',
    pageUrl: item.pageUrl || '',
    userAgent: navigator.userAgent,
  };
  const cookie = await cookieHeader(url);
  if (cookie) payload.cookie = cookie;
  const result = await postJson('/api/item/addFromURL', payload);
  // Browser fallback is limited to the exact player selected by the user.
  if (!result?.ok && kind === 'video' && /HTTP 403\b/.test(result?.error || '')) {
    if (tabId && item.videoId) {
      try {
        const reply = await chrome.tabs.sendMessage(tabId,
          { type: 'cubby-read-player', videoId: item.videoId, url },
          { frameId: Number.isInteger(item.frameId) ? item.frameId : 0 });
        if (reply?.ok && /^data:video\/[a-z0-9.+-]+;base64,/i.test(reply.dataUrl)) {
          return await postJson('/api/item/addFromBase64', { name, kind, data: reply.dataUrl, mime: reply.mime });
        }
        if (reply?.error) return { ok: false, error: reply.error };
      } catch { /* frame navigated or extension was reloaded */ }
    }
    return { ok: false, error: '服务器拒绝视频请求（403），请打开作品页刷新后重新播放，再点存视频' };
  }
  // 直接下视频失败（防盗链 / 返回网页 / 其实是伪装的分段流）：退一步，把当前帧存成图。
  if ((!result || !result.ok) && !item.fileOnly && item.videoId && kind === 'video') {
    const frame = await captureVideoFrameItem(item, tabId);
    if (frame && frame.ok) return { ...frame, note: '视频没能直接下载，已改存当前帧' };
  }
  return result;
}

async function notifyFrame(tabId, frameId, text, bad) {
  if (!tabId) return;
  try {
    await chrome.tabs.sendMessage(tabId, { type: 'cubby-toast', text, bad: !!bad }, { frameId: Number.isInteger(frameId) ? frameId : 0 });
  } catch (error) {
    // 页面里没有内容脚本（浏览器内置页等），用角标提示
  }
}

async function flashBadge(tabId, ok) {
  try {
    await chrome.action.setBadgeBackgroundColor({ color: ok ? '#2c8f5a' : '#c0453d', tabId });
    await chrome.action.setBadgeText({ text: ok ? '✓' : '!', tabId });
    setTimeout(() => {
      chrome.action.setBadgeText({ text: '', tabId }).catch(() => {});
    }, 2600);
  } catch (error) { /* ignore */ }
}

// ---------------------------------------------------------------------
// 右键菜单
//
// 两条硬约束（都是浏览器的行为，扩展没法绕开）：
//   1. 同一扩展**同时可见**的菜单项超过一个 → 浏览器强制折叠成一个二级
//      子菜单（标题是扩展名），扩展无法 opt out。
//   2. 带子菜单的父项**点击只会展开子菜单**，不会执行父项自己。
//
// 所以一级菜单只能有**一个没有子项的可执行项**：「保存到 Cubby」，
// 点一下就走内容脚本的自动识别（内联 SVG / img / video / audio /
// canvas / embed / 链接 / 背景图）。
//
// 按类型细分（图片 / 视频 / 音频 / 链接）不能放进一级 —— 那会触发第 1 条
// 规则把它们折进二级；也不适合挂在父项下 —— 那会触发第 2 条，父项变成
// 不可直接点击。所以细分放到**页面内面板**和**工具栏弹窗**里（那边本来
// 就有按类型筛选），右键入口只保留一键抓取。
// ---------------------------------------------------------------------

const MENU_ROOT = 'cubby-root';

// 历史版本用过的菜单 id（含旧版的父/子项结构）。
// 浏览器会把右键菜单**持久化**在磁盘上，扩展更新后旧 id 可能仍然留着；
// 只要还存在一个挂在 MENU_ROOT 下的子项，浏览器就会把父项折叠成二级
// 菜单（标题变成扩展名），点父项只会展开子菜单 —— 也就是用户看到的
// 「必须右键二级菜单才行」。所以这里必须显式把这些旧 id 逐个删掉。
const LEGACY_MENU_IDS = [
  'cubby-save-element',
  'cubby-save-image',
  'cubby-save-video',
  'cubby-save-audio',
  'cubby-save-link',
  'cubby-scan-page',
];

function setupMenus() {
  // 先删掉所有已知的旧 id（父项留在最后删），再重建唯一的一级项。
  let pending = LEGACY_MENU_IDS.length;
  const done = () => {
    pending -= 1;
    if (pending > 0) return;
    chrome.contextMenus.remove(MENU_ROOT, () => {
      const root = {
        id: MENU_ROOT,
        title: '保存到 Cubby',
        contexts: ['page', 'selection', 'link', 'editable', 'image', 'audio', 'frame'],
      };
      try { chrome.contextMenus.create(root, () => void chrome.runtime.lastError); } catch (error) { /* ignore */ }
    });
  };
  if (pending === 0) {
    done();
    return;
  }
  for (const id of LEGACY_MENU_IDS) {
    try { chrome.contextMenus.remove(id, () => { void chrome.runtime.lastError; done(); }); } catch (error) { done(); }
  }
}

// SW 会被浏览器回收重启，onInstalled / onStartup 不一定都会触发。
// 顶层直接跑一次自愈，保证磁盘上残留的旧菜单项一定被清掉。
try { setupMenus(); } catch (error) { /* ignore */ }

chrome.runtime.onInstalled.addListener(() => {
  setupMenus();
  loadPort();
});
chrome.runtime.onStartup.addListener(() => {
  setupMenus();
  loadPort();
});

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  const tabId = tab && Number.isInteger(tab.id) ? tab.id : null;
  const frameId = Number.isInteger(info.frameId) ? info.frameId : 0;
  const menuId = info.menuItemId;

  if (menuId === 'cubby-scan-page') {
    if (!tabId) return;
    try {
      await chrome.tabs.sendMessage(tabId, { type: 'cubby-open-panel' }, { frameId });
    } catch (error) {
      // 内容脚本还没注入（扩展刚装、页面没刷新）：补注入一次再打开
      try {
        await chrome.scripting.executeScript({ target: { tabId, frameIds: [frameId] }, files: ['content.js'] });
        await chrome.tabs.sendMessage(tabId, { type: 'cubby-open-panel' }, { frameId });
      } catch (inner) {
        await notifyFrame(tabId, frameId, 'Cubby：这个页面不支持抓取（浏览器内置页面 / 商店页面）', true);
      }
    }
    return;
  }

  // 一级菜单「保存到 Cubby」= 自动识别类型（内容脚本里逐层判断）。
  if (menuId === MENU_ROOT || menuId === 'cubby-save-element') {
    if (!tabId) return;
    let response = null;
    try {
      response = await chrome.tabs.sendMessage(tabId, { type: 'cubby-save-element' }, { frameId });
    } catch (error) {
      response = null;
    }
    if (!response) {
      // 扩展装好之前就打开的页面：补注入一次再试
      try {
        await chrome.scripting.executeScript({ target: { tabId, frameIds: [frameId] }, files: ['content.js'] });
        response = await chrome.tabs.sendMessage(tabId, { type: 'cubby-save-element' }, { frameId });
      } catch (error) {
        response = null;
      }
    }
    if (!response) {
      await notifyFrame(tabId, frameId, 'Cubby：这个页面无法识别，请刷新页面后再试', true);
      await flashBadge(tabId, false);
      return;
    }
    await flashBadge(tabId, !!(response.ok && response.result && response.result.ok));
    return;
  }

  let item = null;
  if (menuId === 'cubby-save-image') {
    const url = info.srcUrl || info.linkUrl || '';
    item = { kind: guessKindFromUrl(url), url, name: nameFromUrl(url, 'image'), pageUrl: info.pageUrl || (tab && tab.url) || '', referer: info.pageUrl || (tab && tab.url) || '', frameId };
  } else if (menuId === 'cubby-save-video') {
    const url = info.srcUrl || '';
    item = { kind: 'video', url, name: nameFromUrl(url, 'video.mp4'), pageUrl: info.pageUrl || (tab && tab.url) || '', referer: info.pageUrl || (tab && tab.url) || '', frameId };
  } else if (menuId === 'cubby-save-audio') {
    const url = info.srcUrl || '';
    item = { kind: 'audio', url, name: nameFromUrl(url, 'audio.mp3'), pageUrl: info.pageUrl || (tab && tab.url) || '', referer: info.pageUrl || (tab && tab.url) || '', frameId };
  } else if (menuId === 'cubby-save-link') {
    const url = info.linkUrl || '';
    item = { kind: guessKindFromUrl(url), url, name: nameFromUrl(url, 'link'), pageUrl: info.pageUrl || (tab && tab.url) || '', referer: info.pageUrl || (tab && tab.url) || '', frameId };
  }
  if (!item || !item.url) return;
  const result = await captureItem(item, tabId);
  let text;
  if (result && result.ok) {
    text = result.note
      ? `${result.note}：${result.name}`
      : (result.dedup ? `Cubby：已有相同文件 ${result.name}` : `已保存到 Cubby「下载」：${result.name}`);
  } else {
    text = 'Cubby 保存失败：' + ((result && result.error) || '未知错误');
  }
  await notifyFrame(tabId, frameId, text, !(result && result.ok));
  await flashBadge(tabId, !!(result && result.ok));
});

// ---------------------------------------------------------------------
// 弹窗 / 内容脚本消息
// ---------------------------------------------------------------------

chrome.runtime.onMessage.addListener((message, sender, sendResponse) => {
  if (!message || !message.type) return undefined;
  if (message.type === 'cubby-capture-one') {
    (async () => {
      const tabId = Number.isInteger(message.tabId) ? message.tabId : (sender.tab ? sender.tab.id : null);
      const frameId = Number.isInteger(message.frameId) ? message.frameId : (sender.frameId || 0);
      const item = message.item ? { ...message.item } : null;
      if (item && !Number.isInteger(item.frameId)) item.frameId = frameId;
      const result = await captureItem(item, tabId);
      sendResponse(result);
    })();
    return true;
  }
  if (message.type === 'cubby-ping') {
    (async () => {
      const port = await resolvePort();
      sendResponse({ ok: !!port, port: port || null, info: serverInfo });
    })();
    return true;
  }
  if (message.type === 'cubby-reset-port') {
    activePort = null;
    serverInfo = null;
    sendResponse({ ok: true });
    return undefined;
  }
  return undefined;
});
