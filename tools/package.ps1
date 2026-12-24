# 一键打包到 dist/
#
# 顺序（cubby-setup/build.rs 会直接读 dist/cubby-gpui.exe 当 payload，
# 所以「先构建 → 再复制 → 最后打安装包」的次序不能颠倒）：
#   1. cargo build --target x86_64-pc-windows-gnu --release -p cubby-gpui
#   2. 复制到 dist/cubby-gpui.exe
#   3. cargo build --target x86_64-pc-windows-gnu --release -p cubby-setup   （内嵌主程序 + README + FFmpeg）
#   4. 复制成 dist/Cubby-<setup 版本>-Setup.exe
#
# 用法：
#   package.cmd                # 只打包
#   package.cmd -Bump          # 先把版本号各 +1 再打包
#   package.cmd -SkipSetup     # 只更新绿色版 exe
#   package.cmd -Kill          # 发现占用 dist/构建产物的进程就先关掉它
#   package.cmd -WhatLocks     # 只诊断：谁占着 dist 里的文件，不打包
#
# 关于「没法覆盖、非要重启」：Windows 上正在运行的 exe 不能被覆盖，报错是
# 「另一个程序正在使用此文件」。本脚本会先列出占用者（Restart Manager），
# 带 -Kill 时替你关掉；关不掉时会明确告诉你是哪个进程，而不是让你重启。

param(
    [switch]$Bump,
    [switch]$SkipSetup,
    [switch]$Kill,
    [switch]$WhatLocks
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$dist = Join-Path $repo 'dist'
$targetRoot = Join-Path $(if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repo 'target' }) 'x86_64-pc-windows-gnu/release'
$appToml = Join-Path $repo 'crates\cubby-gpui\Cargo.toml'
$setupToml = Join-Path $repo 'crates\cubby-setup\Cargo.toml'

# 构建环境：这个项目必须用 mingw 工具链，且 dlltool 要在 PATH 里。
$mingw = 'C:\msys64\mingw64\bin'
$cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
foreach ($dir in @($mingw, $cargoBin)) {
    if ((Test-Path $dir) -and ($env:Path -split ';') -notcontains $dir) {
        $env:Path = "$dir;$env:Path"
    }
}
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) { throw 'cargo 不在 PATH' }
if (-not (Test-Path $dist)) { New-Item -ItemType Directory -Path $dist | Out-Null }

function Step($text) { Write-Host "`n=== $text ===" -ForegroundColor Cyan }
function Warn($text) { Write-Host $text -ForegroundColor Yellow }

# ---------------------------------------------------------------------------
# 谁占着文件：Restart Manager。拿不到就返回空（不影响后面的流程）。
# ---------------------------------------------------------------------------
function Get-FileLockers {
    param([string]$Path)
    # 只在第一次编译这段 C#，之后复用类型。
    if (-not ('CubbyFileLocker' -as [type])) {
        $source = @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public static class CubbyFileLocker {
    [StructLayout(LayoutKind.Sequential)]
    struct RM_UNIQUE_PROCESS { public int dwProcessId; public System.Runtime.InteropServices.ComTypes.FILETIME ProcessStartTime; }
    enum RM_APP_TYPE { RmUnknownApp = 0, RmMainWindow = 1, RmOtherWindow = 2, RmService = 3, RmExplorer = 4, RmConsole = 5, RmCritical = 1000 }
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct RM_PROCESS_INFO {
        public RM_UNIQUE_PROCESS Process;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 256)] public string strAppName;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 64)] public string strServiceShortName;
        public RM_APP_TYPE ApplicationType; public uint AppStatus; public uint TSSessionId;
        [MarshalAs(UnmanagedType.Bool)] public bool bRestartable;
    }
    [DllImport("rstrtmgr.dll", CharSet = CharSet.Unicode)]
    static extern int RmStartSession(out uint pSessionHandle, int dwSessionFlags, string strSessionKey);
    [DllImport("rstrtmgr.dll")] static extern int RmEndSession(uint pSessionHandle);
    [DllImport("rstrtmgr.dll", CharSet = CharSet.Unicode)]
    static extern int RmRegisterResources(uint pSessionHandle, uint nFiles, string[] rgsFilenames,
        uint nApplications, [In] RM_UNIQUE_PROCESS[] rgApplications, uint nServices, string[] rgsServiceNames);
    [DllImport("rstrtmgr.dll")]
    static extern int RmGetList(uint dwSessionHandle, out uint pnProcInfoNeeded, ref uint pnProcInfo,
        [In, Out] RM_PROCESS_INFO[] rgAffectedApps, ref uint lpdwRebootReasons);
    public static List<string> WhosLocking(string path) {
        var found = new List<string>();
        uint session;
        if (RmStartSession(out session, 0, Guid.NewGuid().ToString()) != 0) return found;
        try {
            if (RmRegisterResources(session, 1, new[] { path }, 0, null, 0, null) != 0) return found;
            uint needed = 0, count = 0, reasons = 0;
            int more = RmGetList(session, out needed, ref count, null, ref reasons);
            if (more == 234 && needed > 0) {
                var info = new RM_PROCESS_INFO[needed];
                count = needed;
                if (RmGetList(session, out needed, ref count, info, ref reasons) == 0) {
                    for (int i = 0; i < count; i++) {
                        found.Add(info[i].Process.dwProcessId + "|" + info[i].strAppName);
                    }
                }
            }
        } finally { RmEndSession(session); }
        return found;
    }
}
'@
        try { Add-Type -TypeDefinition $source -ErrorAction Stop } catch { return @() }
    }
    try { return [CubbyFileLocker]::WhosLocking($Path) } catch { return @() }
}

