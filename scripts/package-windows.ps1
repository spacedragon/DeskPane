param(
    [string]$Tag = $env:TAG,
    # Isolated smoke testing only. Never publish these archives as MSVC builds.
    [string]$GnuSmokeDirectory
)

$ErrorActionPreference = 'Stop'

if ([string]::IsNullOrWhiteSpace($Tag)) {
    $cargoToml = Get-Content "host\Cargo.toml" -Raw
    if ($cargoToml -match 'version\s*=\s*"([^"]+)"') {
        $Tag = "v$($Matches[1])"
    } else {
        $Tag = "v0.1.0"
    }
}

Write-Host "Packaging Windows for tag $Tag..."

if ($Tag -notmatch '^[A-Za-z0-9._+-]+$') { throw "Invalid package tag." }
# A version tag is compiled into the program. Other tags keep the Cargo version.
$version = if ($Tag -match '^v(\d+\.\d+\.\d+.*)$') { $Matches[1] } else { $null }
if (-not $GnuSmokeDirectory) { $env:DESKPANE_VERSION = $version }
$target = "x86_64-pc-windows-msvc"

# One program is the application, the service, its agent and tray, and the
# installer. It is built as deskpane-gpui and shipped as deskpane.exe.
$suffix = ""
if ($GnuSmokeDirectory) {
    $exePath = Join-Path (Resolve-Path -LiteralPath $GnuSmokeDirectory).Path "deskpane.exe"
    $suffix = "-gnu-test"
} else {
    Push-Location "client-gpui"
    try {
        & cargo build --locked --release --target $target --bin deskpane-gpui
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
        $targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { "target" }
        $exePath = (Resolve-Path (Join-Path $targetDir "$target\release\deskpane-gpui.exe")).Path
    } finally {
        Pop-Location
    }
}

if (-not (Test-Path -LiteralPath $exePath -PathType Leaf)) {
    throw "Built program not found at $exePath"
}
$reader = [System.IO.BinaryReader]::new([System.IO.File]::OpenRead($exePath))
try {
    if ($reader.ReadUInt16() -ne 0x5a4d) { throw "Missing DOS header in $exePath" }
    $reader.BaseStream.Position = 0x3c
    $offset = $reader.ReadUInt32()
    $reader.BaseStream.Position = $offset
    if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) {
        throw "Expected a Windows x64 executable at $exePath"
    }
    # The subsystem field of the optional header: 2 is a windows program.
    # A console program would open a console window next to the application.
    $reader.BaseStream.Position = $offset + 24 + 68
    if ($reader.ReadUInt16() -ne 2) { throw "Expected a windows subsystem program at $exePath" }
} finally {
    $reader.Dispose()
}

# A windows program writes to the pipe that captures its output. Ask the build
# output, so that no exiting process holds the file that is packed.
$reported = (& $exePath --version | Out-String).Trim()
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Write-Host $reported
# Only the start is compared. Without DESKPANE_COMMIT it ends at the "(", so
# any commit or "unknown" passes. With it the start includes "<7 digits>)".
$expected = "deskpane $version ("
if ($env:DESKPANE_COMMIT) { $expected += $env:DESKPANE_COMMIT.Substring(0, 7).ToLowerInvariant() + ")" }
if ($version -and -not $GnuSmokeDirectory -and -not $reported.StartsWith($expected, [StringComparison]::Ordinal)) {
    throw "Built program reports '$reported', expected version $version"
}

$stageDir = Join-Path "dist" ("windows-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $stageDir -Force | Out-Null
Copy-Item -LiteralPath $exePath -Destination (Join-Path $stageDir "deskpane.exe")
New-Item -ItemType Directory -Path (Join-Path $stageDir "docs") -Force | Out-Null
Copy-Item "docs\windows-host.md", "docs\windows-client.md" -Destination (Join-Path $stageDir "docs")
Copy-Item "scripts\install-gamepad-driver.cmd", "scripts\install-gamepad-driver.ps1" -Destination $stageDir
Copy-Item "README.md", "LICENSE", "NOTICE", "THIRD-PARTY-NOTICES.txt" -Destination $stageDir
$files = (Get-ChildItem -LiteralPath $stageDir -Filter *.exe -Recurse).Name
if (($files -join ',') -ne 'deskpane.exe') { throw "The package must contain only deskpane.exe, found: $files" }

$zipName = "DeskPane-$Tag-windows-x86_64$suffix.zip"
$zipPath = Join-Path (Resolve-Path "dist").Path $zipName
# Compress-Archive of Windows PowerShell writes "\" into entry names. The tar of
# Windows writes "/", which every unzip understands.
if (Test-Path -LiteralPath $zipPath) { Remove-Item -LiteralPath $zipPath }
$entries = (Get-ChildItem -LiteralPath $stageDir).Name
& "$env:SystemRoot\System32\tar.exe" --format zip -cf $zipPath -C $stageDir @entries
if ($LASTEXITCODE -ne 0) { throw "Packing $zipPath failed" }
Remove-Item -LiteralPath $stageDir -Recurse -Force

$hash = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
$shaPath = "$zipPath.sha256"
[System.IO.File]::WriteAllText($shaPath, "$hash  $zipName`n", [System.Text.UTF8Encoding]::new($false))

Get-Item $zipPath, $shaPath | Select-Object Name, Length
Get-Content $shaPath
