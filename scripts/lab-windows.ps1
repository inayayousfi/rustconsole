# Windows half of the development lab. scripts/lab.sh copies the workspace here and calls
# this script over SSH; it is not meant to be run by hand.
#
# The development host runs as the manually created service RustConsoleHostDev from
# <workspace>\run\rustconsole-host.exe, on UDP 47998, beside the installed host. The
# scheduled task RustConsoleLabGame starts the test game on the interactive desktop.
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('build', 'start', 'stop', 'status', 'save', 'use')]
    [string]$Action,
    # For save and use: the name of a kept copy of the development host.
    [string]$Name
)

$ErrorActionPreference = 'Stop'
$Workspace = Split-Path -Parent $PSScriptRoot
$Run = Join-Path $Workspace 'run'
$Service = 'RustConsoleHostDev'
$Game = 'RustConsoleLabGame'

function Stop-Lab {
    Stop-ScheduledTask -TaskName $Game -ErrorAction SilentlyContinue
    Get-Process rustconsole-test-game -ErrorAction SilentlyContinue | Stop-Process -Force
    if ((Get-Service $Service).Status -ne 'Stopped') {
        Stop-Service $Service -Force
        (Get-Service $Service).WaitForStatus('Stopped', [TimeSpan]::FromSeconds(20))
    }
}

switch ($Action) {
    'build' {
        $env:VCPKG_ROOT = Join-Path $env:USERPROFILE 'tools\vcpkg'
        $env:VCPKGRS_TRIPLET = 'x64-windows-static'
        $env:LIBCLANG_PATH = 'C:\Program Files\LLVM\bin'
        # Some native dependencies build with CMake, which the SSH session does not have on its
        # search path; Visual Studio ships one.
        $cmake = Get-ChildItem "${env:ProgramFiles(x86)}\Microsoft Visual Studio", "$env:ProgramFiles\Microsoft Visual Studio" `
            -Filter cmake.exe -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($cmake) { $env:Path = "$($cmake.DirectoryName);$env:Path" }
        Set-Location $Workspace
        # Windows PowerShell turns any line cargo writes to standard error into a terminating
        # error, so cmd merges the streams before PowerShell sees them.
        cmd /c 'cargo build --release --locked -p rustconsole-host --features development -p rustconsole-test-game 2>&1' |
            Select-String -NotMatch '^\s+(Compiling|Downloaded|Downloading|Updating|Locking)'
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed with $LASTEXITCODE" }
        Stop-Lab
        New-Item -ItemType Directory -Force $Run | Out-Null
        foreach ($name in 'rustconsole-host.exe', 'rustconsole-test-game.exe') {
            Copy-Item (Join-Path $Workspace "target\release\$name") (Join-Path $Run $name) -Force
        }
        'built'
    }
    'start' {
        Start-Service $Service
        Start-ScheduledTask -TaskName $Game
        # A player that connects before the host listens times out.
        $deadline = (Get-Date).AddSeconds(20)
        while (-not (Get-NetUDPEndpoint -LocalPort 47998 -ErrorAction SilentlyContinue) -and (Get-Date) -lt $deadline) {
            Start-Sleep -Milliseconds 250
        }
        Start-Sleep -Seconds 1
        Get-Service $Service | ForEach-Object { "service $($_.Status)" }
        Get-Process rustconsole-test-game -ErrorAction SilentlyContinue | ForEach-Object { "game pid $($_.Id)" }
    }
    'stop' { Stop-Lab; 'stopped' }
    'save' {
        $saved = Join-Path $Run 'saved'
        New-Item -ItemType Directory -Force $saved | Out-Null
        Copy-Item (Join-Path $Run 'rustconsole-host.exe') (Join-Path $saved "$Name.exe") -Force
        "saved $Name"
    }
    'use' {
        Stop-Lab
        Copy-Item (Join-Path $Run "saved\$Name.exe") (Join-Path $Run 'rustconsole-host.exe') -Force
        "using $Name"
    }
    'status' {
        Get-Service $Service | ForEach-Object { "service $($_.Status)" }
        Get-Process rustconsole-test-game -ErrorAction SilentlyContinue | ForEach-Object { "game pid $($_.Id)" }
    }
}
