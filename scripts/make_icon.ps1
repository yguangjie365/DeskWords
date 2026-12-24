# 从 2048 px 母版 PNG 生成多尺寸 Windows 图标 crates\app\assets\DeskWords.ico。
# 用法：powershell -ExecutionPolicy Bypass -File .\scripts\make_icon.ps1
#
# 分工：
#   * GDI+ 负责 PNG 解码与高质量预缩放到 512（比纯脚本解码快得多）；
#   * scripts\make_icon.py 负责“白底反解 alpha + 圆角抗锯齿遮罩 + 各尺寸降采样 + 写 ICO”。
# 母版四角是白色不透明（AI 生成），因此不能直接缩放，否则会得到带白角的图标；
# 旧版按行首像素猜半径的做法会被噪点干扰，已改为固定比例 + 逐像素圆角覆盖度。

param(
    [string]$Source = "docs\design\icon-master.png",
    [string]$Output = "crates\app\assets\DeskWords.ico",
    [string]$Preview = "crates\app\assets\DeskWords-icon.png",
    [int]$Working = 512,
    [double]$RadiusRatio = 0.195
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$sourcePath = Join-Path $root $Source
$outputPath = Join-Path $root $Output
$previewPath = Join-Path $root $Preview
if (-not (Test-Path $sourcePath)) { throw "icon source not found: $sourcePath" }

$temp = Join-Path ([System.IO.Path]::GetTempPath()) ("deskwords-icon-" + [guid]::NewGuid().ToString("N") + ".bgra")
$python = if ($env:DESKWORDS_PYTHON) { $env:DESKWORDS_PYTHON } else { "python" }

try {
    $src = [System.Drawing.Bitmap]::FromFile($sourcePath)
    try {
        if ($src.Width -ne $src.Height) { throw "icon source must be square: $($src.Width)x$($src.Height)" }
        $bmp = New-Object System.Drawing.Bitmap($Working, $Working, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
        $g = [System.Drawing.Graphics]::FromImage($bmp)
        $g.Clear([System.Drawing.Color]::White)
        $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::HighQuality
        $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
        $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
        $g.CompositingQuality = [System.Drawing.Drawing2D.CompositingQuality]::HighQuality
        $g.DrawImage($src, 0, 0, $Working, $Working)
        $g.Dispose()

        $rect = New-Object System.Drawing.Rectangle(0, 0, $Working, $Working)
        $data = $bmp.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::ReadOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
        $bytes = New-Object byte[] ($data.Stride * $Working)
        [System.Runtime.InteropServices.Marshal]::Copy($data.Scan0, $bytes, 0, $bytes.Length)
        $bmp.UnlockBits($data)
        $bmp.Dispose()
        [System.IO.File]::WriteAllBytes($temp, $bytes)
    } finally {
        $src.Dispose()
    }

    & $python (Join-Path $root "scripts\make_icon.py") --raw $temp --size $Working --output $outputPath --preview $previewPath --radius-ratio $RadiusRatio
    if ($LASTEXITCODE -ne 0) { throw "make_icon.py failed with exit code $LASTEXITCODE" }

    $ico = New-Object System.Drawing.Icon($outputPath)
    Write-Output ("verify: default icon {0}x{1}" -f $ico.Width, $ico.Height)
    $ico.Dispose()
} finally {
    if (Test-Path $temp) { Remove-Item $temp -Force }
}
