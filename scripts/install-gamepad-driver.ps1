# Run only on the Windows machine hosting the game.
$ErrorActionPreference = 'Stop'
if (Test-Path 'HKLM:\SYSTEM\CurrentControlSet\Services\ViGEmBus') {
    Write-Host 'ViGEmBus is already installed. No changes made.'
    return
}

$url = 'https://github.com/nefarius/ViGEmBus/releases/download/v1.22.0/ViGEmBus_1.22.0_x64_x86_arm64.exe'
$expected = '89220a7865076b342892f98865f3499fb7c4cfd673159e89d352c360fd014c6a'
$file = Join-Path ([IO.Path]::GetTempPath()) ("ViGEmBus-" + [guid]::NewGuid() + ".exe")
try {
    Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $file
    if ((Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash -ne $expected) {
        throw 'Unexpected ViGEmBus installer checksum.'
    }
    if ((Get-AuthenticodeSignature -LiteralPath $file).Status -ne 'Valid') {
        throw 'Windows could not verify the ViGEmBus signature.'
    }
    $installer = Start-Process -FilePath $file -Verb RunAs -Wait -PassThru
    if ($installer.ExitCode -notin 0, 3010) {
        throw "ViGEmBus installer exited with code $($installer.ExitCode)."
    }
} finally {
    Remove-Item -LiteralPath $file -Force -ErrorAction SilentlyContinue
}
