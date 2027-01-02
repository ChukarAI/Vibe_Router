#!/bin/sh
# Vibe Router installer — downloads a prebuilt binary from GitHub
# Releases, verifies its SHA-256 checksum, and installs it.
#
#   curl -fsSL https://raw.githubusercontent.com/ChukarAI/Vibe_Router/main/install.sh | sh
#
# Environment overrides:
#   VIBE_ROUTER_VERSION      version to install (default: latest release)
#   VIBE_ROUTER_INSTALL_DIR  install directory (default: ~/.local/bin)
#   VIBE_ROUTER_BASE_URL     release-asset base URL (default: GitHub Releases;
#                            override exists for mirrors and local testing)
#
# The old v0.1.0 release predates the installer assets
# (the first release with them is 1.0.0) and cannot be
# installed by this script from GitHub; it is refused
# by name before any download. A mirror/local rehearsal
# archive still installs via VIBE_ROUTER_BASE_URL.
set -eu

# Argument contract first (wave 119 batch C, proof/demo
# parity from wave 92): arguments were silently ignored,
# so `install.sh --help` — or any typo'd flag — went
# straight to downloading and installing. Help prints
# usage and exits 0; any other argument is a usage
# error. Neither downloads anything. The argument
# itself is never echoed (it may carry a secret or
# control characters).
usage() {
  cat <<'EOF'
Usage: install.sh

Downloads the prebuilt Vibe Router binary for this
platform from GitHub Releases, verifies its SHA-256
checksum, and installs it. Takes no arguments;
environment overrides:

  VIBE_ROUTER_VERSION      version to install (default: latest release)
  VIBE_ROUTER_INSTALL_DIR  install directory (default: ~/.local/bin)
  VIBE_ROUTER_BASE_URL     release-asset base URL (mirrors / local testing)

The old v0.1.0 release predates the installer assets
(the first release with them is 1.0.0) and cannot be
installed by this script from GitHub; until 1.0.0 is
published, build from source instead (see README
Install). A mirror/local rehearsal archive still
installs via VIBE_ROUTER_BASE_URL.
EOF
}
case "${1:-}" in
  -h|--help)
    [ "$#" -eq 1 ] || { usage >&2; exit 2; }
    usage
    exit 0
    ;;
esac
if [ "$#" -gt 0 ]; then
  echo "install: unexpected argument; the installer takes no arguments (use the VIBE_ROUTER_* environment overrides)" >&2
  usage >&2
  exit 2
fi

REPO="ChukarAI/Vibe_Router"

# curl is the download tool; without it the first use
# died with a bare "curl: not found" (wave 100 batch C).
command -v curl >/dev/null 2>&1 \
  || { echo "install: curl is required but not found; install curl, or build from source instead (see README Install)" >&2; exit 1; }
# The rest of the tool chain, named up front (wave 120
# batch C): a missing sha256sum/shasum was discovered
# only after downloading, and a missing tar/gzip read
# as "the archive is corrupt; the mirror is serving a
# bad archive" — a wrong diagnosis blaming the release
# for a local gap. Every tool the script runs is
# checked here, before any download.
for tool in uname sed tr awk cat head mktemp mkdir chmod mv rm install tar gzip wc; do
  command -v "$tool" >/dev/null 2>&1 \
    || { echo "install: $tool is required but not found; install $tool, or build from source instead (see README Install)" >&2; exit 1; }
done
if ! command -v sha256sum >/dev/null 2>&1 && ! command -v shasum >/dev/null 2>&1; then
  echo "install: sha256sum or shasum is required to verify the download but neither was found; install one, or build from source instead (see README Install)" >&2
  exit 1
fi

fail() { echo "install: $*" >&2; exit 1; }

