# Per-user Windows 10/11 registration for PeekView ("打开方式" + 系统「默认应用」列表).
# Writes only to HKCU (no administrator privileges required).
# Works both inside an extracted portable release folder (`.\peekview.exe`) and inside the source repo (`..\dist\peekview.exe`).

param(
    [string]$ExePath = ""
)

$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($ExePath)) {
    $candidates = @(
        (Join-Path $PSScriptRoot "peekview.exe"),
        (Join-Path $PSScriptRoot "..\dist\peekview.exe"),
        (Join-Path $PSScriptRoot "..\target\release\peekview.exe")
    )
    foreach ($c in $candidates) {
        if (Test-Path $c) {
            $ExePath = $c
            break
        }
    }
}

if ([string]::IsNullOrWhiteSpace($ExePath) -or -not (Test-Path $ExePath)) {
    throw "未找到 peekview.exe。请将本脚本放在 peekview.exe 同级目录，或通过 -ExePath 参数指定路径。"
}

$resolved = (Resolve-Path $ExePath).Path
$exts = @(
    ".png", ".jpg", ".jpeg", ".webp", ".gif", ".bmp", ".tif", ".tiff", ".svg",
    ".pdf", ".xlsx", ".xlsm", ".xlsb", ".xls", ".ods", ".docx", ".doc", ".pptx", ".ppt",
    ".md", ".markdown", ".tsv", ".csv", ".txt"
)

# 1. Applications\peekview.exe (used by Explorer "打开方式")
$appKey = "HKCU:\Software\Classes\Applications\peekview.exe"
if (-not (Test-Path -LiteralPath "$appKey\shell\open\command")) { New-Item -Path "$appKey\shell\open\command" -Force | Out-Null }
if (-not (Test-Path -LiteralPath "$appKey\DefaultIcon")) { New-Item -Path "$appKey\DefaultIcon" -Force | Out-Null }
if (-not (Test-Path -LiteralPath "$appKey\SupportedTypes")) { New-Item -Path "$appKey\SupportedTypes" -Force | Out-Null }
Set-ItemProperty -Path $appKey -Name "FriendlyAppName" -Value "PeekView"
Set-ItemProperty -Path "$appKey\shell\open" -Name "FriendlyAppName" -Value "PeekView"
Set-ItemProperty -Path "$appKey\DefaultIcon" -Name "(default)" -Value "`"$resolved`",0"
Set-ItemProperty -Path "$appKey\shell\open\command" -Name "(default)" -Value "`"$resolved`" `"%1`""

# 2. ProgID (PeekView.File) for clean icon & Windows Settings "默认应用"
$progId = "PeekView.File"
$progKey = "HKCU:\Software\Classes\$progId"
if (-not (Test-Path -LiteralPath "$progKey\DefaultIcon")) { New-Item -Path "$progKey\DefaultIcon" -Force | Out-Null }
if (-not (Test-Path -LiteralPath "$progKey\shell\open\command")) { New-Item -Path "$progKey\shell\open\command" -Force | Out-Null }
Set-ItemProperty -Path $progKey -Name "(default)" -Value "PeekView 文档"
Set-ItemProperty -Path "$progKey\DefaultIcon" -Name "(default)" -Value "`"$resolved`",0"
Set-ItemProperty -Path "$progKey\shell\open\command" -Name "(default)" -Value "`"$resolved`" `"%1`""

# 3. RegisteredApplications + Capabilities so PeekView appears in Windows 设置 -> 默认应用
$capKey = "HKCU:\Software\PeekView\Capabilities"
$assocKey = "$capKey\FileAssociations"
if (-not (Test-Path -LiteralPath $assocKey)) { New-Item -Path $assocKey -Force | Out-Null }
Set-ItemProperty -Path $capKey -Name "ApplicationName" -Value "PeekView"
Set-ItemProperty -Path $capKey -Name "ApplicationDescription" -Value "轻量、丝滑的本地文件查看器（支持 PDF、内置双向翻译、图片/SVG、Excel/Word/PPTX、Markdown、TSV/CSV、TXT）"

if (-not (Test-Path -LiteralPath "HKCU:\Software\RegisteredApplications")) { New-Item -Path "HKCU:\Software\RegisteredApplications" -Force | Out-Null }
Set-ItemProperty -Path "HKCU:\Software\RegisteredApplications" -Name "PeekView" -Value "Software\PeekView\Capabilities"

# 4. Extension hooks
foreach ($ext in $exts) {
    New-ItemProperty -Path "$appKey\SupportedTypes" -Name $ext -Value "" -PropertyType String -Force | Out-Null
    Set-ItemProperty -Path $assocKey -Name $ext -Value $progId

    $openWithList = "HKCU:\Software\Classes\$ext\OpenWithList"
    if (-not (Test-Path -LiteralPath $openWithList)) { New-Item -Path $openWithList -Force | Out-Null }
    New-ItemProperty -Path $openWithList -Name "peekview.exe" -Value "" -PropertyType String -Force | Out-Null

    $openWithProgids = "HKCU:\Software\Classes\$ext\OpenWithProgids"
    if (-not (Test-Path -LiteralPath $openWithProgids)) { New-Item -Path $openWithProgids -Force | Out-Null }
    New-ItemProperty -Path $openWithProgids -Name $progId -Value ([byte[]]@()) -PropertyType None -Force | Out-Null
}

# Thumbnail extraction is independent of the default app and can be removed separately.
$binDir = Split-Path -Parent $resolved
if (Test-Path -LiteralPath (Join-Path $binDir 'peekview_thumbnails.dll')) {
    & (Join-Path $PSScriptRoot 'thumbnails.ps1') -Directory $binDir
}

# Notify Windows Explorer & Settings immediately (SHCNE_ASSOCCHANGED)
if (-not ('ShellNotify' -as [type])) {
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class ShellNotify {
    [DllImport("shell32.dll")]
    public static extern void SHChangeNotify(int wEventId, uint uFlags, IntPtr dwItem1, IntPtr dwItem2);
}
"@
}
[ShellNotify]::SHChangeNotify(0x08000000, 0, [IntPtr]::Zero, [IntPtr]::Zero)

Write-Host "注册成功！已将 PeekView 添加到右键「打开方式」与「Windows 设置 -> 默认应用」:" -ForegroundColor Green
Write-Host "  $resolved" -ForegroundColor Cyan