# 正在运行、映像就在这些目录里的进程（最典型的就是从 dist 启动的绿色版）。
function Get-RunningFrom {
    param([string[]]$Roots)
    Get-Process -ErrorAction SilentlyContinue | Where-Object {
        $path = $null
        try { $path = $_.Path } catch { $path = $null }
        if (-not $path) { return $false }
        foreach ($root in $Roots) {
            if ($path.StartsWith($root, [StringComparison]::OrdinalIgnoreCase)) { return $true }
        }
        return $false
    }
}

function Close-BlockingProcesses {
    param([System.Diagnostics.Process[]]$Procs)
    foreach ($proc in $Procs) {
        Warn "  关闭 $($proc.ProcessName) (PID $($proc.Id))：$($proc.Path)"
        try { $proc.CloseMainWindow() | Out-Null } catch { }
    }
    Start-Sleep -Milliseconds 800
    foreach ($proc in $Procs) {
        try { if (-not $proc.HasExited) { $proc | Stop-Process -Force -ErrorAction Stop } } catch { }
    }
    Start-Sleep -Milliseconds 400
}

function Assert-NotBusy {
    param([string]$Path, [string]$What)
    if (-not (Test-Path $Path)) { return }

    $lockers = @(Get-FileLockers -Path $Path)
    $stripes = @()
    try { $stripes = [IO.File]::Open($Path, 'Open', 'ReadWrite', 'None') } catch { }

    if ($stripes) {
        $stripes.Close()
        return
    }

    Warn "`n$What 被占用：$Path"
    if ($lockers.Count -gt 0) {
        Warn '  占用者：'
        foreach ($item in $lockers) {
            $parts = $item.Split('|', 2)
            $procName = '?'
            try { $procName = (Get-Process -Id ([int]$parts[0]) -ErrorAction Stop).ProcessName } catch { }
            Warn "    PID $($parts[0])  $procName  $($parts[1])"
        }
    } else {
        Warn '  查不出具体进程（可能是杀毒软件 / 资源管理器缩略图在扫描）。'
    }

    if (-not $Kill) {
        throw "$What 被占用，复制必然失败。关掉上面的进程后重试，或者加 -Kill 让脚本替你关。"
    }

    $targets = @()
    foreach ($item in $lockers) {
        $pidText = $item.Split('|', 2)[0]
        try { $targets += Get-Process -Id ([int]$pidText) -ErrorAction Stop } catch { }
    }
    $targets += @(Get-RunningFrom -Roots @($dist, $repo) | Where-Object { $_.ProcessName -match 'cubby' })
    $targets = @($targets | Sort-Object Id -Unique)
    if ($targets.Count -eq 0) {
        throw "$What 被占用，但没有可关闭的进程（可能是系统级扫描，等一会儿再试）。"
    }
    Close-BlockingProcesses -Procs $targets
    # 关完再验一次，让失败信息落在真正没释放的那个文件上。
    $still = $null
    try { $still = [IO.File]::Open($Path, 'Open', 'ReadWrite', 'None') } catch { }
    if ($still) { $still.Close() } else { throw "$What 仍然被占用（已尝试关闭进程）。" }
}

function Copy-WithRetry {
    param([string]$Src, [string]$Dst, [int]$Tries = 4)
    for ($i = 1; $i -le $Tries; $i++) {
        try {
            Copy-Item $Src $Dst -Force -ErrorAction Stop
            return
        } catch {
            if ($i -eq $Tries) { throw }
            Warn "  复制失败（第 $i 次），$(200 * $i)ms 后重试：$($_.Exception.Message.Split([char]10)[0])"
            Start-Sleep -Milliseconds (200 * $i)
        }
    }
}

