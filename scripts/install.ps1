# Installs fvm on Windows.
#
#   irm https://raw.githubusercontent.com/MeFax/fvm/main/scripts/install.ps1 | iex
#
# Native Windows support (Hyper-V through HCS) is in development. Until it
# ships, fvm runs inside WSL2, which already gives it KVM through nested
# virtualization on Windows 11. This script installs it there.

$ErrorActionPreference = 'Stop'

$InstallScript = 'https://raw.githubusercontent.com/MeFax/fvm/main/scripts/install.sh'

function Fail([string] $Message) {
    Write-Host "fvm-install: $Message" -ForegroundColor Red
    exit 1
}

if (-not (Get-Command wsl.exe -ErrorAction SilentlyContinue)) {
    Fail 'WSL is not installed. Install it with `wsl --install`, restart, and run this again.'
}

# `wsl -l -q` prints UTF-16; ask for UTF-8 so the names compare cleanly.
$env:WSL_UTF8 = '1'
$distros = @(wsl.exe -l -q | Where-Object { $_ -and $_ -notmatch '^docker-desktop' })
if ($distros.Count -eq 0) {
    Fail 'No WSL distribution found. Install one with `wsl --install -d Ubuntu`, then run this again.'
}

Write-Host "fvm-install: installing into WSL ($($distros[0]))"
wsl.exe -d $distros[0] -- sh -c "curl -fsSL '$InstallScript' | sh"
if ($LASTEXITCODE -ne 0) {
    Fail "the installer inside WSL failed (exit code $LASTEXITCODE)"
}
Write-Host "fvm-install: done. Open WSL (wsl -d $($distros[0])) and run: fvm run alpine"
