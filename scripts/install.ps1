# Standalone installer for statusline on Windows (PowerShell).
# Usage:
#   irm https://github.com/jflab-sources/statusline-cli/releases/latest/download/install.ps1 | iex
# Environment overrides:
#   $env:JFLAB_STATUSLINE_REPO        GitHub repository (default: jflab-sources/statusline-cli)
#   $env:JFLAB_STATUSLINE_VERSION     Pin release tag (e.g. v0.2.0)
#   $env:JFLAB_STATUSLINE_INSTALL_DIR Destination directory (default: $HOME\.jflab-ai\statusline\bin)

$ErrorActionPreference = "Stop"

$Repo = if ($env:JFLAB_STATUSLINE_REPO) { $env:JFLAB_STATUSLINE_REPO } else { "jflab-sources/statusline-cli" }
$Dest = if ($env:JFLAB_STATUSLINE_INSTALL_DIR) { $env:JFLAB_STATUSLINE_INSTALL_DIR } else { Join-Path $HOME ".jflab-ai\statusline\bin" }
$Pin = $env:JFLAB_STATUSLINE_VERSION

$Arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
if ($Arch -ne [System.Runtime.InteropServices.Architecture]::X64) {
    throw "statusline: unsupported Windows architecture '$Arch' (only X64 is prebuilt)"
}
$Triple = "x86_64-pc-windows-msvc"

if ($Pin) {
    $Ver = if ($Pin.StartsWith("v")) { $Pin } else { "v$Pin" }
} else {
    $LatestUrl = "https://github.com/$Repo/releases/latest"
    $Resp = Invoke-WebRequest -Uri $LatestUrl -MaximumRedirection 0 -ErrorAction SilentlyContinue
    $Loc = [string]($Resp.Headers.Location | Select-Object -First 1)
    if ($Loc -and $Loc -match "/releases/tag/([^/?#]+)") {
        $Ver = $Matches[1]
    } else {
        $Api = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -ErrorAction SilentlyContinue
        $Ver = if ($Api) { $Api.tag_name } else { $null }
    }
    if (-not $Ver) { throw "statusline: no published release found at https://github.com/$Repo/releases" }
}

$Archive = "statusline-$Triple.zip"
$Base = "https://github.com/$Repo/releases/download/$Ver"
$Tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("statusline-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $Tmp -Force | Out-Null

try {
    Write-Host "statusline: downloading $Archive ($Ver)..."
    $ArchivePath = Join-Path $Tmp $Archive
    $ShaPath = Join-Path $Tmp "$Archive.sha256"
    Invoke-WebRequest -Uri "$Base/$Archive" -OutFile $ArchivePath
    Invoke-WebRequest -Uri "$Base/$Archive.sha256" -OutFile $ShaPath

    $Expected = ((Get-Content $ShaPath -Raw).Trim() -split "\s+")[0].ToLowerInvariant()
    $Actual = (Get-FileHash -Path $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if (-not $Expected -or $Expected -ne $Actual) {
        throw "statusline: checksum mismatch for $Archive (expected $Expected, got $Actual)"
    }

    Expand-Archive -Path $ArchivePath -DestinationPath $Tmp -Force
    $BinSrc = Join-Path $Tmp "statusline-$Triple\statusline.exe"
    if (-not (Test-Path $BinSrc)) {
        throw "statusline: statusline.exe not found in archive"
    }

    New-Item -ItemType Directory -Path $Dest -Force | Out-Null
    $BinDst = Join-Path $Dest "statusline.exe"
    $Staged = Join-Path $Dest (".statusline-install-" + $PID + ".tmp")
    $Old = "$BinDst.statusline-update.old"

    # Stage onto the same volume first so the final swap is atomic and reversible.
    Copy-Item -Path $BinSrc -Destination $Staged -Force
    $MovedOld = $false
    try {
        if (Test-Path $BinDst) {
            & $BinDst stop 2>$null | Out-Null
            Remove-Item $Old -Force -ErrorAction SilentlyContinue
            Move-Item -Path $BinDst -Destination $Old -Force
            $MovedOld = $true
        }
        Move-Item -Path $Staged -Destination $BinDst -Force
    } catch {
        Remove-Item $Staged -Force -ErrorAction SilentlyContinue
        if ($MovedOld -and -not (Test-Path $BinDst) -and (Test-Path $Old)) {
            Move-Item -Path $Old -Destination $BinDst -Force -ErrorAction SilentlyContinue
        }
        throw
    }

    Set-Content -Path (Join-Path $Dest "VERSION") -Value $Ver -NoNewline

    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($UserPath -notlike "*$Dest*") {
        $NewPath = if ($UserPath) { "$UserPath;$Dest" } else { $Dest }
        [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
        Write-Host "statusline: added $Dest to user PATH (restart your terminal to use 'statusline')"
    }
    Write-Host "statusline $Ver installed to $BinDst"
} finally {
    Remove-Item $Tmp -Recurse -Force -ErrorAction SilentlyContinue
}