# Wave 161 batch C: curl/IDNA (UTS46) maps every
# fullwidth alphanumeric to ASCII and ignores the
# soft hyphen / zero-width space / word joiner /
# variation selector / combining grapheme joiner
# in a host, so github.com spelled with any of
# them (a partial fullwidth host, fullwidth
# uppercase, a fullwidth .com, an ignored char
# inside the name) is the same GitHub asset.
# Wave 160 normalized only the exact fullwidth
# "github" sequence and the Unicode dots; the
# next spellings evaded the v0.1.0 by-name refusal
# below and then died as a malformed authority
# instead of refusing by name. Normalize the whole
# spelling class in one place, for judgement and
# for the mirror base alike (an IDNA-spelled
# mirror still installs). Wave 162 batch C: the
# next UTS46 layer evaded it the same way -
# compatibility letters curl/IDNA maps to ASCII
# (circled, squared, mathematical bold/italic,
# roman-numeral, and script/modifier spellings)
# and the next ignored set (Mongolian vowel
# separators, invisible plus, BOM, the remaining
# variation selectors) inside github.com died as
# a malformed authority instead of refusing by
# name, and a compatibility-spelled mirror died
# the same way instead of installing. Wave 163
# batch C: the remaining mathematical
# alphanumeric families (bold italic, script,
# bold script, fraktur, double-struck, bold
# fraktur, sans, sans bold, sans italic, sans
# bold italic, monospace, and their digits),
# uppercase roman numerals, letterlike
# spellings, the remaining modifier letters,
# and the supplementary variation selectors
# past U+E0100 evaded it the same way again.
# Wave 164 batch C: the last NFKC-to-ASCII
# spellings - superscript/subscript letters and
# digits, circled and segmented digits, the
# remaining modifier-capital and letterlike holes
# (ordinal indicators, long s, Kelvin sign,
# double-struck italic, circled italic), and the
# small/one-dot full stops and small hyphen -
# evaded it the same way again, in the host, the
# port, and the version path alike. Wave 165
# batch C: the structural NFKC spellings wave 164
# missed - fullwidth/small/vertical colon, at
# sign, percent, question, hash, backslash,
# solidus, and low line with its presentation
# forms - the multi-character spellings (roman
# VI/vi, digit-full-stop, square kA/ps), and the
# nameprep-ignored ZWNJ/ZWJ evaded it again (a
# download attempt, or a malformed-authority
# death); mirror bases in the same spellings
# died instead of installing. Wave 167 batch C:
# the remaining multi-character NFKC spellings
# (ligatures, the rest of the roman numerals,
# circled numbers past nine, digit-full-stop past
# one, square units, numero/telephone/trademark,
# the double question mark and two-dot leader)
# evaded it again: a mirror host curl/IDNA maps
# (file/hoﬆ/kg/10/iv spelled with one such char)
# died as a malformed authority instead of
# installing, and the structural spellings in the
# path (v0.1.0 with a double-question query, a
# two-dot dot segment) downloaded instead of
# refusing by name. Wave 168 batch C: the last
# NFKC-to-ASCII layer (159 codepoints:
# parenthesized letters/digits U+2474-24B5 and
# U+1F110-1F129, remaining fullwidth punctuation,
# small/vertical forms U+FE10-FE69,
# superscript/subscript + = ( ), U+203C/2048/2049,
# U+037E, digit-comma U+1F101-1F10A, doubled
# equals U+2A74-2A76, NFKC spaces) evaded it
# again: v0.1.0 with a U+2049 query downloaded
# instead of refusing by name, and a mirror
# spelled with fullwidth IPv6 brackets died as a
# malformed authority instead of installing.
# With this layer every codepoint whose NFKC is
# plain ASCII is normalized.
idna_normalize() {
  # Supplementary variation selectors U+E0100-E01EF
  # are the UTF-8 bytes F3 A0 84-87 80-BF; strip
  # them by byte class at the end. printf '%b' with
  # \0ooo is the portable octal spelling (a bare
  # \ooo in the format string is literal text under
  # dash/coreutils printf, which left backslash-digit
  # text for sed and emptied the authority).
  _idna_vs_pat=$(printf '%b' '\0363\0240[\0204-\0207][\0200-\0277]')
  # Wave 167 batch C: the shorthand format controls
  # U+1BCA0-1BCA3 are UTS46-ignored too (UTF-8
  # F0 9B B2 A0-A3); inside github.com they evaded
  # the refusal and died as a malformed authority,
  # and a mirror host carrying one died instead of
  # installing. Strip them by byte class likewise.
  _idna_sf_pat=$(printf '%b' '\0360\0233\0262[\0240-\0243]')
  printf '%s' "$1" | sed \
      -e 's/０/0/g; s/１/1/g; s/２/2/g; s/３/3/g; s/４/4/g; s/５/5/g' \
      -e 's/６/6/g; s/７/7/g; s/８/8/g; s/９/9/g; s/Ａ/A/g; s/Ｂ/B/g' \
      -e 's/Ｃ/C/g; s/Ｄ/D/g; s/Ｅ/E/g; s/Ｆ/F/g; s/Ｇ/G/g; s/Ｈ/H/g' \
      -e 's/Ｉ/I/g; s/Ｊ/J/g; s/Ｋ/K/g; s/Ｌ/L/g; s/Ｍ/M/g; s/Ｎ/N/g' \
      -e 's/Ｏ/O/g; s/Ｐ/P/g; s/Ｑ/Q/g; s/Ｒ/R/g; s/Ｓ/S/g; s/Ｔ/T/g' \
      -e 's/Ｕ/U/g; s/Ｖ/V/g; s/Ｗ/W/g; s/Ｘ/X/g; s/Ｙ/Y/g; s/Ｚ/Z/g' \
      -e 's/ａ/a/g; s/ｂ/b/g; s/ｃ/c/g; s/ｄ/d/g; s/ｅ/e/g; s/ｆ/f/g' \
      -e 's/ｇ/g/g; s/ｈ/h/g; s/ｉ/i/g; s/ｊ/j/g; s/ｋ/k/g; s/ｌ/l/g' \
      -e 's/ｍ/m/g; s/ｎ/n/g; s/ｏ/o/g; s/ｐ/p/g; s/ｑ/q/g; s/ｒ/r/g' \
      -e 's/ｓ/s/g; s/ｔ/t/g; s/ｕ/u/g; s/ｖ/v/g; s/ｗ/w/g; s/ｘ/x/g' \
      -e 's/ｙ/y/g; s/ｚ/z/g; s/－/-/g; s/。/./g; s/．/./g; s/｡/./g' \
      -e 's/Ⓐ/A/g; s/ⓐ/a/g; s/Ⓑ/B/g; s/ⓑ/b/g; s/Ⓒ/C/g; s/ⓒ/c/g' \
      -e 's/Ⓓ/D/g; s/ⓓ/d/g; s/Ⓔ/E/g; s/ⓔ/e/g; s/Ⓕ/F/g; s/ⓕ/f/g' \
      -e 's/Ⓖ/G/g; s/ⓖ/g/g; s/Ⓗ/H/g; s/ⓗ/h/g; s/Ⓘ/I/g; s/ⓘ/i/g' \
      -e 's/Ⓙ/J/g; s/ⓙ/j/g; s/Ⓚ/K/g; s/ⓚ/k/g; s/Ⓛ/L/g; s/ⓛ/l/g' \
      -e 's/Ⓜ/M/g; s/ⓜ/m/g; s/Ⓝ/N/g; s/ⓝ/n/g; s/Ⓞ/O/g; s/ⓞ/o/g' \
      -e 's/Ⓟ/P/g; s/ⓟ/p/g; s/Ⓠ/Q/g; s/ⓠ/q/g; s/Ⓡ/R/g; s/ⓡ/r/g' \
      -e 's/Ⓢ/S/g; s/ⓢ/s/g; s/Ⓣ/T/g; s/ⓣ/t/g; s/Ⓤ/U/g; s/ⓤ/u/g' \
      -e 's/Ⓥ/V/g; s/ⓥ/v/g; s/Ⓦ/W/g; s/ⓦ/w/g; s/Ⓧ/X/g; s/ⓧ/x/g' \
      -e 's/Ⓨ/Y/g; s/ⓨ/y/g; s/Ⓩ/Z/g; s/ⓩ/z/g; s/🄰/A/g; s/🄱/B/g' \
      -e 's/🄲/C/g; s/🄳/D/g; s/🄴/E/g; s/🄵/F/g; s/🄶/G/g; s/🄷/H/g' \
      -e 's/🄸/I/g; s/🄹/J/g; s/🄺/K/g; s/🄻/L/g; s/🄼/M/g; s/🄽/N/g' \
      -e 's/🄾/O/g; s/🄿/P/g; s/🅀/Q/g; s/🅁/R/g; s/🅂/S/g; s/🅃/T/g' \
      -e 's/🅄/U/g; s/🅅/V/g; s/🅆/W/g; s/🅇/X/g; s/🅈/Y/g; s/🅉/Z/g' \
      -e 's/𝐀/A/g; s/𝐁/B/g; s/𝐂/C/g; s/𝐃/D/g; s/𝐄/E/g; s/𝐅/F/g' \
      -e 's/𝐆/G/g; s/𝐇/H/g; s/𝐈/I/g; s/𝐉/J/g; s/𝐊/K/g; s/𝐋/L/g' \
      -e 's/𝐌/M/g; s/𝐍/N/g; s/𝐎/O/g; s/𝐏/P/g; s/𝐐/Q/g; s/𝐑/R/g' \
      -e 's/𝐒/S/g; s/𝐓/T/g; s/𝐔/U/g; s/𝐕/V/g; s/𝐖/W/g; s/𝐗/X/g' \
      -e 's/𝐘/Y/g; s/𝐙/Z/g; s/𝐚/a/g; s/𝐛/b/g; s/𝐜/c/g; s/𝐝/d/g' \
      -e 's/𝐞/e/g; s/𝐟/f/g; s/𝐠/g/g; s/𝐡/h/g; s/𝐢/i/g; s/𝐣/j/g' \
      -e 's/𝐤/k/g; s/𝐥/l/g; s/𝐦/m/g; s/𝐧/n/g; s/𝐨/o/g; s/𝐩/p/g' \
      -e 's/𝐪/q/g; s/𝐫/r/g; s/𝐬/s/g; s/𝐭/t/g; s/𝐮/u/g; s/𝐯/v/g' \
      -e 's/𝐰/w/g; s/𝐱/x/g; s/𝐲/y/g; s/𝐳/z/g; s/𝐴/A/g; s/𝐵/B/g' \
      -e 's/𝐶/C/g; s/𝐷/D/g; s/𝐸/E/g; s/𝐹/F/g; s/𝐺/G/g; s/𝐻/H/g' \
      -e 's/𝐼/I/g; s/𝐽/J/g; s/𝐾/K/g; s/𝐿/L/g; s/𝑀/M/g; s/𝑁/N/g' \
      -e 's/𝑂/O/g; s/𝑃/P/g; s/𝑄/Q/g; s/𝑅/R/g; s/𝑆/S/g; s/𝑇/T/g' \
      -e 's/𝑈/U/g; s/𝑉/V/g; s/𝑊/W/g; s/𝑋/X/g; s/𝑌/Y/g; s/𝑍/Z/g' \
      -e 's/𝑎/a/g; s/𝑏/b/g; s/𝑐/c/g; s/𝑑/d/g; s/𝑒/e/g; s/𝑓/f/g' \
      -e 's/𝑔/g/g; s/𝑖/i/g; s/𝑗/j/g; s/𝑘/k/g; s/𝑙/l/g; s/𝑚/m/g' \
      -e 's/𝑛/n/g; s/𝑜/o/g; s/𝑝/p/g; s/𝑞/q/g; s/𝑟/r/g; s/𝑠/s/g' \
      -e 's/𝑡/t/g; s/𝑢/u/g; s/𝑣/v/g; s/𝑤/w/g; s/𝑥/x/g; s/𝑦/y/g' \
      -e 's/𝑨/A/g; s/𝑩/B/g; s/𝑪/C/g; s/𝑫/D/g; s/𝑬/E/g; s/𝑭/F/g' \
      -e 's/𝑮/G/g; s/𝑯/H/g; s/𝑰/I/g; s/𝑱/J/g; s/𝑲/K/g; s/𝑳/L/g' \
      -e 's/𝑴/M/g; s/𝑵/N/g; s/𝑶/O/g; s/𝑷/P/g; s/𝑸/Q/g; s/𝑹/R/g' \
      -e 's/𝑺/S/g; s/𝑻/T/g; s/𝑼/U/g; s/𝑽/V/g; s/𝑾/W/g; s/𝑿/X/g' \
      -e 's/𝒀/Y/g; s/𝒁/Z/g; s/𝒂/a/g; s/𝒃/b/g; s/𝒄/c/g; s/𝒅/d/g' \
      -e 's/𝒆/e/g; s/𝒇/f/g; s/𝒈/g/g; s/𝒉/h/g; s/𝒊/i/g; s/𝒋/j/g' \
      -e 's/𝒌/k/g; s/𝒍/l/g; s/𝒎/m/g; s/𝒏/n/g; s/𝒐/o/g; s/𝒑/p/g' \
      -e 's/𝒒/q/g; s/𝒓/r/g; s/𝒔/s/g; s/𝒕/t/g; s/𝒖/u/g; s/𝒗/v/g' \
      -e 's/𝒘/w/g; s/𝒙/x/g; s/𝒚/y/g; s/𝒛/z/g; s/𝒜/A/g; s/𝒞/C/g' \
      -e 's/𝒟/D/g; s/𝒢/G/g; s/𝒥/J/g; s/𝒦/K/g; s/𝒩/N/g; s/𝒪/O/g' \
      -e 's/𝒫/P/g; s/𝒬/Q/g; s/𝒮/S/g; s/𝒯/T/g; s/𝒰/U/g; s/𝒱/V/g' \
      -e 's/𝒲/W/g; s/𝒳/X/g; s/𝒴/Y/g; s/𝒵/Z/g; s/𝒶/a/g; s/𝒷/b/g' \
      -e 's/𝒸/c/g; s/𝒹/d/g; s/𝒻/f/g; s/𝒽/h/g; s/𝒾/i/g; s/𝒿/j/g' \
      -e 's/𝓀/k/g; s/𝓁/l/g; s/𝓂/m/g; s/𝓃/n/g; s/𝓅/p/g; s/𝓆/q/g' \
      -e 's/𝓇/r/g; s/𝓈/s/g; s/𝓉/t/g; s/𝓊/u/g; s/𝓋/v/g; s/𝓌/w/g' \
      -e 's/𝓍/x/g; s/𝓎/y/g; s/𝓏/z/g; s/𝓐/A/g; s/𝓑/B/g; s/𝓒/C/g' \
      -e 's/𝓓/D/g; s/𝓔/E/g; s/𝓕/F/g; s/𝓖/G/g; s/𝓗/H/g; s/𝓘/I/g' \
      -e 's/𝓙/J/g; s/𝓚/K/g; s/𝓛/L/g; s/𝓜/M/g; s/𝓝/N/g; s/𝓞/O/g' \
      -e 's/𝓟/P/g; s/𝓠/Q/g; s/𝓡/R/g; s/𝓢/S/g; s/𝓣/T/g; s/𝓤/U/g' \
      -e 's/𝓥/V/g; s/𝓦/W/g; s/𝓧/X/g; s/𝓨/Y/g; s/𝓩/Z/g; s/𝓪/a/g' \
      -e 's/𝓫/b/g; s/𝓬/c/g; s/𝓭/d/g; s/𝓮/e/g; s/𝓯/f/g; s/𝓰/g/g' \
      -e 's/𝓱/h/g; s/𝓲/i/g; s/𝓳/j/g; s/𝓴/k/g; s/𝓵/l/g; s/𝓶/m/g' \
      -e 's/𝓷/n/g; s/𝓸/o/g; s/𝓹/p/g; s/𝓺/q/g; s/𝓻/r/g; s/𝓼/s/g' \
      -e 's/𝓽/t/g; s/𝓾/u/g; s/𝓿/v/g; s/𝔀/w/g; s/𝔁/x/g; s/𝔂/y/g' \
      -e 's/𝔃/z/g; s/𝔄/A/g; s/𝔅/B/g; s/𝔇/D/g; s/𝔈/E/g; s/𝔉/F/g' \
      -e 's/𝔊/G/g; s/𝔍/J/g; s/𝔎/K/g; s/𝔏/L/g; s/𝔐/M/g; s/𝔑/N/g' \
      -e 's/𝔒/O/g; s/𝔓/P/g; s/𝔔/Q/g; s/𝔖/S/g; s/𝔗/T/g; s/𝔘/U/g' \
      -e 's/𝔙/V/g; s/𝔚/W/g; s/𝔛/X/g; s/𝔜/Y/g; s/𝔞/a/g; s/𝔟/b/g' \
      -e 's/𝔠/c/g; s/𝔡/d/g; s/𝔢/e/g; s/𝔣/f/g; s/𝔤/g/g; s/𝔥/h/g' \
      -e 's/𝔦/i/g; s/𝔧/j/g; s/𝔨/k/g; s/𝔩/l/g; s/𝔪/m/g; s/𝔫/n/g' \
      -e 's/𝔬/o/g; s/𝔭/p/g; s/𝔮/q/g; s/𝔯/r/g; s/𝔰/s/g; s/𝔱/t/g' \
      -e 's/𝔲/u/g; s/𝔳/v/g; s/𝔴/w/g; s/𝔵/x/g; s/𝔶/y/g; s/𝔷/z/g' \
      -e 's/𝔸/A/g; s/𝔹/B/g; s/𝔻/D/g; s/𝔼/E/g; s/𝔽/F/g; s/𝔾/G/g' \
      -e 's/𝕀/I/g; s/𝕁/J/g; s/𝕂/K/g; s/𝕃/L/g; s/𝕄/M/g; s/𝕆/O/g' \
      -e 's/𝕊/S/g; s/𝕋/T/g; s/𝕌/U/g; s/𝕍/V/g; s/𝕎/W/g; s/𝕏/X/g' \
      -e 's/𝕐/Y/g; s/𝕒/a/g; s/𝕓/b/g; s/𝕔/c/g; s/𝕕/d/g; s/𝕖/e/g' \
      -e 's/𝕗/f/g; s/𝕘/g/g; s/𝕙/h/g; s/𝕚/i/g; s/𝕛/j/g; s/𝕜/k/g' \
      -e 's/𝕝/l/g; s/𝕞/m/g; s/𝕟/n/g; s/𝕠/o/g; s/𝕡/p/g; s/𝕢/q/g' \
      -e 's/𝕣/r/g; s/𝕤/s/g; s/𝕥/t/g; s/𝕦/u/g; s/𝕧/v/g; s/𝕨/w/g' \
      -e 's/𝕩/x/g; s/𝕪/y/g; s/𝕫/z/g; s/𝕬/A/g; s/𝕭/B/g; s/𝕮/C/g' \
      -e 's/𝕯/D/g; s/𝕰/E/g; s/𝕱/F/g; s/𝕲/G/g; s/𝕳/H/g; s/𝕴/I/g' \
      -e 's/𝕵/J/g; s/𝕶/K/g; s/𝕷/L/g; s/𝕸/M/g; s/𝕹/N/g; s/𝕺/O/g' \
      -e 's/𝕻/P/g; s/𝕼/Q/g; s/𝕽/R/g; s/𝕾/S/g; s/𝕿/T/g; s/𝖀/U/g' \
      -e 's/𝖁/V/g; s/𝖂/W/g; s/𝖃/X/g; s/𝖄/Y/g; s/𝖅/Z/g; s/𝖆/a/g' \
      -e 's/𝖇/b/g; s/𝖈/c/g; s/𝖉/d/g; s/𝖊/e/g; s/𝖋/f/g; s/𝖌/g/g' \
      -e 's/𝖍/h/g; s/𝖎/i/g; s/𝖏/j/g; s/𝖐/k/g; s/𝖑/l/g; s/𝖒/m/g' \
      -e 's/𝖓/n/g; s/𝖔/o/g; s/𝖕/p/g; s/𝖖/q/g; s/𝖗/r/g; s/𝖘/s/g' \
      -e 's/𝖙/t/g; s/𝖚/u/g; s/𝖛/v/g; s/𝖜/w/g; s/𝖝/x/g; s/𝖞/y/g' \
      -e 's/𝖟/z/g; s/𝖠/A/g; s/𝖡/B/g; s/𝖢/C/g; s/𝖣/D/g; s/𝖤/E/g' \
      -e 's/𝖥/F/g; s/𝖦/G/g; s/𝖧/H/g; s/𝖨/I/g; s/𝖩/J/g; s/𝖪/K/g' \
      -e 's/𝖫/L/g; s/𝖬/M/g; s/𝖭/N/g; s/𝖮/O/g; s/𝖯/P/g; s/𝖰/Q/g' \
      -e 's/𝖱/R/g; s/𝖲/S/g; s/𝖳/T/g; s/𝖴/U/g; s/𝖵/V/g; s/𝖶/W/g' \
      -e 's/𝖷/X/g; s/𝖸/Y/g; s/𝖹/Z/g; s/𝖺/a/g; s/𝖻/b/g; s/𝖼/c/g' \
      -e 's/𝖽/d/g; s/𝖾/e/g; s/𝖿/f/g; s/𝗀/g/g; s/𝗁/h/g; s/𝗂/i/g' \
      -e 's/𝗃/j/g; s/𝗄/k/g; s/𝗅/l/g; s/𝗆/m/g; s/𝗇/n/g; s/𝗈/o/g' \
      -e 's/𝗉/p/g; s/𝗊/q/g; s/𝗋/r/g; s/𝗌/s/g; s/𝗍/t/g; s/𝗎/u/g' \
      -e 's/𝗏/v/g; s/𝗐/w/g; s/𝗑/x/g; s/𝗒/y/g; s/𝗓/z/g; s/𝗔/A/g' \
      -e 's/𝗕/B/g; s/𝗖/C/g; s/𝗗/D/g; s/𝗘/E/g; s/𝗙/F/g; s/𝗚/G/g' \
      -e 's/𝗛/H/g; s/𝗜/I/g; s/𝗝/J/g; s/𝗞/K/g; s/𝗟/L/g; s/𝗠/M/g' \
      -e 's/𝗡/N/g; s/𝗢/O/g; s/𝗣/P/g; s/𝗤/Q/g; s/𝗥/R/g; s/𝗦/S/g' \
      -e 's/𝗧/T/g; s/𝗨/U/g; s/𝗩/V/g; s/𝗪/W/g; s/𝗫/X/g; s/𝗬/Y/g' \
      -e 's/𝗭/Z/g; s/𝗮/a/g; s/𝗯/b/g; s/𝗰/c/g; s/𝗱/d/g; s/𝗲/e/g' \
      -e 's/𝗳/f/g; s/𝗴/g/g; s/𝗵/h/g; s/𝗶/i/g; s/𝗷/j/g; s/𝗸/k/g' \
      -e 's/𝗹/l/g; s/𝗺/m/g; s/𝗻/n/g; s/𝗼/o/g; s/𝗽/p/g; s/𝗾/q/g' \
      -e 's/𝗿/r/g; s/𝘀/s/g; s/𝘁/t/g; s/𝘂/u/g; s/𝘃/v/g; s/𝘄/w/g' \
      -e 's/𝘅/x/g; s/𝘆/y/g; s/𝘇/z/g; s/𝘈/A/g; s/𝘉/B/g; s/𝘊/C/g' \
      -e 's/𝘋/D/g; s/𝘌/E/g; s/𝘍/F/g; s/𝘎/G/g; s/𝘏/H/g; s/𝘐/I/g' \
      -e 's/𝘑/J/g; s/𝘒/K/g; s/𝘓/L/g; s/𝘔/M/g; s/𝘕/N/g; s/𝘖/O/g' \
      -e 's/𝘗/P/g; s/𝘘/Q/g; s/𝘙/R/g; s/𝘚/S/g; s/𝘛/T/g; s/𝘜/U/g' \
      -e 's/𝘝/V/g; s/𝘞/W/g; s/𝘟/X/g; s/𝘠/Y/g; s/𝘡/Z/g; s/𝘢/a/g' \
      -e 's/𝘣/b/g; s/𝘤/c/g; s/𝘥/d/g; s/𝘦/e/g; s/𝘧/f/g; s/𝘨/g/g' \
      -e 's/𝘩/h/g; s/𝘪/i/g; s/𝘫/j/g; s/𝘬/k/g; s/𝘭/l/g; s/𝘮/m/g' \
      -e 's/𝘯/n/g; s/𝘰/o/g; s/𝘱/p/g; s/𝘲/q/g; s/𝘳/r/g; s/𝘴/s/g' \
      -e 's/𝘵/t/g; s/𝘶/u/g; s/𝘷/v/g; s/𝘸/w/g; s/𝘹/x/g; s/𝘺/y/g' \
      -e 's/𝘻/z/g; s/𝘼/A/g; s/𝘽/B/g; s/𝘾/C/g; s/𝘿/D/g; s/𝙀/E/g' \
      -e 's/𝙁/F/g; s/𝙂/G/g; s/𝙃/H/g; s/𝙄/I/g; s/𝙅/J/g; s/𝙆/K/g' \
      -e 's/𝙇/L/g; s/𝙈/M/g; s/𝙉/N/g; s/𝙊/O/g; s/𝙋/P/g; s/𝙌/Q/g' \
      -e 's/𝙍/R/g; s/𝙎/S/g; s/𝙏/T/g; s/𝙐/U/g; s/𝙑/V/g; s/𝙒/W/g' \
      -e 's/𝙓/X/g; s/𝙔/Y/g; s/𝙕/Z/g; s/𝙖/a/g; s/𝙗/b/g; s/𝙘/c/g' \
      -e 's/𝙙/d/g; s/𝙚/e/g; s/𝙛/f/g; s/𝙜/g/g; s/𝙝/h/g; s/𝙞/i/g' \
      -e 's/𝙟/j/g; s/𝙠/k/g; s/𝙡/l/g; s/𝙢/m/g; s/𝙣/n/g; s/𝙤/o/g' \
      -e 's/𝙥/p/g; s/𝙦/q/g; s/𝙧/r/g; s/𝙨/s/g; s/𝙩/t/g; s/𝙪/u/g' \
      -e 's/𝙫/v/g; s/𝙬/w/g; s/𝙭/x/g; s/𝙮/y/g; s/𝙯/z/g; s/𝙰/A/g' \
      -e 's/𝙱/B/g; s/𝙲/C/g; s/𝙳/D/g; s/𝙴/E/g; s/𝙵/F/g; s/𝙶/G/g' \
      -e 's/𝙷/H/g; s/𝙸/I/g; s/𝙹/J/g; s/𝙺/K/g; s/𝙻/L/g; s/𝙼/M/g' \
      -e 's/𝙽/N/g; s/𝙾/O/g; s/𝙿/P/g; s/𝚀/Q/g; s/𝚁/R/g; s/𝚂/S/g' \
      -e 's/𝚃/T/g; s/𝚄/U/g; s/𝚅/V/g; s/𝚆/W/g; s/𝚇/X/g; s/𝚈/Y/g' \
      -e 's/𝚉/Z/g; s/𝚊/a/g; s/𝚋/b/g; s/𝚌/c/g; s/𝚍/d/g; s/𝚎/e/g' \
      -e 's/𝚏/f/g; s/𝚐/g/g; s/𝚑/h/g; s/𝚒/i/g; s/𝚓/j/g; s/𝚔/k/g' \
      -e 's/𝚕/l/g; s/𝚖/m/g; s/𝚗/n/g; s/𝚘/o/g; s/𝚙/p/g; s/𝚚/q/g' \
      -e 's/𝚛/r/g; s/𝚜/s/g; s/𝚝/t/g; s/𝚞/u/g; s/𝚟/v/g; s/𝚠/w/g' \
      -e 's/𝚡/x/g; s/𝚢/y/g; s/𝚣/z/g; s/𝟎/0/g; s/𝟏/1/g; s/𝟐/2/g' \
      -e 's/𝟑/3/g; s/𝟒/4/g; s/𝟓/5/g; s/𝟔/6/g; s/𝟕/7/g; s/𝟖/8/g' \
      -e 's/𝟗/9/g; s/𝟘/0/g; s/𝟙/1/g; s/𝟚/2/g; s/𝟛/3/g; s/𝟜/4/g' \
      -e 's/𝟝/5/g; s/𝟞/6/g; s/𝟟/7/g; s/𝟠/8/g; s/𝟡/9/g; s/𝟢/0/g' \
      -e 's/𝟣/1/g; s/𝟤/2/g; s/𝟥/3/g; s/𝟦/4/g; s/𝟧/5/g; s/𝟨/6/g' \
      -e 's/𝟩/7/g; s/𝟪/8/g; s/𝟫/9/g; s/𝟬/0/g; s/𝟭/1/g; s/𝟮/2/g' \
      -e 's/𝟯/3/g; s/𝟰/4/g; s/𝟱/5/g; s/𝟲/6/g; s/𝟳/7/g; s/𝟴/8/g' \
      -e 's/𝟵/9/g; s/𝟶/0/g; s/𝟷/1/g; s/𝟸/2/g; s/𝟹/3/g; s/𝟺/4/g' \
      -e 's/𝟻/5/g; s/𝟼/6/g; s/𝟽/7/g; s/𝟾/8/g; s/𝟿/9/g; s/Ⅰ/I/g' \
      -e 's/Ⅴ/V/g; s/Ⅹ/X/g; s/Ⅼ/L/g; s/Ⅽ/C/g; s/Ⅾ/D/g; s/Ⅿ/M/g' \
      -e 's/ⁱ/i/g; s/ℓ/l/g; s/ℯ/e/g; s/ℴ/o/g; s/ℭ/C/g; s/ℌ/H/g' \
      -e 's/ℑ/I/g; s/ℜ/R/g; s/ℨ/Z/g; s/ℂ/C/g; s/ℍ/H/g; s/ℕ/N/g' \
      -e 's/ℙ/P/g; s/ℚ/Q/g; s/ℝ/R/g; s/ℤ/Z/g; s/ℬ/B/g; s/ℰ/E/g' \
      -e 's/ℱ/F/g; s/ℋ/H/g; s/ℐ/I/g; s/ℒ/L/g; s/ℳ/M/g; s/ᵃ/a/g' \
      -e 's/ᵇ/b/g; s/ᶜ/c/g; s/ᵈ/d/g; s/ᵉ/e/g; s/ᶠ/f/g; s/ᵍ/g/g' \
      -e 's/ʰ/h/g; s/ʲ/j/g; s/ᵏ/k/g; s/ˡ/l/g; s/ᵐ/m/g; s/ⁿ/n/g' \
      -e 's/ᵒ/o/g; s/ᵖ/p/g; s/ʳ/r/g; s/ˢ/s/g; s/ᵗ/t/g; s/ᵘ/u/g' \
      -e 's/ᵛ/v/g; s/ʷ/w/g; s/ˣ/x/g; s/ʸ/y/g; s/ᶻ/z/g' \
      -e 's/𝑧/z/g; s/ⅰ/i/g; s/ⅴ/v/g; s/ⅹ/x/g; s/ⅼ/l/g; s/ⅽ/c/g' \
      -e 's/ⅾ/d/g; s/ⅿ/m/g; s/ℊ/g/g; s/ℎ/h/g; s/ℹ/i/g; s/ᵍ/g/g' \
      -e 's/ʰ/h/g; s/ᵢ/i/g; s/ᵗ/t/g; s/ᵘ/u/g; s/ᵇ/b/g; s/ᶜ/c/g' \
      -e 's/ᵒ/o/g; s/ᵐ/m/g; s/ʷ/w/g' \
      -e 's/ª/a/g; s/²/2/g; s/³/3/g; s/¹/1/g; s/º/o/g; s/ſ/s/g' \
      -e 's/ᴬ/A/g; s/ᴮ/B/g; s/ᴰ/D/g; s/ᴱ/E/g; s/ᴳ/G/g; s/ᴴ/H/g' \
      -e 's/ᴵ/I/g; s/ᴶ/J/g; s/ᴷ/K/g; s/ᴸ/L/g; s/ᴹ/M/g; s/ᴺ/N/g' \
      -e 's/ᴼ/O/g; s/ᴾ/P/g; s/ᴿ/R/g; s/ᵀ/T/g; s/ᵁ/U/g; s/ᵂ/W/g' \
      -e 's/ᵣ/r/g; s/ᵤ/u/g; s/ᵥ/v/g; s/․/./g; s/⁰/0/g; s/⁴/4/g' \
      -e 's/⁵/5/g; s/⁶/6/g; s/⁷/7/g; s/⁸/8/g; s/⁹/9/g; s/₀/0/g' \
      -e 's/₁/1/g; s/₂/2/g; s/₃/3/g; s/₄/4/g; s/₅/5/g; s/₆/6/g' \
      -e 's/₇/7/g; s/₈/8/g; s/₉/9/g; s/ₐ/a/g; s/ₑ/e/g; s/ₒ/o/g' \
      -e 's/ₓ/x/g; s/ₕ/h/g; s/ₖ/k/g; s/ₗ/l/g; s/ₘ/m/g; s/ₙ/n/g' \
      -e 's/ₚ/p/g; s/ₛ/s/g; s/ₜ/t/g; s/ℛ/R/g; s/K/K/g; s/ⅅ/D/g' \
      -e 's/ⅆ/d/g; s/ⅇ/e/g; s/ⅈ/i/g; s/ⅉ/j/g; s/①/1/g; s/②/2/g' \
      -e 's/③/3/g; s/④/4/g; s/⑤/5/g; s/⑥/6/g; s/⑦/7/g; s/⑧/8/g' \
      -e 's/⑨/9/g; s/⓪/0/g; s/ⱼ/j/g; s/ⱽ/V/g; s/ꟲ/C/g; s/ꟳ/F/g' \
      -e 's/ꟴ/Q/g; s/﹒/./g; s/﹣/-/g; s/𐞥/q/g; s/🄫/C/g; s/🄬/R/g' \
      -e 's/🯰/0/g; s/🯱/1/g; s/🯲/2/g; s/🯳/3/g; s/🯴/4/g; s/🯵/5/g' \
      -e 's/🯶/6/g; s/🯷/7/g; s/🯸/8/g; s/🯹/9/g' \
      -e 's|／|/|g; s|＼|/|g; s|﹨|/|g' \
      -e 's/：/:/g; s/﹕/:/g; s/︓/:/g; s/＠/@/g; s/﹫/@/g' \
      -e 's/％/%/g; s/﹪/%/g; s/？/?/g; s/﹖/?/g; s/︖/?/g' \
      -e 's/＃/#/g; s/﹟/#/g; s/＿/_/g; s/︳/_/g; s/︴/_/g' \
      -e 's/﹍/_/g; s/﹎/_/g; s/﹏/_/g; s/Ⅵ/VI/g; s/ⅵ/vi/g' \
      -e 's/⒈/1./g; s/🄀/0./g; s/㎄/kA/g; s/㎰/ps/g' \
      -e 's|Ĳ|IJ|g; s|ĳ|ij|g; s|Ǉ|LJ|g; s|ǈ|Lj|g; s|ǉ|lj|g; s|Ǌ|NJ|g' \
      -e 's|ǋ|Nj|g; s|ǌ|nj|g; s|Ǳ|DZ|g; s|ǲ|Dz|g; s|ǳ|dz|g; s|‥|..|g' \
      -e 's|…|...|g; s|⁇|??|g; s|₨|Rs|g; s|℀|a/c|g; s|℁|a/s|g; s|℅|c/o|g' \
      -e 's|℆|c/u|g; s|№|No|g; s|℠|SM|g; s|℡|TEL|g; s|™|TM|g; s|℻|FAX|g' \
      -e 's|Ⅱ|II|g; s|Ⅲ|III|g; s|Ⅳ|IV|g; s|Ⅶ|VII|g; s|Ⅷ|VIII|g; s|Ⅸ|IX|g' \
      -e 's|Ⅺ|XI|g; s|Ⅻ|XII|g; s|ⅱ|ii|g; s|ⅲ|iii|g; s|ⅳ|iv|g; s|ⅶ|vii|g' \
      -e 's|ⅷ|viii|g; s|ⅸ|ix|g; s|ⅺ|xi|g; s|ⅻ|xii|g; s|⑩|10|g; s|⑪|11|g' \
      -e 's|⑫|12|g; s|⑬|13|g; s|⑭|14|g; s|⑮|15|g; s|⑯|16|g; s|⑰|17|g' \
      -e 's|⑱|18|g; s|⑲|19|g; s|⑳|20|g; s|⒉|2.|g; s|⒊|3.|g; s|⒋|4.|g' \
      -e 's|⒌|5.|g; s|⒍|6.|g; s|⒎|7.|g; s|⒏|8.|g; s|⒐|9.|g; s|⒑|10.|g' \
      -e 's|⒒|11.|g; s|⒓|12.|g; s|⒔|13.|g; s|⒕|14.|g; s|⒖|15.|g; s|⒗|16.|g' \
      -e 's|⒘|17.|g; s|⒙|18.|g; s|⒚|19.|g; s|⒛|20.|g; s|㉐|PTE|g; s|㉑|21|g' \
      -e 's|㉒|22|g; s|㉓|23|g; s|㉔|24|g; s|㉕|25|g; s|㉖|26|g; s|㉗|27|g' \
      -e 's|㉘|28|g; s|㉙|29|g; s|㉚|30|g; s|㉛|31|g; s|㉜|32|g; s|㉝|33|g' \
      -e 's|㉞|34|g; s|㉟|35|g; s|㊱|36|g; s|㊲|37|g; s|㊳|38|g; s|㊴|39|g' \
      -e 's|㊵|40|g; s|㊶|41|g; s|㊷|42|g; s|㊸|43|g; s|㊹|44|g; s|㊺|45|g' \
      -e 's|㊻|46|g; s|㊼|47|g; s|㊽|48|g; s|㊾|49|g; s|㊿|50|g; s|㋌|Hg|g' \
      -e 's|㋍|erg|g; s|㋎|eV|g; s|㋏|LTD|g; s|㍱|hPa|g; s|㍲|da|g; s|㍳|AU|g' \
      -e 's|㍴|bar|g; s|㍵|oV|g; s|㍶|pc|g; s|㍷|dm|g; s|㍸|dm2|g; s|㍹|dm3|g' \
      -e 's|㍺|IU|g; s|㎀|pA|g; s|㎁|nA|g; s|㎃|mA|g; s|㎅|KB|g; s|㎆|MB|g' \
      -e 's|㎇|GB|g; s|㎈|cal|g; s|㎉|kcal|g; s|㎊|pF|g; s|㎋|nF|g; s|㎎|mg|g' \
      -e 's|㎏|kg|g; s|㎐|Hz|g; s|㎑|kHz|g; s|㎒|MHz|g; s|㎓|GHz|g; s|㎔|THz|g' \
      -e 's|㎖|ml|g; s|㎗|dl|g; s|㎘|kl|g; s|㎙|fm|g; s|㎚|nm|g; s|㎜|mm|g' \
      -e 's|㎝|cm|g; s|㎞|km|g; s|㎟|mm2|g; s|㎠|cm2|g; s|㎡|m2|g; s|㎢|km2|g' \
      -e 's|㎣|mm3|g; s|㎤|cm3|g; s|㎥|m3|g; s|㎦|km3|g; s|㎩|Pa|g; s|㎪|kPa|g' \
      -e 's|㎫|MPa|g; s|㎬|GPa|g; s|㎭|rad|g; s|㎱|ns|g; s|㎳|ms|g; s|㎴|pV|g' \
      -e 's|㎵|nV|g; s|㎷|mV|g; s|㎸|kV|g; s|㎹|MV|g; s|㎺|pW|g; s|㎻|nW|g' \
      -e 's|㎽|mW|g; s|㎾|kW|g; s|㎿|MW|g; s|㏂|a.m.|g; s|㏃|Bq|g; s|㏄|cc|g' \
      -e 's|㏅|cd|g; s|㏇|Co.|g; s|㏈|dB|g; s|㏉|Gy|g; s|㏊|ha|g; s|㏋|HP|g' \
      -e 's|㏌|in|g; s|㏍|KK|g; s|㏎|KM|g; s|㏏|kt|g; s|㏐|lm|g; s|㏑|ln|g' \
      -e 's|㏒|log|g; s|㏓|lx|g; s|㏔|mb|g; s|㏕|mil|g; s|㏖|mol|g; s|㏗|PH|g' \
      -e 's|㏘|p.m.|g; s|㏙|PPM|g; s|㏚|PR|g; s|㏛|sr|g; s|㏜|Sv|g; s|㏝|Wb|g' \
      -e 's|㏿|gal|g; s|ﬀ|ff|g; s|ﬁ|fi|g; s|ﬂ|fl|g; s|ﬃ|ffi|g; s|ﬄ|ffl|g' \
      -e 's|ﬅ|st|g; s|ﬆ|st|g; s|︙|...|g; s|︰|..|g; s|🄭|CD|g; s|🄮|WZ|g' \
      -e 's|🅊|HV|g; s|🅋|MV|g; s|🅌|SD|g; s|🅍|SS|g; s|🅎|PPV|g; s|🅏|WC|g' \
      -e 's|🅪|MC|g; s|🅫|MD|g; s|🅬|MR|g; s|🆐|DJ|g' \
      -e 's| | |g; s|;|;|g; s|`|`|g; s| | |g; s| | |g; s| | |g' \
      -e 's| | |g; s| | |g; s| | |g; s| | |g; s| | |g; s| | |g' \
      -e 's| | |g; s| | |g; s| | |g; s|‼|!!|g; s|⁈|?!|g; s|⁉|!?|g' \
      -e 's| | |g; s|⁺|+|g; s|⁼|=|g; s|⁽|(|g; s|⁾|)|g; s|₊|+|g' \
      -e 's|₌|=|g; s|₍|(|g; s|₎|)|g; s|⑴|(1)|g; s|⑵|(2)|g; s|⑶|(3)|g' \
      -e 's|⑷|(4)|g; s|⑸|(5)|g; s|⑹|(6)|g; s|⑺|(7)|g; s|⑻|(8)|g; s|⑼|(9)|g' \
      -e 's|⑽|(10)|g; s|⑾|(11)|g; s|⑿|(12)|g; s|⒀|(13)|g; s|⒁|(14)|g; s|⒂|(15)|g' \
      -e 's|⒃|(16)|g; s|⒄|(17)|g; s|⒅|(18)|g; s|⒆|(19)|g; s|⒇|(20)|g; s|⒜|(a)|g' \
      -e 's|⒝|(b)|g; s|⒞|(c)|g; s|⒟|(d)|g; s|⒠|(e)|g; s|⒡|(f)|g; s|⒢|(g)|g' \
      -e 's|⒣|(h)|g; s|⒤|(i)|g; s|⒥|(j)|g; s|⒦|(k)|g; s|⒧|(l)|g; s|⒨|(m)|g' \
      -e 's|⒩|(n)|g; s|⒪|(o)|g; s|⒫|(p)|g; s|⒬|(q)|g; s|⒭|(r)|g; s|⒮|(s)|g' \
      -e 's|⒯|(t)|g; s|⒰|(u)|g; s|⒱|(v)|g; s|⒲|(w)|g; s|⒳|(x)|g; s|⒴|(y)|g' \
      -e 's|⒵|(z)|g; s|⩴|::=|g; s|⩵|==|g; s|⩶|===|g; s|　| |g; s|﬩|+|g' \
      -e 's|︐|,|g; s|︔|;|g; s|︕|!|g; s|︵|(|g; s|︶|)|g; s|︷|{|g' \
      -e 's|︸|}|g; s|﹇|[|g; s|﹈|]|g; s|﹐|,|g; s|﹔|;|g; s|﹗|!|g' \
      -e 's|﹙|(|g; s|﹚|)|g; s|﹛|{|g; s|﹜|}|g; s|﹠|\&|g; s|﹡|*|g' \
      -e 's|﹢|+|g; s|﹤|<|g; s|﹥|>|g; s|﹦|=|g; s|﹩|$|g; s|！|!|g' \
      -e 's|＂|"|g; s|＄|$|g; s|＆|\&|g; s|（|(|g; s|）|)|g; s|＊|*|g' \
      -e 's|＋|+|g; s|，|,|g; s|；|;|g; s|＜|<|g; s|＝|=|g; s|＞|>|g' \
      -e 's|［|[|g; s|］|]|g; s|＾|^|g; s|｀|`|g; s|｛|{|g; s/｜/|/g' \
      -e 's|｝|}|g; s|～|~|g; s|🄁|0,|g; s|🄂|1,|g; s|🄃|2,|g; s|🄄|3,|g' \
      -e 's|🄅|4,|g; s|🄆|5,|g; s|🄇|6,|g; s|🄈|7,|g; s|🄉|8,|g; s|🄊|9,|g' \
      -e 's|🄐|(A)|g; s|🄑|(B)|g; s|🄒|(C)|g; s|🄓|(D)|g; s|🄔|(E)|g; s|🄕|(F)|g' \
      -e 's|🄖|(G)|g; s|🄗|(H)|g; s|🄘|(I)|g; s|🄙|(J)|g; s|🄚|(K)|g; s|🄛|(L)|g' \
      -e 's|🄜|(M)|g; s|🄝|(N)|g; s|🄞|(O)|g; s|🄟|(P)|g; s|🄠|(Q)|g; s|🄡|(R)|g' \
      -e 's|🄢|(S)|g; s|🄣|(T)|g; s|🄤|(U)|g; s|🄥|(V)|g; s|🄦|(W)|g; s|🄧|(X)|g' \
      -e 's|🄨|(Y)|g; s|🄩|(Z)|g' \
      -e "s|＇|'|g" \
      -e 's/‌//g; s/‍//g' \
      -e 's/᠋//g; s/᠌//g; s/᠍//g; s/᠏//g; s/⁤//g; s/﻿//g' \
      -e 's/︀//g; s/︁//g; s/︂//g; s/︃//g; s/︄//g; s/︅//g' \
      -e 's/︆//g; s/︇//g; s/︈//g; s/︉//g; s/︊//g; s/︋//g' \
      -e 's/︌//g; s/︍//g; s/︎//g; s/󠄀//g' \
      -e 's/­//g; s/​//g; s/⁠//g; s/️//g; s/͏//g' | \
      LC_ALL=C sed -e "s/$_idna_vs_pat//g" -e "s/$_idna_sf_pat//g"
}

