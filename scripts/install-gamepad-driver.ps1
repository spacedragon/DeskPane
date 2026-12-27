# Run only on the Windows machine hosting the game.
$ErrorActionPreference = 'Stop'
if (Test-Path 'HKLM:\SYSTEM\CurrentControlSet\Services\ViGEmBus') {
    Write-Host 'ViGEmBus is already installed. No changes made.'
    exit 0
}

$url = 'https://github.com/nefarius/ViGEmBus/releases/download/v1.22.0/ViGEmBus_1.22.0_x64_x86_arm64.exe'
$expected = '89220a7865076b342892f98865f3499fb7c4cfd673159e89d352c360fd014c6a'
$file = Join-Path ([IO.Path]::GetTempPath()) ('ViGEmBus-' + [guid]::NewGuid() + '.exe')
$lock = $null
try {
    Invoke-WebRequest -UseBasicParsing -TimeoutSec 120 -Uri $url -OutFile $file
    # Keep the verified file read-only through the Windows elevation dialog.
    $lock = [IO.File]::Open($file, 'Open', 'Read', 'Read')
    if ((Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash -ne $expected) {
        throw 'Unexpected ViGEmBus installer checksum.'
    }
    if ((Get-AuthenticodeSignature -LiteralPath $file).Status -ne 'Valid') {
        throw 'Windows could not verify the ViGEmBus signature.'
    }
    try {
        $installer = Start-Process -FilePath $file -Verb RunAs -Wait -PassThru
    } catch {
        for ($cause = $_.Exception; $null -ne $cause; $cause = $cause.InnerException) {
            if ($cause -is [ComponentModel.Win32Exception] -and $cause.NativeErrorCode -eq 1223) {
                exit 1223
            }
        }
        throw
    }
    if ($installer.ExitCode -eq 3010) {
        Write-Host 'Restart Windows to complete installation.'
        exit 3010
    }
    if ($installer.ExitCode -eq 1602) { exit 1602 }
    if ($installer.ExitCode -ne 0) {
        throw ('ViGEmBus installer exited with code ' + $installer.ExitCode)
    }
} finally {
    if ($null -ne $lock) { $lock.Dispose() }
    Remove-Item -LiteralPath $file -Force -ErrorAction SilentlyContinue
}
exit 0
