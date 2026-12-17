# Build and verify a portable Windows x64 installer ZIP with a native Rust toolchain.
[CmdletBinding()]
param([string]$Output = 'dist')
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Run([string]$Program, [string[]]$Arguments) {
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Program failed with exit code $LASTEXITCODE." }
}

$root = Split-Path $PSScriptRoot -Parent
Push-Location $root
try {
    $target = 'x86_64-pc-windows-msvc'
    $env:RUSTFLAGS = '-C target-feature=+crt-static'
    Run cargo @('build','--locked','--release','--target',$target,'--features','desktop',
      '--bin','the-clerk','--bin','the-clerk-gui')
    $bin = Join-Path $root "target/$target/release"
    $cli = Join-Path $bin 'the-clerk.exe'
    $gui = Join-Path $bin 'the-clerk-gui.exe'
    $env:CLERK_SETUP_CLI_SHA256 = (Get-FileHash -Algorithm SHA256 -LiteralPath $cli).Hash.ToLowerInvariant()
    $env:CLERK_SETUP_GUI_SHA256 = (Get-FileHash -Algorithm SHA256 -LiteralPath $gui).Hash.ToLowerInvariant()
    Run cargo @('build','--locked','--release','--target',$target,'--features','windows-setup',
      '--bin','the-clerk-setup')
    $setup = Join-Path $bin 'the-clerk-setup.exe'

    $out = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Output)
    $zip = Join-Path $out 'The-Clerk-Windows-x64.zip'
    if (Test-Path -LiteralPath $zip) { throw "Choose an output directory without an existing $zip." }
    New-Item -ItemType Directory -Force -Path $out | Out-Null
    $stageRoot = Join-Path ([IO.Path]::GetTempPath()) ('clerk-package-' + [guid]::NewGuid().ToString())
    $bundle = Join-Path $stageRoot 'The Clerk'
    $payload = Join-Path $bundle 'payload'
    New-Item -ItemType Directory -Force -Path $payload | Out-Null
    try {
        Copy-Item -LiteralPath $cli -Destination $payload
        Copy-Item -LiteralPath $gui -Destination $payload
        $launcher = Join-Path $bundle 'The Clerk Setup.exe'
        Copy-Item -LiteralPath $setup -Destination $launcher
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'WINDOWS.txt') -Destination (Join-Path $bundle 'Read me.txt')
        Run $cli @('--help')
        $check = Start-Process -FilePath $launcher -ArgumentList '--verify-bundle' -PassThru -Wait
        if ($check.ExitCode -ne 0) { throw "Setup could not verify its packaged application files." }
        Compress-Archive -LiteralPath $bundle -DestinationPath $zip
        $sha = (Get-FileHash -Algorithm SHA256 -LiteralPath $zip).Hash.ToLowerInvariant()
        Set-Content -LiteralPath "$zip.sha256" -Encoding ascii -Value "$sha  The-Clerk-Windows-x64.zip"
        Write-Host "Verified Windows package: $zip"
    } finally {
        Remove-Item -LiteralPath $stageRoot -Recurse -Force
    }
} finally {
    Pop-Location
}
