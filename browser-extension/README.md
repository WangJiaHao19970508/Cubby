# Cubby 网页素材抓取（浏览器扩展）

类似 Eagle 的浏览器抓取扩展：把网页上的 **图片、SVG、音频、视频** 保存到 Cubby 收藏夹的 **「下载」** 分类里。
播放器左上角支持保存文件、存帧和录制允许的片段。仅保存有权使用的内容。

> 适用浏览器：Microsoft Edge / Google Chrome（Manifest V3）；Firefox / Safari 的安装步骤见文末。

## 安装

**推荐做法（Cubby 桌面端里一键搞定）**

1. 打开 Cubby → 设置 →「浏览器抓取」。
2. 点 **「安装到本机」** —— 扩展会被复制到固定目录 `%USERPROFILE%\.cubby\browser-extension`。
3. 点 **「打开 Edge 扩展页」**（或 Chrome / Firefox）。
4. 在扩展页打开右上角 **开发人员模式** → 点 **加载解压缩的扩展** →
   粘贴（Cubby 已经帮你复制好了）`%USERPROFILE%\.cubby\browser-extension`。
5. 刷新一下已经打开的网页，右键菜单和悬停按钮才会生效。

**手动做法**

1. 打开 `edge://extensions`（Edge）或 `chrome://extensions`（Chrome）。
2. 打开右上角 **开发人员模式**。
3. 点 **加载解压缩的扩展**，选择本文件夹（`browser-extension`）。
4. 把扩展固定到工具栏（可选）。安装后**刷新一下已经打开的网页**，右键菜单和悬停按钮才会生效。

> 为什么不能「双击就装」：Edge / Chrome 只允许商店扩展或管理员策略强制安装，
> 第三方扩展必须由用户手动确认一次。Cubby 能做的就是把文件摆到好找的位置并打开扩展页。

Cubby 启动后默认在 127.0.0.1:41596 监听。文件保存在当前资源管理配置目录的「下载」文件夹中。

## 使用方式