# One percent-decode pass (wave 166 batch C): the
# v0.1.0 judgement below and the mirror host
# normalization share it, so a spelling one side
# judges is the spelling the other side installs.
percent_decode() {
  _pct_decoded=""
  _pct_rest=$1
  while case "$_pct_rest" in *%*) true ;; *) false ;; esac; do
    _pct_decoded="$_pct_decoded${_pct_rest%%\%*}"
    _pct_rest="${_pct_rest#*%}"
    _pct_hex="$(printf '%.2s' "$_pct_rest")"
    case "$_pct_hex" in
      [0-9a-fA-F][0-9a-fA-F])
        _pct_decoded="$_pct_decoded$(printf "\\$(printf '%03o' "0x$_pct_hex")")"
        _pct_rest="${_pct_rest#??}"
        ;;
      *) _pct_decoded="$_pct_decoded%" ;;
    esac
  done
  printf '%s' "$_pct_decoded$_pct_rest"
}

# Strict IPv4/IPv6 grammar, mirroring docker-entrypoint.sh
# (wave 115 batch C): the mirror authority check below was
# charset/balance-level for bracketed IPv6, so `[1:2:3]`, a
# nine-group literal, a five-hex-digit group, a doubled
# `::`, and a garbage IPv4 tail reached curl verbatim and
# the failure blamed unpublished release assets. A zone id
# (`%25eth0`) is refused too, matching the binary's own
# endpoint validation.
valid_ipv4() {
  _ipv4_rest=$1
  _ipv4_labels=0
  while :; do
    _ipv4_more=0
    case "$_ipv4_rest" in
      *.*)
        _ipv4_label=${_ipv4_rest%%.*}
        _ipv4_rest=${_ipv4_rest#*.}
        _ipv4_more=1
        ;;
      *)
        _ipv4_label=$_ipv4_rest
        _ipv4_rest=""
        ;;
    esac
    _ipv4_labels=$((_ipv4_labels + 1))
    case "$_ipv4_label" in
      ''|0?*|*[!0-9]*) return 1 ;;
    esac
    [ "${#_ipv4_label}" -le 3 ] && [ "$_ipv4_label" -le 255 ] || return 1
    [ "$_ipv4_more" = 1 ] || break
  done
  [ "$_ipv4_labels" -eq 4 ]
}
valid_ipv6() {
  case "$1" in
    ''|*[!0-9A-Fa-f:.]*|*:::*) return 1 ;;
  esac
  _ipv6_double=0
  case "$1" in
    *::*)
      _ipv6_double=1
      _ipv6_after=${1#*::}
      case "$_ipv6_after" in
        *::*) return 1 ;;
      esac
      ;;
  esac
  case "$1" in
    :[!:]*) return 1 ;;
    *[!:]:) return 1 ;;
  esac
  _ipv6_rest=$1
  _ipv6_groups=0
  while :; do
    _ipv6_more=0
    case "$_ipv6_rest" in
      *:*)
        _ipv6_label=${_ipv6_rest%%:*}
        _ipv6_rest=${_ipv6_rest#*:}
        _ipv6_more=1
        ;;
      *)
        _ipv6_label=$_ipv6_rest
        _ipv6_rest=""
        ;;
    esac
    if [ -n "$_ipv6_label" ]; then
      case "$_ipv6_label" in
        *.*)
          [ "$_ipv6_more" = 0 ] || return 1
          valid_ipv4 "$_ipv6_label" || return 1
          _ipv6_groups=$((_ipv6_groups + 2))
          ;;
        *)
          [ "${#_ipv6_label}" -le 4 ] || return 1
          _ipv6_groups=$((_ipv6_groups + 1))
          ;;
      esac
    fi
    [ "$_ipv6_more" = 1 ] || break
  done
  if [ "$_ipv6_double" = 1 ]; then
    [ "$_ipv6_groups" -le 7 ]
  else
    [ "$_ipv6_groups" -eq 8 ]
  fi
}
# Wave 169 batch C: a genuine IDN mirror host
# (münchen.example, straße.example) died as a
# malformed authority instead of installing,
# although curl/IDNA resolves it and only its
# punycode spelling installed - a defect named
# that does not exist (the wave-109 scheme-case
# class). No non-ASCII spelling maps to
# github.com outside the NFKC layer normalized
# above (checked exhaustively against nameprep),
# so an IDN host is never the v0.1.0 base in
# disguise. The authority judge below shapes the
# host by its ASCII skeleton (each non-ASCII
# byte read as a letter) and this check keeps
# invalid UTF-8 (overlong, surrogate, truncated)
# a named malformed authority instead of a
# curl rejection blaming unpublished assets.
valid_utf8() {
  printf '%s' "$1" | LC_ALL=C awk '
    BEGIN { for (i = 128; i < 256; i++) B[sprintf("%c", i)] = i }
    {
      s = $0; n = length(s); i = 1
      while (i <= n) {
        c = substr(s, i, 1); b = (c in B) ? B[c] : 0
        if (b == 0) { i++; continue }
        if (b >= 194 && b <= 223) need = 1
        else if (b >= 224 && b <= 239) need = 2
        else if (b >= 240 && b <= 244) need = 3
        else exit 1
        if (i + need > n) exit 1
        for (j = 1; j <= need; j++) {
          d = substr(s, i + j, 1); db = (d in B) ? B[d] : 0
          if (db < 128 || db > 191) exit 1
        }
        db1 = B[substr(s, i + 1, 1)]
        if (b == 224 && db1 < 160) exit 1
        if (b == 237 && db1 > 159) exit 1
        if (b == 240 && db1 < 144) exit 1
        if (b == 244 && db1 > 143) exit 1
        i += need + 1
      }
    }'
}
# An all-numeric dotted host is judged as a URL IPv4
# spelling, mirroring the binary's --endpoint validation
# (wave 116 batch C): `999.1.1.1`, `1.2.3.4.5`,
# `08.1.1.1`, `256.1`, and `4294967296` passed the host
# charset below, reached curl verbatim, and the download
# failure blamed unpublished release assets. One to four
# labels; a leading zero spells octal (`0377.0.0.1` stays
# valid, `08` does not); labels before the last are at
# most 255 and the last carries the remaining bytes
# (`127.1`, `255.16777215`, `1234` stay valid). One
# trailing root dot is judged after stripping it.
# Wave 125 batch C: hex labels are the same spelling
# class (`0x7f000001` and `0x7f.0.0.1` reach loopback
# through curl's inet_aton parsing, but read as
# hostnames here, so they were neither range-judged
# nor proxy-bypassed). A host whose every label is
# decimal/octal/hex numeric is judged as an address;
# `_nh_total` carries the 32-bit value for the
# loopback judgement below.
is_numeric_host_spelling() {
  _ns_host=$1
  case "$_ns_host" in
    *.) _ns_host=${_ns_host%.} ;;
  esac
  [ -n "$_ns_host" ] || return 1
  _ns_rest=$_ns_host
  while :; do
    case "$_ns_rest" in
      *.*) _ns_label=${_ns_rest%%.*}; _ns_rest=${_ns_rest#*.} ;;
      *) _ns_label=$_ns_rest; _ns_rest="" ;;
    esac
    case "$_ns_label" in
      0[xX]*)
        case "${_ns_label#0?}" in
          ''|*[!0-9A-Fa-f]*) return 1 ;;
        esac
        ;;
      ''|*[!0-9]*) return 1 ;;
    esac
    [ -n "$_ns_rest" ] || break
  done
  return 0
}
valid_numeric_host() {
  _nh_host=$1
  case "$_nh_host" in
    *.) _nh_host=${_nh_host%.} ;;
  esac
  _nh_labels=1
  _nh_rest=$_nh_host
  while :; do
    case "$_nh_rest" in
      *.*) _nh_rest=${_nh_rest#*.}; _nh_labels=$((_nh_labels + 1)) ;;
      *) break ;;
    esac
  done
  [ "$_nh_labels" -le 4 ] || return 1
  case "$_nh_labels" in
    1) _nh_last_max=4294967295 ;;
    2) _nh_last_max=16777215 ;;
    3) _nh_last_max=65535 ;;
    *) _nh_last_max=255 ;;
  esac
  _nh_rest=$_nh_host
  _nh_index=0
  _nh_total=0
  while :; do
    _nh_index=$((_nh_index + 1))
    case "$_nh_rest" in
      *.*) _nh_label=${_nh_rest%%.*}; _nh_rest=${_nh_rest#*.} ;;
      *) _nh_label=$_nh_rest; _nh_rest="" ;;
    esac
    _nh_base=10
    _nh_digits=$_nh_label
    case "$_nh_label" in
      0[xX]*)
        _nh_base=16
        _nh_digits=${_nh_label#0?}
        case "$_nh_digits" in
          ''|*[!0-9A-Fa-f]*) return 1 ;;
        esac
        [ "${#_nh_digits}" -le 12 ] || return 1
        ;;
      ''|*[!0-9]*) return 1 ;;
      0?*)
        _nh_base=8
        case "$_nh_label" in
          *[89]*) return 1 ;;
        esac
        [ "${#_nh_label}" -le 12 ] || return 1
        ;;
      *)
        [ "${#_nh_label}" -le 10 ] || return 1
        ;;
    esac
    _nh_value=0
    while [ -n "$_nh_digits" ]; do
      _nh_digit=${_nh_digits%"${_nh_digits#?}"}
      _nh_digits=${_nh_digits#?}
      case "$_nh_digit" in
        [0-9]) _nh_digit_value=$_nh_digit ;;
        [aA]) _nh_digit_value=10 ;;
        [bB]) _nh_digit_value=11 ;;
        [cC]) _nh_digit_value=12 ;;
        [dD]) _nh_digit_value=13 ;;
        [eE]) _nh_digit_value=14 ;;
        [fF]) _nh_digit_value=15 ;;
        *) return 1 ;;
      esac
      _nh_value=$((_nh_value * _nh_base + _nh_digit_value))
    done
    if [ "$_nh_index" -lt "$_nh_labels" ]; then
      [ "$_nh_value" -le 255 ] || return 1
      _nh_total=$((_nh_total + (_nh_value << (8 * (4 - _nh_index)))))
    else
      [ "$_nh_value" -le "$_nh_last_max" ] || return 1
      _nh_total=$((_nh_total + _nh_value))
    fi
    [ -n "$_nh_rest" ] || break
  done
  return 0
}
# Loopback/unspecified judgement by parsed value, not
# spelling patterns (wave 125 batch C): the pattern
# list missed the numeric spellings curl resolves to
# loopback without canonicalising for proxy purposes
# (`2130706433`, `0177.0.0.1`, `0x7f000001`, bare `0`)
# and zero-padded IPv6 forms (`[0000::0001]`, the
# padded mapped `[0000:...:ffff:7f00:0001]`), so those
# mirrors went through the environment proxy and the
# download failure blamed unpublished assets.
ipv6_loopback_or_unspecified() {
  _v6_inner=$1
  # Split at the :: compression, if any.
  _v6_left=$_v6_inner
  _v6_right=""
  _v6_double=0
  case "$_v6_inner" in
    *::*)
      _v6_double=1
      _v6_left=${_v6_inner%%::*}
      _v6_right=${_v6_inner#*::}
      ;;
  esac
  _v6_groups=""
  _v6_count=0
  _v6_left_count=0
  _v6_side_index=0
  for _v6_side in "$_v6_left" "$_v6_right"; do
    _v6_side_index=$((_v6_side_index + 1))
    [ -n "$_v6_side" ] || continue
    _v6_rest=$_v6_side
    while :; do
      case "$_v6_rest" in
        *:*) _v6_label=${_v6_rest%%:*}; _v6_rest=${_v6_rest#*:} ;;
        *) _v6_label=$_v6_rest; _v6_rest="" ;;
      esac
      case "$_v6_label" in
        *.*)
          # Strict IPv4 tail, already grammar-judged
          # by valid_ipv6; it counts as two groups.
          valid_numeric_host "$_v6_label" || return 1
          _v6_groups="$_v6_groups $((_nh_total >> 16)) $((_nh_total & 65535))"
          _v6_count=$((_v6_count + 2))
          ;;
        *)
          _v6_value=0
          _v6_digits=$_v6_label
          while [ -n "$_v6_digits" ]; do
            _v6_digit=${_v6_digits%"${_v6_digits#?}"}
            _v6_digits=${_v6_digits#?}
            case "$_v6_digit" in
              [0-9]) _v6_digit_value=$_v6_digit ;;
              [aA]) _v6_digit_value=10 ;;
              [bB]) _v6_digit_value=11 ;;
              [cC]) _v6_digit_value=12 ;;
              [dD]) _v6_digit_value=13 ;;
              [eE]) _v6_digit_value=14 ;;
              [fF]) _v6_digit_value=15 ;;
              *) return 1 ;;
            esac
            _v6_value=$((_v6_value * 16 + _v6_digit_value))
          done
          _v6_groups="$_v6_groups $_v6_value"
          _v6_count=$((_v6_count + 1))
          ;;
      esac
      [ -n "$_v6_rest" ] || break
    done
    if [ "$_v6_side_index" -eq 1 ] && [ "$_v6_double" = 1 ]; then
      _v6_left_count=$_v6_count
    fi
  done
  if [ "$_v6_double" = 1 ]; then
    # Rebuild with the zero run the :: stands for.
    _v6_zeros=$((8 - _v6_count))
    [ "$_v6_zeros" -ge 1 ] || return 1
    _v6_expanded=""
    _v6_index=0
    for _v6_group in $_v6_groups; do
      if [ "$_v6_index" -eq "${_v6_left_count:-0}" ]; then
        _v6_z=0
        while [ "$_v6_z" -lt "$_v6_zeros" ]; do
          _v6_expanded="$_v6_expanded 0"
          _v6_z=$((_v6_z + 1))
        done
      fi
      _v6_expanded="$_v6_expanded $_v6_group"
      _v6_index=$((_v6_index + 1))
    done
    if [ "$_v6_index" -eq "${_v6_left_count:-0}" ]; then
      _v6_z=0
      while [ "$_v6_z" -lt "$_v6_zeros" ]; do
        _v6_expanded="$_v6_expanded 0"
        _v6_z=$((_v6_z + 1))
      done
    fi
    _v6_groups=$_v6_expanded
  fi
  # Judge the eight group values positionally.
  _v6_index=0
  _v6_first_five_zero=1
  _v6_sixth=0
  _v6_seventh=0
  _v6_eighth=0
  for _v6_group in $_v6_groups; do
    _v6_index=$((_v6_index + 1))
    case "$_v6_index" in
      1|2|3|4|5) [ "$_v6_group" -eq 0 ] || _v6_first_five_zero=0 ;;
      6) _v6_sixth=$_v6_group ;;
      7) _v6_seventh=$_v6_group ;;
      8) _v6_eighth=$_v6_group ;;
    esac
  done
  [ "$_v6_index" -eq 8 ] || return 1
  [ "$_v6_first_five_zero" = 1 ] || return 1
  # :: (unspecified) and ::1 (loopback).
  if [ "$_v6_sixth" -eq 0 ] && [ "$_v6_seventh" -eq 0 ] \
      && { [ "$_v6_eighth" -eq 0 ] || [ "$_v6_eighth" -eq 1 ]; }; then
    return 0
  fi
  # IPv4-mapped ::ffff:a.b.c.d with a in 127/8 or 0/8.
  if [ "$_v6_sixth" -eq 65535 ]; then
    _v6_mapped_first=$((_v6_seventh >> 8))
    if [ "$_v6_mapped_first" -eq 127 ] || [ "$_v6_mapped_first" -eq 0 ]; then
      return 0
    fi
  fi
  return 1
}
is_loopback_host() {
  case "$1" in
    localhost|localhost.) return 0 ;;
    \[*\])
      _lh_inner=${1#\[}
      _lh_inner=${_lh_inner%\]}
      ipv6_loopback_or_unspecified "$_lh_inner"
      ;;
    *)
      if is_numeric_host_spelling "$1" && valid_numeric_host "$1"; then
        _lh_first=$((_nh_total >> 24))
        [ "$_lh_first" -eq 127 ] || [ "$_lh_first" -eq 0 ]
      else
        return 1
      fi
      ;;
  esac
}

