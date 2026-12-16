# Register or remove the current user's PeekView Explorer thumbnail provider.
# Input is the directory containing the two native DLLs. This never changes UserChoice,
# DefaultIcon, other thumbnail providers, Explorer policy or the thumbnail cache.
[CmdletBinding()]
param(
    [string]$Directory,
    [switch]$Remove
)

$ErrorActionPreference = 'Stop'
if (-not $Directory) {
    $Directory = $PSScriptRoot
    if (-not (Test-Path -LiteralPath (Join-Path $Directory 'peekview_thumbnails.dll')) -and
        (Test-Path -LiteralPath (Join-Path $Directory '..\target\release\peekview_thumbnails.dll'))) {
        $Directory = Join-Path $PSScriptRoot '..\target\release'
    }
}
if (-not [Environment]::Is64BitProcess) { throw '请使用 Windows x64 的 64 位 PowerShell。' }
$clsid = '{4E73B6F8-58DF-4F84-8032-F10811391981}'
$iid = '{E357FCCD-A995-4576-B01F-234630154E96}'
$extensions = @('.svg', '.pdf')
$classes = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Software\Classes', $true)
$merged = [Microsoft.Win32.Registry]::ClassesRoot
$server = "CLSID\$clsid\InprocServer32"

function Get-ThumbnailValue($Root, [string]$Key, [string]$Name = '') {
    $sub = $Root.OpenSubKey($Key)
    if ($null -ne $sub) {
        try { return $sub.GetValue($Name) } finally { $sub.Dispose() }
    }
}

function Set-ThumbnailValue([string]$Key, [string]$Name, [string]$Value) {
    $sub = $classes.CreateSubKey($Key)
    try { $sub.SetValue($Name, $Value, [Microsoft.Win32.RegistryValueKind]::String) }
    finally { $sub.Dispose() }
}

function Remove-ThumbnailValue([string]$Key, [string]$Name) {
    $sub = $classes.OpenSubKey($Key, $true)
    if ($null -eq $sub) { return }
    try {
        $sub.DeleteValue($Name, $false)
        $empty = $sub.ValueCount -eq 0 -and $sub.SubKeyCount -eq 0
    } finally { $sub.Dispose() }
    if ($empty) { $classes.DeleteSubKey($Key, $false) }
}

# Windows otherwise stamps the app icon on every preview. Scope this to PeekView
# registrations only. Track which empty values we created for a clean uninstall.
function Set-PeekViewBadge([bool]$Restore) {
    foreach ($key in @('PeekView.File', 'Applications\peekview.exe')) {
        $marker = 'PeekViewThumbnailOverlay'
        if ($Restore) {
            if ((Get-ThumbnailValue $classes $key $marker) -eq $clsid) {
                if ((Get-ThumbnailValue $classes $key 'TypeOverlay') -eq '') {
                    Remove-ThumbnailValue $key 'TypeOverlay'
                }
                Remove-ThumbnailValue $key $marker
            }
        } elseif ((Get-ThumbnailValue $classes "$key\shell\open\command") -and
                  $null -eq (Get-ThumbnailValue $merged $key 'TypeOverlay')) {
            Set-ThumbnailValue $key $marker $clsid
            Set-ThumbnailValue $key 'TypeOverlay' ''
        }
    }
}

try {
    if ($Remove) {
        Set-PeekViewBadge $true
        foreach ($ext in $extensions) {
            $key = "$ext\ShellEx\$iid"
            if ((Get-ThumbnailValue $classes $key) -eq $clsid) {
                Remove-ThumbnailValue $key ''
                Write-Host "已取消 PeekView $ext 缩略图。"
            }
        }
        if ((Get-ThumbnailValue $classes $server) -like '*\peekview_thumbnails.dll') {
            Remove-ThumbnailValue $server 'ThreadingModel'
            Remove-ThumbnailValue $server ''
            Remove-ThumbnailValue "CLSID\$clsid" ''
        }
    } else {
        $dll = Join-Path $Directory 'peekview_thumbnails.dll'
        if (-not (Test-Path -LiteralPath $dll -PathType Leaf)) {
            throw "未找到 $dll，请先构建完整 Release 或解压便携版。"
        }
        $dll = (Resolve-Path -LiteralPath $dll).ProviderPath
        $available = @()
        foreach ($ext in $extensions) {
            if ($ext -eq '.pdf' -and -not (Test-Path -LiteralPath (Join-Path $Directory 'pdfium.dll') -PathType Leaf)) {
                Write-Warning '缺少 pdfium.dll，跳过 PDF 缩略图。'
                continue
            }
            # Only fill empty extension slots. Do not shadow another application's
            # machine-wide or per-user provider, even on a subsequent install.
            $existing = Get-ThumbnailValue $merged "$ext\ShellEx\$iid"
            if ($existing -and $existing -ne $clsid) {
                Write-Host "保留已有的 $ext 缩略图提供程序 $existing"
                continue
            }
            $available += $ext
        }
        Set-PeekViewBadge $false
        if ($available.Count -gt 0) {
            Set-ThumbnailValue "CLSID\$clsid" '' 'PeekView Thumbnail Provider'
            Set-ThumbnailValue $server '' $dll
            Set-ThumbnailValue $server 'ThreadingModel' 'Apartment'
            foreach ($ext in $available) {
                Set-ThumbnailValue "$ext\ShellEx\$iid" '' $clsid
                Write-Host "已启用 PeekView $ext 缩略图。"
            }
        }
    }
} finally { $classes.Dispose() }

# Let Explorer re-evaluate associations without restarting the user's shell.
if (-not ('PeekViewThumbnailNotify' -as [type])) {
    Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class PeekViewThumbnailNotify {
    [DllImport("shell32.dll")]
    public static extern void SHChangeNotify(int eventId, uint flags, IntPtr item1, IntPtr item2);
}
'@
}
[PeekViewThumbnailNotify]::SHChangeNotify(0x08000000, 0, [IntPtr]::Zero, [IntPtr]::Zero)
