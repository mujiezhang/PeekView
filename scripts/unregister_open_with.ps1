# Remove all per-user HKCU Explorer / Default Apps registration for PeekView.

# Remove only thumbnail slots still owned by PeekView.
& (Join-Path $PSScriptRoot 'thumbnails.ps1') -Remove

$ErrorActionPreference = "SilentlyContinue"
$progId = "PeekView.File"
$exts = @(
    ".png", ".jpg", ".jpeg", ".webp", ".gif", ".bmp", ".tif", ".tiff", ".svg",
    ".pdf", ".xlsx", ".xlsm", ".xlsb", ".xls", ".ods", ".docx", ".doc", ".pptx", ".ppt",
    ".md", ".markdown", ".tsv", ".csv", ".txt"
)

foreach ($path in @(
    "HKCU:\Software\Classes\Applications\peekview.exe",
    "HKCU:\Software\Classes\$progId",
    "HKCU:\Software\PeekView"
)) {
    if (Test-Path $path) {
        Remove-Item -Path $path -Recurse -Force
    }
}

Remove-ItemProperty -Path "HKCU:\Software\RegisteredApplications" -Name "PeekView"

foreach ($ext in $exts) {
    $openWithList = "HKCU:\Software\Classes\$ext\OpenWithList"
    if (Test-Path $openWithList) {
        Remove-ItemProperty -Path $openWithList -Name "peekview.exe"
    }
    $openWithProgids = "HKCU:\Software\Classes\$ext\OpenWithProgids"
    if (Test-Path $openWithProgids) {
        Remove-ItemProperty -Path $openWithProgids -Name $progId
    }
}

Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class ShellNotifyUnreg {
    [DllImport("shell32.dll")]
    public static extern void SHChangeNotify(int wEventId, uint uFlags, IntPtr dwItem1, IntPtr dwItem2);
}
"@
[ShellNotifyUnreg]::SHChangeNotify(0x08000000, 0, [IntPtr]::Zero, [IntPtr]::Zero)

Write-Host "已完整移除 PeekView 的系统打开方式与默认应用注册项。" -ForegroundColor Yellow