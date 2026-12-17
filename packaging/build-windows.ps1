# Build and verify The Clerk's self-contained Windows x64 setup with Rust/MSVC.
[CmdletBinding()]
param(
    [string]$Output = 'dist',
    [string]$ToolsArchive = '',
    [switch]$RequireSignedRelease,
    [string]$PublisherThumbprint = '',
    [string]$TimestampUrl = '',
    [string]$SignToolPath = ''
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Run([string]$Program, [string[]]$Arguments) {
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) { throw "$Program failed with exit code $LASTEXITCODE." }
}

function Get-Sha256([string]$Path) {
    (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant()
}

function Assert-X64Pe([string]$Path) {
    $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($Path))
    try {
        if ($reader.BaseStream.Length -lt 64 -or $reader.ReadUInt16() -ne 0x5a4d) {
            throw "Missing Windows executable header: $Path"
        }
        $reader.BaseStream.Position = 0x3c
        $pe = $reader.ReadUInt32()
        if ($pe -lt 64 -or $pe -gt ($reader.BaseStream.Length - 26)) {
            throw "Invalid PE header address: $Path"
        }
        $reader.BaseStream.Position = $pe
        if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) {
            throw "Expected a Windows x64 executable: $Path"
        }
        $reader.BaseStream.Position = $pe + 22
        $characteristics = $reader.ReadUInt16()
        if (($characteristics -band 0x2) -eq 0 -or ($characteristics -band 0x2000) -ne 0 -or
            $reader.ReadUInt16() -ne 0x20b) {
            throw "Expected a PE32+ program, not a DLL: $Path"
        }
    } finally {
        $reader.Dispose()
    }
}

function Copy-Notice([string]$Source, [string]$CrateRoot, [string]$Destination) {
    $sourcePath = [IO.Path]::GetFullPath($Source)
    $prefix = $CrateRoot.TrimEnd([IO.Path]::DirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
    if (-not $sourcePath.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) {
        throw "A dependency notice points outside its package: $Source"
    }
    $destinationPath = Join-Path $Destination $sourcePath.Substring($prefix.Length)
    [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($destinationPath)) | Out-Null
    [IO.File]::Copy($sourcePath, $destinationPath, $true)
}

function Write-Notices($Metadata, [string]$Stage, [string]$Destination, [string]$EguiLicenses) {
    $nodes = @{}
    foreach ($node in $Metadata.resolve.nodes) { $nodes[$node.id] = $node }
    $packages = @{}
    foreach ($package in $Metadata.packages) { $packages[$package.id] = $package }
    $rootId = $Metadata.resolve.root
    if (-not $rootId) { throw 'Cargo could not identify the root Windows package.' }

    # Walk the locked, target-filtered runtime and build graph rather than
    # including unrelated platforms and developer-only test dependencies.
    $queue = [Collections.Generic.Queue[string]]::new()
    $seen = @{}
    $components = [Collections.Generic.List[object]]::new()
    $queue.Enqueue($rootId)
    while ($queue.Count -gt 0) {
        $id = $queue.Dequeue()
        if ($seen.ContainsKey($id)) { continue }
        $seen[$id] = $true
        if ($id -ne $rootId) { $components.Add($packages[$id]) }
        foreach ($dependency in $nodes[$id].deps) {
            foreach ($kind in $dependency.dep_kinds) {
                if ($null -eq $kind.kind -or $kind.kind -eq 'build') {
                    $queue.Enqueue($dependency.pkg)
                    break
                }
            }
        }
    }
    if ($components.Count -eq 0) { throw 'No Windows dependencies were resolved for the notices.' }

    $index = [Collections.Generic.List[string]]::new()
    $index.Add('The Clerk | Third-party components')
    $index.Add('Optional external tools are not included: Poppler, LibreOffice, OCRmyPDF and Tesseract.')
    if ($components | Where-Object { $_.name -eq 'egui' -and $_.version -eq '0.31.1' }) {
        # Some published crates omit the workspace-root license files.
        # These are the upstream 0.31.1 tag's two exact license texts.
        $dest = Join-Path (Join-Path $Stage 'Licenses') 'egui-upstream-0.31.1'
        [IO.Directory]::CreateDirectory($dest) | Out-Null
        foreach ($name in @('LICENSE-MIT', 'LICENSE-APACHE')) {
            [IO.File]::Copy((Join-Path $EguiLicenses $name), (Join-Path $dest $name), $false)
        }
        $index.Add('Workspace-root egui licenses: Licenses/egui-upstream-0.31.1.')
    }
    $index.Add('')
    foreach ($package in $components | Sort-Object -Property name, version) {
        $component = "$($package.name)-$($package.version)"
        $license = if ($package.license) { $package.license } else { 'See package notice files' }
        $index.Add("$($package.name) $($package.version) | $license | $($package.repository)")
        $crate = [IO.Path]::GetDirectoryName($package.manifest_path)
        $dest = Join-Path (Join-Path $Stage 'Licenses') $component
        $files = @(Get-ChildItem -LiteralPath $crate -File -Recurse | Where-Object {
            $_.Name -match '^(licen[cs]e|copying|copyright|notices?|unlicense|ofl|ufl|patents?)([._-]|$)' -or
            $_.Name -match '[-_]licen[cs]e\.(txt|md)$'
        })
        if ($package.license_file) {
            $declared = Join-Path $crate $package.license_file
            $files += Get-Item -LiteralPath $declared
        }
        if ($package.name -eq 'epaint_default_fonts') {
            $fonts = Join-Path $crate 'fonts'
            if (Test-Path -LiteralPath $fonts -PathType Container) {
                $files += Get-ChildItem -LiteralPath $fonts -Filter '*.txt' -File
            }
        }
        if ($files.Count -eq 0) {
            $files = @(Get-ChildItem -LiteralPath $crate -Filter 'README*' -File)
        }
        foreach ($file in $files | Sort-Object -Property FullName -Unique) {
            Copy-Notice $file.FullName $crate $dest
        }
    }
    $interDest = Join-Path (Join-Path $Stage 'Licenses') 'Inter-4.1'
    [IO.Directory]::CreateDirectory($interDest) | Out-Null
    [IO.File]::Copy((Join-Path $PSScriptRoot '../assets/fonts/Inter-OFL.txt'), (Join-Path $interDest 'OFL.txt'), $false)
    $index.Add('Inter 4.1 | OFL-1.1 | https://github.com/rsms/inter/releases/tag/v4.1')
    $editorialDest = Join-Path (Join-Path $Stage 'Licenses') 'Playfair-Display-1.203'
    [IO.Directory]::CreateDirectory($editorialDest) | Out-Null
    [IO.File]::Copy((Join-Path $PSScriptRoot '../assets/fonts/PlayfairDisplay-OFL.txt'), (Join-Path $editorialDest 'OFL.txt'), $false)
    $index.Add('Playfair Display 1.203 | OFL-1.1 | https://github.com/clauseggers/Playfair-Display')
    [IO.File]::WriteAllLines((Join-Path $Stage 'Third-party components.txt'), $index.ToArray())
    [IO.Compression.ZipFile]::CreateFromDirectory($Stage, $Destination, [IO.Compression.CompressionLevel]::Optimal, $false)
}

function Write-Payload([string]$Path, [string[]]$Files) {
    $zip = [IO.Compression.ZipFile]::Open($Path, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($file in $Files) {
            [IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                $zip, $file, [IO.Path]::GetFileName($file), [IO.Compression.CompressionLevel]::Optimal
            ) | Out-Null
        }
    } finally {
        $zip.Dispose()
    }
}

if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
    throw 'Run this script on Windows with the Rust MSVC target and the Visual Studio Build Tools.'
}
. (Join-Path $PSScriptRoot 'windows-authenticode.ps1')
$signingOptions = @{ Required = $RequireSignedRelease }
foreach ($name in @('PublisherThumbprint', 'TimestampUrl', 'SignToolPath')) {
    if ($PSBoundParameters.ContainsKey($name)) {
        # Explicit blank CI variables are a signed-build configuration error,
        # not permission to silently produce an unsigned beta.
        $signingOptions[$name] = $PSBoundParameters[$name]
    }
}
$signing = New-ClerkSigningConfig @signingOptions
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