# Cleanup + signal contract (wave 92 batch C): the old
# cleanup-only EXIT/INT/TERM trap cleaned up on
# INT/TERM but then let the script carry on (or exit 0),
# so an interrupted install could report success, and a
# signal during the version lookup — before the trap was
# set — had no contract at all. Traps are set first,
# INT exits 130 and TERM exits 143 through the EXIT
# cleanup, and the staged install temp (below) is
# removed if a signal lands before the atomic rename.
tmp=""
staged=""
cleanup() {
  [ -n "$staged" ] && rm -f "$staged"
  [ -n "$tmp" ] && rm -rf "$tmp"
  true
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# HOME may be unset (cron/systemd/container shells): under
# `set -u` the default expansion died with a bare
# "HOME: parameter not set". Name the remedy instead.
if [ -n "${VIBE_ROUTER_INSTALL_DIR:-}" ]; then
  INSTALL_DIR="$VIBE_ROUTER_INSTALL_DIR"
elif [ -n "${HOME:-}" ]; then
  INSTALL_DIR="$HOME/.local/bin"
else
  fail "HOME is not set; set VIBE_ROUTER_INSTALL_DIR to choose where to install"
fi
# A quoted '~/bin' (the natural paste) is not expanded
# by the shell inside an environment value: it created
# a literal ./~/bin directory and printed a quoted
# '~/bin/vibe-router' Next line that does not
# paste-run (wave 110 batch C). Expand a leading ~/
# (or bare ~) against HOME like the config's
# sqlite_path does; a ~user form names someone else's
# home and is refused by name. Trailing slashes are
# stripped (the PATH note compared '/dir/' against
# PATH's '/dir' and falsely said "not on your PATH"),
# and a relative dir is reported by its absolute path
# (the Next line called it a full path).
# A control-carrying install dir (wave 111 batch C)
# installed into a directory whose name injected fake
# lines into the install log and broke the Next line
# (the proof.sh model twin wave 110 refused). Refuse
# by name before any download; the value is not printed.
case "$INSTALL_DIR" in
  *[[:cntrl:]]*)
    fail "VIBE_ROUTER_INSTALL_DIR must not contain control characters; give a plain directory path"
    ;;
