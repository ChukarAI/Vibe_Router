# Source before any cargo command in this Git-Bash shell:
#   source scripts/env.sh
# Adds cargo and — critically — the MSVC linker to PATH ahead of Git's coreutils
# `link.exe`, plus the Windows SDK LIB/INCLUDE the linker needs.
#
# MACHINE-SPECIFIC: the MSVC (14.44.35207) and Windows SDK (10.0.26100.0)
# versions below are pinned to one developer machine. If those directories
# do not exist on yours, edit VS/MSVC/SDK and the versioned LIB/INCLUDE
# paths to match your installed Build Tools / SDK, or set PATH/LIB/INCLUDE
# by hand the same way (MSVC bin ahead of Git's link.exe).
export PATH="$HOME/.cargo/bin:$PATH"
VS="/c/Program Files (x86)/Microsoft Visual Studio/2022/BuildTools"
MSVC="$VS/VC/Tools/MSVC/14.44.35207"
SDK="/c/Program Files (x86)/Windows Kits/10"
export PATH="$MSVC/bin/Hostx64/x64:$PATH"
export LIB="$MSVC/lib/x64;$SDK/Lib/10.0.26100.0/ucrt/x64;$SDK/Lib/10.0.26100.0/um/x64"
export INCLUDE="$MSVC/include;$SDK/Include/10.0.26100.0/ucrt;$SDK/Include/10.0.26100.0/um;$SDK/Include/10.0.26100.0/shared"
export RUST_MIN_STACK=16777216
# Warn at source time when the pinned directories do not
# exist on this machine (wave 105 batch C): silently
# prepending nonexistent paths left the failure to surface
# later as a linker error far from the cause.
if [ ! -d "$MSVC/bin/Hostx64/x64" ]; then
  echo "env.sh: warning: $MSVC/bin/Hostx64/x64 does not exist on this machine;" >&2
  echo "env.sh: the pinned MSVC/SDK versions are machine-specific - edit VS/MSVC/SDK" >&2
  echo "env.sh: and the versioned LIB/INCLUDE paths in scripts/env.sh to match your" >&2
  echo "env.sh: installed Build Tools / SDK before building." >&2
fi
