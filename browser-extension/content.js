// Cubby 网页素材抓取 —— 内容脚本
// 负责：右键元素识别、悬停保存按钮、页面抓取面板、扫描页面媒体、内联 SVG 序列化。
(() => {
  if (window.__cubbyLoaded) return;
  window.__cubbyLoaded = true;

  const MAX_ITEMS = 400;

  const state = {
    lastContextTarget: null,
    hoverEnabled: true,
    panelOpen: false,
    items: [],
    selected: new Set(),
    tab: 'all',
    saving: false,
    hoverEl: null,
    lastMove: null,
    moveRaf: 0,
    seq: 0,
  };

  const KIND_LABEL = { image: '图片', svg: 'SVG', video: '视频', audio: '音频' };
  const SOURCE_LABEL = {
    img: '图片', background: '背景图', svg: '内联 SVG', video: '视频', audio: '音频',
    link: '链接', canvas: '画布', poster: '视频封面', meta: '页面封面', embed: '嵌入', page: '页面',
    'video-frame': '视频当前帧', 'x-post': 'X 视频',
  };

  // ---------------------------------------------------------------------
  // 基础工具
  // ---------------------------------------------------------------------

  function absUrl(raw) {
    if (!raw) return '';
    const text = String(raw).trim();
    if (!text) return '';
    if (text.startsWith('data:') || text.startsWith('blob:')) return text;
    try {
      return new URL(text, document.baseURI).href;
    } catch (error) {
      return text;
    }
  }

  function isUsefulUrl(raw) {
    if (!raw) return false;
    const text = String(raw).trim();
    if (!text) return false;
    if (/^(javascript|about|chrome|edge|moz-extension|chrome-extension):/i.test(text)) return false;
    if (text === 'about:blank') return false;
    return true;
  }

  function guessKindFromUrl(raw) {
    if (!raw) return '';
    const text = String(raw).trim();
    if (text.startsWith('data:')) {
      const mime = text.slice(5).split(/[;,]/)[0].toLowerCase();
      if (mime.includes('svg')) return 'svg';
      if (mime.startsWith('image/')) return 'image';
      if (mime.startsWith('video/')) return 'video';
      if (mime.startsWith('audio/')) return 'audio';
      return '';
    }
    let path = text;
    try { path = new URL(text, document.baseURI).pathname; } catch (error) { path = text.split(/[?#]/)[0]; }
    path = path.toLowerCase();
    const ext = path.includes('.') ? path.slice(path.lastIndexOf('.') + 1) : '';
    if (ext === 'svg') return 'svg';
    if (['png', 'jpg', 'jpeg', 'gif', 'webp', 'bmp', 'avif', 'apng', 'ico', 'tif', 'tiff', 'jfif'].includes(ext)) return 'image';
    if (['mp4', 'webm', 'mov', 'm4v', 'mkv', 'avi', 'ogv', 'flv', 'ts', '3gp'].includes(ext)) return 'video';
    if (['mp3', 'wav', 'ogg', 'oga', 'flac', 'm4a', 'aac', 'opus', 'wma', 'weba'].includes(ext)) return 'audio';
    return '';
  }

  function nameFromUrl(raw, fallback) {
    if (!raw) return fallback;
    try {
      if (raw.startsWith('data:')) return fallback;
      const path = raw.startsWith('blob:') ? raw : new URL(raw, document.baseURI).pathname;
      const segment = path.split('/').filter(Boolean).pop() || '';
      let decoded = segment;
      try { decoded = decodeURIComponent(segment); } catch (error) { decoded = segment; }
      decoded = decoded.trim();
      return decoded || fallback;
    } catch (error) {
      return fallback;
    }
  }

  function cleanName(text, fallback) {
    const value = String(text || '').replace(/[\r\n\t]+/g, ' ').replace(/\s+/g, ' ').trim().slice(0, 80);
    return value || fallback;
  }

  function svgName(svg) {
    const label = svg.getAttribute('aria-label') || svg.getAttribute('data-name') || svg.getAttribute('id') || '';
    const title = svg.querySelector(':scope > title');
    const base = cleanName(label || (title && title.textContent) || '', '');
    return base ? (base.toLowerCase().endsWith('.svg') ? base : base + '.svg') : 'svg.svg';
  }

  function serializeSvg(svg) {
    try {
      const clone = svg.cloneNode(true);
      clone.setAttribute('xmlns', 'http://www.w3.org/2000/svg');
      if (!clone.getAttribute('xmlns:xlink')) clone.setAttribute('xmlns:xlink', 'http://www.w3.org/1999/xlink');
      clone.querySelectorAll('script').forEach((node) => node.remove());
      clone.querySelectorAll('*').forEach((node) => {
        for (const attr of Array.from(node.attributes)) {
          if (/^on/i.test(attr.name)) node.removeAttribute(attr.name);
        }
      });
      for (const attr of Array.from(clone.attributes)) {
        if (/^on/i.test(attr.name)) clone.removeAttribute(attr.name);
      }
      const rect = svg.getBoundingClientRect();
      if (!clone.getAttribute('width') && !clone.getAttribute('height')) {
        if (rect.width >= 1 && rect.height >= 1) {
          clone.setAttribute('width', String(Math.round(rect.width)));
          clone.setAttribute('height', String(Math.round(rect.height)));
        }
      }
      if (!clone.getAttribute('color')) {
        try {
          const color = getComputedStyle(svg).color;
          if (color) clone.setAttribute('color', color);
        } catch (error) { /* ignore */ }
      }
      return new XMLSerializer().serializeToString(clone);
    } catch (error) {
      return '';
    }
  }

  function previewSrc(item) {
    if (item.previewUrl) return item.previewUrl;
    if (item.kind === 'video' || item.kind === 'audio') return '';
    if (item.dataUrl) return item.dataUrl;
    if (item.url) return item.url;
    return '';
  }

  function mediaSrc(el) {
    if (!el) return '';
    let src = el.currentSrc || el.src || el.getAttribute('src') || '';
    if (!src) {
      const source = el.querySelector && el.querySelector('source[src]');
      if (source) src = source.src || source.getAttribute('src') || '';
    }
    return src;
  }

  // ---------------------------------------------------------------------
  // 视频：能不能直接下？不能就抓当前帧
  //
  // 视频网站（B 站 / YouTube / 抖音…）的 <video> 基本都是：
  //   - MSE 流：src 是 blob:（hls.js / dash.js / flv.js 喂给 MediaSource），fetch 不出字节；
  //   - HLS / DASH 分段清单：src 指向 .m3u8 / .mpd，本体是成百上千个分片；
  //   - EME 加密：video.mediaKeys 存在（Widevine / PlayReady），浏览器只给黑帧。
  // 这三种都下不到视频本体 —— 不折腾，直接抓当前帧存成 PNG。
  // 只有 src 直接指向一个普通视频文件（mp4 / webm…）且没加密，才去下视频本身；
  // blob: 先试着读字节（读得出 = 页面把文件包成了 Blob，能存视频；读不出 = MSE，后台兜底抓帧）。
  // ---------------------------------------------------------------------

  const DIRECT_VIDEO_EXT = ['mp4', 'm4v', 'webm', 'mov', 'mkv', 'avi', 'ogv', 'flv', '3gp'];
  const STREAM_MANIFEST = /\.(m3u8|m3u|mpd|isml?|f4m)(?:$|[?#])/i;

  // 只取网页公开给当前作品的媒体地址，不把作品详情页或分片当视频。
  const xpc = /(^|\.)xinpianchang\.com$/i.test(location.hostname);
  function fileVideo(value, base = document.baseURI) {
    if (typeof value !== 'string' || !value.trim()) return '';
    try {
      const u = new URL(value, base);
      return /^https?:$/.test(u.protocol) && DIRECT_VIDEO_EXT.includes(u.pathname.split('.').pop().toLowerCase())
        && !STREAM_MANIFEST.test(u.href) && !/\b(?:segment|chunk|init)[-_]?\d*\.mp4$/i.test(u.pathname) ? u.href : '';
    } catch { return ''; }
  }

  function cardSource(node) {
    if (!node) return '';
    for (const key of ['data-video-url', 'data-video-src', 'data-video', 'data-play-url', 'data-preview-url', 'data-mp4', 'data-src', 'href']) {
      const src = fileVideo(node.getAttribute(key));
      if (src) return src;
    }
    return '';
  }

  function imageSource(img) {
    const current = img.currentSrc || img.getAttribute('src') || '';
    const lazy = ['data-original', 'data-src', 'data-lazy-src', 'data-actualsrc', 'data-echo', 'data-url']
      .map(k => img.getAttribute(k)).find(v => isUsefulUrl(v) && !fileVideo(v));
    if (lazy && (!current || /^(data:|blob:)|placeholder|blank\.gif|loading\./i.test(current) || img.naturalWidth <= 2)) return lazy;
    return current || lazy || (img.getAttribute('data-srcset') || img.getAttribute('srcset') || '').split(',').pop().trim().split(/\s+/)[0];
  }

  function pageVideo(doc = document, base = document.baseURI) {
    for (const meta of doc.querySelectorAll('meta[property^="og:video"],meta[name="twitter:player:stream"],link[itemprop="contentUrl"]')) {
      const url = fileVideo(meta.content || meta.getAttribute('href'), base);
      if (url) return url;
    }
    for (const script of doc.querySelectorAll('script[type="application/ld+json"]')) {
      if (script.textContent.length > 2000000) continue;
      try {
        const json = JSON.parse(script.textContent);
        for (const entry of [json].flat().flatMap(obj => obj?.['@graph'] || obj)) {
          if (entry?.['@type'] === 'VideoObject' && fileVideo(entry.contentUrl, base)) return fileVideo(entry.contentUrl, base);
        }
      } catch { /* 不完整的结构化数据 */ }
    }
    return '';
  }

  let lastData, cards = new Map();
  function workSource(link, doc = document) {
    if (!xpc || !link) return '';
    const id = /^\/a(\d+)\/?$/.exec(link.pathname)?.[1];
    if (!id || link.origin !== location.origin) return '';
    const data = doc.getElementById('__NEXT_DATA__')?.textContent || '';
    if (data !== lastData) {
      lastData = data;
      cards = new Map();
      if (data && data.length < 8000000) {
        try {
          const stack = [JSON.parse(data)];
          while (stack.length) {
            const obj = stack.pop();
            if (!obj || typeof obj !== 'object') continue;
            const key = obj.article_id || obj.articleId || obj.id;
            if (key) {
              const src = [obj.video_url, obj.videoUrl, obj.video, obj.video?.url, obj.play_url, obj.preview_url, obj.video_preview, obj.videofile, obj.video_file, obj.preview, obj.video?.source, obj.video?.play_url, obj.video?.preview_url].map(value => fileVideo(value, link.href)).find(Boolean);
              if (src) cards.set(String(key), src);
            }
            for (const child of Object.values(obj)) if (child && typeof child === 'object') stack.push(child);
          }
        } catch { /* 等待页面完成加载 */ }
      }
    }
    return cards.get(id) || '';
  }

  function workLink(node) {
    return xpc && node?.origin === location.origin && /^\/a\d+\/?$/.test(node.pathname)
      && node.querySelector('img,picture,[data-bg],[style*="background"]');
  }

  // 作者页可能只展示封面与作品链接。仅在点击该作品时读取同站公开详情。
  async function resolveWork(link) {
    const url = new URL(link.pathname, location.origin);
    const response = await fetch(url.href, { credentials: 'omit', redirect: 'error', signal: AbortSignal.timeout(10000) });
    if (!response.ok) throw new Error('暂时无法读取作品，请打开作品并播放后再试');
    const html = await response.text();
    const doc = new DOMParser().parseFromString(html, 'text/html');
    const direct = pageVideo(doc, url.href) || workSource(link, doc) ||
      [...doc.querySelectorAll('video[src],video source[src],video[data-src]')]
        .map(el => fileVideo(el.getAttribute('src') || el.dataset.src, url.href)).find(Boolean);
    if (!direct) throw new Error('作品页没有公开的视频文件地址，请打开作品并播放，再点左上角按钮');
    return { kind: 'video', source: 'video', url: direct, name: cleanName(doc.title || link.title, nameFromUrl(direct, 'video.mp4')),
      referer: url.href, pageUrl: url.href };
  }

  const cardSelector = '[data-video-url],[data-video-src],[data-video],[data-play-url],[data-preview-url],[data-mp4],a[href]';
  function cardItem(node) {
    const src = cardSource(node) || workSource(node);
    if (!src) return null;
    const img = node.querySelector('img');
    const preview = img && imageSource(img);
    return { kind: 'video', source: 'video', url: src, previewUrl: preview ? absUrl(preview) : '',
      name: cleanName(node.title || img?.alt || node.textContent, nameFromUrl(src, 'video.mp4')) };
  }

  function videoSource(video) {
    const src = mediaSrc(video);
    if (src && !src.startsWith('blob:') && !STREAM_MANIFEST.test(src)) return src;
    const direct = cardSource(video) || cardSource(video.querySelector('source[data-src]'))
      || [...video.querySelectorAll('source[src]')].map(el => fileVideo(el.src)).find(Boolean)
      || cardItem(video.parentElement?.closest(cardSelector) || video)?.url;
    if (direct) return direct;
    if (document.querySelectorAll('video').length === 1 && video === document.querySelector('video')) {
      return (xpc && workSource(location)) || pageVideo() || src;
    }
    return src;
  }

  function videoFrameItem(video) {
    return { kind: 'video', source: 'video-frame', frameOnly: true, videoId: videoHandle(video),
      name: frameName(video.title || video.getAttribute('aria-label') || document.title),
      width: video.videoWidth, height: video.videoHeight, previewUrl: video.poster || '',
      pageUrl: location.href, referer: location.href };
  }

  function scanVideos(add) {
    const videos = document.querySelectorAll('video');
    for (const video of videos) {
      if (video.mediaKeys || video.webkitKeys) continue;
      const item = itemFromVideo(video);
      add(item);
      if (video.poster) add({ kind: 'image', source: 'poster', url: video.poster, name: nameFromUrl(video.poster, 'poster') });
    }
    if (!videos.length) {
      const url = (xpc && workSource(location)) || pageVideo();
      if (url) add({ kind: 'video', source: 'meta', url, name: cleanName(document.title, nameFromUrl(url, 'video.mp4')) });
    }
    for (const node of document.querySelectorAll(cardSelector)) {
      const item = cardItem(node);
      if (item) add(item);
    }
  }



  function videoDownloadable(video) {
    if (!video) return { ok: false, reason: 'none' };
    if (video.mediaKeys || video.webkitKeys) return { ok: false, reason: 'drm' };
    const src = videoSource(video);
    if (!src) return { ok: false, reason: 'mse' };
    if (src.startsWith('blob:')) {
      // blob: 两种可能：MSE 流（fetch 不出字节）或页面把下好的文件包成了 Blob。
      // 先当视频试：读得出字节就存视频本体，读不出（MSE）后台会兜底抓当前帧。
      return { ok: true, reason: 'blob' };
    }
    if (src.startsWith('data:')) {
      return /^data:video\//i.test(src) ? { ok: true, reason: '' } : { ok: false, reason: 'stream' };
    }
    let url;
    try { url = new URL(src, document.baseURI); } catch (error) { return { ok: false, reason: 'unknown' }; }
    if (!/^(https?|file):$/i.test(url.protocol)) return { ok: false, reason: 'stream' };
    if (STREAM_MANIFEST.test(url.pathname) || STREAM_MANIFEST.test(url.search)) return { ok: false, reason: 'hls' };
    const match = /\.([a-z0-9]+)$/i.exec(url.pathname);
    const ext = match ? match[1].toLowerCase() : '';
    if (DIRECT_VIDEO_EXT.includes(ext)) return { ok: true, reason: '' };
    // 没后缀的 http 地址（CDN 直链常见）：分不清是直链还是伪装的流，先当视频试，
    // 下不动再由后台兜底抓当前帧（见 background.js captureItem）。
    return { ok: true, reason: 'unknown' };
  }

  // <video> 元素登记表：抓帧要按 id 找回元素（面板 / 弹窗里的条目只是数据，保存时元素还在页面上）。
  const videoRegistry = new Map();
  let videoSeq = 0;

  function videoHandle(video) {
    if (!video) return '';
    let id = video.__cubbyVid;
    if (!id) {
      id = `v${++videoSeq}`;
      try { video.__cubbyVid = id; } catch (error) { id = ''; }
    }
    if (id) {
      if (videoRegistry.size > 300) {
        for (const [key, el] of videoRegistry) { if (!el.isConnected) videoRegistry.delete(key); }
      }
      videoRegistry.set(id, video);
    }
    return id;
  }

  function videoById(id) {
    if (!id) return null;
    const el = videoRegistry.get(id);
    if (el && el.isConnected) return el;
    // 页面重渲染换了节点：页面上只剩一个 <video> 时认它，多个就不猜了。
    const all = document.querySelectorAll('video');
    return all.length === 1 ? all[0] : null;
  }

  function frameName(base) {
    let text = cleanName(base, '')
      .replace(/\.(mp4|webm|mov|m4v|mkv|avi|ogv|flv|3gp|m3u8|mpd)$/i, '')
      .replace(/_当前帧$/i, '')
      .replace(/\.png$/i, '');
    if (!text) text = 'video';
    return text + '_当前帧.png';
  }

  // 抽一帧：canvas.drawImage 拿到的是视频原始分辨率的整帧。
  // 跨域视频没开 CORS 时 canvas 被污染，toDataURL 会抛 SecurityError —— 这时把
  // 播放器在视口里的矩形报回去，后台改用 captureVisibleTab 截屏 + 裁剪。
  function grabVideoFrame(video) {
    if (!video) return { ok: false, error: '找不到这个视频了（页面可能刷新过）' };
    if (video.mediaKeys || video.webkitKeys) return { ok: false, error: '当前视频受保护，不能抓取' };
    const w = video.videoWidth || 0;
    const h = video.videoHeight || 0;
    if (w < 2 || h < 2) return { ok: false, error: '视频还没出画面，先让它播一下再抓' };
    try {
      const canvas = document.createElement('canvas');
      canvas.width = w;
      canvas.height = h;
      const ctx = canvas.getContext('2d');
      ctx.drawImage(video, 0, 0, w, h);
      const dataUrl = canvas.toDataURL('image/png');
      if (!dataUrl || dataUrl.length < 200) return { ok: false, error: '这一帧是空的' };
      return { ok: true, dataUrl, width: w, height: h };
    } catch (error) {
      const rect = video.getBoundingClientRect();
      let win = window, x = rect.left, y = rect.top;
      while (win !== win.top) {
        const host = win.frameElement;
        if (!host) return { ok: false, error: '跨域嵌入的视频无法安全定位，请打开播放器原页面后再试' };
        const box = host.getBoundingClientRect();
        if (Math.abs(box.width - host.offsetWidth) > 1 || Math.abs(box.height - host.offsetHeight) > 1)
          return { ok: false, error: '嵌入播放器已缩放，请打开播放器原页面后再试' };
        x += box.left + host.clientLeft;
        y += box.top + host.clientTop;
        win = win.parent;
      }
      if (rect.width < 8 || rect.height < 8) return { ok: false, error: '视频还没显示出来' };
      return {
        ok: false, tainted: true,
        error: '这个视频跨域，浏览器不允许直接读画面像素',
        rect: { x, y, width: rect.width, height: rect.height },
      };
    }
  }

  async function cropFrame(dataUrl, rect) {
    const image = await new Promise((resolve, reject) => {
      const img = new Image();
      img.onload = () => resolve(img);
      img.onerror = () => reject(new Error('截图解码失败'));
      img.src = dataUrl;
    });
    const vw = window.innerWidth || 1;
    const vh = window.innerHeight || 1;
    const left = Math.max(0, Math.min(vw, rect.x || 0));
    const top = Math.max(0, Math.min(vh, rect.y || 0));
    const right = Math.max(0, Math.min(vw, (rect.x || 0) + (rect.width || 0)));
    const bottom = Math.max(0, Math.min(vh, (rect.y || 0) + (rect.height || 0)));
    if (right - left < 4 || bottom - top < 4) throw new Error('视频不在窗口的可视区域里');
    const sx = Math.round(left * image.naturalWidth / vw);
    const sy = Math.round(top * image.naturalHeight / vh);
    const sw = Math.max(1, Math.min(image.naturalWidth - sx, Math.round((right - left) * image.naturalWidth / vw)));
    const sh = Math.max(1, Math.min(image.naturalHeight - sy, Math.round((bottom - top) * image.naturalHeight / vh)));
    const canvas = document.createElement('canvas');
    canvas.width = sw;
    canvas.height = sh;
    const ctx = canvas.getContext('2d');
    ctx.drawImage(image, sx, sy, sw, sh, 0, 0, sw, sh);
    return { ok: true, dataUrl: canvas.toDataURL('image/png'), width: sw, height: sh };
  }

  // 在时间线中按视频所在帖子定位，避免把当前网址误当成另一条帖子的地址。
  function xPost(video) {
    const onX = host => /^(?:(?:www|mobile)\.)?(?:twitter|x)\.com$/i.test(host);
    if (!onX(location.hostname) || video.mediaKeys || video.webkitKeys) return null;
    const article = video.closest('article,[data-testid="tweet"]');
    const parse = href => {
      if (!href) return null;
      const url = new URL(href, document.baseURI);
      const match = /^\/(?:[\w]+\/status|i\/web\/status)\/([1-9]\d{0,19})(?:\/video\/([1-4]))?\/?$/.exec(url.pathname);
      return match && onX(url.hostname) ? { status: match[1], index: Number(match[2] || 0) } : null;
    };
    const wrapped = parse(video.closest('a[href]')?.href);
    const stamp = parse(article?.querySelector('time')?.closest('a[href]')?.href);
    const current = parse(location.href);
    const post = wrapped || stamp || parse(article?.querySelector('a[href*="/status/"]')?.href)
      || (!article && current);
    if (!post) return null;
    const videos = article ? [...article.querySelectorAll('video')] : [];
    if (!post.index && !article && document.querySelectorAll('video').length > 1) return null;
    if (!post.index && current?.status === post.status && videos.length <= 1) post.index = current.index;
    if (!post.index) post.index = Math.max(1, videos.indexOf(video) + 1);
    return post.index <= 4 ? post : null;
  }



  function itemFromVideo(video) {
    const post = xPost(video);
    if (post) {
      return { kind: 'video', source: 'x-post', post, videoId: videoHandle(video),
        name: 'X_' + post.status + '_' + post.index + '.mp4', previewUrl: video.poster || '',
        width: video.videoWidth, height: video.videoHeight, pageUrl: location.href };
    }
    const label = cleanName(video.getAttribute('title') || video.getAttribute('aria-label'), '');
    const direct = videoDownloadable(video);
    if (direct.ok) {
      const src = videoSource(video);
      const url = absUrl(src);
      // blob: 地址里没有文件名（末段是 UUID），名字优先用标题 / 页面标题
      const fallback = src.startsWith('blob:')
        ? cleanName(document.title, 'video')
        : nameFromUrl(url, 'video.mp4');
      return {
        kind: 'video', source: 'video', url, previewUrl: video.poster || '',
        name: cleanName(label, fallback),
        width: video.videoWidth || 0, height: video.videoHeight || 0,
        // 直接下失败时（防盗链 / 其实是伪装流）后台拿它兜底抓当前帧。
        videoId: videoHandle(video),
        pageUrl: location.href, referer: location.href,
      };
    }
    return videoFrameItem(video);
  }

  function backgroundUrl(el) {
    let node = el;
    for (let depth = 0; node && node.nodeType === 1 && depth < 5; depth += 1, node = node.parentElement) {
      let bg = '';
      try { bg = getComputedStyle(node).backgroundImage; } catch (error) { bg = ''; }
      if (!bg || bg === 'none') continue;
      const match = /url\((['"]?)(.*?)\1\)/i.exec(bg);
      if (!match) continue;
      let url = (match[2] || '').trim();
      if (!url) continue;
      if (url.startsWith('data:') && url.length < 2048) continue;
      return url;
    }
    return '';
  }

  // ---------------------------------------------------------------------
  // 元素 → 抓取项（右键识别 / 悬停按钮共用）
  // ---------------------------------------------------------------------

  function itemFromImg(img) {
    const src = imageSource(img);
    if (!isUsefulUrl(src)) return { error: '这张图片还没有可下载的地址' };
    if (src.startsWith('data:') && src.length < 150) return { error: '这张图片只是很小的占位图' };
    const url = absUrl(src);
    const kind = guessKindFromUrl(url) === 'svg' ? 'svg' : 'image';
    return {
      kind,
      source: 'img',
      url,
      name: cleanName(img.alt || img.getAttribute('title'), nameFromUrl(url, kind === 'svg' ? 'image.svg' : 'image')),
      width: img.naturalWidth || Math.round(img.getBoundingClientRect().width) || 0,
      height: img.naturalHeight || Math.round(img.getBoundingClientRect().height) || 0,
      pageUrl: location.href,
      referer: location.href,
    };
  }

  function describeElement(target) {
    let el = target;
    if (el && el.nodeType !== 1) el = el.parentElement;
    if (!el) return { error: '没有识别到元素' };
    if (el.id === 'cubby-capture-root' || (el.closest && el.closest('#cubby-capture-root'))) {
      return { error: '这是 Cubby 自己的界面' };
    }
    // 1) 内联 SVG（<svg> 自身或里面的 path / g / text）
    const svg = el.closest ? el.closest('svg') : null;
    if (svg) {
      const content = serializeSvg(svg);
      if (!content) return { error: '这个 SVG 无法序列化' };
      const rect = svg.getBoundingClientRect();
      return {
        kind: 'svg', source: 'svg', inline: true, content, name: svgName(svg),
        width: Math.round(rect.width), height: Math.round(rect.height),
        pageUrl: location.href, referer: location.href,
      };
    }
    // 2) <img> / <picture>
    const img = el.closest ? el.closest('img') : null;
    if (img) return itemFromImg(img);
    const picture = el.closest ? el.closest('picture') : null;
    if (picture && picture.querySelector('img')) return itemFromImg(picture.querySelector('img'));
    // 3) <video>
    let video = el.closest ? el.closest('video') : null;
    if (!video && el.tagName === 'SOURCE' && el.parentElement) video = el.parentElement.closest('video');
    if (video) return itemFromVideo(video);
    // 4) <audio>
    let audio = el.closest ? el.closest('audio') : null;
    if (!audio && el.tagName === 'SOURCE' && el.parentElement) audio = el.parentElement.closest('audio');
    if (audio) {
      const src = mediaSrc(audio);
      if (!src) return { error: '这个音频还没有可下载的地址' };
      return {
        kind: 'audio', source: 'audio', url: absUrl(src),
        name: cleanName(audio.getAttribute('title') || audio.getAttribute('aria-label'), nameFromUrl(src, 'audio.mp3')),
        pageUrl: location.href, referer: location.href,
      };
    }
    // 5) <canvas>
    const canvas = el.closest ? el.closest('canvas') : null;
    if (canvas) {
      try {
        const dataUrl = canvas.toDataURL('image/png');
        if (!dataUrl || dataUrl.length < 100) return { error: '画布是空的' };
        return {
          kind: 'image', source: 'canvas', dataUrl,
          name: `canvas_${canvas.width}x${canvas.height}.png`,
          width: canvas.width, height: canvas.height,
          pageUrl: location.href, referer: location.href,
        };
      } catch (error) {
        return { error: '画布内容受跨域保护，无法导出' };
      }
    }
    // 6) <object> / <embed>
    const embed = el.closest ? el.closest('object,embed') : null;
    if (embed) {
      const src = embed.getAttribute('data') || embed.getAttribute('src') || '';
      if (isUsefulUrl(src)) {
        const url = absUrl(src);
        const kind = guessKindFromUrl(url) || 'auto';
        return { kind, source: 'embed', url, name: nameFromUrl(url, 'embed'), pageUrl: location.href, referer: location.href };
      }
    }
    // 7) <a href>
    const anchor = el.closest ? el.closest('a[href]') : null;
    if (anchor) {
      const href = anchor.href;
      if (isUsefulUrl(href)) {
        const kind = guessKindFromUrl(href) || 'auto';
        return {
          kind, source: 'link', url: absUrl(href),
          name: cleanName(anchor.getAttribute('download') || anchor.textContent, nameFromUrl(href, 'link')),
          pageUrl: location.href, referer: location.href,
        };
      }
    }
    // 8) 背景图（自身或祖先）
    const bg = backgroundUrl(el);
    if (bg) {
      const url = absUrl(bg);
      const kind = guessKindFromUrl(url) === 'svg' ? 'svg' : 'image';
      return { kind, source: 'background', url, name: nameFromUrl(url, kind === 'svg' ? 'background.svg' : 'background'), pageUrl: location.href, referer: location.href };
    }
    // 9) 右键点在容器上：容器里只有一张图/一个视频，也认
    if (el.querySelector) {
      const child = el.querySelector('img,svg,video,audio,canvas');
      if (child && child !== el) return describeElement(child);
    }
    return { error: '没有在右键位置识别到可保存的图片、SVG、音频或视频' };
  }

  // ---------------------------------------------------------------------
  // 扫描整个页面
  // ---------------------------------------------------------------------

  function scanPage() {
    const items = [];
    const seen = new Set();
    const add = (item) => {
      if (!item || items.length >= MAX_ITEMS) return;
      let key;
      if (item.inline) key = `svg:${item.content}`;
      else if (item.dataUrl) key = `data:${item.kind}:${item.dataUrl.slice(0, 160)}:${item.dataUrl.length}`;
      else if (item.url) key = `${item.kind}:${item.url}`;
      else if (item.post) key = 'x:' + item.post.status + ':' + item.post.index;
      else if (item.videoId) key = `frame:${item.videoId}`;
      else return;
      if (seen.has(key)) return;
      seen.add(key);
      item.id = `cubby-${++state.seq}`;
      item.pageUrl = location.href;
      item.referer = location.href;
      if (item.inline && !item.previewUrl) {
        item.previewUrl = 'data:image/svg+xml;charset=utf-8,' + encodeURIComponent(item.content);
      }
      if (item.dataUrl && !item.previewUrl) item.previewUrl = item.dataUrl;
      items.push(item);
    };

    // 先扫描视频，避免长列表里的缩略图和图标耗尽上限。
    scanVideos(add);
    document.querySelectorAll('img').forEach(img => {
      const item = itemFromImg(img);
      if (!item.error) add(item);
    });
    document.querySelectorAll('[data-background], [data-bg], [data-background-image]').forEach(node => {
      const src = node.dataset.background || node.dataset.bg || node.dataset.backgroundImage;
      if (!src || !/^(?:https?:|\/)/i.test(src) || fileVideo(src)) return;
      const url = absUrl(src);
      add({ kind: 'image', source: 'background', url, name: nameFromUrl(url, 'image') });
    });

    // 2) CSS 背景图
    let scanned = 0;
    document.querySelectorAll('body *').forEach((el) => {
      if (scanned >= 5000 || items.length >= MAX_ITEMS) return;
      scanned += 1;
      let bg = '';
      try { bg = getComputedStyle(el).backgroundImage; } catch (error) { return; }
      if (!bg || bg === 'none') return;
      const regex = /url\((['"]?)(.*?)\1\)/gi;
      let match;
      while ((match = regex.exec(bg))) {
        let raw = (match[2] || '').trim();
        if (!raw) continue;
        if (raw.startsWith('data:') && raw.length < 2048) continue;
        const url = absUrl(raw);
        const kind = guessKindFromUrl(url) === 'svg' ? 'svg' : 'image';
        add({ kind, source: 'background', url, name: nameFromUrl(url, kind === 'svg' ? 'background.svg' : 'background') });
      }
    });

    // 3) 内联 SVG
    document.querySelectorAll('svg').forEach((svg) => {
      if (items.length >= MAX_ITEMS) return;
      if (svg.parentElement && svg.parentElement.closest('svg')) return; // 只看最外层
      const rect = svg.getBoundingClientRect();
      if (rect.width < 16 && rect.height < 16) return;
      const content = serializeSvg(svg);
      if (!content || content.length < 30) return;
      add({
        kind: 'svg', source: 'svg', inline: true, content, name: svgName(svg),
        width: Math.round(rect.width), height: Math.round(rect.height),
      });
    });

    // 5) <audio>
    document.querySelectorAll('audio').forEach((audio) => {
      const src = mediaSrc(audio);
      if (!isUsefulUrl(src)) return;
      const url = absUrl(src);
      add({
        kind: 'audio', source: 'audio', url,
        name: cleanName(audio.getAttribute('title') || audio.getAttribute('aria-label'), nameFromUrl(url, 'audio.mp3')),
      });
    });

    // 6) <canvas>
    document.querySelectorAll('canvas').forEach((canvas) => {
      if (items.length >= MAX_ITEMS) return;
      const rect = canvas.getBoundingClientRect();
      if (rect.width < 16 && rect.height < 16) return;
      try {
        const dataUrl = canvas.toDataURL('image/png');
        if (dataUrl && dataUrl.length > 100) {
          add({
            kind: 'image', source: 'canvas', dataUrl,
            name: `canvas_${canvas.width}x${canvas.height}.png`,
            width: canvas.width, height: canvas.height,
          });
        }
      } catch (error) { /* 跨域画布读不了，跳过 */ }
    });

    // 7) 指向媒体文件的链接
    let links = 0;
    document.querySelectorAll('a[href]').forEach((anchor) => {
      if (links >= 3000 || items.length >= MAX_ITEMS) return;
      links += 1;
      const href = anchor.href;
      if (!isUsefulUrl(href)) return;
      const kind = guessKindFromUrl(href);
      if (!kind) return;
      add({
        kind, source: 'link', url: absUrl(href),
        name: cleanName(anchor.getAttribute('download') || anchor.textContent, nameFromUrl(href, kind === 'svg' ? 'link.svg' : 'link')),
      });
    });

    // 8) og:image 页面封面
    const og = document.querySelector('meta[property="og:image"], meta[name="og:image"], meta[name="twitter:image"]');
    if (og) {
      const content = og.getAttribute('content') || '';
      if (isUsefulUrl(content)) {
        const url = absUrl(content);
        const kind = guessKindFromUrl(url) === 'svg' ? 'svg' : 'image';
        add({ kind, source: 'meta', url, name: nameFromUrl(url, 'og-image') });
      }
    }

    return items;
  }

  // ---------------------------------------------------------------------
  // 与扩展后台通信
  // ---------------------------------------------------------------------

  async function blobToDataUrl(url) {
    const response = await fetch(url);
    if (!response.ok) throw new Error('HTTP ' + response.status);
    const blob = await response.blob();
    if (blob.size > 300 * 1024 * 1024) throw new Error('文件超过 300MB，无法通过浏览器转存');
    return await new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => resolve(String(reader.result));
      reader.onerror = () => reject(new Error('读取失败'));
      reader.readAsDataURL(blob);
    });
  }

  // Keep base64 below Chromium's message limit. Never transfer an opaque or partial response.
  async function readPlayerFile({ videoId, url }) {
    const video = videoRegistry.get(videoId);
    if (!video?.isConnected || video.mediaKeys || video.webkitKeys ||
        !/^https?:\/\//i.test(url) || absUrl(videoSource(video)) !== url || STREAM_MANIFEST.test(url)) {
      throw new Error('播放器已切换或视频受保护，无法转存');
    }
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), 25000);
    try {
      const response = await fetch(url, { mode: 'cors', credentials: 'same-origin', signal: controller.signal });
      const mime = (response.headers.get('content-type') || '').split(';')[0].trim().toLowerCase();
      if (response.status !== 200 || !/^video\/[a-z0-9.+-]+$/.test(mime) || !response.body) {
        throw new Error('服务器未提供完整视频（HTTP ' + response.status + '），请刷新作品页重新播放后再试');
      }
      const max = 40 * 1024 * 1024;
      const expected = Number(response.headers.get('content-length'));
      const tooBig = '直链被拒绝（403），浏览器备用转存上限为 40 MB';
      if (expected > max) throw new Error(tooBig);
      const reader = response.body.getReader();
      let total = 0;
      const parts = [];
      for (;;) {
        const {done, value} = await reader.read();
        if (done) break;
        total += value.byteLength;
        if (total > max) throw new Error(tooBig);
        parts.push(value);
      }
      if (!total || (expected && expected !== total)) throw new Error('视频数据不完整，未保存');
      const blob = new Blob(parts, { type: mime });
      const dataUrl = await new Promise((resolve, reject) => {
        const file = new FileReader();
        file.onload = () => resolve(file.result);
        file.onerror = () => reject(new Error('视频读取失败'));
        file.readAsDataURL(blob);
      });
      return { ok: true, mime, dataUrl };
    } finally {
      clearTimeout(timeout);
      controller.abort();
    }
  }

  async function requestCapture(item) {
    const payload = {
      kind: item.kind || 'auto',
      name: item.name || '',
      pageUrl: item.pageUrl || location.href,
      referer: item.referer || location.href,
      source: item.source || '',
    };
    if (item.videoId) payload.videoId = item.videoId;
    if (item.fileOnly) payload.fileOnly = true;
    if (item.post) {
      payload.post = item.post;
    } else if (item.inline && item.content) {
      payload.inline = true;
      payload.content = item.content;
      payload.mime = item.mime || 'image/svg+xml';
    } else if (item.frameOnly && item.videoId) {
      // 流媒体 / 加密视频：不带视频地址，交给后台现抓当前帧
      //（canvas 抽帧 → 跨域被污染就截屏裁剪）。
      payload.kind = 'image';
      payload.frameOnly = true;
    } else if (item.dataUrl) {
      payload.dataUrl = item.dataUrl;
    } else if (item.url) {
      if (item.url.startsWith('blob:')) {
        try {
          payload.dataUrl = await blobToDataUrl(item.url);
        } catch (error) {
          // 读不出字节 = MSE 流（分段喂给 MediaSource 的 blob）：不报错，改抓当前帧。
          if (item.fileOnly) return { ok: false, error: '没有可直接保存的视频文件，可尝试录片段或存帧' };
          if (!item.videoId) return { ok: false, error: '读取 blob 失败：' + (error && error.message ? error.message : error) };
          payload.kind = 'image';
          payload.frameOnly = true;
          payload.blobFallback = true;
          payload.name = frameName(item.name || document.title);
        }
      } else {
        payload.url = item.url;
      }
    } else if (item.content) {
      payload.inline = true;
      payload.content = item.content;
    } else {
      return { ok: false, error: '这一项没有可保存的地址' };
    }
    try {
      const response = await chrome.runtime.sendMessage({ type: 'cubby-capture-one', item: payload });
      return response || { ok: false, error: '扩展后台没有响应' };
    } catch (error) {
      return { ok: false, error: String(error && error.message ? error.message : error) };
    }
  }

  function resultToast(result) {
    if (result && result.ok) {
      if (result.note) showToast(`${result.note}：${result.name}`, false);
      else showToast(result.dedup ? `Cubby：已有相同文件 ${result.name}` : `已保存到 Cubby「下载」：${result.name}`, false);
    } else {
      showToast('Cubby 保存失败：' + ((result && result.error) || '未知错误'), true);
    }
  }

  // ---------------------------------------------------------------------
  // Shadow DOM 界面：toast / 悬停按钮 / 抓取面板
  // ---------------------------------------------------------------------

  const ui = { host: null, shadow: null, toast: null, hover: null, panel: null, tabs: null, list: null, msg: null, save: null, all: null, sel: null, count: null, toastTimer: 0 };

  function ensureUi() {
    if (ui.host) {
      if (!ui.host.isConnected) document.documentElement.appendChild(ui.host);
      return ui;
    }
    const host = document.createElement('div');
    host.id = 'cubby-capture-root';
    host.style.cssText = 'all: initial; position: fixed; inset: 0; z-index: 2147483647; pointer-events: none;';
    const shadow = host.attachShadow({ mode: 'closed' });
    shadow.innerHTML = `
      <style>
        :host { all: initial; }
        * { box-sizing: border-box; }
        .toast {
          position: fixed; right: 18px; bottom: 18px; max-width: 380px;
          background: rgba(24, 25, 28, .96); color: #f2f3f5; border: 1px solid #3a3d42;
          padding: 10px 14px; border-radius: 10px; font: 13px/1.45 "Microsoft YaHei", "Segoe UI", sans-serif;
          box-shadow: 0 8px 24px rgba(0,0,0,.35); pointer-events: none; z-index: 3;
        }
        .toast.bad { border-color: #c0453d; color: #ffd6d2; }
        .toast[hidden] { display: none; }
        .hover {
          position: fixed; display: inline-flex; align-items: center; gap: 5px;
          height: 28px; padding: 0 10px; border-radius: 8px; border: 1px solid #4a4e56;
          background: rgba(28, 30, 34, .96); color: #eef0f3; cursor: pointer;
          font: 12px/1 "Microsoft YaHei", "Segoe UI", sans-serif; white-space: nowrap;
          box-shadow: 0 4px 14px rgba(0,0,0,.35); pointer-events: auto; z-index: 2;
        }
        .hover:hover { background: #3b6fd8; border-color: #5a8cf0; }
        .hover[hidden], .video-bar[hidden], .video-bar [hidden] { display: none; }
        .video-bar {
          display: flex; align-items: center; position: fixed; z-index: 2; pointer-events: auto;
          padding: 3px; gap: 2px; background: rgba(23,25,29,.88); border: 1px solid #ffffff32;
          box-shadow: 0 2px 9px #0003; backdrop-filter: blur(12px); border-radius: 10px;
          overflow-x: auto; scrollbar-width: none;
        }
        .video-bar button {
          color: #f2f4f8; border: 0; background: transparent; border-radius: 7px; padding: 0 8px;
          font: 500 12px/26px "Microsoft YaHei",system-ui,sans-serif; white-space: nowrap; cursor: pointer;
        }
        .video-bar button:hover, .video-bar button:focus-visible { background: #3479db; }
        .video-bar .active { background: #b63941; }
        .video-bar svg { vertical-align: -2px; margin-right: 4px; }
        .panel {
          position: fixed; right: 16px; top: 16px; width: 430px; max-width: calc(100vw - 32px);
          max-height: calc(100vh - 32px); display: flex; flex-direction: column;
          background: #1f2024; color: #e8eaee; border: 1px solid #3a3d44; border-radius: 12px;
          box-shadow: 0 16px 48px rgba(0,0,0,.5); overflow: hidden; pointer-events: auto; z-index: 1;
          font: 13px/1.4 "Microsoft YaHei", "Segoe UI", sans-serif;
        }
        .panel[hidden] { display: none; }
        .head { display: flex; align-items: center; gap: 8px; padding: 10px 12px; border-bottom: 1px solid #32353b; }
        .title { flex: 1; font-weight: 600; font-size: 13.5px; }
        .count { color: #9aa1ab; font-weight: 400; margin-left: 4px; }
        .close { border: 0; background: transparent; color: #9aa1ab; font-size: 14px; cursor: pointer; padding: 2px 6px; border-radius: 6px; }
        .close:hover { background: #33363d; color: #fff; }
        .tabs { display: flex; gap: 4px; padding: 8px 12px 0; flex-wrap: wrap; }
        .tab {
          border: 1px solid transparent; background: #2a2c31; color: #b7bcc5; border-radius: 7px;
          padding: 4px 9px; font-size: 12px; cursor: pointer; font-family: inherit;
        }
        .tab.on { background: #3b6fd8; color: #fff; }
        .tab:hover:not(.on) { background: #34373d; }
        .tools { display: flex; align-items: center; gap: 10px; padding: 8px 12px; color: #b7bcc5; font-size: 12px; }
        .tools label { display: inline-flex; align-items: center; gap: 5px; cursor: pointer; }
        .tools .sel { margin-left: auto; color: #8f96a1; }
        .list { flex: 1; min-height: 80px; overflow-y: auto; padding: 0 8px 8px; }
        .empty { padding: 26px 12px; text-align: center; color: #8f96a1; }
        .row {
          display: flex; align-items: center; gap: 9px; padding: 6px 6px; border-radius: 8px; cursor: pointer;
          border: 1px solid transparent;
        }
        .row:hover { background: #2a2c31; }
        .row.on { background: #252c3c; border-color: #2f446d; }
        .row.ok { border-color: #2c6b45; }
        .row.fail { border-color: #7a3a36; }
        .row input { flex-shrink: 0; width: 15px; height: 15px; accent-color: #3b6fd8; margin: 0; }
        .thumb {
          flex-shrink: 0; width: 46px; height: 46px; border-radius: 6px; background: #2a2c31;
          display: flex; align-items: center; justify-content: center; overflow: hidden;
          color: #9aa1ab; font-size: 18px;
        }
        .thumb img { width: 100%; height: 100%; object-fit: contain; display: block; }
        .info { flex: 1; min-width: 0; }
        .name { font-size: 12.5px; color: #e8eaee; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
        .meta { font-size: 11px; color: #8f96a1; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; margin-top: 2px; }
        .msg { padding: 7px 12px; border-top: 1px solid #32353b; font-size: 12px; color: #b7bcc5; min-height: 30px; word-break: break-all; }
        .foot { display: flex; justify-content: flex-end; padding: 8px 12px; border-top: 1px solid #32353b; }
        .save {
          border: 0; border-radius: 8px; background: #3b6fd8; color: #fff; padding: 7px 16px;
          font: 600 12.5px "Microsoft YaHei", "Segoe UI", sans-serif; cursor: pointer;
        }
        .save:hover { background: #4b7ee6; }
        .save:disabled { opacity: .5; cursor: default; }
      </style>
      <div class="toast" hidden></div>
      <button class="hover" hidden type="button"><span>⬇</span><span>保存到 Cubby</span></button>
      <div class="video-bar" role="group" aria-label="Cubby 视频抓取" hidden>
        <button type="button" data-action="save" title="保存视频文件到 Cubby"><svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><path d="M8 2v8m-3-3 3 3 3-3M2 10v3h12v-3"/></svg>存视频</button>
        <button type="button" data-action="record" title="录制播放片段到 Cubby，单段最多 32 MB">录片段</button>
        <button type="button" data-action="frame" title="保存当前画面为 PNG 到 Cubby">存帧</button>
      </div>
      <div class="panel" hidden>
        <div class="head"><div class="title">Cubby 抓取<span class="count"></span></div><button class="close" type="button" title="关闭">✕</button></div>
        <div class="tabs"></div>
        <div class="tools"><label><input type="checkbox" class="all" checked> 全选</label><span class="sel"></span></div>
        <div class="list"></div>
        <div class="msg"></div>
        <div class="foot"><button class="save" type="button">保存所选</button></div>
      </div>
    `;
    ui.host = host;
    ui.shadow = shadow;
    ui.toast = shadow.querySelector('.toast');
    ui.hover = shadow.querySelector('.hover');
    ui.videoBar = shadow.querySelector('.video-bar');
    bindVideoBar();
    ui.panel = shadow.querySelector('.panel');
    ui.tabs = shadow.querySelector('.tabs');
    ui.list = shadow.querySelector('.list');
    ui.msg = shadow.querySelector('.msg');
    ui.save = shadow.querySelector('.save');
    ui.all = shadow.querySelector('.all');
    ui.sel = shadow.querySelector('.sel');
    ui.count = shadow.querySelector('.count');

    ui.hover.addEventListener('mousedown', (event) => { event.stopPropagation(); event.preventDefault(); });
    ui.hover.addEventListener('click', (event) => {
      event.stopPropagation();
      event.preventDefault();
      saveHovered();
    });
    // 悬停按钮上右键 = 打开整页抓取面板（右键一级菜单被浏览器限制成一项，
    // 批量抓取从这条路进）。
    ui.hover.addEventListener('contextmenu', (event) => {
      event.stopPropagation();
      event.preventDefault();
      openPanel();
    });
    shadow.querySelector('.close').addEventListener('click', closePanel);
    ui.save.addEventListener('click', saveSelected);
    ui.all.addEventListener('change', () => {
      const visible = visibleItems();
      if (ui.all.checked) visible.forEach((item) => state.selected.add(item.id));
      else visible.forEach((item) => state.selected.delete(item.id));
      renderPanel();
    });
    ui.tabs.addEventListener('click', (event) => {
      const button = event.target.closest('.tab');
      if (!button) return;
      state.tab = button.dataset.tab || 'all';
      renderPanel();
    });
    ui.list.addEventListener('click', (event) => {
      const row = event.target.closest('.row');
      if (!row) return;
      const id = row.dataset.id;
      if (!id) return;
      if (state.selected.has(id)) state.selected.delete(id);
      else state.selected.add(id);
      renderPanel();
    });
    ui.list.addEventListener('dblclick', (event) => {
      const row = event.target.closest('.row');
      if (!row) return;
      const item = state.items.find((entry) => entry.id === row.dataset.id);
      if (item) saveOne(item);
    });

    const root = document.fullscreenElement;
    (root && root.tagName !== 'VIDEO' ? root : document.documentElement).appendChild(host);
    return ui;
  }

  function showToast(text, bad) {
    ensureUi();
    ui.toast.textContent = text;
    ui.toast.classList.toggle('bad', !!bad);
    ui.toast.hidden = false;
    clearTimeout(ui.toastTimer);
    ui.toastTimer = setTimeout(() => { if (ui.toast) ui.toast.hidden = true; }, 3200);
  }

  function restoreCaptureUi() {
    clearTimeout(ui.restoreTimer);
    if (ui.host) ui.host.style.visibility = '';
  }

  function hideHoverButton() {
    if (ui.hover) ui.hover.hidden = true;
    if (ui.videoBar && !recording) ui.videoBar.hidden = true;
  }

  function visibleItems() {
    if (state.tab === 'all') return state.items;
    return state.items.filter((item) => item.kind === state.tab);
  }

  function setMsg(text) {
    if (ui.msg) ui.msg.textContent = text;
  }

  function renderPanel() {
    if (!ui.panel || ui.panel.hidden) return;
    const visible = visibleItems();
    const counts = { all: state.items.length, image: 0, svg: 0, video: 0, audio: 0 };
    state.items.forEach((item) => { if (counts[item.kind] !== undefined) counts[item.kind] += 1; });
    const tabs = [
      ['all', '全部'], ['image', '图片'], ['svg', 'SVG'], ['video', '视频'], ['audio', '音频'],
    ];
    ui.tabs.replaceChildren();
    tabs.forEach(([key, label]) => {
      const button = document.createElement('button');
      button.type = 'button';
      button.className = 'tab' + (state.tab === key ? ' on' : '');
      button.dataset.tab = key;
      button.textContent = `${label} ${counts[key] || 0}`;
      ui.tabs.appendChild(button);
    });
    ui.count.textContent = `（${state.items.length}）`;
    ui.list.replaceChildren();
    if (!visible.length) {
      const empty = document.createElement('div');
      empty.className = 'empty';
      empty.textContent = state.items.length ? '这个分类下没有素材' : '这个页面上没有找到可保存的图片、SVG、音频或视频';
      ui.list.appendChild(empty);
    }
    visible.forEach((item) => {
      const row = document.createElement('div');
      row.className = 'row' + (state.selected.has(item.id) ? ' on' : '') + (item._status ? ' ' + item._status : '');
      row.dataset.id = item.id;
      row.title = item._error || item.url || item.name || '';
      const check = document.createElement('input');
      check.type = 'checkbox';
      check.checked = state.selected.has(item.id);
      const thumb = document.createElement('div');
      thumb.className = 'thumb';
      const source = previewSrc(item);
      if (source && /^(https?:|data:|blob:)/i.test(source)) {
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
      ui.list.appendChild(row);
    });
    const selectedCount = state.items.filter((item) => state.selected.has(item.id)).length;
    ui.sel.textContent = `已选 ${selectedCount} / ${state.items.length}`;
    ui.all.checked = visible.length > 0 && visible.every((item) => state.selected.has(item.id));
    ui.save.disabled = state.saving || selectedCount === 0;
    ui.save.textContent = state.saving ? '正在保存…' : `保存所选（${selectedCount}）`;
  }

  async function openPanel() {
    ensureUi();
    state.panelOpen = true;
    ui.panel.hidden = false;
    hideHoverButton();
    setMsg('正在扫描页面…');
    state.items = [];
    state.selected = new Set();
    state.tab = 'all';
    renderPanel();
    await new Promise((resolve) => requestAnimationFrame(resolve));
    let items = [];
    try { items = scanPage() || []; } catch (error) { items = []; }
    state.items = items;
    state.selected = new Set(items.map((item) => item.id));
    renderPanel();
    setMsg(items.length ? `共找到 ${items.length} 项素材，勾选后点「保存所选」` : '这个页面上没有找到可保存的图片、SVG、音频或视频');
  }

  function closePanel() {
    state.panelOpen = false;
    if (ui.panel) ui.panel.hidden = true;
    refreshHover();
  }

  async function saveHovered() {
    const el = state.hoverEl;
    hideHoverButton();
    if (!el) return;
    const item = describeElement(el);
    if (item.error) {
      showToast('Cubby：' + item.error, true);
      return;
    }
    showToast(`正在保存到 Cubby：${item.name || '素材'}…`, false);
    const result = await requestCapture(item);
    resultToast(result);
  }

  async function saveOne(item) {
    if (!item || state.saving) return;
    setMsg(`正在保存：${item.name || ''}`);
    const result = await requestCapture(item);
    if (result && result.ok) item._status = result.queued ? 'queued' : 'ok';
    else { item._status = 'fail'; item._error = (result && result.error) || '未知错误'; }
    renderPanel();
    resultToast(result);
  }

  async function saveSelected() {
    if (state.saving) return;
    const targets = state.items.filter((item) => state.selected.has(item.id));
    if (!targets.length) { setMsg('先勾选要保存的素材'); return; }
    state.saving = true;
    renderPanel();
    let ok = 0, queued = 0;
    let dedup = 0;
    let fail = 0;
    let firstError = '';
    for (let index = 0; index < targets.length; index += 1) {
      const item = targets[index];
      setMsg(`正在保存 ${index + 1}/${targets.length}：${item.name || ''}`);
      const result = await requestCapture(item);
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
      renderPanel();
    }
    state.saving = false;
    renderPanel();
    const parts = [];
    if (queued) parts.push('已提交 ' + queued + ' 项到 Cubby 任务进度');
    if (ok) parts.push(`成功 ${ok} 项${dedup ? `（其中 ${dedup} 项已存在，未重复保存）` : ''}`);
    if (fail) parts.push(`失败 ${fail} 项：${firstError}`);
    const summary = parts.join('，');
    setMsg(summary);
    showToast('Cubby：' + summary, fail > 0);
  }

  // ---------------------------------------------------------------------
  // 悬停保存按钮
  // ---------------------------------------------------------------------

  function findHoverTarget(target) {
    if (!target || target.nodeType !== 1) return null;
    if (target.id === 'cubby-capture-root' || (target.closest && target.closest('#cubby-capture-root'))) return null;
    const svg = target.closest ? target.closest('svg') : null;
    if (svg) {
      const rect = svg.getBoundingClientRect();
      return rect.width >= 24 && rect.height >= 24 ? svg : null;
    }
    const img = target.closest ? target.closest('img') : null;
    if (img) {
      const rect = img.getBoundingClientRect();
      return rect.width >= 32 && rect.height >= 32 ? img : null;
    }
    const video = target.closest ? target.closest('video') : null;
    if (video) return video;
    const audio = target.closest ? target.closest('audio') : null;
    if (audio) return audio;
    const canvas = target.closest ? target.closest('canvas') : null;
    if (canvas) {
      const rect = canvas.getBoundingClientRect();
      return rect.width >= 32 && rect.height >= 32 ? canvas : null;
    }
    // 背景图块：只查自己与直接父级，避免每次移动都算一堆样式
    let node = target;
    for (let depth = 0; node && node.nodeType === 1 && depth < 2; depth += 1, node = node.parentElement) {
      let bg = '';
      try { bg = getComputedStyle(node).backgroundImage; } catch (error) { bg = ''; }
      if (bg && bg !== 'none' && /url\(/i.test(bg)) {
        const rect = node.getBoundingClientRect();
        if (rect.width >= 48 && rect.height >= 48) return node;
      }
    }
    return null;
  }

  // 播放器的封面、字幕、控制层经常位于 video 上方。按同一播放器内的可见区域命中。
  function hitMedia(move) {
    const { x, y, target } = move;
    const inside = el => {
      const r = el.getBoundingClientRect();
      return r.width >= 60 && r.height >= 42 && x >= r.left && x < r.right && y >= r.top && y < r.bottom
        && getComputedStyle(el).visibility !== 'hidden' && getComputedStyle(el).opacity !== '0';
    };
    const layer = document.elementsFromPoint?.(x, y) || [];
    const video = [target, ...layer].find(el => el.tagName === 'VIDEO' && inside(el));
    if (video) return video;
    let node = target;
    for (let depth = 0; node && node !== document.body && node !== document.documentElement && depth < 6; depth++, node = node.parentElement) {
      if (!inside(node)) continue;
      const player = node.querySelector('video') || node.shadowRoot?.querySelector('video');
      if (player && inside(player)) return player;
      if (node.matches(cardSelector) && (cardItem(node) || workLink(node))) return node;
      if (xpc && (node.matches('a[href]') || node.querySelector('a[href*="/a"]'))) {
        const image = [...node.querySelectorAll('img')].find(inside);
        if (image) return image;
      }
    }
    return layer.find(el => el.tagName === 'IMG' && inside(el)) || findHoverTarget(target);
  }

  let recording = null;
  function finishRecording() {
    if (recording && recording.recorder.state !== 'inactive') recording.recorder.stop();
  }

  function recordClip(video) {
    if (recording) { finishRecording(); return; }
    if (video.mediaKeys || video.webkitKeys || video.paused || !video.videoWidth) {
      showToast('请先播放允许录制的视频', true);
      return;
    }
    let stream;
    try {
      stream = video.captureStream();
      if (!stream.getVideoTracks().some(track => !track.muted)) throw new Error('没有可用视频轨道');
      const recorder = new MediaRecorder(stream, { mimeType: 'video/webm' });
      const session = { video, recorder };
      const chunks = [];
      let bytes = 0, failed = false;
      const name = cleanName(video.title || document.title, 'video') + '_clip.webm';
      recorder.ondataavailable = e => {
        if (!e.data.size) return;
        bytes += e.data.size;
        // Chromium 消息有大小上限，给 Base64 和 JSON 留出空间。
        if (bytes > 32 * 1024 * 1024) { if (recorder.state === 'recording') recorder.stop(); return; }
        chunks.push(e.data);
      };
      recorder.onerror = () => { failed = true; };
      recorder.onstop = async () => {
        video.removeEventListener('ended', finishRecording);
        video.removeEventListener('emptied', finishRecording);
        stream.getTracks().forEach(track => track.stop());
        recording = null;
        refreshHover();
        if (failed || !chunks.length) { showToast('录制失败，浏览器未提供可用画面', true); return; }
        const url = URL.createObjectURL(new Blob(chunks, { type: 'video/webm' }));
        try {
          const dataUrl = await blobToDataUrl(url);
          const result = await requestCapture({ kind: 'video', source: 'video', dataUrl, name });
          if (bytes > 32 * 1024 * 1024 && result.ok) result.note = '达到 32 MB 上限，已保存前段';
          resultToast(result);
        } catch (e) { showToast('保存片段失败：' + e.message, true); }
        finally { URL.revokeObjectURL(url); }
      };
      recorder.start(1000);
      recording = session;
      video.addEventListener('ended', finishRecording, { once: true });
      video.addEventListener('emptied', finishRecording, { once: true });
      refreshHover();
      showToast('正在录制播放内容，点击停止保存为 WebM，单段最多 32 MB', false);
    } catch {
      stream?.getTracks().forEach(track => track.stop());
      showToast('浏览器不允许录制这段视频，可以尝试存帧', true);
    }
  }

  function showVideoBar(target) {
    const video = target.tagName === 'VIDEO' ? target : null;
    const rect = target.getBoundingClientRect();
    const left = Math.max(0, rect.left), top = Math.max(0, rect.top);
    const width = Math.min(innerWidth, rect.right) - left;
    if (width < 64 || Math.min(innerHeight, rect.bottom) - top < 40) {
      if (recording) ui.videoBar.hidden = true;
      else hideHoverButton();
      return;
    }
    ensureUi();
    ui.hover.hidden = true;
    const bar = ui.videoBar;
    const post = video && xPost(video);
    const src = video && !post ? videoSource(video) : '';
    const work = !video && workLink(target);
    const drm = video && (video.mediaKeys || video.webkitKeys);
    const streaming = !!video && !post && (!src || src.startsWith('blob:') || STREAM_MANIFEST.test(src));
    const active = recording?.video === target;
    const save = bar.querySelector('[data-action="save"]');
    const frame = bar.querySelector('[data-action="frame"]');
    const record = bar.querySelector('[data-action="record"]');
    save.title = post ? '下载 X 视频，进度见 Cubby 任务进度' : work && !cardItem(target) ? '从作品详情页查找视频文件' : '保存视频文件到 Cubby';
    frame.textContent = work ? '存封面' : '存帧';
    frame.title = work ? '保存作品封面到 Cubby' : '保存当前画面为 PNG 到 Cubby';
    save.hidden = !!drm || (streaming && !src.startsWith('blob:')) || active;
    frame.hidden = (!video && !work?.tagName) || !!drm;
    record.hidden = !active && (!streaming || !!drm || !video?.captureStream || !window.MediaRecorder);
    record.textContent = active ? '● 停止并保存' : '录片段';
    record.classList.toggle('active', active);
    bar.hidden = save.hidden && frame.hidden && record.hidden;
    bar.style.left = Math.round(left + 8) + 'px';
    bar.style.top = Math.round(top + 8) + 'px';
    bar.style.maxWidth = (width - 12) + 'px';
    state.hoverEl = target;
  }

  function bindVideoBar() {
    const bar = ui.videoBar;
    for (const type of ['pointerdown', 'mousedown', 'dblclick']) bar.addEventListener(type, e => e.stopPropagation());
    bar.addEventListener('click', async event => {
      event.preventDefault();
      event.stopPropagation();
      const action = event.target.closest('button')?.dataset.action;
      const el = state.hoverEl;
      if (!action || !el?.isConnected || state.videoBusy) return;
      if (action === 'record') { recordClip(el); return; }
      const video = el.tagName === 'VIDEO';
      if (video && (el.mediaKeys || el.webkitKeys)) return;
      state.videoBusy = true;
      bar.hidden = true;
      ui.toast.hidden = true;
      try {
        let item;
        if (video) item = action === 'frame' ? videoFrameItem(el) : itemFromVideo(el);
        else if (action === 'frame') item = describeElement(workLink(el));
        else {
          item = cardItem(el);
          if (!item && workLink(el)) {
            showToast('正在查找作品的视频文件…', false);
            item = await resolveWork(el);
          }
        }
        if (!item || item.error || (action === 'save' && item.frameOnly)) {
          showToast(item?.error || '当前没有视频文件地址，请先播放或选择存帧', true); return;
        }
        item.fileOnly = action === 'save';
        resultToast(await requestCapture(item));
      } catch (error) {
        showToast('Cubby：' + error.message, true);
      } finally {
        state.videoBusy = false;
        refreshHover();
      }
    });
  }

  function updateHover() {
    const move = state.lastMove;
    if (state.videoBusy || state.panelOpen || !state.hoverEnabled) { hideHoverButton(); return; }
    if (recording) {
      if (!recording.video.isConnected) { finishRecording(); return; }
      showVideoBar(recording.video);
      if (ui.videoBar.hidden) {
        ui.videoBar.hidden = false;
        ui.videoBar.style.left = ui.videoBar.style.top = '8px';
        ui.videoBar.style.maxWidth = 'none';
        ui.videoBar.querySelector('[data-action="save"]').hidden = true;
        ui.videoBar.querySelector('[data-action="frame"]').hidden = true;
        const stop = ui.videoBar.querySelector('[data-action="record"]');
        stop.hidden = false;
        stop.textContent = '● 停止并保存';
      }
      return;
    }
    if (!move) { hideHoverButton(); return; }
    const target = hitMedia(move);
    state.hoverEl = target;
    if (!target?.isConnected) { hideHoverButton(); return; }
    if (target.tagName === 'VIDEO' || (target.matches(cardSelector) && (cardItem(target) || workLink(target)))) {
      showVideoBar(target);
      return;
    }
    ensureUi();
    ui.videoBar.hidden = true;
    const rect = target.getBoundingClientRect();
    ui.hover.hidden = false;
    ui.hover.style.left = Math.min(Math.max(8, rect.left + 8), Math.max(8, innerWidth - 140)) + 'px';
    ui.hover.style.top = Math.min(Math.max(8, rect.top + 8), Math.max(8, innerHeight - 40)) + 'px';
  }

  function refreshHover() {
    if (state.moveRaf) return;
    state.moveRaf = requestAnimationFrame(() => {
      state.moveRaf = 0;
      updateHover();
    });
  }

  document.addEventListener('mousemove', event => {
    if (event.target === ui.host || !state.hoverEnabled || state.panelOpen) return;
    state.lastMove = { x: event.clientX, y: event.clientY, target: event.composedPath()[0] };
    refreshHover();
  }, true);
  document.addEventListener('mouseleave', () => {
    state.lastMove = null;
    if (!recording) hideHoverButton();
  });
  function refreshPosition() {
    const move = state.lastMove;
    if (move) {
      const target = document.elementFromPoint(move.x, move.y);
      if (target && target !== ui.host) move.target = target;
    }
    if (move || recording) refreshHover();
  }
  window.addEventListener('scroll', refreshPosition, true);
  window.addEventListener('resize', refreshPosition);
  for (const type of ['loadedmetadata', 'playing', 'emptied', 'loadeddata']) {
    document.addEventListener(type, e => {
      if (e.target.tagName === 'VIDEO') refreshPosition();
    }, true);
  }
  document.addEventListener('fullscreenchange', () => {
    const root = document.fullscreenElement || document.documentElement;
    if (ui.host && root.tagName !== 'VIDEO') root.appendChild(ui.host);
    refreshPosition();
  });
  window.addEventListener('pagehide', finishRecording);



  document.addEventListener('contextmenu', (event) => {
    state.lastContextTarget = event.target;
  }, true);

  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && state.panelOpen) {
      closePanel();
      return;
    }
    // Alt+S：打开整页抓取面板。
    // 右键一级菜单被浏览器限制成只有一项（「保存到 Cubby」），批量抓取
    // 改由这个快捷键 / 工具栏弹窗 / 悬停按钮右键进入。
    if (event.altKey && (event.key === 's' || event.key === 'S')) {
      event.preventDefault();
      openPanel();
    }
  }, true);

  // 悬停按钮开关（弹窗里改）
  try {
    chrome.storage.local.get({ hoverButton: true }, (value) => {
      state.hoverEnabled = value.hoverButton !== false;
    });
    chrome.storage.onChanged.addListener((changes, area) => {
      if (area === 'local' && changes.hoverButton) {
        state.hoverEnabled = changes.hoverButton.newValue !== false;
        if (!state.hoverEnabled) { finishRecording(); hideHoverButton(); }
      }
    });
  } catch (error) { /* ignore */ }

  // 给弹窗 / 后台注入扫描用
  window.__cubbyScanMedia = scanPage;

  chrome.runtime.onMessage.addListener((message, sender, sendResponse) => {
    if (!message || !message.type) return undefined;
    if (message.type === 'cubby-open-panel') {
      openPanel();
      sendResponse({ ok: true });
      return undefined;
    }
    if (message.type === 'cubby-save-element') {
      (async () => {
        const target = state.lastContextTarget || document.activeElement;
        const item = describeElement(target);
        if (item.error) {
          showToast('Cubby：' + item.error, true);
          sendResponse({ ok: false, error: item.error });
          return;
        }
        showToast(`正在保存到 Cubby：${item.name || '素材'}…`, false);
        const result = await requestCapture(item);
        resultToast(result);
        sendResponse({ ok: !!(result && result.ok), result });
      })();
      return true;
    }
    if (message.type === 'cubby-read-player') {
      readPlayerFile(message).then(sendResponse).catch(e => sendResponse({
        ok: false, error: e.name === 'Error' ? e.message : '视频直链被拒绝（403），请刷新作品页并重新播放，或使用录片段'
      }));
      return true;
    }
    if (message.type === 'cubby-blob') {
      blobToDataUrl(message.url)
        .then((dataUrl) => sendResponse({ ok: true, dataUrl }))
        .catch((error) => sendResponse({ ok: false, error: String(error && error.message ? error.message : error) }));
      return true;
    }
    // 抓视频当前帧（后台 `cubby-capture-frame` 流程用）：canvas 抽帧，失败时把播放器矩形报回去。
    if (message.type === 'cubby-video-frame') {
      const frame = grabVideoFrame(videoById(message.videoId));
      if (!frame.tainted || !ui.host) { sendResponse(frame); return undefined; }
      ui.host.style.visibility = 'hidden';
      clearTimeout(ui.restoreTimer);
      ui.restoreTimer = setTimeout(restoreCaptureUi, 3000);
      requestAnimationFrame(() => requestAnimationFrame(() => sendResponse(frame)));
      return true;
    }
    if (message.type === 'cubby-restore-ui') {
      restoreCaptureUi();
      sendResponse({ ok: true });
      return undefined;
    }
    // 跨域视频兜底：后台截了整页可见区域，这里按视频矩形裁成一张图。
    if (message.type === 'cubby-crop-frame') {
      cropFrame(message.dataUrl, message.rect || {})
        .then((result) => sendResponse(result))
        .catch((error) => sendResponse({ ok: false, error: String(error && error.message ? error.message : error) }));
      return true;
    }
    if (message.type === 'cubby-toast') {
      showToast(message.text || '', !!message.bad);
      sendResponse({ ok: true });
      return undefined;
    }
    if (message.type === 'cubby-ping') {
      sendResponse({ ok: true });
      return undefined;
    }
    return undefined;
  });
})();
