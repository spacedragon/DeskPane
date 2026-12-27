<#
.SYNOPSIS
    Launches DeskPane Host with Administrator (High integrity) privileges on Windows,
    or optionally registers a highest-privilege Scheduled Task to run without UAC prompts.

.DESCRIPTION
    Windows UIPI blocks SendInput from standard (Medium integrity) processes into
    elevated (High integrity) windows such as Task Manager, Admin terminals, installers,
    and games running as Administrator. This script starts deskpane-host.exe elevated
    in one step, or installs an optional Scheduled Task for UAC-free startup.

.EXAMPLE
    .\start-host-elevated.ps1
    Launches the Host as Administrator. Type pair in its console to issue a code.

.EXAMPLE
    .\start-host-elevated.ps1 -OpenPairing
    Launches elevated and issues a one-time pairing code. Keep the console private.

.EXAMPLE
    .\start-host-elevated.ps1 -InstallTask
    Registers "DeskPaneHost" from an Admin PowerShell without issuing codes at logon.
    Avoid combining -InstallTask with -OpenPairing, which would issue a code at every logon.

.EXAMPLE
    .\start-host-elevated.ps1 -RunTask
    Starts the registered Scheduled Task elevated without a UAC prompt.

.EXAMPLE
    .\start-host-elevated.ps1 -UninstallTask
    Removes the registered Scheduled Task "DeskPaneHost".
#>
param(
    [string]$Listen = "0.0.0.0:39450",
    [switch]$NoOpenPairing,
    [string]$HostExe = "",
    [string]$StateDir = "",
    [switch]$InstallTask,
    [switch]$RunTask,
    [switch]$UninstallTask,
    [string]$TaskName = "DeskPaneHost",
    [string[]]$ExtraArgs = @(),
    [switch]$OpenPairing
)

$ErrorActionPreference = 'Stop'

function Test-IsAdministrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Format-WindowsArg {
    param([string]$Value)
    if ([string]::IsNullOrEmpty($Value)) {
        return '""'
    }
    if ($Value -notmatch '[\s"]') {
        return $Value
    }
    $escaped = $Value -replace '(\\*)"', '$1$1\"'
    $escaped = $escaped -replace '(\\+)$', '$1$1'
    return '"' + $escaped + '"'
}

function Resolve-HostExecutable {
    param([string]$ExplicitPath)

    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        if (-not (Test-Path $ExplicitPath)) {
            throw "Specified -HostExe not found: $ExplicitPath"
        }
        return (Resolve-Path $ExplicitPath).Path
    }

    $candidates = @(
        (Join-Path $PSScriptRoot "deskpane-host.exe"),
        (Join-Path $PSScriptRoot "..\host\target\release\deskpane-host.exe"),
        (Join-Path $PSScriptRoot "..\host\target\debug\deskpane-host.exe")
    )

    foreach ($cand in $candidates) {
        if (Test-Path $cand) {
            return (Resolve-Path $cand).Path
        }
    }

    $cmd = Get-Command "deskpane-host.exe" -ErrorAction SilentlyContinue
    if ($cmd) {
        return $cmd.Source
    }

    throw "Could not locate deskpane-host.exe. Place this script beside deskpane-host.exe, build via 'cargo build --release -p deskpane-host', or pass -HostExe <path>."
}

if ($UninstallTask) {
    if (-not (Test-IsAdministrator)) {
        throw "Uninstalling Scheduled Task '$TaskName' requires an Administrator PowerShell."
    }
    Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
    Write-Host "Removed Scheduled Task '$TaskName'."
    exit 0
}

if ($RunTask) {
    Start-ScheduledTask -TaskName $TaskName
    Write-Host "Started Scheduled Task '$TaskName' (elevated, no UAC prompt)."
    exit 0
}

$exePath = Resolve-HostExecutable -ExplicitPath $HostExe
$workDir = Split-Path -Parent $exePath

$serveArgs = New-Object System.Collections.Generic.List[string]
if (-not [string]::IsNullOrWhiteSpace($StateDir)) {
    $serveArgs.Add("--state-dir")
    $serveArgs.Add($StateDir)
}
$serveArgs.Add("serve")
$serveArgs.Add("--listen")
$serveArgs.Add($Listen)
if ($OpenPairing -and -not $NoOpenPairing) {
    $serveArgs.Add("--open-pairing")
}
foreach ($arg in $ExtraArgs) {
    $serveArgs.Add($arg)
}

$argLine = ($serveArgs | ForEach-Object { Format-WindowsArg $_ }) -join ' '

if ($InstallTask) {
    if (-not (Test-IsAdministrator)) {
        throw "Installing a highest-privilege Scheduled Task requires an Administrator PowerShell."
    }

    $currentUser = [Security.Principal.WindowsIdentity]::GetCurrent().Name
    $action = New-ScheduledTaskAction -Execute $exePath -Argument $argLine -WorkingDirectory $workDir
    $trigger = New-ScheduledTaskTrigger -AtLogOn -User $currentUser
    $principal = New-ScheduledTaskPrincipal -UserId $currentUser -LogonType Interactive -RunLevel Highest
    $settings = New-ScheduledTaskSettingsSet `
        -AllowStartIfOnBatteries `
        -DontStopIfGoingOnBatteries `
        -ExecutionTimeLimit ([TimeSpan]::Zero) `
        -MultipleInstances IgnoreNew

    Register-ScheduledTask `
        -TaskName $TaskName `
        -Action $action `
        -Trigger $trigger `
        -Principal $principal `
        -Settings $settings `
        -Description "DeskPane Windows Host (High integrity for UIPI input injection)" `
        -Force | Out-Null

    Write-Host "Registered Scheduled Task '$TaskName' for $currentUser (RunLevel: Highest)."
    Write-Host "  Executable: $exePath"
    Write-Host "  Arguments:  $argLine"
    Write-Host "Start immediately without UAC via:"
    Write-Host "  .\start-host-elevated.ps1 -RunTask"
    Write-Host "  # or: schtasks /Run /TN `"$TaskName`""
    exit 0
}

if (Test-IsAdministrator) {
    Write-Host "Running DeskPane Host inline in elevated Administrator session..."
    & $exePath @serveArgs
    exit $LASTEXITCODE
}

Write-Host "Requesting Administrator elevation via Windows UAC for $exePath..."
Start-Process -FilePath $exePath -ArgumentList $argLine -WorkingDirectory $workDir -Verb RunAs
