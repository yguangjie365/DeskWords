# 从 1024/2048 母版 PNG 生成多尺寸 Windows 图标 assets\DeskWords.ico。
# 用法：powershell -ExecutionPolicy Bypass -File .\scripts\make_icon.ps1
# 说明：母版若为不透明白底（AI 生成），会按检测到的圆角半径裁出透明圆角；
#       若母版已带透明圆角，则直接使用。

param(
    [string]$Source = "crates\app\assets\DeskWords-icon.png",
    [string]$Output = "crates\app\assets\DeskWords.ico",
    [int[]]$Sizes = @(16, 20, 24, 32, 40, 48, 64, 128, 256)
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$sourcePath = Join-Path $root $Source
$outputPath = Join-Path $root $Output
if (-not (Test-Path $sourcePath)) { throw "icon source not found: $sourcePath" }

$src = [System.Drawing.Bitmap]::FromFile($sourcePath)
try {
    $w = $src.Width
    $h = $src.Height
    if ($w -ne $h) { throw "icon source must be square: ${w}x${h}" }

    # 母版：若四角已透明则直接缩放；否则按白色背景检测圆角半径并裁剪。
    $corner = $src.GetPixel(0, 0)
    $masterSize = [Math]::Min(1024, $w)
    $master = New-Object System.Drawing.Bitmap($masterSize, $masterSize, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($master)
    $g.Clear([System.Drawing.Color]::Transparent)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::HighQuality
    $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
    $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $g.CompositingQuality = [System.Drawing.Drawing2D.CompositingQuality]::HighQuality

    if ($corner.A -lt 8) {
        $g.DrawImage($src, 0, 0, $masterSize, $masterSize)
    } else {
        $radius = 0
        for ($x = 0; $x -lt $w; $x++) {
            $c = $src.GetPixel($x, 0)
            if ($c.R -lt 245 -or $c.G -lt 245 -or $c.B -lt 245) { $radius = $x; break }
        }
        if ($radius -le 0) { $radius = [int]($w * 0.20) }
        # 略微向内收 2%，确保圆角外不残留白边
        $scaled = [int]([Math]::Round($radius * $masterSize / $w - $masterSize * 0.02))
        if ($scaled -lt 1) { $scaled = 1 }

        $path = New-Object System.Drawing.Drawing2D.GraphicsPath
        $d = $scaled * 2
        $path.AddArc(0, 0, $d, $d, 180, 90)
        $path.AddArc($masterSize - $d, 0, $d, $d, 270, 90)
        $path.AddArc($masterSize - $d, $masterSize - $d, $d, $d, 0, 90)
        $path.AddArc(0, $masterSize - $d, $d, $d, 90, 90)
        $path.CloseFigure()
        $g.SetClip($path)
        $g.DrawImage($src, 0, 0, $masterSize, $masterSize)
        $path.Dispose()
    }
    $g.Dispose()

    # 生成各尺寸 32bpp DIB（BMP）条目，兼容性优于 PNG 压缩条目。
    $dibs = @()
    foreach ($size in $Sizes) {
        $bmp = New-Object System.Drawing.Bitmap($size, $size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
        $bg = [System.Drawing.Graphics]::FromImage($bmp)
        $bg.Clear([System.Drawing.Color]::Transparent)
        $bg.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::HighQuality
        $bg.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
        $bg.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
        $bg.CompositingQuality = [System.Drawing.Drawing2D.CompositingQuality]::HighQuality
        $bg.DrawImage($master, 0, 0, $size, $size)
        $bg.Dispose()

        $maskRow = [int]([Math]::Ceiling($size / 32.0) * 4)
        $xorSize = $size * $size * 4
        $maskSize = $maskRow * $size
        $ms = New-Object System.IO.MemoryStream
        $bw = New-Object System.IO.BinaryWriter($ms)
        # BITMAPINFOHEADER
        $bw.Write([int]40)
        $bw.Write([int]$size)
        $bw.Write([int]($size * 2))
        $bw.Write([int16]1)
        $bw.Write([int16]32)
        $bw.Write([int]0)
        $bw.Write([int]($xorSize + $maskSize))
        $bw.Write([int]0)
        $bw.Write([int]0)
        $bw.Write([int]0)
        $bw.Write([int]0)
        for ($y = $size - 1; $y -ge 0; $y--) {
            for ($x = 0; $x -lt $size; $x++) {
                $c = $bmp.GetPixel($x, $y)
                $bw.Write([byte]$c.B)
                $bw.Write([byte]$c.G)
                $bw.Write([byte]$c.R)
                $bw.Write([byte]$c.A)
            }
        }
        # AND 掩码全 0：透明度由 32bpp alpha 通道承担
        $bw.Write((New-Object byte[] $maskSize))
        $bw.Flush()
        $dibs += ,($ms.ToArray())
        $bw.Dispose()
        $ms.Dispose()
        $bmp.Dispose()
    }

    $count = $dibs.Count
    $stream = New-Object System.IO.MemoryStream
    $writer = New-Object System.IO.BinaryWriter($stream)
    $writer.Write([int16]0)
    $writer.Write([int16]1)
    $writer.Write([int16]$count)
    $offset = 6 + 16 * $count
    foreach ($index in 0..($count - 1)) {
        $size = $Sizes[$index]
        $dib = $dibs[$index]
        $dim = if ($size -ge 256) { 0 } else { $size }
        $writer.Write([byte]$dim)
        $writer.Write([byte]$dim)
        $writer.Write([byte]0)
        $writer.Write([byte]0)
        $writer.Write([int16]1)
        $writer.Write([int16]32)
        $writer.Write([int]$dib.Length)
        $writer.Write([int]$offset)
        $offset += $dib.Length
    }
    foreach ($dib in $dibs) { $writer.Write($dib) }
    $writer.Flush()
    [System.IO.File]::WriteAllBytes($outputPath, $stream.ToArray())
    $writer.Dispose()
    $stream.Dispose()
    $master.Dispose()
    Write-Output ("wrote {0} ({1} sizes, {2:N0} bytes)" -f $outputPath, $count, (Get-Item $outputPath).Length)
} finally {
    $src.Dispose()
}
