# Package a portable, ready-to-run Windows x64 ZIP archive for GitHub Releases.

param(
    [string]$Version = "v0.2.0",
    [switch]$SkipBuild,
    [switch]$LocalPreview
)

$ErrorActionPreference = "Stop"
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Set-Location $repoRoot

if (-not $SkipBuild) {
    Write-Host "正在编译 Release 版本..." -ForegroundColor Cyan
    cargo build --workspace --release --locked
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

$exePath = Join-Path $repoRoot "target\release\peekview.exe"
$thumbnailPath = Join-Path $repoRoot 'target\release\peekview_thumbnails.dll'
if (-not (Test-Path $thumbnailPath)) { throw '缺少缩略图组件，请运行 cargo build --workspace --release --locked' }
$dllPath = Join-Path $repoRoot "third_party\pdfium\bin\pdfium.dll"
if (-not (Test-Path $exePath)) { throw "未找到 peekview.exe，请先运行 cargo build --release" }
if (-not (Test-Path $dllPath)) { throw "未找到 pdfium.dll ($dllPath)" }

$outDir = Join-Path $repoRoot "release"
$stageDir = Join-Path $outDir ("PeekView-$Version-windows-x64")
$zipPath = Join-Path $outDir ("PeekView-$Version-windows-x64.zip")

# Local previews leave the published checksum manifest and older releases untouched.
if ($LocalPreview -and ((Test-Path $stageDir) -or (Test-Path $zipPath))) {
    throw '本地预览包已存在，请指定新的版本名。'
}
if (Test-Path $stageDir) { Remove-Item -Recurse -Force $stageDir }
if (Test-Path $zipPath) { Remove-Item -Force $zipPath }
New-Item -ItemType Directory -Force -Path $stageDir | Out-Null

Copy-Item -Force $exePath (Join-Path $stageDir "peekview.exe")
Copy-Item -Force $thumbnailPath (Join-Path $stageDir 'peekview_thumbnails.dll')
Copy-Item -Force (Join-Path $repoRoot 'scripts\thumbnails.ps1') (Join-Path $stageDir 'thumbnails.ps1')
Copy-Item -Force $dllPath (Join-Path $stageDir "pdfium.dll")
Copy-Item -Force (Join-Path $repoRoot "scripts\register_open_with.ps1") (Join-Path $stageDir "register_open_with.ps1")
Copy-Item -Force (Join-Path $repoRoot "scripts\unregister_open_with.ps1") (Join-Path $stageDir "unregister_open_with.ps1")
Copy-Item -Force (Join-Path $repoRoot "README.md") (Join-Path $stageDir "README.md")
Copy-Item -Force (Join-Path $repoRoot "LICENSE") (Join-Path $stageDir "LICENSE")
Copy-Item -Force (Join-Path $repoRoot "THIRD_PARTY_NOTICES.md") (Join-Path $stageDir "THIRD_PARTY_NOTICES.md")

# Keep the relative paths referenced by README and THIRD_PARTY_NOTICES intact.
$icons = New-Item -ItemType Directory -Force -Path (Join-Path $stageDir 'assets\icons')
Copy-Item (Join-Path $repoRoot 'assets\icons\icon-02-prism-layers.svg') $icons.FullName
$notices = New-Item -ItemType Directory -Force -Path (Join-Path $stageDir 'third_party\pdfium')
foreach ($name in @('LICENSE', 'VERSION', 'licenses')) {
    Copy-Item -Recurse (Join-Path $repoRoot "third_party\pdfium\$name") $notices.FullName
}

Compress-Archive -Path "$stageDir\*" -DestinationPath $zipPath -CompressionLevel Optimal -Force
Remove-Item -Recurse -Force $stageDir

$hash = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
$zipName = Split-Path -Leaf $zipPath
$shaFile = if ($LocalPreview) { "$zipPath.sha256" } else { Join-Path $outDir "SHA256SUMS.txt" }
[System.IO.File]::WriteAllText($shaFile, "$hash  $zipName`n", (New-Object System.Text.UTF8Encoding($false)))

$sizeMB = [math]::Round((Get-Item $zipPath).Length / 1MB, 2)
Write-Host "打包完成: $zipPath ($sizeMB MB)" -ForegroundColor Green
Write-Host "SHA256:   $hash" -ForegroundColor Cyan