$root = Split-Path $PSScriptRoot -Parent
$stage = $null
$savedEnv = @{}
foreach ($name in @('RUSTFLAGS','CARGO_ENCODED_RUSTFLAGS','CLERK_SETUP_EMBEDDED_ZIP',
    'CLERK_SETUP_CLI_SHA256','CLERK_SETUP_GUI_SHA256','CLERK_SETUP_NOTICES_SHA256','CLERK_SETUP_TOOLS_SHA256')) {
    $savedEnv[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
}
if ($ToolsArchive) {
    $ToolsArchive = (Get-Item -LiteralPath $ToolsArchive).FullName
}
Push-Location $root
try {
    $out = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Output)
    $launcherName = 'The Clerk Setup.exe'
    $launcher = Join-Path $out $launcherName
    $checksum = "$launcher.sha256"
    if ((Test-Path -LiteralPath $launcher) -or (Test-Path -LiteralPath $checksum)) {
        throw "Choose an output directory without an existing $launcherName or checksum."
    }
    [IO.Directory]::CreateDirectory($out) | Out-Null
    $stage = Join-Path $out ('.clerk-setup-' + [guid]::NewGuid().ToString())
    $noticesStage = Join-Path $stage 'notices'
    $verificationStage = Join-Path $stage 'verify'
    $binariesStage = Join-Path $stage 'first-party'
    [IO.Directory]::CreateDirectory($noticesStage) | Out-Null
    [IO.Directory]::CreateDirectory($verificationStage) | Out-Null
    [IO.Directory]::CreateDirectory($binariesStage) | Out-Null

    $target = 'x86_64-pc-windows-msvc'
    [Environment]::SetEnvironmentVariable('CARGO_ENCODED_RUSTFLAGS', $null, 'Process')
    $env:RUSTFLAGS = '-C target-feature=+crt-static'
    $metadataJson = & cargo metadata --locked --format-version 1 --filter-platform $target --features windows-setup-embedded
    if ($LASTEXITCODE -ne 0) { throw "cargo metadata failed with exit code $LASTEXITCODE." }
    $metadata = ConvertFrom-Json -InputObject ($metadataJson -join "`n")
    Run cargo @('build','--locked','--release','--target',$target,'--features','desktop',
        '--bin','the-clerk','--bin','the-clerk-gui')

    $bin = Join-Path $metadata.target_directory "$target/release"
    $cli = Join-Path $binariesStage 'the-clerk.exe'
    $gui = Join-Path $binariesStage 'the-clerk-gui.exe'
    # Do not sign or rewrite Cargo's cached binaries. The exact staged copies
    # are signed, verified, hashed, and embedded in the finished launcher.
    [IO.File]::Copy((Join-Path $bin 'the-clerk.exe'), $cli, $false)
    [IO.File]::Copy((Join-Path $bin 'the-clerk-gui.exe'), $gui, $false)
    Assert-X64Pe $cli
    Assert-X64Pe $gui
    if ($null -ne $signing) {
        Protect-ClerkExecutable $signing $cli
        Protect-ClerkExecutable $signing $gui
    }
    Run $cli @('--help')

    $notices = Join-Path $stage 'Third-party notices.zip'
    Write-Notices $metadata $noticesStage $notices (Join-Path $PSScriptRoot 'licenses/egui-0.31.1')
    $payload = Join-Path $stage 'embedded-payload.zip'
    $payloadFiles = @($cli, $gui, $notices)
    [Environment]::SetEnvironmentVariable('CLERK_SETUP_TOOLS_SHA256', $null, 'Process')
    if ($ToolsArchive) {
        # Only accept an audited tool bundle. Setup independently checks its
        # layout and digest before it extracts executables.
        $localTools = Join-Path $stage 'Local tools.zip'
        [IO.File]::Copy($ToolsArchive, $localTools, $false)
        if ((Get-Item -LiteralPath $localTools).Length -gt 192MB) {
            throw 'Local tools ZIP exceeds the supported size.'
        }
        $env:CLERK_SETUP_TOOLS_SHA256 = Get-Sha256 $localTools
        $payloadFiles += $localTools
    }
    Write-Payload $payload $payloadFiles
    $env:CLERK_SETUP_EMBEDDED_ZIP = [IO.Path]::GetFullPath($payload)
    $env:CLERK_SETUP_CLI_SHA256 = Get-Sha256 $cli
    $env:CLERK_SETUP_GUI_SHA256 = Get-Sha256 $gui
    $env:CLERK_SETUP_NOTICES_SHA256 = Get-Sha256 $notices
    Run cargo @('build','--locked','--release','--target',$target,'--features','windows-setup-embedded',
        '--bin','the-clerk-setup')

    # Test from a separate folder with no companion payload, without installing.
    $testLauncher = Join-Path $verificationStage $launcherName
    [IO.File]::Copy((Join-Path $bin 'the-clerk-setup.exe'), $testLauncher, $false)
    Assert-X64Pe $testLauncher
    if ($null -ne $signing) {
        Protect-ClerkExecutable $signing $testLauncher
    }
    $check = Start-Process -FilePath $testLauncher -WorkingDirectory $verificationStage -ArgumentList '--verify-bundle' -PassThru
    try {
        if (-not $check.WaitForExit(60000)) {
            $check.Kill()
            $check.WaitForExit()
            throw 'Embedded bundle verification timed out.'
        }
        if ($check.ExitCode -ne 0) { throw "Embedded bundle verification failed (exit $($check.ExitCode))." }
    } finally {
        $check.Dispose()
    }
    if ($null -ne $signing) {
        # Attest the exact file that passed bundle verification and is about to ship.
        Assert-ClerkAuthenticode $signing $testLauncher
    }
    $sha = Get-Sha256 $testLauncher
    $stagedChecksum = "$testLauncher.sha256"
    Set-Content -LiteralPath $stagedChecksum -Encoding ascii -Value "$sha  $launcherName"
    # File.Move does not overwrite; staging in the output directory keeps the
    # publishes on the same filesystem even when the target is on another drive.
    [IO.File]::Move($testLauncher, $launcher)
    [IO.File]::Move($stagedChecksum, $checksum)
    if ($null -ne $signing) {
        Write-Host "Verified Authenticode-signed standalone Windows setup: $launcher"
    } else {
        Write-Host "Verified standalone Windows setup (unsigned beta): $launcher"
    }
} finally {
    if ($stage -and (Test-Path -LiteralPath $stage)) {
        Remove-Item -LiteralPath $stage -Recurse -Force
    }
    foreach ($name in $savedEnv.Keys) {
        [Environment]::SetEnvironmentVariable($name, $savedEnv[$name], 'Process')
    }
    Pop-Location
}