esac
case "$INSTALL_DIR" in
  '~'|'~/'*)
    [ -n "${HOME:-}" ] \
      || fail "HOME is not set; set VIBE_ROUTER_INSTALL_DIR to an absolute directory"
    INSTALL_DIR="${HOME}${INSTALL_DIR#\~}"
    ;;
  '~'*)
    fail "VIBE_ROUTER_INSTALL_DIR '$INSTALL_DIR' uses a ~user form; give an absolute path or a ~/ path"
    ;;
esac
case "$INSTALL_DIR" in
  /*) ;;
  *) INSTALL_DIR="${PWD:-.}/$INSTALL_DIR" ;;
esac
# Strip trailing separators and trailing `/.` segments
# (wave 111 batch C): INSTALL_DIR=. absolutised to
# "<cwd>/." and the PATH note compared that spelling
# against PATH's "<cwd>", falsely saying the cwd was
# not on PATH.
while [ "${#INSTALL_DIR}" -gt 1 ]; do
  case "$INSTALL_DIR" in
    */) INSTALL_DIR="${INSTALL_DIR%/}" ;;
    */.) INSTALL_DIR="${INSTALL_DIR%/.}" ;;
    *) break ;;
  esac
done
[ -n "$INSTALL_DIR" ] || INSTALL_DIR="/"
# An install dir naming an existing file (or a broken
# symlink) downloaded first, then died with a raw mkdir
# error and a misleading "(permission?)" guess (wave
# 108 batch C). Refuse by name before any download.
if { [ -e "$INSTALL_DIR" ] || [ -L "$INSTALL_DIR" ]; } && [ ! -d "$INSTALL_DIR" ]; then
  fail "install directory ${INSTALL_DIR} exists and is not a directory; set VIBE_ROUTER_INSTALL_DIR to a directory"
