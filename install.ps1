# Vibe Router installer for Windows — downloads a prebuilt binary from
# GitHub Releases, verifies its SHA-256 checksum, and installs it.
#
#   irm https://raw.githubusercontent.com/ChukarAI/Vibe_Router/main/install.ps1 | iex
#
# Environment overrides:
#   VIBE_ROUTER_VERSION      version to install (default: latest release)
#   VIBE_ROUTER_INSTALL_DIR  install directory (default: %LOCALAPPDATA%\VibeRouter\bin)
#   VIBE_ROUTER_BASE_URL     release-asset base URL (mirrors / local testing)
#
# The old v0.1.0 release predates the installer assets
# (the first release with them is 1.0.0; its single
# Windows zip is a pre-installer layout) and cannot be
# installed by this script from GitHub; it is refused
# by name before any download. A mirror/local rehearsal
# archive still installs via VIBE_ROUTER_BASE_URL.
$ErrorActionPreference = "Stop"

# Argument contract first (wave 119 batch C,
# install.sh parity): arguments were silently ignored,
# so `install.ps1 --help` — or any typo'd flag — went
# straight to downloading and installing. Help prints
# usage and returns; any other argument is refused by
# name. Neither downloads anything, and the argument
# itself is never echoed.
if ($args.Count -gt 0) {
    if ($args.Count -eq 1 -and $args[0] -in @('-h', '--help', '-Help')) {
        Write-Host @"
Usage: install.ps1

Downloads the prebuilt Vibe Router binary for Windows
from GitHub Releases, verifies its SHA-256 checksum,
and installs it. Takes no arguments; environment
overrides:

  VIBE_ROUTER_VERSION      version to install (default: latest release)
  VIBE_ROUTER_INSTALL_DIR  install directory (default: %LOCALAPPDATA%\VibeRouter\bin)
  VIBE_ROUTER_BASE_URL     release-asset base URL (mirrors / local testing)

The old v0.1.0 release predates the installer assets
(the first release with them is 1.0.0) and cannot be
installed by this script from GitHub; until 1.0.0 is
published, build from source instead (see README
Install). A mirror/local rehearsal archive still
installs via VIBE_ROUTER_BASE_URL.
"@
        return
    }
    throw "install: unexpected argument; the installer takes no arguments (use the VIBE_ROUTER_* environment overrides)"
}

