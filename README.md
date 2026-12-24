# Cubby

面向 Windows 的本地素材管理器。用文件夹、智能收藏和参考画布整理图片、视频、音频与三维模型。支持时间线片段、拼贴、批量水印和模型材质预览。

## 下载安装包

可直接在 GitHub Releases 下载 Windows 安装包，无需自行编译环境：

- [下载最新版 Cubby 安装包](https://github.com/WangJiaHao19970508/Cubby/releases/latest)（适用于 Windows 10 / 11 64 位；Releases 里的安装包可能落后于源码，当前源码版本为 `0.1.355`）
- 安装包已内置主程序、FFmpeg / FFprobe 与浏览器扩展，双击安装即可使用。

## 从源码运行

在 64 位 Windows 安装 Rustup 和 MinGW-w64，将 gcc、dlltool、windres 所在的 bin 目录加入 PATH。建议在纯英文路径下构建。从源码运行时需要本机已安装 FFmpeg 和 FFprobe（视频预览与转码依赖它们）。

```powershell
cargo build --locked --release -p cubby-gpui --target x86_64-pc-windows-gnu
.\target\x86_64-pc-windows-gnu\release\cubby-gpui.exe
```

设置中的「从 Edge 商店安装」会打开 Cubby 的商店详情页。如果商店暂未上架，可在 Edge 扩展管理页开启开发人员模式，加载 `browser-extension` 目录（也可在设置中一键复制扩展文件到固定目录）。启动桌面版并启用网页抓取后，可将选中的网页素材保存到本机。请仅保存有权使用的素材。[隐私政策](https://wangjiahao19970508.github.io/cubby-privacy/privacy.html)

## 源码与许可

桌面版 0.1.355 的公开源码快照，配套扩展 1.1.3。公开构建采用 Windows 字体和生成的 LUT 测试色卡。Blender 缩略图组件从本机安装目录查找。公开源码快照未附带商业字体、外部 DLL、FFmpeg、个人素材或可选的 FBX 和 Wave.glb 测试资源（Release 安装包内已内置运行所需的 FFmpeg 与浏览器扩展）。

原创代码采用 MIT 许可。第三方内容保留各自许可，详见 `licenses` 和 `vendor/gpu-allocator`。内置环境贴图来自 Poly Haven（CC0），分别为 Ferndale Studio 03 和 Pergola Walkway。图标来自 Lucide 和 kubai-icons，FBX 加载使用 ufbx。
