# Runs fvm's privileged broker for development, from an elevated shell.
#
# Watches $Stage for a new fvm.exe; when one appears it stops the running
# broker, copies the new binary next to this runner and starts it again.
# Close the window to stop. Development only: anything placed in $Stage
# runs elevated. This broker runs in your session, not session 0 like the
# service, so start the daemon with FVM_DEV_BROKER=1 to accept it.
#
# -Pipe serves another pipe than the service's, so both can run: give the
# daemon the same name in FVM_BROKER_PIPE, next to FVM_DEV_BROKER=1.
#
#   Start-Process pwsh -Verb RunAs -ArgumentList '-NoExit', '-File', 'scripts\dev-broker.ps1'
#   ... -File scripts\dev-broker.ps1 -Pipe '\\.\pipe\fvm-broker-dev'

param(
    [string]$Root = (Join-Path $PSScriptRoot '..\..\.fvm-dev'),
    [string]$Pipe = ''
)

$ErrorActionPreference = 'Stop'
$principal = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'dev-broker.ps1 must run elevated.'
}

$Root = [IO.Path]::GetFullPath($Root)
$Stage = Join-Path $Root 'staged\fvm.exe'
$RunDir = Join-Path $Root 'run'
$Log = Join-Path $Root 'broker.log'
New-Item -ItemType Directory -Force (Split-Path $Stage), $RunDir | Out-Null

if ($Pipe) { $env:FVM_BROKER_PIPE = $Pipe }
$process = $null
$stamp = $null
Write-Host "fvm dev broker: watching $Stage (log: $Log)"
while ($true) {
    $current = if (Test-Path $Stage) { (Get-Item $Stage).LastWriteTimeUtc } else { $null }
    $changed = $current -and $current -ne $stamp
    $died = $process -and $process.HasExited
    if ($changed -or ($died -and $current)) {
        if ($process -and -not $process.HasExited) {
            Stop-Process -Id $process.Id -Force
            $process.WaitForExit()
        }
        Start-Sleep -Milliseconds 300
        $binary = Join-Path $RunDir 'fvm.exe'
        Copy-Item $Stage $binary -Force
        $stamp = $current
        Write-Host "$(Get-Date -Format T) starting broker ($current)"
        $process = Start-Process -FilePath $binary -ArgumentList '__broker', '--log', "`"$Log`"" `
            -PassThru -WindowStyle Hidden
    }
    Start-Sleep -Seconds 1
}