fi
# A destination that already exists as a directory
# (wave 117 batch C) made the atomic rename move the
# staged binary INTO it, print "Installed:", leave
# the staging temp behind, and die with a bare
# "Permission denied" from the version test-run.
# Refuse by name before any download.
if [ -d "${INSTALL_DIR}/vibe-router" ]; then
  fail "install destination ${INSTALL_DIR}/vibe-router exists and is a directory; move it aside or set VIBE_ROUTER_INSTALL_DIR elsewhere"
fi

os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
  Linux)  os_part="unknown-linux-gnu" ;;
  Darwin) os_part="apple-darwin" ;;
  *) fail "unsupported OS '$os' — build from source instead (see README)" ;;
esac
case "$arch" in
  x86_64|amd64)  arch_part="x86_64" ;;
  arm64|aarch64) arch_part="aarch64" ;;
  *) fail "unsupported architecture '$arch' — build from source instead (see README)" ;;
esac
target="${arch_part}-${os_part}"

# Platform floor (wave 89 batch C): the Linux binaries are
# built on ubuntu-24.04, so they need glibc >= 2.39; the
# macOS binaries are built on macOS 15 runners. An older
# system used to get a binary that died at exec with a
# loader error and no remedy named. Check glibc up front
# (before any download), and below, test-run the staged
# binary before installing it, so a dead binary is never
# left in place looking installed.
if [ "$os" = "Linux" ]; then
  glibc_version=""
  if command -v getconf >/dev/null 2>&1; then
    glibc_version="$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{print $NF}')" || glibc_version=""
  fi
  if [ -z "$glibc_version" ] && command -v ldd >/dev/null 2>&1; then
    ldd_output="$(ldd --version 2>/dev/null)" || ldd_output=""
    case "$ldd_output" in
      # musl (Alpine and friends): the prebuilt binary is
      # a glibc build and cannot exec there at all. This
      # used to fall through as "could not determine the
      # glibc version", download, and only fail at the
      # staged test-run (wave 105 batch C). Refuse by
      # name before any download.
      *musl*)
        fail "this prebuilt binary needs glibc >= 2.39 (built on ubuntu-24.04); this system uses musl libc, so it cannot run here. Build from source or use the Docker image instead (see README Install)"
        ;;
    esac
    glibc_version="$(printf '%s\n' "$ldd_output" | head -n 1 | sed -n 's/.*\([0-9][0-9]*\.[0-9][0-9]*\)[^0-9.]*$/\1/p')" || glibc_version=""
  fi
  case "$glibc_version" in
    [0-9]*.[0-9]*)
      glibc_major="${glibc_version%%.*}"
      glibc_minor="${glibc_version#*.}"
      glibc_minor="${glibc_minor%%.*}"
      if [ "$glibc_major" -lt 2 ] || { [ "$glibc_major" -eq 2 ] && [ "$glibc_minor" -lt 39 ]; }; then
        fail "this prebuilt binary needs glibc >= 2.39 (built on ubuntu-24.04); this system has glibc ${glibc_version}. Build from source or use the Docker image instead (see README Install)"
      fi
      ;;
    *)
      echo "install: note: could not determine the glibc version; the prebuilt binary needs glibc >= 2.39 (built on ubuntu-24.04)" >&2
      ;;
  esac
fi
if [ "$os" = "Darwin" ]; then
  # The macOS binaries are built on macOS 15 runners, so
  # they need macOS 15 or newer. Below-floor Linux is
  # refused by name above, but an older macOS used to
  # download first: the failure then blamed unpublished
  # release assets, and only a successful download
  # reached the staged test-run that names the floor
  # (wave 107 batch C). Refuse by name before any
  # download; an undeterminable version only notes, the
  # staged test-run below still guards.
  macos_version=""
  if command -v sw_vers >/dev/null 2>&1; then
    macos_version="$(sw_vers -productVersion 2>/dev/null)" || macos_version=""
  fi
  case "$macos_version" in
    [0-9]*)
      macos_major="${macos_version%%.*}"
      case "$macos_major" in
        *[!0-9]*)
          echo "install: note: could not determine the macOS version; the prebuilt binary needs macOS 15 or newer" >&2
          ;;
        *)
          if [ "$macos_major" -lt 15 ]; then
            fail "this prebuilt binary needs macOS 15 or newer (built on macOS 15 runners); this system has macOS ${macos_version}. Build from source or use the Docker image instead (see README Install)"
          fi
          ;;
      esac
      ;;
    *)
      echo "install: note: could not determine the macOS version; the prebuilt binary needs macOS 15 or newer" >&2
      ;;
  esac
fi

version="${VIBE_ROUTER_VERSION:-}"
version_resolved_latest=0
if [ -z "$version" ]; then
  version_resolved_latest=1
  # Resolve "latest" from the redirect GitHub serves for /releases/latest.
  # Bounded (wave 126 batch C): no curl here carried a
  # timeout, so a stalled mirror/GitHub connection hung
  # the installer forever with no named failure. The
  # archive download below bounds by stall speed rather
  # than total time, so a slow-but-moving link still
  # installs; the small lookups bound by total time.
  latest_url="$(curl -fsSLI --connect-timeout 15 --max-time 60 -o /dev/null -w '%{url_effective}' \
    "https://github.com/${REPO}/releases/latest")" \
    || fail "could not resolve the latest release (no release published yet?)"
  version="${latest_url##*/v}"
  [ -n "$version" ] && [ "$version" != "$latest_url" ] \
    || fail "could not parse latest version from '$latest_url'"
fi
# A version pasted with surrounding spaces (or any
# other stray character) used to reach curl verbatim,
# and the malformed-URL failure then blamed unpublished
# release assets (wave 102 batch C). Trim the paste,
# then refuse anything that is not a release version
# by name, before any download.
version="$(printf '%s' "$version" | sed 's/^[[:space:]]*//; s/[[:space:]]*$//')"
# Refusals name the spelling the operator gave (wave
# 111 batch C): a bare "v" was refused as version ''.
# A control-carrying spelling is never echoed (wave
# 112 batch C): a newline/ESC in the version injected
# fake lines / escape sequences into the install log.
version_shown="$version"
case "$version_shown" in
  *[[:cntrl:]]*) version_shown="(control-carrying value)" ;;
esac
# A capital V prefix is the same paste (install.ps1's
# -replace already accepts it; wave 110 batch C).
case "$version" in
  [vV]*) version="${version#?}" ;;
esac
case "$version" in
  [0-9]*.[0-9]*.[0-9]*)
    case "$version" in
      # Empty components (`1..2.3`, `1.0.0.`) passed the
      # shape above and reached the download, whose 404
      # then blamed unpublished assets; install.ps1's
      # regex refuses them by name (wave 103 batch C
      # parity). Wave 104 batch C: the same for a
      # trailing build separator (`1.0.0+`), an empty
      # first prerelease/build identifier
      # (`1.0.0-.alpha`), a second build separator, and
      # leading-zero core components (`01.0.0`, which no
      # release tag or --version output ever spells that
      # way). A trailing hyphen is NOT refused here
      # (wave 116 batch C): a hyphen-ending prerelease/
      # build identifier (`1.0.0-alpha-`, `1.0.0--`,
      # `1.0.0+-`) is semver-valid and install.ps1
      # accepts it; an empty prerelease (`1.0.0-`) still
      # refuses in the identifier loop below.
      *[!0-9A-Za-z.+-]*|*..*|*.|*+|*+*+*|*.+*)
        fail "VIBE_ROUTER_VERSION '$version_shown' is not a release version (expected e.g. 1.0.0)" ;;
    esac
    core_version="${version%%[-+]*}"
    # The core is exactly three numeric components
    # (wave 105 batch C): `1.0.0.4` and `1a.0.0` passed
    # the shape check above (a shell `[0-9]*` is a digit
    # plus anything), reached the download, and the 404
    # then blamed unpublished assets; install.ps1's
    # regex refuses both by name.
    case "$core_version" in
      *[!0-9.]*|*.*.*.*)
        fail "VIBE_ROUTER_VERSION '$version_shown' is not a release version (expected e.g. 1.0.0)" ;;
      0[0-9]*.*|*.0[0-9]*.*|*.0[0-9]*)
        fail "VIBE_ROUTER_VERSION '$version_shown' is not a release version (expected e.g. 1.0.0)" ;;
    esac
    case "${version#"$core_version"}" in
      # An empty prerelease (`1.0.0-+build`) slipped past
      # the checks above the same way (wave 105 batch C).
      -.*|+.*|-+*)
        fail "VIBE_ROUTER_VERSION '$version_shown' is not a release version (expected e.g. 1.0.0)" ;;
    esac
    # A leading-zero numeric prerelease identifier
    # (`1.0.0-alpha.01`) is invalid semver no release
    # tag spells; it reached the download and the 404
    # blamed unpublished assets (wave 115 batch C).
    # Build metadata identifiers may carry leading
    # zeros (`1.0.0+001` stays valid).
    case "${version#"$core_version"}" in
      -*)
        prerelease="${version#"$core_version"}"
        prerelease="${prerelease#-}"
        prerelease="${prerelease%%+*}"
        while :; do
          case "$prerelease" in
            *.*)
              identifier="${prerelease%%.*}"
              prerelease="${prerelease#*.}"
              ;;
            *)
              identifier="$prerelease"
              prerelease=""
              ;;
          esac
          case "$identifier" in
            ''|0[0-9]*)
              case "$identifier" in
                *[!0-9]*) ;;
                *)
                  fail "VIBE_ROUTER_VERSION '$version_shown' is not a release version (expected e.g. 1.0.0)" ;;
              esac
              ;;
          esac
          [ -n "$prerelease" ] || break
        done
        ;;
    esac
    ;;
  *)
    fail "VIBE_ROUTER_VERSION '$version_shown' is not a release version (expected e.g. 1.0.0)" ;;
esac

# The old v0.1.0 release is the one published release
# that predates the installer assets (wave 149 batch
# B, stranger rehearsal): resolving "latest" to it (or
# pinning it) used to print "Downloading Vibe Router
# 0.1.0" and then blame a download that "may not
# publish installer assets yet, or stalled", so a
# stranger could not tell the old release from a
# network stall or from the current build (which also
# reports 0.1.0 before the 1.0.0 bump). Refuse it by
# name before any download, on the default GitHub base
# only: a mirror/local rehearsal archive labelled
# 0.1.0 (the pre-bump dry run) still installs through
# the documented VIBE_ROUTER_BASE_URL override.
# Wave 177 batch C: build metadata spells the
# same release version (0.1.0+build), yet it
# evaded the refusal below and downloaded a
# tag that does not exist, the 404 blaming
# unpublished assets. A prerelease spelling
# (0.1.0-alpha) is a different version and
# keeps the honest download failure.
case "$version" in
  0.1.0|0.1.0+*) version_is_old=1 ;;
  *) version_is_old=0 ;;
esac
if [ "$version_is_old" = 1 ] && [ -z "${VIBE_ROUTER_BASE_URL:-}" ]; then
  if [ "$version_resolved_latest" = 1 ]; then
    fail "the latest published release is v0.1.0, which predates the installer assets (the first release with them is 1.0.0); nothing was downloaded or installed. Build from source or use the Docker image instead (see README Install)"
  fi
  fail "release v0.1.0 predates the installer assets (the first release with them is 1.0.0) and cannot be installed by this script from GitHub; nothing was downloaded or installed. Build from source or use the Docker image instead (see README Install)"
fi