function Read-Version($path) {
    # 必须按 UTF-8 读！PowerShell 5.1 的 Get-Content / Select-String 在文件没有 BOM 时
    # 按 ANSI(GBK) 解码，中文注释会变成乱码；一旦再以 UTF-8 写回就把注释彻底毁了
    # （2026-12-03 踩过：-Bump 把两个 Cargo.toml 的中文注释全变成乱码）。
    $text = [IO.File]::ReadAllText($path, [Text.Encoding]::UTF8)
    $m = [regex]::Match($text, '(?m)^version = "(\d+\.\d+\.\d+)"')
    if (-not $m.Success) { throw "读不到版本号：$path" }
    return $m.Groups[1].Value
}

function Write-Version($path, $version) {
    $text = [IO.File]::ReadAllText($path, [Text.Encoding]::UTF8)
    # 只改 [package] 的那一行：依赖里的 `version = "1"` 不带三段号，不会误伤。
    $new = [regex]::Replace($text, '(?m)^version = "\d+\.\d+\.\d+"', "version = `"$version`"")
    # 显式写 UTF-8 **不带 BOM**：TOML 规范不允许 BOM。
    [IO.File]::WriteAllText($path, $new, (New-Object Text.UTF8Encoding $false))
}

# ---------------------------------------------------------------------------
# 预检：谁在跑 / 谁占着文件
# ---------------------------------------------------------------------------
Step '预检：占用情况'
$watching = @(
    (Join-Path $dist 'cubby-gpui.exe')
) + @(Get-ChildItem $dist -Filter 'Cubby-*-Setup.exe' -ErrorAction SilentlyContinue | ForEach-Object { $_.FullName }) +
    @((Join-Path $targetRoot 'cubby-gpui.exe'), (Join-Path $targetRoot 'cubby-setup.exe'))

$busy = @()
foreach ($file in $watching) {
    if (-not (Test-Path $file)) { continue }
    $handle = $null
    try { $handle = [IO.File]::Open($file, 'Open', 'ReadWrite', 'None') } catch { }
    if ($handle) { $handle.Close() } else { $busy += $file }
}

$running = @(Get-RunningFrom -Roots @($dist, (Join-Path $repo 'crates')))
if ($running.Count -gt 0) {
    Warn '发现有进程正在从工程/dist 目录里运行：'
    foreach ($proc in $running) { Warn "  $($proc.ProcessName) (PID $($proc.Id))  $($proc.Path)" }
} else {
    Write-Host '没有从 dist/工程目录运行的进程。'
}

if ($WhatLocks) {
    if ($busy.Count -eq 0) { Write-Host 'dist 里的文件都可以覆盖。' }
    foreach ($file in $busy) { Assert-NotBusy -Path $file -What (Split-Path -Leaf $file) }
    return
}

if ($running.Count -gt 0) {
    if ($Kill) {
        Close-BlockingProcesses -Procs $running
    } else {
        throw '有进程正从 dist/工程目录运行（多半是从 dist 启动的绿色版）。关掉它再打包，或者加 -Kill。'
    }
}
foreach ($file in $busy) { Assert-NotBusy -Path $file -What (Split-Path -Leaf $file) }

# ---------------------------------------------------------------------------
# 版本号
#
# 规则（用户 2026-12-03）：**安装包版本跟随主程序**，产物名
# `Cubby-<主程序版本>-Setup.exe`。不再给安装包单独计数 —— 以前会错开
# （安装包 0.1.142 里装的是 0.1.184，用户对不上号）。
# ---------------------------------------------------------------------------
if ($Bump) {
    $old = Read-Version $appToml
    $parts = $old.Split('.')
    $new = "$($parts[0]).$($parts[1]).$([int]$parts[2] + 1)"
    Write-Version $appToml $new
    Write-Version $setupToml $new
    Write-Host "主程序 $old -> $new；安装包版本同步为 $new"
}

$appVersion = Read-Version $appToml
$setupVersion = Read-Version $setupToml
if ($setupVersion -ne $appVersion) {
    Write-Version $setupToml $appVersion
    Write-Host "安装包版本 $setupVersion -> $appVersion（跟着主程序走）"
    $setupVersion = $appVersion
}
Write-Host "主程序 $appVersion / 安装包 $setupVersion"

# dist\README.md 会被打进安装包，里面的版本号必须跟着走。
# 手改迟早忘：2026-12-07 抓到 README 还写着「主程序 0.1.131 / 安装包 0.1.97」，
# 而主程序已经是 0.1.231 —— 用户看到的版本号是错的。
$readme = Join-Path $dist 'README.md'
if (Test-Path $readme) {
    $readmeText = [IO.File]::ReadAllText($readme, [Text.Encoding]::UTF8)
    $readmeNew = [regex]::Replace(
        $readmeText,
        '(?m)^- \*\*主程序与安装包版本\*\*：\d+\.\d+\.\d+',
        "- **主程序与安装包版本**：$appVersion")
    if ($readmeNew -ne $readmeText) {
        [IO.File]::WriteAllText($readme, $readmeNew, (New-Object Text.UTF8Encoding $false))
        Write-Host "README.md 版本号同步为 $appVersion"
    }
}

# ---------------------------------------------------------------------------
# 构建 + 部署
# ---------------------------------------------------------------------------
Step 'cargo build --target x86_64-pc-windows-gnu --release -p cubby-gpui'
Push-Location $repo
try {
    cargo build --target x86_64-pc-windows-gnu --release -p cubby-gpui
    if ($LASTEXITCODE -ne 0) { throw "cubby-gpui 构建失败（exit $LASTEXITCODE）" }
} finally { Pop-Location }

$builtApp = Join-Path $targetRoot 'cubby-gpui.exe'
if (-not (Test-Path $builtApp)) { throw "找不到构建产物：$builtApp" }

Step '部署主程序 -> dist\cubby-gpui.exe'
$destApp = Join-Path $dist 'cubby-gpui.exe'
Assert-NotBusy -Path $destApp -What 'dist\cubby-gpui.exe'
Copy-WithRetry -Src $builtApp -Dst $destApp
$app = Get-Item $destApp
Write-Host ("cubby-gpui.exe  {0:N1} MB  {1}" -f ($app.Length / 1MB), $app.LastWriteTime)

# 浏览器扩展（0.1.300）：和绿色版 exe 放在一起，用户在 Edge/Chrome 里「加载解压缩的扩展」即可。
$extSrc = Join-Path $repo 'browser-extension'
$extDest = Join-Path $dist 'browser-extension'
if (Test-Path $extSrc) {
    Step '部署浏览器扩展 -> dist\browser-extension'
    if (Test-Path $extDest) { Remove-Item -LiteralPath $extDest -Recurse -Force }
    Copy-Item -LiteralPath $extSrc -Destination $extDest -Recurse -Force
    Write-Host 'browser-extension 已复制'
}

if ($SkipSetup) {
    Warn "`n跳过安装包（-SkipSetup）。"
    return
}

Step 'cargo build --target x86_64-pc-windows-gnu --release -p cubby-setup'
# dist\cubby-gpui.exe 是 Copy-Item 拷过来的，会保留旧时间戳；如果它比上次
# 生成安装器的时间还早，cargo 会误以为 build.rs 的输入没变，跳过重打，
# 结果新安装包里装的还是旧版主程序。强制触发一次 build.rs 重写载荷。
$setupBuildRs = Join-Path $repo 'crates\cubby-setup\build.rs'
if (Test-Path $setupBuildRs) { (Get-Item $setupBuildRs).LastWriteTime = Get-Date }
Push-Location $repo
try {
    cargo build --target x86_64-pc-windows-gnu --release -p cubby-setup
    if ($LASTEXITCODE -ne 0) { throw "cubby-setup 构建失败（exit $LASTEXITCODE）" }
} finally { Pop-Location }

$builtSetup = Join-Path $targetRoot 'cubby-setup.exe'
if (-not (Test-Path $builtSetup)) { throw "找不到安装器：$builtSetup" }
$setupName = "Cubby-$setupVersion-Setup.exe"
$destSetup = Join-Path $dist $setupName

Step "部署安装包 -> dist\$setupName"
Assert-NotBusy -Path $destSetup -What $setupName
Copy-WithRetry -Src $builtSetup -Dst $destSetup
$setup = Get-Item $destSetup
Write-Host ("{0}  {1:N1} MB  {2}" -f $setupName, ($setup.Length / 1MB), $setup.LastWriteTime)

# 只保留刚生成的这个安装包：一个安装包 150+ MB，旧版本留着没意义（用户 2026-12-04）。
$stale = @(Get-ChildItem $dist -Filter 'Cubby-*-Setup.exe' -File -ErrorAction SilentlyContinue |
    Where-Object { $_.Name -ne $setupName })
if ($stale.Count -gt 0) {
    Step '清理旧安装包'
    foreach ($old in $stale) {
        try {
            Remove-Item -LiteralPath $old.FullName -Force -ErrorAction Stop
            Write-Host ("已删除旧安装包：{0}" -f $old.Name)
        } catch {
            Warn ("旧安装包删不掉（可能被占用）：{0}" -f $old.Name)
        }
    }
}

Step 'dist 现状'
Get-ChildItem $dist -File | Sort-Object Name |
    Select-Object Name, @{n = 'MB'; e = { [math]::Round($_.Length / 1MB, 1) } }, LastWriteTime |
    Format-Table -AutoSize