- **视频**　鼠标移入播放器，点击左上角的「存视频」或「存帧」。部分流媒体可手动「录片段」，点击停止后保存 WebM，单段最多 32 MB。
- **X 公开视频**　需 Cubby 0.1.335 或以上，使用本机独立的 [yt-dlp](https://github.com/yt-dlp/yt-dlp/releases/latest) 解析公开 MP4。官方 Windows 版 yt-dlp.exe 放在 %LOCALAPPDATA%\Cubby\tools 或 Cubby 程序旁的 tools 文件夹。只提交帖子编号和视频序号。到 Cubby 的「任务进度」查看下载进度。无需提供 X 登录信息，无法处理私密、登录限定或受保护的内容。
- **新片场**　作品卡片可存封面，有公开文件地址时可存视频。若详情页要求验证或需要播放，请打开作品正常播放后再使用视频按钮。
- **其他素材**　可在网页上右键保存到 Cubby。
- **整页批量抓取**：按 `Alt` + `S`，或在悬停出来的「⬇ 保存到 Cubby」按钮上点**右键**，
  或点工具栏 Cubby 图标弹窗里的「页面面板」；页面右上角会弹出抓取面板，
  按 全部 / 图片 / SVG / 视频 / 音频 分类列出素材，勾选后「保存所选」；双击某一项可单独保存。
- **悬停快捷保存**：鼠标停在图片、视频、SVG（或较大的背景图块）上，旁边出现「⬇ 保存到 Cubby」按钮，点一下即可。
  可在扩展弹窗的「设置与说明」里关闭。
- **工具栏弹窗**：点浏览器工具栏的 Cubby 图标，扫描当前页（包括 iframe）并批量保存；里面也能改端口、开关悬停按钮。

## 支持的内容

- `<img>`（含 `currentSrc` / `srcset` / 懒加载 `data-src`）、`<picture>`
- 内联 `<svg>`（序列化成独立 `.svg` 文件）与外部 `.svg` 链接
- `<video>` / `<source>`：
  - **能直接下的**（`src` 指向 mp4 / webm 这类普通视频文件、且没加密）→ 保存视频本体；
  - 分段流可以保存当前帧，浏览器允许时可手动录制。受保护内容无法抓取。
  - `poster` 封面仍单独作为图片收录。
- `<audio>` / `<source>`
- CSS `background-image`
- `<canvas>`（未受跨域污染时）
- `<object>` / `<embed>`、指向媒体文件的 `<a>` 链接、`og:image`
- `data:` / `base64` 内联资源

## 保存规则

- 文件名优先级：扩展传入的名字 → `Content-Disposition` → URL 最后一段 → `capture_<时间>`。
- 没有后缀或后缀是 `.php` 这类动态后缀时，按 `Content-Type` 补真实后缀；SVG 一律 `.svg`。
- 同名且内容相同 → 不重复保存（提示「已有相同文件」）。
- 同名但内容不同 → 自动加 `_1`、`_2`… 后缀，绝不覆盖已有文件。
- 下载会带上网页的 `Referer`、浏览器 `Cookie`、`User-Agent`，很多有防盗链的图/视频也能抓到。
- 网页链接如果返回的是 HTML（不是直接的媒体文件），会提示「链接指向的是网页」，不会把网页当图片存下来。

## 常见问题

- **右键菜单里看不到「保存到 Cubby」**：扩展没装好或页面没刷新。刷新页面；再到 `edge://extensions` 确认扩展已启用。
- **提示「未连接 Cubby」**：先打开 Cubby 桌面端。Cubby 在设置 →「浏览器抓取」里能看到服务状态和端口。
  端口被占用时 Cubby 会顺延（41596、41597…），扩展会自动往后探测，无需手动改；也可以手动在弹窗里改起始端口。
- **跨域视频存帧**　优先使用播放器画面，浏览器不允许读像素时尝试裁剪可见标签页。请保持播放器可见，必要时先点击工具栏的 Cubby 扩展图标。跨域嵌入且不能直接读取时，请打开原页面。
- **内联 SVG 样式丢失**：只保存 SVG 自身标记，依赖页面外部 CSS 的样式不会带过去。
- **刚装扩展时旧页面没反应**：刷新页面；或者在扩展详情里重新加载扩展。

## Firefox / Safari

- **Firefox**：本扩展是 Manifest V3，Firefox 125+ 支持 MV3，但需要在 `about:debugging#/runtime/this-firefox` 里
  点 **「临时载入附加组件」** 并选择本文件夹的 `manifest.json`（每次重启 Firefox 需要重新载入）。
  Firefox 的右键菜单同样受「同扩展多可见项折叠」规则影响。
- **Safari**：需要用 Safari 的「开发 → 转换网页扩展」把 `manifest.json` 转成 Xcode 工程再签名，
  本目录是 Chrome/Edge 格式，不能直接在 Safari 里加载。

## 本机接口（给二次开发 / 其他脚本用）

服务只监听 `127.0.0.1`，并拒绝带网页 `Origin` 的请求。扩展后台使用的接口：

- `GET /api/ping` → `{ ok, app: "cubby", version, port, folder, folder_name }`
- `POST /api/item/addFromURL` → `{ url, name?, kind?, referer?, pageUrl?, cookie?, userAgent?, headers? }`
- `POST /api/item/addFromText` → `{ content, name?, kind?, mime? }`（内联 SVG 等）
- `POST /api/item/addFromBase64` → `{ data, name?, kind?, mime? }`（`data:` URL 或纯 base64）
- `POST /api/item/add` → 上面三种按字段自动分发

返回：`{ ok: true, path, name, size, dedup }` 或 `{ ok: false, error }`。

视频直链返回 403 时，Cubby 0.1.336 会尝试完整字节范围请求。插件 1.1.3 可从当前播放器所在页面转存浏览器允许读取的完整视频（备用转存上限 40 MB）。受保护视频、已失效的链接和未授权内容无法转存。