# Wave 155 batch C: spelling that same default GitHub
# v0.1.0 download base explicitly in VIBE_ROUTER_BASE_URL
# evaded the refusal above and downloaded, the 404 then
# blaming unpublished assets. The explicit GitHub
# v0.1.0 base is the old release however spelled
# (scheme/host/path case, www host, trailing slash),
# whatever version rides beside it; a genuine mirror
# base still installs. Wave 156 batch C: the next
# spellings evaded it too - a default port, a
# trailing-dot host, userinfo, percent-encoding, dot
# segments, and a doubled slash all resolve to the
# same GitHub asset - so the base is normalized
# (query/fragment dropped, percent-decoded, userinfo
# and default port and host root dot stripped, path
# segments resolved) before it is judged.
if [ -n "${VIBE_ROUTER_BASE_URL:-}" ]; then
  base_norm="$(printf '%s' "$VIBE_ROUTER_BASE_URL" | tr '[:upper:]\\' '[:lower:]/')"
  # Wave 165 batch C: normalize before the
  # query/fragment strip and percent-decode too,
  # so a fullwidth question/hash states the query
  # it spells and a fullwidth percent states the
  # encoding it spells (the post-decode pass
  # below still judges percent-encoded letters).
  # Wave 166 batch C: one pass was not enough -
  # the percent-encoded fullwidth percent
  # (%EF%BC%8567ithub.com) decoded to a fullwidth
  # percent only after the strip/decode had run,
  # so it stated %67ithub.com to nobody and died
  # as a malformed authority instead of refusing
  # by name (the plain %2567ithub double encoding
  # and a percent-encoded query/fragment/slash
  # evaded the same way, and downloaded). Judge
  # to a fixed point, bounded: each round
  # normalizes, drops the query/fragment it now
  # states, percent-decodes, and lowers again (a
  # decoded or normalized letter states its case
  # only once it appears), until a round changes
  # nothing.
  base_round=0
  while [ "$base_round" -lt 8 ]; do
    base_prev="$base_norm"
    base_norm="$(idna_normalize "$base_norm" | tr '[:upper:]\\' '[:lower:]/')"
    base_norm="${base_norm%%[?#]*}"
    base_norm="$(percent_decode "$base_norm")"
    base_norm="$(idna_normalize "$base_norm" | tr '[:upper:]\\' '[:lower:]/')"
    [ "$base_norm" = "$base_prev" ] && break
    base_round=$((base_round + 1))
  done
  # Wave 162 batch C: curl resolves a single or
  # tripled scheme slash to the same host
  # (https:/github.com/... and
  # https:///github.com/... download the same
  # asset), yet both evaded the refusal below and
  # died as a malformed base. Collapse the scheme
  # slashes for judgement; the mirror base below
  # gets the same collapse to install.
  base_norm="$(printf '%s' "$base_norm" | sed -e 's|^\(https\)://*|\1://|' -e 's|^\(http\)://*|\1://|')"
  case "$base_norm" in
    http://*|https://*)
      base_scheme="${base_norm%%://*}"
      base_rest="${base_norm#*://}"
      case "$base_rest" in
        */*)
          base_authority="${base_rest%%/*}"
          base_path="/${base_rest#*/}"
          ;;
        *)
          base_authority="$base_rest"
          base_path=""
          ;;
      esac
      base_authority="${base_authority##*@}"
      # Wave 157 batch C: the port is numeric, so a
      # leading-zero default port (:0443, :080) is
      # the same GitHub asset and evaded the refusal
      # below; normalize its leading zeros first.
      # Wave 159 batch C: an empty port (github.com:/)
      # is the scheme default to curl, the same asset
      # again; strip it before judging.
      base_authority="${base_authority%:}"
      case "$base_authority" in
        *:[0-9]*)
          base_port="${base_authority##*:}"
          case "$base_port" in
            *[!0-9]*) ;;
            *)
              while case "$base_port" in 0?*) true ;; *) false ;; esac; do
                base_port="${base_port#0}"
              done
              base_authority="${base_authority%:*}:$base_port"
              ;;
          esac
          ;;
      esac
      case "$base_scheme:$base_authority" in
        https:*:443) base_authority="${base_authority%:443}" ;;
        http:*:80) base_authority="${base_authority%:80}" ;;
      esac
      while case "$base_authority" in *.) true ;; *) false ;; esac; do
        base_authority="${base_authority%.}"
      done
      base_resolved=""
      base_rest="$base_path"
      while [ -n "$base_rest" ]; do
        case "$base_rest" in
          */*)
            base_seg="${base_rest%%/*}"
            base_rest="${base_rest#*/}"
            ;;
          *)
            base_seg="$base_rest"
            base_rest=""
            ;;
        esac
        case "$base_seg" in
          ''|.) ;;
          ..) base_resolved="${base_resolved%/*}" ;;
          *) base_resolved="$base_resolved/$base_seg" ;;
        esac
      done
      base_norm="$base_scheme://$base_authority$base_resolved"
      ;;
  esac
  # Wave 177 batch C: the v0.1.0+build segment
  # spells the same old release (build metadata)
  # and evaded the refusal the same way.
  case "$base_norm" in
    https://github.com/chukarai/vibe_router/releases/download/v0.1.0|\
    http://github.com/chukarai/vibe_router/releases/download/v0.1.0|\
    https://www.github.com/chukarai/vibe_router/releases/download/v0.1.0|\
    http://www.github.com/chukarai/vibe_router/releases/download/v0.1.0|\
    https://github.com/chukarai/vibe_router/releases/download/v0.1.0+*|\
    http://github.com/chukarai/vibe_router/releases/download/v0.1.0+*|\
    https://www.github.com/chukarai/vibe_router/releases/download/v0.1.0+*|\
    http://www.github.com/chukarai/vibe_router/releases/download/v0.1.0+*)
      fail "release v0.1.0 predates the installer assets (the first release with them is 1.0.0) and cannot be installed by this script from GitHub; nothing was downloaded or installed. Build from source or use the Docker image instead (see README Install)" ;;
  esac
fi

base_url="${VIBE_ROUTER_BASE_URL:-https://github.com/${REPO}/releases/download/v${version}}"
# Wave 160/161 batch C: an IDNA-spelled mirror base
# (Unicode dots / fullwidth host / ignored chars)
# is the same host to curl; normalize it so it
# installs instead of dying as a malformed
# authority.
base_url="$(idna_normalize "$base_url")"
# Wave 162 batch C: the scheme-slash collapse
# above, for the mirror base alike (a single- or
# triple-slash mirror is the same host to curl).
base_url="$(printf '%s' "$base_url" | sed -e 's|^\([Hh][Tt][Tt][Pp][Ss]\)://*|\1://|' -e 's|^\([Hh][Tt][Tt][Pp]\)://*|\1://|')"
# Wave 166 batch C (judgement twin above): a
# mirror host spelled through the double layer
# (%EF%BC%856Dirror.example, %256Dirror.example)
# died as a malformed authority instead of
# installing. Decode the host[:port] alone to the
# same fixed point - never the userinfo (its
# percent-encoding is credential data) and never
# the path (its encoding is the mirror's own) -
# and only when the decoded form is a plain
# host[:port]; anything else keeps the spelling
# it arrived in and the authority judge below
# refuses it by name as before.
case "$base_url" in
  *://*%*)
    _mirror_scheme="${base_url%%://*}"
    _mirror_rest="${base_url#*://}"
    case "$_mirror_rest" in
      */*)
        _mirror_authority="${_mirror_rest%%/*}"
        _mirror_suffix="/${_mirror_rest#*/}"
        ;;
      *)
        _mirror_authority="$_mirror_rest"
        _mirror_suffix=""
        ;;
    esac
    case "$_mirror_authority" in
      *@*)
        _mirror_userinfo="${_mirror_authority%@*}@"
        _mirror_hostport="${_mirror_authority##*@}"
        ;;
      *)
        _mirror_userinfo=""
        _mirror_hostport="$_mirror_authority"
        ;;
    esac
    case "$_mirror_hostport" in
      *%*)
        _mirror_decoded="$_mirror_hostport"
        _mirror_round=0
        while [ "$_mirror_round" -lt 8 ]; do
          _mirror_prev="$_mirror_decoded"
          _mirror_decoded="$(idna_normalize "$_mirror_decoded")"
          _mirror_decoded="$(percent_decode "$_mirror_decoded")"
          _mirror_decoded="$(idna_normalize "$_mirror_decoded")"
          [ "$_mirror_decoded" = "$_mirror_prev" ] && break
          _mirror_round=$((_mirror_round + 1))
        done
        case "$_mirror_decoded" in
          ''|*[!A-Za-z0-9._:-]*|*:*:*) ;;
          *)
            base_url="$_mirror_scheme://$_mirror_userinfo$_mirror_decoded$_mirror_suffix"
            ;;
        esac
        ;;
    esac
    ;;
esac
# A mirror base URL pasted with a trailing slash (the
# natural spelling) doubled the separator in every
# download URL (`...//vibe-router-...tar.gz`), which
# strict static hosts 404 (wave 101 batch C). Strip
# trailing slashes, never the scheme's own `//`.
while :; do
  case "$base_url" in
    *://) break ;;
    */) base_url="${base_url%/}" ;;
    *) break ;;
  esac
done
# A mirror base carrying a query string or fragment (or
# no scheme/host at all) mangles every download path
# (`$base/archive` lands after the query), and the
# failure then blamed unpublished assets (wave 104
# batch C, proof.sh parity). Refuse it by name before
# any download; the pasted value is never printed (it
# may carry a token). file:// stays valid: the release
# rehearsal installs from a local dist directory.
case "$base_url" in
  *'?'*|*'#'*|*[[:space:]]*|*[[:cntrl:]]*)
    fail "VIBE_ROUTER_BASE_URL must not contain a query string, fragment, whitespace, or control characters; give the bare release-asset base URL" ;;
esac
base_url_lower="$(printf '%s' "$base_url" | tr '[:upper:]' '[:lower:]')"
case "$base_url_lower" in
  http://?*|https://?*|file://?*) ;;
  *)
    fail "VIBE_ROUTER_BASE_URL is not a valid base URL (expected e.g. https://github.com/${REPO}/releases/download/v${version})" ;;
esac
# A garbage authority (bad/oversized port, empty host,
# unbalanced bracket, `file://host`) passed the scheme
# check above, reached curl verbatim, and the download
# failure then blamed unpublished release assets
# (wave 114 batch C, proof.sh wave-108 parity). Judge
# the authority here, before any download; the pasted
# value is never printed (it may carry credentials).
# Userinfo mirrors stay valid, as do bracketed IPv6, a
# trailing-dot host, and an empty port (the scheme
# default, which curl accepts).
base_authority="${base_url#*://}"
base_authority="${base_authority%%/*}"
base_host=""
case "$base_url_lower" in
  file://*)
    # curl accepts only an empty or localhost file
    # authority (`file:///dist`, `file://localhost/dist`).
    authority_lower="$(printf '%s' "$base_authority" | tr '[:upper:]' '[:lower:]')"
    case "$authority_lower" in
      ''|localhost) ;;
      *)
        fail "VIBE_ROUTER_BASE_URL has a malformed authority (bad host or port); give the bare release-asset base URL (expected e.g. https://github.com/${REPO}/releases/download/v${version})" ;;
    esac
    ;;
  *)
    host_port="${base_authority##*@}"
    base_host=""
    base_port=""
    case "$host_port" in
      \[*)
        # Bracketed IPv6: inner is up to the FIRST `]`,
        # and only an optional `:port` may follow it
        # (`[::1]]:8080` is malformed, not `[::1]`).
        host_inner="${host_port#\[}"
        case "$host_inner" in
          *\]*)
            host_rest="${host_inner#*\]}"
            host_inner="${host_inner%%\]*}"
            ;;
          *)
            fail "VIBE_ROUTER_BASE_URL has a malformed authority (bad host or port); give the bare release-asset base URL (expected e.g. https://github.com/${REPO}/releases/download/v${version})" ;;
        esac
        case "$host_rest" in
          '') ;;
          :*) base_port="${host_rest#:}" ;;
          *)
            fail "VIBE_ROUTER_BASE_URL has a malformed authority (bad host or port); give the bare release-asset base URL (expected e.g. https://github.com/${REPO}/releases/download/v${version})" ;;
        esac
        base_host="[$host_inner]"
        ;;
      *\[*|*\]*)
        fail "VIBE_ROUTER_BASE_URL has a malformed authority (bad host or port); give the bare release-asset base URL (expected e.g. https://github.com/${REPO}/releases/download/v${version})" ;;
      *:*)
        base_host="${host_port%%:*}"
        base_port="${host_port##*:}"
        case "$base_host" in
          *:*)
            fail "VIBE_ROUTER_BASE_URL has a malformed authority (bad host or port); give the bare release-asset base URL (expected e.g. https://github.com/${REPO}/releases/download/v${version})" ;;
        esac
        ;;
      *)
        base_host="$host_port"
        ;;
    esac
    # Wave 169 batch C: judge the host shape by
    # its ASCII skeleton, so a genuine IDN mirror
    # host installs (valid_utf8 above); ASCII
    # garbage beside the IDN letters still fails
    # the same charset/shape checks.
    host_skeleton="$(printf '%s' "$base_host" | LC_ALL=C tr '\200-\377' 'a')"
    case "$base_host" in
      \[*\])
        host_inner="${base_host#\[}"
        host_inner="${host_inner%\]}"
        valid_ipv6 "$host_inner" \
          || fail "VIBE_ROUTER_BASE_URL has a malformed authority (bad host or port); give the bare release-asset base URL (expected e.g. https://github.com/${REPO}/releases/download/v${version})"
        ;;
      *)
        case "$host_skeleton" in
          ''|*[!A-Za-z0-9._-]*|.*|*..*|-*|*-|*.-*|*-.*)
            fail "VIBE_ROUTER_BASE_URL has a malformed authority (bad host or port); give the bare release-asset base URL (expected e.g. https://github.com/${REPO}/releases/download/v${version})" ;;
        esac
        if [ "$host_skeleton" != "$base_host" ]; then
          valid_utf8 "$base_host" \
            || fail "VIBE_ROUTER_BASE_URL has a malformed authority (bad host or port); give the bare release-asset base URL (expected e.g. https://github.com/${REPO}/releases/download/v${version})"
        elif is_numeric_host_spelling "$base_host"; then
          # All-numeric dotted host: judge the URL
          # IPv4 spelling itself (wave 116 batch C;
          # hex labels wave 125 batch C).
          valid_numeric_host "$base_host" \
            || fail "VIBE_ROUTER_BASE_URL has a malformed authority (bad host or port); give the bare release-asset base URL (expected e.g. https://github.com/${REPO}/releases/download/v${version})"
        fi
        ;;
    esac
    if [ -n "$base_port" ]; then
      case "$base_port" in
        *[!0-9]*)
          fail "VIBE_ROUTER_BASE_URL has a malformed authority (bad host or port); give the bare release-asset base URL (expected e.g. https://github.com/${REPO}/releases/download/v${version})" ;;
      esac
      port_num="$base_port"
      while [ "${#port_num}" -gt 1 ]; do
        case "$port_num" in
          0*) port_num="${port_num#0}" ;;
          *) break ;;
        esac
      done
      if [ "${#port_num}" -gt 5 ] || [ "$port_num" -lt 1 ] || [ "$port_num" -gt 65535 ]; then
        fail "VIBE_ROUTER_BASE_URL has a malformed authority (bad host or port); give the bare release-asset base URL (expected e.g. https://github.com/${REPO}/releases/download/v${version})"
      fi
    fi
    ;;
