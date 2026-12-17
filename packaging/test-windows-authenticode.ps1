# Cross-platform policy tests. No certificate store, network, or signed fixture
# is needed; full release signing still requires a Windows publisher account.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$helper = Join-Path $PSScriptRoot 'windows-authenticode.ps1'
$builder = Join-Path $PSScriptRoot 'build-windows.ps1'
foreach ($source in @($helper, $builder)) {
    $tokens = $null
    $errors = $null
    $null = [Management.Automation.Language.Parser]::ParseFile($source, [ref]$tokens, [ref]$errors)
    if ($errors.Count) { throw "PowerShell parse errors in ${source}: $($errors -join '; ')" }
}
. $helper

function Assert-ClerkTestThrows([scriptblock]$Run, [string]$Message) {
    try {
        & $Run | Out-Null
    } catch {
        if ($_.Exception.Message -notmatch $Message) { throw }
        return
    }
    throw "Expected refusal matching: $Message"
}

if ($null -ne (New-ClerkSigningConfig)) { throw 'No signing settings must permit an unsigned beta.' }
Assert-ClerkTestThrows { New-ClerkSigningConfig -Required } 'exact 40-hex'
Assert-ClerkTestThrows { New-ClerkSigningConfig -PublisherThumbprint '' -TimestampUrl '' } 'exact 40-hex'
Assert-ClerkTestThrows { New-ClerkSigningConfig -SignToolPath '' } 'exact 40-hex'
Assert-ClerkTestThrows { New-ClerkSigningConfig -SignToolPath 'signtool.exe' } 'exact 40-hex'
Assert-ClerkTestThrows { New-ClerkSigningConfig -PublisherThumbprint 'bad-pin' } 'exact 40-hex'
$pin = 'A' * 40
foreach ($url in @('', 'http://example.invalid/', 'https://user@example.invalid/', 'https://example.invalid/?secret=1',
                  'https://example.invalid/#fragment')) {
    Assert-ClerkTestThrows { New-ClerkSigningConfig -PublisherThumbprint $pin -TimestampUrl $url } 'HTTPS RFC 3161'
}
if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
    Assert-ClerkTestThrows {
        New-ClerkSigningConfig -Required -PublisherThumbprint $pin -TimestampUrl 'https://example.invalid/'
    } 'requires Windows'
    Assert-ClerkTestThrows { & $builder -RequireSignedRelease } 'Run this script on Windows'
}

$signature = [PSCustomObject]@{
    Status = 'Valid'
    SignatureType = 'Authenticode'
    SignerCertificate = [PSCustomObject]@{ Thumbprint = $pin }
    TimeStamperCertificate = [object]::new()
}
Assert-ClerkPublisher $signature $pin
Assert-ClerkTestThrows { Assert-ClerkPublisher $signature ('B' * 40) } 'pinned publisher'
$signature.TimeStamperCertificate = $null
Assert-ClerkTestThrows { Assert-ClerkPublisher $signature $pin } 'missing a timestamp'
$signature.TimeStamperCertificate = [object]::new()
$signature.Status = 'NotTrusted'
Assert-ClerkTestThrows { Assert-ClerkPublisher $signature $pin } 'trusted by Windows'
$signature.Status = 'Valid'
$signature.SignatureType = 'Catalog'
Assert-ClerkTestThrows { Assert-ClerkPublisher $signature $pin } 'embedded Authenticode'
$signature.SignatureType = 'Authenticode'

# Exercise the actual native exit checker, including SignTool's warning code.
$shell = (Get-Process -Id $PID).Path
Invoke-ClerkSignTool $shell @('-NoLogo', '-NoProfile', '-NonInteractive', '-Command', 'exit 0')
Assert-ClerkTestThrows {
    Invoke-ClerkSignTool $shell @('-NoLogo', '-NoProfile', '-NonInteractive', '-Command', 'exit 2')
} 'exit 2'

# Record invocations without opening an OS certificate store or timestamp URL.
$script:ClerkTestCalls = [Collections.Generic.List[object]]::new()
function Invoke-ClerkSignTool([string]$Program, [string[]]$Arguments) {
    $script:ClerkTestCalls.Add($Arguments)
}
function Get-AuthenticodeSignature([string]$LiteralPath) {
    $signature
}
$testRoot = Join-Path ([IO.Path]::GetTempPath()) ('clerk-sign-test-' + [guid]::NewGuid())
try {
    [IO.Directory]::CreateDirectory($testRoot) | Out-Null
    $fixture = Join-Path $testRoot 'The Clerk Setup.exe'
    [IO.File]::WriteAllText($fixture, 'not an executable; mocked only')
    $config = [PSCustomObject]@{ SignTool = 'unused'; PublisherThumbprint = $pin; TimestampUrl = 'https://example.invalid/' }
    Protect-ClerkExecutable $config $fixture
    if ($script:ClerkTestCalls.Count -ne 2) { throw 'Expected exactly one signing invocation and one verification.' }
    $signArgs = "sign|/s|My|/sha1|$pin|/fd|SHA256|/tr|$($config.TimestampUrl)|/td|SHA256|$fixture"
    if (($script:ClerkTestCalls[0] -join '|') -cne $signArgs -or
        ($script:ClerkTestCalls[1] -join '|') -cne "verify|/pa|/all|/tw|$fixture") {
        throw 'Unexpected Authenticode digest, timestamp, verification options, or path argument.'
    }
    $signature.TimeStamperCertificate = $null
    Assert-ClerkTestThrows { Protect-ClerkExecutable $config $fixture } 'missing a timestamp'
} finally {
    if (Test-Path -LiteralPath $testRoot) { Remove-Item -LiteralPath $testRoot -Recurse -Force }
}
Write-Host 'Clerk Authenticode release policy tests passed (no live signing).'