# Windows PowerShell 5.1 can default to TLS 1.0/1.1,
# which GitHub refuses; the download then failed with
# a generic web error the script blamed on unpublished
# assets (wave 102 batch C). Ask for TLS 1.2 up front;
# newer hosts already negotiate it and ignore this.
try {
    [Net.ServicePointManager]::SecurityProtocol =
        [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch { }

$Repo = "ChukarAI/Vibe_Router"
$InstallDir = if ($env:VIBE_ROUTER_INSTALL_DIR) { $env:VIBE_ROUTER_INSTALL_DIR }
              elseif ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA "VibeRouter\bin" }
              else { throw "install: LOCALAPPDATA is not set; set VIBE_ROUTER_INSTALL_DIR to choose where to install" }
# A control-carrying install dir injected fake lines
# into the install log (wave 111 batch C, install.sh
# parity). Refuse by name before any download; the
# value is not printed.
if ($InstallDir -match '[\x00-\x1F\x7F]') {
    throw "install: VIBE_ROUTER_INSTALL_DIR must not contain control characters; give a plain directory path"
}
# A quoted '~\bin' is not expanded inside an
# environment value, a trailing separator made the
# PATH note false, and a relative dir was reported
# as a full path (wave 110 batch C, install.sh
# parity). Expand ~ against HOME, strip trailing
# separators (never a drive root), and absolutize.
if ($InstallDir -eq '~' -or $InstallDir.StartsWith('~\') -or $InstallDir.StartsWith('~/')) {
    if (-not $HOME) { throw "install: HOME is not set; set VIBE_ROUTER_INSTALL_DIR to an absolute directory" }
    $rest = $InstallDir.Substring(1).TrimStart('\', '/')
    $InstallDir = if ($rest) { Join-Path $HOME $rest } else { $HOME }
} elseif ($InstallDir.StartsWith('~')) {
    throw "install: VIBE_ROUTER_INSTALL_DIR '$InstallDir' uses a ~user form; give an absolute path or a ~\ path"
}
if ($InstallDir.Length -gt 3) { $InstallDir = $InstallDir.TrimEnd('\', '/') }
if (-not [System.IO.Path]::IsPathRooted($InstallDir)) {
    $InstallDir = Join-Path (Get-Location).Path $InstallDir
}
# A trailing `\.` segment (INSTALL_DIR=.) made the
# PATH note compare "<cwd>\." against PATH's "<cwd>"
# and falsely say it was not on PATH (wave 111
# batch C, install.sh parity). A drive root spelled
# `C:\.` (wave 117 batch C) must stay the rooted
# `C:\`: stripping the segment left the
# drive-relative `C:`, which names the current
# directory on that drive, not its root.
while ($InstallDir.Length -gt 2 -and ($InstallDir.EndsWith('\.') -or $InstallDir.EndsWith('/.'))) {
    $candidate = $InstallDir.Substring(0, $InstallDir.Length - 2).TrimEnd('\', '/')
    if ($candidate -match '^[A-Za-z]:$') { $InstallDir = "$candidate\"; break }
    if (-not $candidate) { $InstallDir = '\'; break }
    $InstallDir = $candidate
}
# An install dir naming an existing file downloaded
# first, then died in New-Item with a misleading
# "(permission?)" guess (wave 108 batch C, install.sh
# parity). Refuse by name before any download.
if ((Test-Path $InstallDir) -and -not (Test-Path $InstallDir -PathType Container)) {
    throw "install: install directory $InstallDir exists and is not a directory; set VIBE_ROUTER_INSTALL_DIR to a directory"
}
# A destination that already exists as a directory
# (wave 117 batch C, install.sh parity) made the
# copy step land the staged binary INTO it, print
# "Installed:", and die on the version test-run.
# Refuse by name before any download.
$Destination = Join-Path $InstallDir "vibe-router.exe"
if (Test-Path $Destination -PathType Container) {
    throw "install: install destination $Destination exists and is a directory; move it aside or set VIBE_ROUTER_INSTALL_DIR elsewhere"
}
$Target = "x86_64-pc-windows-msvc"
# Only an x86_64 (AMD64) Windows binary is published. On
# ARM64 Windows it may run under emulation, but that is
# untested; say so before downloading instead of letting
# a loader failure be the first sign (wave 89 batch C).
# PROCESSOR_ARCHITEW6432 carries the real architecture
# when a 32-bit PowerShell runs on 64-bit Windows
# (WOW64): PROCESSOR_ARCHITECTURE then says x86 on an
# AMD64 machine, and warning "non-AMD64" there is
# simply wrong (wave 105 batch C).
$ProcessorArch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
# Never echo a control-carrying environment value
# (wave 112 batch C).
if ($ProcessorArch -match '[\x00-\x1F\x7F]') { $ProcessorArch = "(control-carrying value)" }
if ($ProcessorArch -and $ProcessorArch -ne "AMD64") {
    Write-Warning "install: this system reports processor architecture $ProcessorArch, but only an x86_64 (AMD64) Windows binary is published; it may run under emulation or not at all. Building from source is the supported path on non-AMD64 Windows (see README Install)."
}

$Version = $env:VIBE_ROUTER_VERSION
$VersionResolvedLatest = $false
if (-not $Version) {
    $VersionResolvedLatest = $true
    # Bounded (wave 126 batch C, install.sh parity):
    # Invoke-WebRequest without -TimeoutSec waits
    # indefinitely on a stalled connection.
    $resp = Invoke-WebRequest -Uri "https://github.com/$Repo/releases/latest" `
        -MaximumRedirection 0 -TimeoutSec 60 -ErrorAction SilentlyContinue
    $location = $resp.Headers.Location
    if (-not $location -or $location -notmatch '/v([^/]+)$') {
        throw "install: could not resolve the latest release (no release published yet?)"
    }
    $Version = $Matches[1]
}
# Trim a pasted version and refuse anything that is
# not a release version by name, before any download:
# surrounding spaces used to reach the URL and the
# failure blamed unpublished assets (wave 102 batch C,
# install.sh parity). Wave 104 batch C: the regex now
# also refuses empty components (`1.0.0.`, `1..2.3`),
# a trailing prerelease/build separator (`1.0.0-`),
# and leading-zero core components (`01.0.0`), which
# install.sh already refused.
# Refusals name the spelling the operator gave (wave
# 111 batch C, install.sh parity): a bare "v" was
# refused as version ''. A control-carrying spelling
# is never echoed (wave 112 batch C, install.sh
# parity): it would inject fake lines / escape
# sequences into the install log.
$VersionShown = $Version.Trim()
$Version = $VersionShown -replace '^v', ''
if ($VersionShown -match '[\x00-\x1F\x7F]') { $VersionShown = "(control-carrying value)" }
# Wave 115 batch C: a leading-zero numeric prerelease
# identifier (`1.0.0-alpha.01`, invalid semver) reached
# the download; the prerelease identifier alternative
# now refuses it (build metadata leading zeros stay
# valid), install.sh parity.
if ($Version -notmatch '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)(\.(0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*)?(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$') {
    throw "install: VIBE_ROUTER_VERSION '$VersionShown' is not a release version (expected e.g. 1.0.0)"
}

# The old v0.1.0 release is the one published release
# that predates the installer assets (wave 149 batch
# B, stranger rehearsal, install.sh parity):
# resolving "latest" to it (or pinning it) used to
# print "Downloading Vibe Router 0.1.0" and then blame
# a download that "may not publish installer assets
# yet", so a stranger could not tell the old release
# (whose single Windows zip is a pre-installer layout)
# from a network failure or from the current build
# (which also reports 0.1.0 before the 1.0.0 bump).
# Refuse it by name before any download, on the
# default GitHub base only: a mirror/local rehearsal
# archive labelled 0.1.0 still installs through the
# documented VIBE_ROUTER_BASE_URL override.
# Wave 177 batch C (install.sh parity): build
# metadata spells the same release version
# (0.1.0+build) and evaded the refusal.
if (($Version -eq '0.1.0' -or $Version -like '0.1.0+*') -and -not $env:VIBE_ROUTER_BASE_URL) {
    if ($VersionResolvedLatest) {
        throw "install: the latest published release is v0.1.0, which predates the installer assets (the first release with them is 1.0.0); nothing was downloaded or installed. Build from source instead (see README Install)"
    }
    throw "install: release v0.1.0 predates the installer assets (the first release with them is 1.0.0) and cannot be installed by this script from GitHub; nothing was downloaded or installed. Build from source instead (see README Install)"
}

# Wave 161 batch C (install.sh parity): IDNA/UTS46
# maps every fullwidth alphanumeric to ASCII and
# ignores the soft hyphen / zero-width space / word
# joiner / variation selector / combining grapheme
# joiner in a host, so github.com spelled with any
# of them (partial fullwidth, fullwidth uppercase,
# a fullwidth .com, an ignored char inside the
# name) is the same GitHub asset. Wave 160
# normalized only the exact fullwidth "github"
# sequence and the Unicode dots (\u3002 \uff0e
# \uff61); normalize the whole spelling class in
# one place, for judgement and for the mirror base
# alike (an IDNA-spelled mirror still installs).
function ConvertTo-IdnaNormalized([string]$Value) {
    $Normalized = [regex]::Replace($Value, '[\uFF10-\uFF19\uFF21-\uFF3A\uFF41-\uFF5A]', {
        param($Match) [string][char]([int][char]$Match.Value - 0xFEE0)
    })
    $Normalized = $Normalized.Replace("。", ".").Replace("．", ".").Replace("｡", ".").Replace("－", "-")
    # Wave 162 batch C (install.sh parity): the next
    # UTS46 layer - compatibility letters IDNA maps
    # to ASCII (circled, squared, mathematical
    # bold/italic, roman-numeral, script/modifier
    # spellings) and the next ignored set
    # (Mongolian vowel separators, invisible plus,
    # BOM, the remaining variation selectors).
    $Normalized = [regex]::Replace($Normalized, '[\u24B6-\u24CF]', {
        param($Match) [string][char]([int][char]$Match.Value - 0x24B6 + 0x41)
    })
    $Normalized = [regex]::Replace($Normalized, '[\u24D0-\u24E9]', {
        param($Match) [string][char]([int][char]$Match.Value - 0x24D0 + 0x61)
    })
    # Wave 163 batch C (install.sh parity): every
    # mathematical alphanumeric family, not only
    # bold/italic - bold italic, script, bold
    # script, fraktur, double-struck, bold
    # fraktur, sans, sans bold, sans italic, sans
    # bold italic, monospace, and their digits.
    # Each family is a contiguous A/a/0 run; the
    # reserved holes (letters that live in the
    # letterlike block instead, handled in the pair
    # table below) stay unmapped, as in install.sh.
    $Normalized = [regex]::Replace($Normalized, '\uD83C[\uDD30-\uDD49]|\uD835[\uDC00-\uDFFF]', {
        param($Match)
        $CodePoint = [char]::ConvertToUtf32($Match.Value, 0)
        if ($CodePoint -ge 0x1F130) { return [string][char]($CodePoint - 0x1F130 + 0x41) }
        if ($CodePoint -in @(0x1D455, 0x1D49D, 0x1D4A0, 0x1D4A1, 0x1D4A3,
                0x1D4A4, 0x1D4A7, 0x1D4A8, 0x1D4AD, 0x1D4BA, 0x1D4BC,
                0x1D4C4, 0x1D506, 0x1D50B, 0x1D50C, 0x1D515, 0x1D51D,
                0x1D53A, 0x1D53F, 0x1D545, 0x1D547, 0x1D548, 0x1D549,
                0x1D551)) { return $Match.Value }
        foreach ($Family in @(
                @(0x1D400, 0x41, 26), @(0x1D41A, 0x61, 26),
                @(0x1D434, 0x41, 26), @(0x1D44E, 0x61, 26),
                @(0x1D468, 0x41, 26), @(0x1D482, 0x61, 26),
                @(0x1D49C, 0x41, 26), @(0x1D4B6, 0x61, 26),
                @(0x1D4D0, 0x41, 26), @(0x1D4EA, 0x61, 26),
                @(0x1D504, 0x41, 26), @(0x1D51E, 0x61, 26),
                @(0x1D538, 0x41, 26), @(0x1D552, 0x61, 26),
                @(0x1D56C, 0x41, 26), @(0x1D586, 0x61, 26),
                @(0x1D5A0, 0x41, 26), @(0x1D5BA, 0x61, 26),
                @(0x1D5D4, 0x41, 26), @(0x1D5EE, 0x61, 26),
                @(0x1D608, 0x41, 26), @(0x1D622, 0x61, 26),
                @(0x1D63C, 0x41, 26), @(0x1D656, 0x61, 26),
                @(0x1D670, 0x41, 26), @(0x1D68A, 0x61, 26),
                @(0x1D7CE, 0x30, 10), @(0x1D7D8, 0x30, 10),
                @(0x1D7E2, 0x30, 10), @(0x1D7EC, 0x30, 10),
                @(0x1D7F6, 0x30, 10))) {
            if ($CodePoint -ge $Family[0] -and $CodePoint -lt ($Family[0] + $Family[2])) {
                return [string][char]($CodePoint - $Family[0] + $Family[1])
            }
        }
        return $Match.Value
    })
    # Pair table: roman numerals (both cases),
    # letterlike spellings, modifier letters
    # (wave 163 batch C added the uppercase roman,
    # letterlike, and remaining modifier rows).
    # Wave 164 batch C (install.sh parity): the last
    # NFKC-to-ASCII spellings - superscript/subscript
    # letters and digits, circled digits, the
    # remaining modifier-capital and letterlike holes
    # (ordinal indicators, long s, Kelvin sign,
    # double-struck italic), and the small/one-dot
    # full stops and small hyphen. The astral rows
    # (circled italic, modifier small q, segmented
    # digits) follow the pair table.
    foreach ($Pair in @(
            @(0x2170, 'i'), @(0x2174, 'v'), @(0x2179, 'x'),
            @(0x217C, 'l'), @(0x217D, 'c'), @(0x217E, 'd'),
            @(0x217F, 'm'), @(0x210A, 'g'), @(0x210E, 'h'),
            @(0x2139, 'i'), @(0x1D4D, 'g'), @(0x02B0, 'h'),
            @(0x1D62, 'i'), @(0x1D57, 't'), @(0x1D58, 'u'),
            @(0x1D47, 'b'), @(0x1D9C, 'c'), @(0x1D52, 'o'),
            @(0x1D50, 'm'), @(0x02B7, 'w'),
            @(0x2160, 'I'), @(0x2164, 'V'), @(0x2169, 'X'),
            @(0x216C, 'L'), @(0x216D, 'C'), @(0x216E, 'D'),
            @(0x216F, 'M'), @(0x2071, 'i'), @(0x2113, 'l'),
            @(0x212F, 'e'), @(0x2134, 'o'), @(0x212D, 'C'),
            @(0x210C, 'H'), @(0x2111, 'I'), @(0x211C, 'R'),
            @(0x2128, 'Z'), @(0x2102, 'C'), @(0x210D, 'H'),
            @(0x2115, 'N'), @(0x2119, 'P'), @(0x211A, 'Q'),
            @(0x211D, 'R'), @(0x2124, 'Z'), @(0x212C, 'B'),
            @(0x2130, 'E'), @(0x2131, 'F'), @(0x210B, 'H'),
            @(0x2110, 'I'), @(0x2112, 'L'), @(0x2133, 'M'),
            @(0x1D43, 'a'), @(0x1D48, 'd'), @(0x1D49, 'e'),
            @(0x1DA0, 'f'), @(0x02B2, 'j'), @(0x1D4F, 'k'),
            @(0x02E1, 'l'), @(0x207F, 'n'), @(0x1D56, 'p'),
            @(0x02B3, 'r'), @(0x02E2, 's'), @(0x1D5B, 'v'),
            @(0x00AA, 'a'), @(0x00B2, '2'), @(0x00B3, '3'),
            @(0x00B9, '1'), @(0x00BA, 'o'), @(0x017F, 's'),
            @(0x1D2C, 'A'), @(0x1D2E, 'B'), @(0x1D30, 'D'),
            @(0x1D31, 'E'), @(0x1D33, 'G'), @(0x1D34, 'H'),
            @(0x1D35, 'I'), @(0x1D36, 'J'), @(0x1D37, 'K'),
            @(0x1D38, 'L'), @(0x1D39, 'M'), @(0x1D3A, 'N'),
            @(0x1D3C, 'O'), @(0x1D3E, 'P'), @(0x1D3F, 'R'),
            @(0x1D40, 'T'), @(0x1D41, 'U'), @(0x1D42, 'W'),
            @(0x1D63, 'r'), @(0x1D64, 'u'), @(0x1D65, 'v'),
            @(0x2024, '.'), @(0x2070, '0'), @(0x2074, '4'),
            @(0x2075, '5'), @(0x2076, '6'), @(0x2077, '7'),
            @(0x2078, '8'), @(0x2079, '9'), @(0x2080, '0'),
            @(0x2081, '1'), @(0x2082, '2'), @(0x2083, '3'),
            @(0x2084, '4'), @(0x2085, '5'), @(0x2086, '6'),
            @(0x2087, '7'), @(0x2088, '8'), @(0x2089, '9'),
            @(0x2090, 'a'), @(0x2091, 'e'), @(0x2092, 'o'),
            @(0x2093, 'x'), @(0x2095, 'h'), @(0x2096, 'k'),
            @(0x2097, 'l'), @(0x2098, 'm'), @(0x2099, 'n'),
            @(0x209A, 'p'), @(0x209B, 's'), @(0x209C, 't'),
            @(0x211B, 'R'), @(0x212A, 'K'), @(0x2145, 'D'),
            @(0x2146, 'd'), @(0x2147, 'e'), @(0x2148, 'i'),
            @(0x2149, 'j'), @(0x2460, '1'), @(0x2461, '2'),
            @(0x2462, '3'), @(0x2463, '4'), @(0x2464, '5'),
            @(0x2465, '6'), @(0x2466, '7'), @(0x2467, '8'),
            @(0x2468, '9'), @(0x24EA, '0'), @(0x2C7C, 'j'),
            @(0x2C7D, 'V'), @(0xA7F2, 'C'), @(0xA7F3, 'F'),
            @(0xA7F4, 'Q'), @(0xFE52, '.'), @(0xFE63, '-'),
            @(0x02E3, 'x'), @(0x02B8, 'y'), @(0x1DBB, 'z'),
            # Wave 165 batch C (install.sh parity):
            # the structural NFKC spellings -
            # fullwidth/small/vertical colon, at
            # sign, percent, question, hash,
            # backslash, solidus, low line and its
            # presentation forms - and the
            # multi-character spellings (roman
            # VI/vi, digit-full-stop, square kA/ps).
            @(0xFF0F, '/'), @(0xFF3C, '/'), @(0xFE68, '/'),
            @(0xFF1A, ':'), @(0xFE55, ':'), @(0xFE13, ':'),
            @(0xFF20, '@'), @(0xFE6B, '@'), @(0xFF05, '%'),
            @(0xFE6A, '%'), @(0xFF1F, '?'), @(0xFE56, '?'),
            @(0xFE16, '?'), @(0xFF03, '#'), @(0xFE5F, '#'),
            @(0xFF3F, '_'), @(0xFE33, '_'), @(0xFE34, '_'),
            @(0xFE4D, '_'), @(0xFE4E, '_'), @(0xFE4F, '_'),
            @(0x2165, 'VI'), @(0x2175, 'vi'), @(0x2488, '1.'),
            @(0x3384, 'kA'), @(0x33B0, 'ps'),
            @(0x0132, 'IJ'), @(0x0133, 'ij'), @(0x01C7, 'LJ'), @(0x01C8, 'Lj'),
            @(0x01C9, 'lj'), @(0x01CA, 'NJ'), @(0x01CB, 'Nj'), @(0x01CC, 'nj'),
            @(0x01F1, 'DZ'), @(0x01F2, 'Dz'), @(0x01F3, 'dz'), @(0x2025, '..'),
            @(0x2026, '...'), @(0x2047, '??'), @(0x20A8, 'Rs'), @(0x2100, 'a/c'),
            @(0x2101, 'a/s'), @(0x2105, 'c/o'), @(0x2106, 'c/u'), @(0x2116, 'No'),
            @(0x2120, 'SM'), @(0x2121, 'TEL'), @(0x2122, 'TM'), @(0x213B, 'FAX'),
            @(0x2161, 'II'), @(0x2162, 'III'), @(0x2163, 'IV'), @(0x2166, 'VII'),
            @(0x2167, 'VIII'), @(0x2168, 'IX'), @(0x216A, 'XI'), @(0x216B, 'XII'),
            @(0x2171, 'ii'), @(0x2172, 'iii'), @(0x2173, 'iv'), @(0x2176, 'vii'),
            @(0x2177, 'viii'), @(0x2178, 'ix'), @(0x217A, 'xi'), @(0x217B, 'xii'),
            @(0x2469, '10'), @(0x246A, '11'), @(0x246B, '12'), @(0x246C, '13'),
            @(0x246D, '14'), @(0x246E, '15'), @(0x246F, '16'), @(0x2470, '17'),
            @(0x2471, '18'), @(0x2472, '19'), @(0x2473, '20'), @(0x2489, '2.'),
            @(0x248A, '3.'), @(0x248B, '4.'), @(0x248C, '5.'), @(0x248D, '6.'),
            @(0x248E, '7.'), @(0x248F, '8.'), @(0x2490, '9.'), @(0x2491, '10.'),
            @(0x2492, '11.'), @(0x2493, '12.'), @(0x2494, '13.'), @(0x2495, '14.'),
            @(0x2496, '15.'), @(0x2497, '16.'), @(0x2498, '17.'), @(0x2499, '18.'),
            @(0x249A, '19.'), @(0x249B, '20.'), @(0x3250, 'PTE'), @(0x3251, '21'),
            @(0x3252, '22'), @(0x3253, '23'), @(0x3254, '24'), @(0x3255, '25'),
            @(0x3256, '26'), @(0x3257, '27'), @(0x3258, '28'), @(0x3259, '29'),
            @(0x325A, '30'), @(0x325B, '31'), @(0x325C, '32'), @(0x325D, '33'),
            @(0x325E, '34'), @(0x325F, '35'), @(0x32B1, '36'), @(0x32B2, '37'),
            @(0x32B3, '38'), @(0x32B4, '39'), @(0x32B5, '40'), @(0x32B6, '41'),
            @(0x32B7, '42'), @(0x32B8, '43'), @(0x32B9, '44'), @(0x32BA, '45'),
            @(0x32BB, '46'), @(0x32BC, '47'), @(0x32BD, '48'), @(0x32BE, '49'),
            @(0x32BF, '50'), @(0x32CC, 'Hg'), @(0x32CD, 'erg'), @(0x32CE, 'eV'),
            @(0x32CF, 'LTD'), @(0x3371, 'hPa'), @(0x3372, 'da'), @(0x3373, 'AU'),
            @(0x3374, 'bar'), @(0x3375, 'oV'), @(0x3376, 'pc'), @(0x3377, 'dm'),
            @(0x3378, 'dm2'), @(0x3379, 'dm3'), @(0x337A, 'IU'), @(0x3380, 'pA'),
            @(0x3381, 'nA'), @(0x3383, 'mA'), @(0x3385, 'KB'), @(0x3386, 'MB'),
            @(0x3387, 'GB'), @(0x3388, 'cal'), @(0x3389, 'kcal'), @(0x338A, 'pF'),
            @(0x338B, 'nF'), @(0x338E, 'mg'), @(0x338F, 'kg'), @(0x3390, 'Hz'),
            @(0x3391, 'kHz'), @(0x3392, 'MHz'), @(0x3393, 'GHz'), @(0x3394, 'THz'),
            @(0x3396, 'ml'), @(0x3397, 'dl'), @(0x3398, 'kl'), @(0x3399, 'fm'),
            @(0x339A, 'nm'), @(0x339C, 'mm'), @(0x339D, 'cm'), @(0x339E, 'km'),
            @(0x339F, 'mm2'), @(0x33A0, 'cm2'), @(0x33A1, 'm2'), @(0x33A2, 'km2'),
            @(0x33A3, 'mm3'), @(0x33A4, 'cm3'), @(0x33A5, 'm3'), @(0x33A6, 'km3'),
            @(0x33A9, 'Pa'), @(0x33AA, 'kPa'), @(0x33AB, 'MPa'), @(0x33AC, 'GPa'),
            @(0x33AD, 'rad'), @(0x33B1, 'ns'), @(0x33B3, 'ms'), @(0x33B4, 'pV'),
            @(0x33B5, 'nV'), @(0x33B7, 'mV'), @(0x33B8, 'kV'), @(0x33B9, 'MV'),
            @(0x33BA, 'pW'), @(0x33BB, 'nW'), @(0x33BD, 'mW'), @(0x33BE, 'kW'),
            @(0x33BF, 'MW'), @(0x33C2, 'a.m.'), @(0x33C3, 'Bq'), @(0x33C4, 'cc'),
            @(0x33C5, 'cd'), @(0x33C7, 'Co.'), @(0x33C8, 'dB'), @(0x33C9, 'Gy'),
            @(0x33CA, 'ha'), @(0x33CB, 'HP'), @(0x33CC, 'in'), @(0x33CD, 'KK'),
            @(0x33CE, 'KM'), @(0x33CF, 'kt'), @(0x33D0, 'lm'), @(0x33D1, 'ln'),
            @(0x33D2, 'log'), @(0x33D3, 'lx'), @(0x33D4, 'mb'), @(0x33D5, 'mil'),
            @(0x33D6, 'mol'), @(0x33D7, 'PH'), @(0x33D8, 'p.m.'), @(0x33D9, 'PPM'),
            @(0x33DA, 'PR'), @(0x33DB, 'sr'), @(0x33DC, 'Sv'), @(0x33DD, 'Wb'),
            @(0x33FF, 'gal'), @(0xFB00, 'ff'), @(0xFB01, 'fi'), @(0xFB02, 'fl'),
            @(0xFB03, 'ffi'), @(0xFB04, 'ffl'), @(0xFB05, 'st'), @(0xFB06, 'st'),
            @(0xFE19, '...'), @(0xFE30, '..'))) {
        $Normalized = $Normalized.Replace([string][char]$Pair[0], [string]$Pair[1])
    }
    # Astral wave-164 rows: modifier small q and the
    # circled italic letters by code point, segmented
    # digits as a contiguous run.
    foreach ($Pair in @(@(0x107A5, 'q'), @(0x1F12B, 'C'), @(0x1F12C, 'R'), @(0x1F100, '0.'),
            @(0x1F12D, 'CD'), @(0x1F12E, 'WZ'), @(0x1F14A, 'HV'), @(0x1F14B, 'MV'),
            @(0x1F14C, 'SD'), @(0x1F14D, 'SS'), @(0x1F14E, 'PPV'), @(0x1F14F, 'WC'),
            @(0x1F16A, 'MC'), @(0x1F16B, 'MD'), @(0x1F16C, 'MR'), @(0x1F190, 'DJ'))) {
        $Normalized = $Normalized.Replace([char]::ConvertFromUtf32($Pair[0]), [string]$Pair[1])
    }
    $Normalized = [regex]::Replace($Normalized, '\uD83E[\uDFF0-\uDFF9]', {
        param($Match) [string][char]([char]::ConvertToUtf32($Match.Value, 0) - 0x1FBF0 + 0x30)
    })
    $Normalized = [regex]::Replace($Normalized, '[\uFE00-\uFE0F]|\uDB40[\uDD00-\uDDEF]', '')
    # Wave 168 batch C (install.sh parity): the
    # last NFKC-to-ASCII layer - parenthesized
    # letters/digits, remaining fullwidth/small/
    # vertical punctuation, superscript/subscript
    # + = ( ), U+203C/2048/2049, U+037E,
    # digit-comma, doubled equals, NFKC spaces.
    foreach ($Pair in @(@(0x00A0, ' '), @(0x037E, ';'), @(0x1FEF, '`'), @(0x2000, ' '),
            @(0x2001, ' '), @(0x2002, ' '), @(0x2003, ' '), @(0x2004, ' '),
            @(0x2005, ' '), @(0x2006, ' '), @(0x2007, ' '), @(0x2008, ' '),
            @(0x2009, ' '), @(0x200A, ' '), @(0x202F, ' '), @(0x203C, '!!'),
            @(0x2048, '?!'), @(0x2049, '!?'), @(0x205F, ' '), @(0x207A, '+'),
            @(0x207C, '='), @(0x207D, '('), @(0x207E, ')'), @(0x208A, '+'),
            @(0x208C, '='), @(0x208D, '('), @(0x208E, ')'), @(0x2474, '(1)'),
            @(0x2475, '(2)'), @(0x2476, '(3)'), @(0x2477, '(4)'), @(0x2478, '(5)'),
            @(0x2479, '(6)'), @(0x247A, '(7)'), @(0x247B, '(8)'), @(0x247C, '(9)'),
            @(0x247D, '(10)'), @(0x247E, '(11)'), @(0x247F, '(12)'), @(0x2480, '(13)'),
            @(0x2481, '(14)'), @(0x2482, '(15)'), @(0x2483, '(16)'), @(0x2484, '(17)'),
            @(0x2485, '(18)'), @(0x2486, '(19)'), @(0x2487, '(20)'), @(0x249C, '(a)'),
            @(0x249D, '(b)'), @(0x249E, '(c)'), @(0x249F, '(d)'), @(0x24A0, '(e)'),
            @(0x24A1, '(f)'), @(0x24A2, '(g)'), @(0x24A3, '(h)'), @(0x24A4, '(i)'),
            @(0x24A5, '(j)'), @(0x24A6, '(k)'), @(0x24A7, '(l)'), @(0x24A8, '(m)'),
            @(0x24A9, '(n)'), @(0x24AA, '(o)'), @(0x24AB, '(p)'), @(0x24AC, '(q)'),
            @(0x24AD, '(r)'), @(0x24AE, '(s)'), @(0x24AF, '(t)'), @(0x24B0, '(u)'),
            @(0x24B1, '(v)'), @(0x24B2, '(w)'), @(0x24B3, '(x)'), @(0x24B4, '(y)'),
            @(0x24B5, '(z)'), @(0x2A74, '::='), @(0x2A75, '=='), @(0x2A76, '==='),
            @(0x3000, ' '), @(0xFB29, '+'), @(0xFE10, ','), @(0xFE14, ';'),
            @(0xFE15, '!'), @(0xFE35, '('), @(0xFE36, ')'), @(0xFE37, '{'),
            @(0xFE38, '}'), @(0xFE47, '['), @(0xFE48, ']'), @(0xFE50, ','),
            @(0xFE54, ';'), @(0xFE57, '!'), @(0xFE59, '('), @(0xFE5A, ')'),
            @(0xFE5B, '{'), @(0xFE5C, '}'), @(0xFE60, '&'), @(0xFE61, '*'),
            @(0xFE62, '+'), @(0xFE64, '<'), @(0xFE65, '>'), @(0xFE66, '='),
            @(0xFE69, '$'), @(0xFF01, '!'), @(0xFF02, '"'), @(0xFF04, '$'),
            @(0xFF06, '&'), @(0xFF07, ''''), @(0xFF08, '('), @(0xFF09, ')'),
            @(0xFF0A, '*'), @(0xFF0B, '+'), @(0xFF0C, ','), @(0xFF1B, ';'),
            @(0xFF1C, '<'), @(0xFF1D, '='), @(0xFF1E, '>'), @(0xFF3B, '['),
            @(0xFF3D, ']'), @(0xFF3E, '^'), @(0xFF40, '`'), @(0xFF5B, '{'),
            @(0xFF5C, '|'), @(0xFF5D, '}'), @(0xFF5E, '~'))) {
        $Normalized = $Normalized.Replace([string][char]$Pair[0], [string]$Pair[1])
    }
    foreach ($Pair in @(@(0x1F101, '0,'), @(0x1F102, '1,'), @(0x1F103, '2,'), @(0x1F104, '3,'),
            @(0x1F105, '4,'), @(0x1F106, '5,'), @(0x1F107, '6,'), @(0x1F108, '7,'),
            @(0x1F109, '8,'), @(0x1F10A, '9,'), @(0x1F110, '(A)'), @(0x1F111, '(B)'),
            @(0x1F112, '(C)'), @(0x1F113, '(D)'), @(0x1F114, '(E)'), @(0x1F115, '(F)'),
            @(0x1F116, '(G)'), @(0x1F117, '(H)'), @(0x1F118, '(I)'), @(0x1F119, '(J)'),
            @(0x1F11A, '(K)'), @(0x1F11B, '(L)'), @(0x1F11C, '(M)'), @(0x1F11D, '(N)'),
            @(0x1F11E, '(O)'), @(0x1F11F, '(P)'), @(0x1F120, '(Q)'), @(0x1F121, '(R)'),
            @(0x1F122, '(S)'), @(0x1F123, '(T)'), @(0x1F124, '(U)'), @(0x1F125, '(V)'),
            @(0x1F126, '(W)'), @(0x1F127, '(X)'), @(0x1F128, '(Y)'), @(0x1F129, '(Z)'))) {
        $Normalized = $Normalized.Replace([char]::ConvertFromUtf32($Pair[0]), [string]$Pair[1])
    }
    # Wave 167 batch C (install.sh parity): the
    # shorthand format controls U+1BCA0-1BCA3 are
    # UTS46-ignored; the multi-character NFKC rows
    # above are the rest of that wave's class.
    $Normalized = [regex]::Replace($Normalized, '\uD82F[\uDCA0-\uDCA3]', '')
    foreach ($Ignored in @([char]0x00AD, [char]0x200B, [char]0x2060, [char]0xFE0F, [char]0x034F,
            [char]0x180B, [char]0x180C, [char]0x180D, [char]0x180F, [char]0x2064, [char]0xFEFF,
            [char]0x200C, [char]0x200D)) {
        $Normalized = $Normalized.Replace([string]$Ignored, "")
    }
    return $Normalized
}

# Wave 155 batch C (install.sh parity): spelling that
# same default GitHub v0.1.0 download base explicitly
# in VIBE_ROUTER_BASE_URL evaded the refusal above and
# downloaded, the 404 then blaming unpublished assets.
# The explicit GitHub v0.1.0 base is the old release
# however spelled (scheme/host/path case, www host,
# trailing slash, and the wave-156 spellings below),
# whatever version rides beside it;
# a genuine mirror base still installs.
if ($env:VIBE_ROUTER_BASE_URL) {
    # Wave 156 batch C (install.sh parity): normalize
    # before judging - a default port, trailing-dot
    # host, userinfo, percent-encoding, dot segments,
    # or a doubled slash resolves to the same asset.
    $BaseNorm = $env:VIBE_ROUTER_BASE_URL.ToLowerInvariant().Replace('\', '/')
    # Wave 165 batch C (install.sh parity):
    # normalize before the query/fragment split
    # and percent-decode too, so a fullwidth
    # question/hash/percent states what it spells.
    # Wave 166 batch C (install.sh parity): one
    # pass was not enough - the percent-encoded
    # fullwidth percent (%EF%BC%8567ithub.com)
    # decoded to a fullwidth percent only after
    # the split/decode had run and died as a
    # malformed authority instead of refusing by
    # name (the plain %2567ithub double encoding
    # and a percent-encoded query/fragment/slash
    # evaded the same way). Judge to a fixed
    # point, bounded, lowering again each round
    # (a decoded or normalized letter states its
    # case only once it appears).
    for ($BaseRound = 0; $BaseRound -lt 8; $BaseRound++) {
        $BasePrev = $BaseNorm
        $BaseNorm = (ConvertTo-IdnaNormalized $BaseNorm).ToLowerInvariant().Replace('\', '/')
        $BaseNorm = ($BaseNorm -split '[?#]')[0]
        try { $BaseNorm = [uri]::UnescapeDataString($BaseNorm) } catch { }
        $BaseNorm = (ConvertTo-IdnaNormalized $BaseNorm).ToLowerInvariant().Replace('\', '/')
        if ($BaseNorm -eq $BasePrev) { break }
    }
    # Wave 162 batch C (install.sh parity): curl
    # resolves a single or tripled scheme slash to
    # the same host; collapse for judgement, and
    # for the mirror base below alike.
    $BaseNorm = $BaseNorm -replace '^(https?)://*', '$1://'
    if ($BaseNorm -match '^(https?)://([^/]*)(/.*)?$') {
        $BaseScheme = $Matches[1]
        $BaseAuthority = $Matches[2]
        $BasePath = $Matches[3]
        if ($BaseAuthority.Contains('@')) {
            $BaseAuthority = ($BaseAuthority -split '@')[-1]
        }
        # Wave 157 batch C (install.sh parity): the
        # port is numeric, so a leading-zero default
        # port (:0443, :080) is the same GitHub asset;
        # normalize its leading zeros before judging.
        # Wave 159 batch C (install.sh parity): an
        # empty port (github.com:/) is the scheme
        # default, the same asset again; strip it
        # before judging.
        $BaseAuthority = $BaseAuthority -replace ':$', ''
        if ($BaseAuthority -match '^(.*):0+([0-9]+)$') {
            $BaseAuthority = $Matches[1] + ':' + $Matches[2]
        }
        if ($BaseScheme -eq 'https' -and $BaseAuthority.EndsWith(':443')) {
            $BaseAuthority = $BaseAuthority.Substring(0, $BaseAuthority.Length - 4)
        }
        if ($BaseScheme -eq 'http' -and $BaseAuthority.EndsWith(':80')) {
            $BaseAuthority = $BaseAuthority.Substring(0, $BaseAuthority.Length - 3)
        }
        $BaseAuthority = $BaseAuthority.TrimEnd('.')
        $BaseSegments = @()
        foreach ($BaseSeg in ($BasePath -split '/')) {
            if ($BaseSeg -eq '' -or $BaseSeg -eq '.') { continue }
            if ($BaseSeg -eq '..') {
                if ($BaseSegments.Count -gt 1) {
                    $BaseSegments = @($BaseSegments[0..($BaseSegments.Count - 2)])
                } elseif ($BaseSegments.Count -eq 1) {
                    $BaseSegments = @()
                }
                continue
            }
            $BaseSegments += $BaseSeg
        }
        $BaseNorm = $BaseScheme + '://' + $BaseAuthority + '/' + ($BaseSegments -join '/')
    }
    # Wave 177 batch C (install.sh parity): the
    # v0.1.0+build segment spells the same old
    # release and evaded the refusal.
    if ($BaseNorm -in @(
            'https://github.com/chukarai/vibe_router/releases/download/v0.1.0',
            'http://github.com/chukarai/vibe_router/releases/download/v0.1.0',
            'https://www.github.com/chukarai/vibe_router/releases/download/v0.1.0',
            'http://www.github.com/chukarai/vibe_router/releases/download/v0.1.0') -or
        $BaseNorm -like 'https://github.com/chukarai/vibe_router/releases/download/v0.1.0+*' -or
        $BaseNorm -like 'http://github.com/chukarai/vibe_router/releases/download/v0.1.0+*' -or
        $BaseNorm -like 'https://www.github.com/chukarai/vibe_router/releases/download/v0.1.0+*' -or
        $BaseNorm -like 'http://www.github.com/chukarai/vibe_router/releases/download/v0.1.0+*') {
        throw "install: release v0.1.0 predates the installer assets (the first release with them is 1.0.0) and cannot be installed by this script from GitHub; nothing was downloaded or installed. Build from source instead (see README Install)"
    }
}

$BaseUrl = if ($env:VIBE_ROUTER_BASE_URL) { $env:VIBE_ROUTER_BASE_URL }
           else { "https://github.com/$Repo/releases/download/v$Version" }
# Wave 160/161 batch C (install.sh parity): an
# IDNA-spelled mirror base is the same host;
# normalize it so it installs instead of dying as
# a malformed authority.
$BaseUrl = ConvertTo-IdnaNormalized $BaseUrl
$BaseUrl = $BaseUrl -replace '^(?i)(https?)://*', '$1://'
# Wave 166 batch C (install.sh parity): a mirror
# host spelled through the double layer
# (%EF%BC%856Dirror.example, %256Dirror.example)
# died as a malformed authority instead of
# installing. Decode the host[:port] alone to
# the same fixed point - never the userinfo
# (credential data) and never the path (the
# mirror's own encoding) - and only when the
# decoded form is a plain host[:port].
if ($BaseUrl -match '^(?i)(https?)://([^/]*)(/.*)?$') {
    $MirrorScheme = $Matches[1]
    $MirrorAuthority = $Matches[2]
    $MirrorSuffix = $Matches[3]
    $MirrorUserinfo = ''
    $MirrorHostPort = $MirrorAuthority
    if ($MirrorAuthority.Contains('@')) {
        $MirrorAt = $MirrorAuthority.LastIndexOf('@')
        $MirrorUserinfo = $MirrorAuthority.Substring(0, $MirrorAt + 1)
        $MirrorHostPort = $MirrorAuthority.Substring($MirrorAt + 1)
    }
    if ($MirrorHostPort.Contains('%')) {
        $MirrorDecoded = $MirrorHostPort
        for ($MirrorRound = 0; $MirrorRound -lt 8; $MirrorRound++) {
            $MirrorPrev = $MirrorDecoded
            $MirrorDecoded = ConvertTo-IdnaNormalized $MirrorDecoded
            try { $MirrorDecoded = [uri]::UnescapeDataString($MirrorDecoded) } catch { }
            $MirrorDecoded = ConvertTo-IdnaNormalized $MirrorDecoded
            if ($MirrorDecoded -eq $MirrorPrev) { break }
        }
        if ($MirrorDecoded -match '^[A-Za-z0-9._-]+(:[0-9]*)?$') {
            $BaseUrl = $MirrorScheme + '://' + $MirrorUserinfo + $MirrorDecoded + $MirrorSuffix
        }
    }
}
# A mirror base URL pasted with a trailing slash doubled
# the separator in every download URL, which strict
# static hosts 404 (wave 101 batch C). Strip trailing
# slashes, never the scheme's own `//` (a bare
# `https://` used to trim to `https:`).
while ($BaseUrl.EndsWith('/') -and -not $BaseUrl.EndsWith('://')) {
    $BaseUrl = $BaseUrl.TrimEnd('/')
}
# A mirror base carrying a query string or fragment (or
# no scheme/host at all) mangles every download path,
# and the failure then blamed unpublished assets
# (wave 104 batch C, install.sh parity). Refuse it by
# name before any download; the pasted value is never
# printed (it may carry a token).
if ($BaseUrl -match '[?#\s\x00-\x1F\x7F]') {
    throw "install: VIBE_ROUTER_BASE_URL must not contain a query string, fragment, whitespace, or control characters; give the bare release-asset base URL"
}
if ($BaseUrl -match '^(?i)file://') {
    # install.sh accepts a file:// mirror base (curl
    # does); Invoke-WebRequest does not, and the generic
    # "not a valid base URL" below never named that
    # (wave 120 batch C). Name the defect and the HTTP
    # remedy the release checklist states.
    throw "install: VIBE_ROUTER_BASE_URL does not support a file:// base URL on Windows (Invoke-WebRequest cannot fetch it); serve the release-asset directory over local HTTP and give that http:// base instead"
}
if ($BaseUrl -notmatch '^(?i)https?://[^/]') {
    throw "install: VIBE_ROUTER_BASE_URL is not a valid base URL (expected e.g. https://github.com/$Repo/releases/download/v$Version)"
}
# A garbage authority (bad/oversized port, empty host,
# unbalanced bracket) passed the scheme check above,
# reached the download verbatim, and the failure then
# blamed unpublished release assets (wave 114 batch C,
# install.sh parity). Judge the authority here, before
# any download; the pasted value is never printed (it
# may carry credentials). Userinfo mirrors stay valid,
# as do bracketed IPv6, a trailing-dot host, and an
# empty port (the scheme default).
$Authority = (($BaseUrl -replace '^(?i)https?://', '') -split '/')[0]
$HostPort = $Authority -replace '^.*@', ''
$AuthorityOk = $false
$NumericHostTotal = $null
$BasePort = $null
if ($HostPort -match '^\[([0-9A-Fa-f:.]+)\](?::([0-9]*))?$') {
    # Strict IPv6 grammar (wave 115 batch C,
    # install.sh parity): the charset check alone let
    # `[1:2:3]`, a nine-group literal, and a garbage
    # IPv4 tail reach the download. TryParse judges
    # the grammar; the family check keeps a bracketed
    # IPv4 out, and the capture charset already keeps
    # a zone id (`%25eth0`) out.
    $Ipv6Inner = $Matches[1]
    $Ipv6Port = $Matches[2]
    $ParsedIp = $null
    # An IPv4 tail's octets carry no leading zeros
    # either (install.sh valid_ipv4 parity), whatever
    # TryParse tolerates.
    $Ipv4TailOk = $true
    if ($Ipv6Inner -match '\.') {
        $Tail = ($Ipv6Inner -split ':')[-1]
        foreach ($Octet in ($Tail -split '\.')) {
            if ($Octet -match '^0[0-9]') { $Ipv4TailOk = $false }
        }
    }
    if ($Ipv4TailOk -and
        [System.Net.IPAddress]::TryParse($Ipv6Inner, [ref]$ParsedIp) -and
        $ParsedIp.AddressFamily -eq [System.Net.Sockets.AddressFamily]::InterNetworkV6) {
        $AuthorityOk = $true
        $BasePort = $Ipv6Port
    }
# Wave 169 batch C (install.sh parity): a genuine
# IDN mirror host (münchen.example) died as a
# malformed authority instead of installing;
# Unicode letters/marks/numbers are host
# characters, ASCII garbage beside them still
# fails the shape checks below. Static only: no
# PowerShell here to run it.
} elseif ($HostPort -match '^([\p{L}\p{M}\p{N}._-]+)(?::([0-9]*))?$') {
    $BaseHost = $Matches[1]
    $CapturedPort = $Matches[2]
    if ($BaseHost -notmatch '^\.' -and $BaseHost -notmatch '\.\.' -and
        $BaseHost -notmatch '^-' -and $BaseHost -notmatch '-$' -and
        $BaseHost -notmatch '\.-' -and $BaseHost -notmatch '-\.') {
        # An all-numeric dotted host is judged as a URL
        # IPv4 spelling (wave 116 batch C, install.sh
        # parity): `999.1.1.1`, `1.2.3.4.5`, `08.1.1.1`,
        # `256.1`, and `4294967296` passed the charset
        # check, reached the download verbatim, and the
        # failure blamed unpublished assets. One to four
        # labels; a leading zero spells octal
        # (`0377.0.0.1` stays valid, `08` does not);
        # labels before the last are at most 255 and the
        # last carries the remaining bytes (`127.1`,
        # `255.16777215`, `1234` stay valid). One
        # trailing root dot is judged after stripping it.
        $NumericHostOk = $true
        $NumericCandidate = $BaseHost -replace '\.$', ''
        # Hex labels are the same spelling class
        # (wave 125 batch C, install.sh parity):
        # `0x7f000001` reaches loopback through
        # inet_aton parsing but read as a hostname
        # here, neither range-judged nor bypassed.
        # The 32-bit total is kept for the loopback
        # judgement below.
        if ($NumericCandidate -match '^((0[xX][0-9A-Fa-f]+|[0-9]+)\.)*(0[xX][0-9A-Fa-f]+|[0-9]+)$') {
            $NumericLabels = $NumericCandidate -split '\.'
            if ($NumericLabels.Count -gt 4) { $NumericHostOk = $false }
            $LastMax = @(4294967295, 16777215, 65535, 255)[$NumericLabels.Count - 1]
            $NumericTotal = [uint64]0
            for ($i = 0; $NumericHostOk -and $i -lt $NumericLabels.Count; $i++) {
                $Label = $NumericLabels[$i]
                $Value = [uint64]0
                if ($Label -match '^0[xX]') {
                    if ($Label.Length -gt 14) { $NumericHostOk = $false; break }
                    try { $Value = [Convert]::ToUInt64($Label.Substring(2), 16) }
                    catch { $NumericHostOk = $false; break }
                } elseif ($Label.Length -gt 1 -and $Label.StartsWith('0')) {
                    if ($Label -match '[89]') { $NumericHostOk = $false; break }
                    try { $Value = [Convert]::ToUInt64($Label, 8) }
                    catch { $NumericHostOk = $false; break }
                } elseif (-not [uint64]::TryParse($Label, [ref]$Value)) {
                    $NumericHostOk = $false; break
                }
                $Limit = if ($i -lt $NumericLabels.Count - 1) { 255 } else { $LastMax }
                if ($Value -gt $Limit) { $NumericHostOk = $false; break }
                if ($i -lt $NumericLabels.Count - 1) {
                    $NumericTotal += $Value -shl (8 * (3 - $i))
                } else {
                    $NumericTotal += $Value
                }
            }
            if ($NumericHostOk) { $NumericHostTotal = $NumericTotal }
        }
        if ($NumericHostOk) {
            $AuthorityOk = $true
            $BasePort = $CapturedPort
        }
    }
}
if ($AuthorityOk -and $BasePort) {
    $PortDigits = $BasePort.TrimStart('0')
    if (-not $PortDigits -or $PortDigits.Length -gt 5 -or [int]$PortDigits -gt 65535) {
        $AuthorityOk = $false
    }
}
if (-not $AuthorityOk) {
    throw "install: VIBE_ROUTER_BASE_URL has a malformed authority (bad host or port); give the bare release-asset base URL (expected e.g. https://github.com/$Repo/releases/download/v$Version)"
}
# Display form with any userinfo redacted (wave 109
# batch C, install.sh parity): a mirror base carrying
# credentials was printed verbatim in the
# download-failure message below, where logs keep it.
# The userinfo match is greedy to the LAST `@` in the
# authority (wave 118 batch C, install.sh parity): a
# password carrying an `@` leaked everything after
# the first one into the printed form.
$DisplayBaseUrl = $BaseUrl -replace '^(https?://)[^/]+@', '$1***@'
# A loopback mirror must never be reached through a
# proxy (wave 118 batch C, install.sh parity): the
# [::1] spelling is the one proxy handling does not
# auto-bypass. -NoProxy exists only on newer
# PowerShell hosts, so it is splatted in only where
# the parameter exists.
$MirrorHost = if ($HostPort -match '^\[(.+)\]') { $Matches[1] } else { ($HostPort -split ':')[0] }
# Judged by parsed value, not spelling patterns
# (wave 125 batch C, install.sh parity): the regex
# list missed numeric spellings that resolve to
# loopback (`2130706433`, `0177.0.0.1`,
# `0x7f000001`, bare `0`) and zero-padded IPv6
# forms, while a hostname spelled
# 127.example.com is a remote mirror and keeps
# the proxy. Mapped/unspecified IPv6 forms bypass
# too, as proof.sh's parse already does.
$IsLoopbackMirror = $false
if ($MirrorHost -in @('localhost', 'localhost.')) {
    $IsLoopbackMirror = $true
} elseif ($null -ne $NumericHostTotal) {
    $FirstOctet = $NumericHostTotal -shr 24
    $IsLoopbackMirror = ($FirstOctet -eq 127 -or $FirstOctet -eq 0)
} else {
    $MirrorIp = $null
    if ([System.Net.IPAddress]::TryParse($MirrorHost, [ref]$MirrorIp)) {
        $Bytes = $MirrorIp.GetAddressBytes()
        if ($Bytes.Length -eq 4) {
            $IsLoopbackMirror = ($Bytes[0] -eq 127 -or $Bytes[0] -eq 0)
        } elseif ($Bytes.Length -eq 16) {
            $HeadZero = $true
            for ($i = 0; $i -lt 15; $i++) {
                if ($Bytes[$i] -ne 0) { $HeadZero = $false }
            }
            $Mapped = $true
            for ($i = 0; $i -lt 10; $i++) {
                if ($Bytes[$i] -ne 0) { $Mapped = $false }
            }
            if ($Bytes[10] -ne 255 -or $Bytes[11] -ne 255) { $Mapped = $false }
            $IsLoopbackMirror = ($HeadZero -and $Bytes[15] -le 1) -or
                ($Mapped -and ($Bytes[12] -eq 127 -or $Bytes[12] -eq 0))
        }
    }
}
$DownloadArgs = @{}
if ($IsLoopbackMirror -and (Get-Command Invoke-WebRequest).Parameters.ContainsKey('NoProxy')) {
    $DownloadArgs['NoProxy'] = $true
}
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
        # Archive bound is generous total time (no
        # stall-speed knob here); checksums are small.
        Invoke-WebRequest @DownloadArgs -Uri "$BaseUrl/$Archive" -TimeoutSec 900 -OutFile (Join-Path $Tmp $Archive)
        Invoke-WebRequest @DownloadArgs -Uri "$BaseUrl/checksums.txt" -TimeoutSec 60 -OutFile (Join-Path $Tmp "checksums.txt")
        # Size caps before either file is processed
        # (wave 127 batch C, install.sh parity):
        # Invoke-WebRequest has no max-filesize knob,
        # and the checksums file was read whole by
        # Get-Content below while install.sh capped it
        # at 1 MiB during download (wave 126). Refuse
        # an implausibly large archive/checksums by
        # name before hashing or unpacking it.
        if ((Get-Item (Join-Path $Tmp $Archive)).Length -gt 268435456) {
            throw "install: downloaded $Archive is implausibly large (over 256 MiB); refusing to install a bad archive. Nothing was installed."
        }
        if ((Get-Item (Join-Path $Tmp "checksums.txt")).Length -gt 1048576) {
            throw "install: downloaded checksums.txt is implausibly large (over 1 MiB); refusing to install. Nothing was installed."
        }
    } catch {
        # The size-cap refusals above already name the
        # defect; do not rewrap them as a download
        # failure blaming unpublished assets.
        if ($_.Exception.Message -like 'install: downloaded*implausibly large*') { throw }
        throw "install: download failed from $DisplayBaseUrl - release v$Version may not publish installer assets for $Target yet (the first release with them is 1.0.0). Build from source instead (see README Install). ($($_.Exception.Message))"
    }

    $expected = $null
    foreach ($line in Get-Content (Join-Path $Tmp "checksums.txt")) {
        # A leading-space line split into an empty first
        # field and read as no entry, a UTF-8 BOM glued
        # itself to the first digest, and a `.\name`
        # filename (the Windows path spelling) read as
        # no entry (wave 118 batch C, install.sh
        # parity); trim and normalise before matching.
        $parts = (($line -replace '^\uFEFF', '').Trim()) -split '\s+'
        # A mirror checksums.txt may spell the filename
        # `./name` or `*name` (wave 102 batch C,
        # install.sh parity); normalise before matching.
        # Wave 120 batch C: the combined `*./name`
        # spelling (`sha256sum -b ./file`) needs the
        # binary marker stripped before the ./ prefix.
        $entry = if ($parts.Count -ge 2) { $parts[1] -replace '^\*', '' } else { $null }
        # Repeated ././ (or .\.\.) prefixes strip
        # too (wave 121 batch C, install.sh parity).
        while ($entry -and ($entry.StartsWith('./') -or $entry.StartsWith('.\'))) {
            $entry = $entry.Substring(2)
        }
        if ($entry -eq $Archive) {
            # Duplicate entries (wave 111 batch C):
            # install.sh fails closed on them; taking
            # the last here silently blessed whichever
            # digest came second. Refuse by name.
            if ($expected) {
                throw "install: duplicate checksum entries for $Archive in checksums.txt; refusing to install"
            }
            $expected = $parts[0].ToLower()
        }
    }
    if (-not $expected) { throw "install: no checksum entry for $Archive in checksums.txt" }
    # A digest field that is not 64 hex characters
    # (wave 117 batch C, install.sh parity) was echoed
    # verbatim in the mismatch message below, escape
    # sequences included. Name the defect without
    # printing the field.
    if ($expected -notmatch '^[0-9a-f]{64}$') {
        throw "install: malformed checksum entry for $Archive in checksums.txt (digest is not 64 hex characters); refusing to install"
    }
    $actual = (Get-FileHash -Algorithm SHA256 (Join-Path $Tmp $Archive)).Hash.ToLower()
    if ($actual -ne $expected) {
        throw "install: checksum mismatch for $Archive (expected $expected, got $actual) - refusing to install"
    }

    # A corrupt archive whose checksum matches (both
    # come from the same mirror) died with a raw
    # Expand-Archive error (wave 105 batch C,
    # install.sh parity). Name it; nothing installed.
    try {
        Expand-Archive -Path (Join-Path $Tmp $Archive) -DestinationPath $Tmp
    } catch {
        throw "install: could not unpack $Archive - the archive is corrupt or not a zip. Nothing was installed; any existing install is untouched. The release or mirror is serving a bad archive. ($($_.Exception.Message))"
    }
    # Test-run the STAGED binary before installing (wave 89
    # batch C): copying first and testing after would
    # destroy a working existing install when the new
    # binary cannot run here (non-AMD64 without emulation).
    $Staged = Join-Path $Tmp "vibe-router-$Version-$Target\vibe-router.exe"
    # A missing staged binary is an archive-layout error,
    # not a platform failure: name it before the test-run
    # can blame the architecture (wave 97 batch C).
    # -PathType Leaf (wave 127 batch C, install.sh
    # -f parity): a directory named vibe-router.exe
    # passed Test-Path and died raw on the test-run
    # below instead of earning the layout refusal.
    if (-not (Test-Path $Staged -PathType Leaf)) {
        throw "install: unexpected archive layout: $Archive does not contain vibe-router-$Version-$Target\vibe-router.exe. Nothing was installed; any existing install is untouched."
    }
    if ((Get-Item $Staged).Length -gt 536870912) {
        throw "install: the unpacked binary in $Archive is implausibly large (over 512 MiB); refusing to install a bad archive. Nothing was installed; any existing install is untouched."
    }
    $stagedVersionOutput = & $Staged --version
    if ($LASTEXITCODE -ne 0) {
        throw "install: the downloaded binary does not run on this system (only x86_64/AMD64 Windows is published). Nothing was installed; any existing install is untouched. Build from source instead (see README Install)."
    }
    # The archive name and checksum come from the same
    # source, so neither proves the binary inside is
    # the version asked for (wave 102 batch C,
    # install.sh parity): its own --version must agree.
    $stagedVersion = ("$stagedVersionOutput" -split '\s+')[-1] -replace '^v', ''
    if ($stagedVersion -ne $Version) {
        # Mirror-controlled token: never echo a
        # control-carrying one (wave 112 batch C).
        if ($stagedVersion -match '[\x00-\x1F\x7F]') { $stagedVersion = "(control-carrying value)" }
        throw "install: the downloaded binary reports version '$stagedVersion', which does not match the requested version '$Version'. Nothing was installed; any existing install is untouched. The release or mirror is serving the wrong archive."
    }
    try {
        New-Item -ItemType Directory -Force $InstallDir | Out-Null
    } catch {
        throw "install: could not create install directory $InstallDir (permission?); set VIBE_ROUTER_INSTALL_DIR to a writable directory. ($($_.Exception.Message))"
    }
    try {
        Copy-Item $Staged $Destination -Force
    } catch {
        # Upgrading over a running router: Windows locks
        # the running exe, and the raw Copy-Item error
        # named neither the cause nor the remedy (wave
        # 102 batch C). Nothing was installed.
        throw "install: could not replace $InstallDir\vibe-router.exe - is it running? Stop the running Vibe Router and re-run the installer. ($($_.Exception.Message))"
    }

    Write-Host "Installed: $InstallDir\vibe-router.exe"
    & (Join-Path $InstallDir "vibe-router.exe") --version
    # PATH entries spelled with a trailing separator
    # or `\.` (wave 117 batch C, install.sh parity)
    # name the same directory, but the raw comparison
    # falsely said the install dir was not on PATH.
    # Wave 118 batch C: the same false note for a
    # doubled separator, an interior `\.` or `..`
    # segment, forward-slash spellings, and a
    # relative entry. Compare full paths instead:
    # GetFullPath resolves every spelling above
    # (relative against the current location, which
    # is where a relative PATH entry resolves too).
    # An empty entry names nothing here (PowerShell
    # does not run bare commands from the cwd), and
    # a drive root keeps its trailing separator (the
    # wave-117 drive-relative trap).
    # Wave 119 batch C (wave-118 deferred): GetFullPath
    # does not resolve a junction/symlink, so a PATH
    # entry through one (C:\link\bin where C:\link is a
    # junction to the install dir's parent) still read
    # as a different directory and the note falsely
    # said not on PATH — install.sh's physical-directory
    # comparison resolved the symlink twin. Walk the
    # components, rewriting the first reparse point
    # found to its target (relative symlink targets
    # resolve against the link's parent), and repeat
    # for chained links; the hop cap keeps a link cycle
    # bounded, falling back to the spelling comparison.
    # Segments that do not exist yet are kept as-is, so
    # a not-yet-created tail under a junction still
    # resolves through its existing parent.
    function Resolve-ReparsePath([string]$Path) {
        for ($hop = 0; $hop -lt 40; $hop++) {
            $root = [System.IO.Path]::GetPathRoot($Path)
            if (-not $root) { return $Path }
            $current = $root
            $rewritten = $null
            foreach ($segment in ($Path.Substring($root.Length) -split '[\\/]+' |
                    Where-Object { $_ })) {
                $current = Join-Path $current $segment
                $item = Get-Item -LiteralPath $current -Force `
                    -ErrorAction SilentlyContinue
                if ($item -and $item.LinkType -and $item.Target) {
                    $target = @($item.Target)[0]
                    if (-not [System.IO.Path]::IsPathRooted($target)) {
                        $target = Join-Path (Split-Path -Parent $current) $target
                    }
                    $tail = $Path.Substring($current.Length).TrimStart('\', '/')
                    $rewritten = if ($tail) { Join-Path $target $tail } else { $target }
                    break
                }
            }
            if (-not $rewritten) { return $Path }
            $Path = [System.IO.Path]::GetFullPath($rewritten)
        }
        return $Path
    }
    function Get-CanonicalDir([string]$Path) {
        if (-not $Path) { return "" }
        try {
            $candidate = $Path
            if (-not [System.IO.Path]::IsPathRooted($candidate)) {
                $candidate = Join-Path (Get-Location).Path $candidate
            }
            $full = Resolve-ReparsePath ([System.IO.Path]::GetFullPath($candidate))
        } catch {
            return $Path
        }
        if ($full.Length -gt 3) { $full = $full.TrimEnd('\', '/') }
        return $full
    }
    $PathEntries = @($env:PATH -split ';' | ForEach-Object { Get-CanonicalDir $_ })
    if ($PathEntries -notcontains (Get-CanonicalDir $InstallDir)) {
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