esac
# Display form with any userinfo redacted (wave 109
# batch C): a mirror base carrying credentials was
# printed verbatim in the download-failure message
# below, where logs keep it. Requests still use
# base_url itself; only the printed form is redacted
# (proof.sh display-base parity).
display_base_url="$base_url"
case "$base_url" in
  *://*)
    _rest="${base_url#*://}"
    _authority="${_rest%%/*}"
    _suffix="${_rest#"$_authority"}"
    _hostpart="${_authority##*@}"
    if [ "$_hostpart" != "$_authority" ]; then
      display_base_url="${base_url%%://*}://***@${_hostpart}${_suffix}"
    fi
    ;;
esac
# A loopback mirror must never be reached through a
# proxy from the environment (wave 118 batch C): curl
# auto-bypasses 127.0.0.1/localhost but not [::1], so
# an IPv6-loopback mirror with http_proxy set failed
# the download and blamed unpublished assets (the
# proof.sh/healthcheck loopback class). Name the
# bypass explicitly for every loopback spelling,
# judged by parsed value (wave 125 batch C): the
# pattern list missed numeric spellings curl resolves
# to loopback (`2130706433`, `0177.0.0.1`,
# `0x7f000001`, bare `0`) and zero-padded IPv6 forms,
# while a hostname spelled 127.example.com is a
# remote mirror and keeps the proxy.
set --
base_host_lower="$(printf '%s' "$base_host" | tr '[:upper:]' '[:lower:]')"
if is_loopback_host "$base_host_lower"; then
  set -- --noproxy '*'
fi
archive="vibe-router-${version}-${target}.tar.gz"

tmp="$(mktemp -d)"

echo "Downloading Vibe Router ${version} (${target})..."
# A 404 here usually means the resolved release predates the
# installer assets (the old v0.1.0 release publishes none), not a
# network problem: name that and the remedy instead of leaving a
# bare curl 404 as the whole explanation (wave 99 batch C).
# The archive download is size-capped too (wave 127
# batch C): the stall-speed bound alone let a mirror
# streaming steadily above 1 KiB/s fill the disk
# indefinitely, where the checksums beside it were
# already capped at 1 MiB (wave 126). 256 MiB is
# far above the ~18 MB binary's compressed archive.
curl -fsSL --connect-timeout 15 --speed-limit 1024 --speed-time 30 --max-filesize 268435456 "$@" "${base_url}/${archive}" -o "${tmp}/${archive}" \
  || fail "download failed: ${display_base_url}/${archive} — release v${version} may not publish installer assets for ${target} yet, or the download stalled (the first release with them is 1.0.0). Build from source or use the Docker image instead (see README Install)"
curl -fsSL --connect-timeout 15 --max-time 60 --max-filesize 1048576 "$@" "${base_url}/checksums.txt" -o "${tmp}/checksums.txt" \
  || fail "download failed: ${display_base_url}/checksums.txt — release v${version} may not publish installer assets yet, or the download stalled (the first release with them is 1.0.0). Build from source or use the Docker image instead (see README Install)"

# Strip a trailing CR from the filename field: a
# mirror-hosted checksums.txt with CRLF endings (the
# documented VIBE_ROUTER_BASE_URL override) otherwise
# reads as "no checksum entry" for a valid archive
# (wave 97 batch C). Wave 102 batch C: the same mirror
# simulation showed uppercase hex refused as a
# mismatch (install.ps1 already lowercases) and a
# `./`-prefixed filename read as no entry; normalise
# both, the digest comparison stays exact.
# A UTF-8 BOM (a mirror checksums.txt saved by a
# Windows editor) glued itself to the first digest
# and read as a malformed entry, and a `.\archive`
# filename (the Windows path spelling) read as no
# entry (wave 118 batch C, install.ps1 parity).
# Wave 120 batch C: the `sha256sum -b ./file` spelling
# combines both prefixes (`*./archive`); stripping
# `./` before `*` left `./archive` unmatched and read
# as no entry. Strip the binary marker first.
expected="$(awk -v f="$archive" '{if (substr($1, 1, 3) == "\357\273\277") $1 = substr($1, 4); sub(/\r$/, "", $2); sub(/^\*/, "", $2); while (sub(/^\.\//, "", $2) || sub(/^\.\\/, "", $2)) {}} $2 == f {print tolower($1)}' "${tmp}/checksums.txt")"
# Duplicate entries for the archive (wave 111 batch
# C) failed closed, but as a "checksum mismatch"
# whose expected and got digests were identical when
# the duplicates agreed. Name the actual defect;
# still refuse either way.
case "$expected" in
  *"
"*)
    fail "duplicate checksum entries for ${archive} in checksums.txt; refusing to install" ;;
esac
[ -n "$expected" ] || fail "no checksum entry for ${archive} in checksums.txt"
# A digest field that is not 64 hex characters
# (wave 117 batch C) was echoed verbatim in the
# mismatch message below, escape sequences included
# (the wave-112 mirror-controlled echo class). Name
# the defect without printing the field.
case "$expected" in
  *[!0-9a-f]*)
    fail "malformed checksum entry for ${archive} in checksums.txt (digest is not 64 hex characters); refusing to install" ;;
esac
[ "${#expected}" -eq 64 ] \
  || fail "malformed checksum entry for ${archive} in checksums.txt (digest is not 64 hex characters); refusing to install"
if command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "${tmp}/${archive}" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
  actual="$(shasum -a 256 "${tmp}/${archive}" | awk '{print $1}')"
else
  fail "need sha256sum or shasum to verify the download"
fi
[ "$actual" = "$expected" ] \
  || fail "checksum mismatch for ${archive} (expected ${expected}, got ${actual}) — refusing to install"

# A corrupt archive whose checksum matches (both come
# from the same mirror) died with a bare tar/gzip error
# and no word on whether anything was installed (wave
# 105 batch C). Name it like the layout error below.
tar -xzf "${tmp}/${archive}" -C "$tmp" 2>/dev/null \
  || fail "could not unpack ${archive}: the archive is corrupt or not a gzip tarball. Nothing was installed; the release or mirror is serving a bad archive"
# A missing staged binary is an archive-layout error,
# not a platform failure: name it before the test-run
# below can blame glibc/macOS for a packaging error
# (wave 97 batch C).
[ -f "${tmp}/vibe-router-${version}-${target}/vibe-router" ] \
  || fail "unexpected archive layout: ${archive} does not contain vibe-router-${version}-${target}/vibe-router. Nothing was installed"
# Copy the staged binary to a fresh file before any
# chmod/test-run (wave 127 batch C): an archive whose
# vibe-router entry is a symlink (or hardlink) to a
# local file made the chmod below rewrite that
# file's permissions (a mode-600 file came out 755)
# and the test-run execute the target in place. The
# copy is ours alone; its size is bounded first so a
# decompression-bomb entry is refused by name
# instead of copied whole.
staged_src="${tmp}/vibe-router-${version}-${target}/vibe-router"
head -c 536870913 "$staged_src" > "${tmp}/vibe-router.bin" \
  || fail "could not stage the unpacked binary from ${archive}. Nothing was installed"
staged_size="$(wc -c < "${tmp}/vibe-router.bin" | tr -d ' ')"
case "$staged_size" in
  ''|*[!0-9]*)
    fail "could not size the unpacked binary in ${archive}. Nothing was installed" ;;
esac
if [ "$staged_size" -gt 536870912 ]; then
  fail "the unpacked binary in ${archive} is implausibly large (over 512 MiB); refusing to install a bad archive. Nothing was installed"
fi
staged_src="${tmp}/vibe-router.bin"
# Test-run the staged binary BEFORE installing: on a system
# below the platform floor (glibc < 2.39 on Linux, older
# than macOS 15 on macOS) it cannot exec, and installing it
# anyway left a dead binary in place looking installed. A
# failure here installs nothing and names the remedy; an
# existing install is left untouched.
chmod 0755 "$staged_src" 2>/dev/null || true
staged_version="$("$staged_src" --version 2>/dev/null)" \
  || fail "the downloaded binary does not run on this system (platform floor: glibc >= 2.39 on Linux, macOS 15 or newer on macOS). Nothing was installed; build from source or use the Docker image instead (see README Install)"
# The archive name and checksum come from the same
# source, so neither proves the binary inside is the
# version asked for: a stale mirror serving an older
# binary in a correctly named archive installed it
# silently under the requested name (wave 102 batch
# C). The binary's own --version must agree.
staged_version="${staged_version##* }"
staged_version="${staged_version#v}"
if [ "$staged_version" != "$version" ]; then
  # The staged token is mirror-controlled: never echo
  # a control-carrying one (wave 112 batch C).
  case "$staged_version" in
    *[[:cntrl:]]*) staged_version="(control-carrying value)" ;;
  esac
  fail "the downloaded binary reports version '$staged_version', which does not match the requested version '$version'. Nothing was installed; the release or mirror is serving the wrong archive"
fi
mkdir -p "$INSTALL_DIR" \
  || fail "could not create install directory ${INSTALL_DIR} (permission?); set VIBE_ROUTER_INSTALL_DIR to a writable directory"
# Atomic install (wave 92 batch C): stage the verified
# binary in a temp file inside the install directory
# (same filesystem) and rename it over the destination,
# so a signal or crash mid-copy never leaves a truncated
# binary at the installed path, and a running old binary
# keeps its inode. The EXIT trap removes the staged temp
# if the rename never happens.
staged="$(mktemp "${INSTALL_DIR}/.vibe-router.tmp.XXXXXX")" \
  || fail "could not create a staging file in ${INSTALL_DIR} (is it writable?)"
install -m 0755 "$staged_src" "$staged" \
  || fail "could not stage the binary in ${INSTALL_DIR}; nothing was installed"
mv -f "$staged" "${INSTALL_DIR}/vibe-router" \
  || fail "could not install into ${INSTALL_DIR}; nothing was installed"
staged=""

echo "Installed: ${INSTALL_DIR}/vibe-router"
"${INSTALL_DIR}/vibe-router" --version
# Next line must paste-run (wave 100 batch C): a path
# with spaces unquoted splits into a broken command,
# and the dashboard port is the serve default, not a
# promise when a config sets another port.
quoted_dir="$(printf '%s' "$INSTALL_DIR" | sed "s/'/'\\\\''/g")"
# PATH entries spelled with a trailing slash or `/.`
# (wave 117 batch C) name the same directory, but the
# old whole-string comparison falsely said the install
# dir was not on PATH (wave 110 normalised the install
# dir spelling, not the PATH entries). Wave 118 batch
# C: the same false note for a doubled slash or
# interior `/.` in the install dir, a `..` segment or
# a symlink in the PATH entry, a relative PATH entry,
# and an empty PATH entry (which names the cwd).
# Compare physical directories: an existing entry
# canonicalises through cd/pwd -P (which resolves
# every spelling above); a missing entry falls back
# to its trimmed spelling and simply does not match.
canonical_dir() {
  _cd_path=$1
  [ -n "$_cd_path" ] || _cd_path="."
  if [ -d "$_cd_path" ]; then
    (cd "$_cd_path" 2>/dev/null && pwd -P) && return 0
  fi
  while [ "${#_cd_path}" -gt 1 ]; do
    case "$_cd_path" in
      */) _cd_path="${_cd_path%/}" ;;
      */.) _cd_path="${_cd_path%/.}" ;;
      *) break ;;
    esac
  done
  printf '%s' "$_cd_path"
}
on_path=0
if [ -n "${PATH:-}" ]; then
  _install_canonical="$(canonical_dir "$INSTALL_DIR")"
  _path_rest="${PATH}:"
  while [ -n "$_path_rest" ]; do
    _path_entry="${_path_rest%%:*}"
    _path_rest="${_path_rest#*:}"
    if [ "$(canonical_dir "$_path_entry")" = "$_install_canonical" ]; then
      on_path=1
    fi
  done
fi
if [ "$on_path" = 1 ]; then
  echo "Next: vibe-router serve   (dashboard at http://127.0.0.1:20128/ by default; serve prints the actual URL)"
else
  echo "Note: ${INSTALL_DIR} is not on your PATH — add it, or run the binary by full path."
  echo "Next: '${quoted_dir}/vibe-router' serve   (dashboard at http://127.0.0.1:20128/ by default; serve prints the actual URL)"
fi
