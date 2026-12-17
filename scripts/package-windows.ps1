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

Write-Host "Packaging Windows Host for tag $Tag..."

if ($Tag -notmatch '^[A-Za-z0-9._+-]+$') { throw "Invalid package tag." }
# A version tag is compiled into the programs. Other tags keep the Cargo version.
$version = if ($Tag -match '^v(\d+\.\d+\.\d+.*)$') { $Matches[1] } else { $null }
if (-not $GnuSmokeDirectory) { $env:DESKPANE_VERSION = $version }
$target = "x86_64-pc-windows-msvc"

$suffix = ""
$binaryDir = "host\target\$target\release"
if ($GnuSmokeDirectory) {
    $binaryDir = (Resolve-Path -LiteralPath $GnuSmokeDirectory).Path
    $suffix = "-gnu-test"
} else {
    Push-Location "host"
    try {
        & cargo build --locked --release --target $target --bins -p deskpane-host
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } finally {
        Pop-Location
    }
    # The application lives in its own workspace. Same target directory, so
    # that all three programs come from one build.
    $env:CARGO_TARGET_DIR = (Resolve-Path "host\target").Path
    Push-Location "client-gpui"
    try {
        & cargo build --locked --release --target $target --bin deskpane-gpui
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } finally {
        Pop-Location
        Remove-Item Env:CARGO_TARGET_DIR
    }
}

$exePath = Join-Path $binaryDir "deskpane-host.exe"
$appPath = Join-Path $binaryDir "deskpane.exe"
$guiPath = Join-Path $binaryDir "deskpane-gpui.exe"
$programs = @($exePath, $appPath)
# The GNU smoke build has no application. The service works without it.
if (-not $GnuSmokeDirectory) { $programs += $guiPath }
foreach ($file in $programs) {
    if (-not (Test-Path -LiteralPath $file -PathType Leaf)) {
        throw "Built binary not found at $file"
    }
    $reader = [System.IO.BinaryReader]::new([System.IO.File]::OpenRead((Resolve-Path -LiteralPath $file).Path))
    try {
        if ($reader.ReadUInt16() -ne 0x5a4d) { throw "Missing DOS header in $file" }
        $reader.BaseStream.Position = 0x3c
        $offset = $reader.ReadUInt32()
        $reader.BaseStream.Position = $offset
        if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) {
            throw "Expected a Windows x64 executable at $file"
        }
    } finally {
        $reader.Dispose()
    }
}

$reported = & $exePath --version
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Write-Host $reported
if ($version -and -not $GnuSmokeDirectory -and $reported -ne "deskpane-host $version") {
    throw "Built program reports '$reported', expected version $version"
}

$stageDir = Join-Path "dist" ("host-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $stageDir -Force | Out-Null
Copy-Item $appPath -Destination (Join-Path $stageDir "deskpane.exe")
Copy-Item $exePath -Destination (Join-Path $stageDir "deskpane-host.exe")
if (-not $GnuSmokeDirectory) {
    Copy-Item $guiPath -Destination (Join-Path $stageDir "deskpane-gpui.exe")
}
New-Item -ItemType Directory -Path (Join-Path $stageDir "docs") -Force | Out-Null
Copy-Item "docs\windows-host.md", "docs\windows-client.md" -Destination (Join-Path $stageDir "docs")
Copy-Item "README.md", "LICENSE", "NOTICE", "THIRD-PARTY-NOTICES.txt" -Destination $stageDir

$zipName = "DeskPaneHost-$Tag-windows-x86_64$suffix.zip"
$zipPath = Join-Path "dist" $zipName
Compress-Archive -Path "$stageDir\*" -DestinationPath $zipPath -Force
Remove-Item -LiteralPath $stageDir -Recurse -Force

$hash = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
$shaPath = "$zipPath.sha256"
$fullShaPath = Join-Path (Get-Location).Path $shaPath
[System.IO.File]::WriteAllText($fullShaPath, "$hash  $zipName`n", [System.Text.UTF8Encoding]::new($false))

Get-Item $zipPath, $shaPath | Select-Object Name, Length
Get-Content $shaPath
