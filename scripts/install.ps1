# Installs fvm on Windows 11.
#
#   irm https://raw.githubusercontent.com/MeFax/fvm/main/scripts/install.ps1 | iex
#
# fvm boots VMs through the Host Compute Service, the hypervisor platform
# WSL2 uses, so it needs the Virtual Machine Platform feature (present
# wherever WSL2 works). HCS answers only administrators: the installer asks
# for administrator rights once, to install the fvm service, which then boots
# VMs for every user. fvm itself runs unprivileged.
#
# Environment:
#   FVM_VERSION      version to install, e.g. 0.1.0 (default: latest release)
#   FVM_INSTALL_DIR  directory for fvm.exe (default: %LOCALAPPDATA%\Programs\fvm)
#   FVM_BINARY       install this local file instead of downloading
#   FVM_NO_SERVICE=1 do not install the service
#   FVM_NO_SETUP=1   do not run `fvm setup` afterwards
#
# Everything runs inside one script block, invoked on the last line, so a
# download cut short never executes half a script.

& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    $Repo = 'MeFax/fvm'

    function Say([string] $Message) { Write-Host "fvm-install: $Message" }
    # `throw`, not `exit`: under `irm | iex`, exit would close the caller's
    # PowerShell.
    function Fail([string] $Message) { throw "fvm-install: $Message" }

    if (-not [Environment]::Is64BitOperatingSystem -or $env:PROCESSOR_ARCHITECTURE -ne 'AMD64') {
        Fail 'fvm needs 64-bit Windows on x86_64.'
    }
    if ([Environment]::OSVersion.Version.Build -lt 22000) {
        Fail 'fvm needs Windows 11.'
    }

    $dir = if ($env:FVM_INSTALL_DIR) { $env:FVM_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\fvm' }
    New-Item -ItemType Directory -Force $dir | Out-Null
    $exe = Join-Path $dir 'fvm.exe'
    $tmp = Join-Path ([IO.Path]::GetTempPath()) "fvm-install-$PID"
    New-Item -ItemType Directory -Force $tmp | Out-Null

    try {
        if ($env:FVM_BINARY) {
            Copy-Item $env:FVM_BINARY $exe -Force
        } else {
            $version = $env:FVM_VERSION
            if (-not $version) {
                $latest = Invoke-RestMethod "https://api.github.com/repos/$Repo/releases/latest"
                $version = $latest.tag_name
            }
            $version = $version.TrimStart('v')
            $name = "fvm-$version-x86_64-windows.exe"
            $base = "https://github.com/$Repo/releases/download/v$version"
            Say "downloading fvm $version"
            Invoke-WebRequest "$base/$name" -OutFile (Join-Path $tmp $name)
            Invoke-WebRequest "$base/SHA256SUMS" -OutFile (Join-Path $tmp 'SHA256SUMS')
            $expected = (Get-Content (Join-Path $tmp 'SHA256SUMS') |
                Where-Object { $_ -match "\s$([regex]::Escape($name))$" } |
                ForEach-Object { ($_ -split '\s+')[0] }) | Select-Object -First 1
            $actual = (Get-FileHash (Join-Path $tmp $name) -Algorithm SHA256).Hash
            if (-not $expected -or $actual -ne $expected.ToUpperInvariant()) {
                Fail "checksum mismatch for $name"
            }
            Move-Item (Join-Path $tmp $name) $exe -Force
        }
    } finally {
        Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    }
    Say "installed $exe"

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (-not (($userPath -split ';') -contains $dir)) {
        [Environment]::SetEnvironmentVariable('Path', ($userPath.TrimEnd(';') + ";$dir").TrimStart(';'), 'User')
        $env:Path = "$env:Path;$dir"
        Say "added $dir to your PATH (new terminals pick it up)"
    }
    # Other programs are called fvm too (Flutter Version Management, for
    # one). Whichever comes first on PATH answers to `fvm`.
    $first = Get-Command fvm -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($first -and $first.Source -ne $exe) {
        Say "warning: another program called fvm comes first on your PATH: $($first.Source)"
        Say "  typing fvm runs that one, not this. Remove or rename it, or put $dir"
        Say "  before its folder in PATH. Meanwhile run: & '$exe'"
    }

    if (-not (Test-Path (Join-Path $env:SystemRoot 'System32\vmcompute.exe'))) {
        Say 'the Virtual Machine Platform feature is off. Turn it on from an elevated terminal:'
        Say '  wsl --install --no-distribution'
        Say 'then restart Windows and run `fvm service install` and `fvm setup`.'
        return
    }

    if ($env:FVM_NO_SERVICE -ne '1') {
        Say 'installing the fvm service (Windows asks for administrator rights)'
        & $exe service install
        if ($LASTEXITCODE -ne 0) { Fail 'the service was not installed; run `fvm service install` to retry' }
    }
    if ($env:FVM_NO_SETUP -ne '1') {
        & $exe setup
    }
}
