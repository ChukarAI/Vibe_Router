# Vibe Router installer for Windows — downloads a prebuilt binary from
# GitHub Releases, verifies its SHA-256 checksum, and installs it.
#
#   irm https://raw.githubusercontent.com/ChukarAI/Vibe_Router/main/install.ps1 | iex
#
# Environment overrides:
#   VIBE_ROUTER_VERSION      version to install (default: latest release)
#   VIBE_ROUTER_INSTALL_DIR  install directory (default: %LOCALAPPDATA%\VibeRouter\bin)
#   VIBE_ROUTER_BASE_URL     release-asset base URL (mirrors / local testing)
$ErrorActionPreference = "Stop"

$Repo = "ChukarAI/Vibe_Router"
$InstallDir = if ($env:VIBE_ROUTER_INSTALL_DIR) { $env:VIBE_ROUTER_INSTALL_DIR }
              elseif ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA "VibeRouter\bin" }
              else { throw "install: LOCALAPPDATA is not set; set VIBE_ROUTER_INSTALL_DIR to choose where to install" }
$Target = "x86_64-pc-windows-msvc"
# Only an x86_64 (AMD64) Windows binary is published. On
# ARM64 Windows it may run under emulation, but that is
# untested; say so before downloading instead of letting
# a loader failure be the first sign (wave 89 batch C).
if ($env:PROCESSOR_ARCHITECTURE -and $env:PROCESSOR_ARCHITECTURE -ne "AMD64") {
    Write-Warning "install: this system reports PROCESSOR_ARCHITECTURE=$env:PROCESSOR_ARCHITECTURE, but only an x86_64 (AMD64) Windows binary is published; it may run under emulation or not at all. Building from source is the supported path on non-AMD64 Windows (see README Install)."
}

$Version = $env:VIBE_ROUTER_VERSION
if (-not $Version) {
    $resp = Invoke-WebRequest -Uri "https://github.com/$Repo/releases/latest" `
        -MaximumRedirection 0 -ErrorAction SilentlyContinue
    $location = $resp.Headers.Location
    if (-not $location -or $location -notmatch '/v([^/]+)$') {
        throw "install: could not resolve the latest release (no release published yet?)"
    }
    $Version = $Matches[1]
}
$Version = $Version -replace '^v', ''

$BaseUrl = if ($env:VIBE_ROUTER_BASE_URL) { $env:VIBE_ROUTER_BASE_URL }
           else { "https://github.com/$Repo/releases/download/v$Version" }
# A mirror base URL pasted with a trailing slash doubled
# the separator in every download URL, which strict
# static hosts 404 (wave 101 batch C).
$BaseUrl = $BaseUrl.TrimEnd('/')
$Archive = "vibe-router-$Version-$Target.zip"

$Tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("vibe-router-install-" + [guid]::NewGuid())
New-Item -ItemType Directory -Force $Tmp | Out-Null
try {
    Write-Host "Downloading Vibe Router $Version ($Target)..."
    # A 404 here usually means the resolved release predates the
    # installer assets (the old v0.1.0 release publishes none in
    # this layout), not a network problem: name that and the
    # remedy instead of leaving a bare web error as the whole
    # explanation (wave 99 batch C).
    try {
        Invoke-WebRequest -Uri "$BaseUrl/$Archive" -OutFile (Join-Path $Tmp $Archive)
        Invoke-WebRequest -Uri "$BaseUrl/checksums.txt" -OutFile (Join-Path $Tmp "checksums.txt")
    } catch {
        throw "install: download failed from $BaseUrl - release v$Version may not publish installer assets for $Target yet (the first release with them is 1.0.0). Build from source instead (see README Install). ($($_.Exception.Message))"
    }

    $expected = $null
    foreach ($line in Get-Content (Join-Path $Tmp "checksums.txt")) {
        $parts = $line -split '\s+'
        if ($parts.Count -ge 2 -and ($parts[1] -eq $Archive -or $parts[1] -eq "*$Archive")) {
            $expected = $parts[0].ToLower()
        }
    }
    if (-not $expected) { throw "install: no checksum entry for $Archive in checksums.txt" }
    $actual = (Get-FileHash -Algorithm SHA256 (Join-Path $Tmp $Archive)).Hash.ToLower()
    if ($actual -ne $expected) {
        throw "install: checksum mismatch for $Archive (expected $expected, got $actual) - refusing to install"
    }

    Expand-Archive -Path (Join-Path $Tmp $Archive) -DestinationPath $Tmp
    # Test-run the STAGED binary before installing (wave 89
    # batch C): copying first and testing after would
    # destroy a working existing install when the new
    # binary cannot run here (non-AMD64 without emulation).
    $Staged = Join-Path $Tmp "vibe-router-$Version-$Target\vibe-router.exe"
    # A missing staged binary is an archive-layout error,
    # not a platform failure: name it before the test-run
    # can blame the architecture (wave 97 batch C).
    if (-not (Test-Path $Staged)) {
        throw "install: unexpected archive layout: $Archive does not contain vibe-router-$Version-$Target\vibe-router.exe. Nothing was installed; any existing install is untouched."
    }
    & $Staged --version | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "install: the downloaded binary does not run on this system (only x86_64/AMD64 Windows is published). Nothing was installed; any existing install is untouched. Build from source instead (see README Install)."
    }
    try {
        New-Item -ItemType Directory -Force $InstallDir | Out-Null
    } catch {
        throw "install: could not create install directory $InstallDir (permission?); set VIBE_ROUTER_INSTALL_DIR to a writable directory. ($($_.Exception.Message))"
    }
    Copy-Item $Staged (Join-Path $InstallDir "vibe-router.exe") -Force

    Write-Host "Installed: $InstallDir\vibe-router.exe"
    & (Join-Path $InstallDir "vibe-router.exe") --version
    if (($env:PATH -split ';') -notcontains $InstallDir) {
        Write-Host "Note: $InstallDir is not on your PATH - add it, or run the binary by full path."
        # Quoted call-operator form (wave 100 batch C):
        # an unquoted path with spaces does not run in
        # PowerShell. Port is the serve default.
        Write-Host "Next: & \"$InstallDir\vibe-router.exe\" serve   (dashboard at http://127.0.0.1:20128/ by default; serve prints the actual URL)"
    } else {
        Write-Host "Next: vibe-router serve   (dashboard at http://127.0.0.1:20128/ by default; serve prints the actual URL)"
    }
} finally {
    Remove-Item -Recurse -Force $Tmp -ErrorAction SilentlyContinue
}
