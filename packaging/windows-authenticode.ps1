# Release-side helpers only. A signed build requires an existing code-signing
# certificate and provider already configured for the Windows release account.
# No key import, certificate selection by subject, or unsigned fallback.

function Get-ClerkSignTool([string]$SignToolPath) {
    if ([string]::IsNullOrEmpty($SignToolPath)) {
        $command = Get-Command 'signtool.exe' -CommandType Application -ErrorAction SilentlyContinue |
            Select-Object -First 1
        if (-not $command) {
            throw 'Windows SDK SignTool was not found. Run from a developer shell or pass -SignToolPath.'
        }
        $SignToolPath = $command.Source
    }
    $tool = Get-Item -LiteralPath $SignToolPath -ErrorAction Stop
    if ($tool -isnot [IO.FileInfo] -or $tool.Name -ine 'signtool.exe') {
        throw '-SignToolPath must refer to the Windows SDK signtool.exe.'
    }
    $signature = Get-AuthenticodeSignature -LiteralPath $tool.FullName
    if ($signature.Status -ne 'Valid' -or -not $signature.SignerCertificate) {
        throw 'The selected signtool.exe does not have a valid Microsoft signature. Use the Windows SDK copy.'
    }
    $publisher = $signature.SignerCertificate.GetNameInfo(
        [Security.Cryptography.X509Certificates.X509NameType]::SimpleName, $false
    )
    if ($publisher -notin @('Microsoft Corporation', 'Microsoft Windows', 'Microsoft Windows Publisher')) {
        throw 'The selected signtool.exe is not published by Microsoft. Use the Windows SDK copy.'
    }
    return $tool.FullName
}

function New-ClerkSigningConfig {
    [CmdletBinding()]
    param(
        [switch]$Required,
        [string]$PublisherThumbprint = '',
        [string]$TimestampUrl = '',
        [string]$SignToolPath = ''
    )
    if (-not $Required -and -not $PSBoundParameters.ContainsKey('PublisherThumbprint') -and
        -not $PSBoundParameters.ContainsKey('TimestampUrl') -and -not $PSBoundParameters.ContainsKey('SignToolPath')) {
        return $null
    }
    if ($PublisherThumbprint -notmatch '\A[0-9a-fA-F]{40}\z') {
        throw 'A signed release requires -PublisherThumbprint with the exact 40-hex certificate thumbprint.'
    }
    $timestamp = $null
    if (-not [Uri]::TryCreate($TimestampUrl, [UriKind]::Absolute, [ref]$timestamp) -or
        $timestamp.Scheme -ne [Uri]::UriSchemeHttps -or [string]::IsNullOrEmpty($timestamp.Host) -or
        $timestamp.UserInfo -or $timestamp.Query -or $timestamp.Fragment) {
        throw 'A signed release requires -TimestampUrl with an HTTPS RFC 3161 endpoint and no credentials, query, or fragment.'
    }
    if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
        throw 'Authenticode release signing requires Windows and the Windows SDK.'
    }
    $thumbprint = $PublisherThumbprint.ToUpperInvariant()
    $certificate = Get-Item -LiteralPath "Cert:\CurrentUser\My\$thumbprint" -ErrorAction SilentlyContinue
    if (-not $certificate -or -not $certificate.HasPrivateKey) {
        throw 'The pinned certificate and its configured signing provider must already be available in Cert:\CurrentUser\My.'
    }
    return [PSCustomObject]@{
        SignTool = Get-ClerkSignTool $SignToolPath
        PublisherThumbprint = $thumbprint
        TimestampUrl = $timestamp.AbsoluteUri
    }
}

function Invoke-ClerkSignTool([string]$Program, [string[]]$Arguments) {
    & $Program @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "SignTool $($Arguments[0]) did not succeed (exit $LASTEXITCODE). Refusing to publish."
    }
}

function Assert-ClerkPublisher($Signature, [string]$PublisherThumbprint) {
    if ($Signature.Status -ne 'Valid' -or $Signature.SignatureType -ne 'Authenticode') {
        throw 'An embedded Authenticode signature trusted by Windows is required. Refusing to publish.'
    }
    if (-not $Signature.SignerCertificate -or
        $Signature.SignerCertificate.Thumbprint -ine $PublisherThumbprint) {
        throw 'The embedded Authenticode signature does not match the pinned publisher. Refusing to publish.'
    }
    if (-not $Signature.TimeStamperCertificate) {
        throw 'The embedded Authenticode signature is missing a timestamp. Refusing to publish.'
    }
}

function Assert-ClerkAuthenticode($Config, [string]$Path) {
    # /pa uses Authenticode trust policy; /all checks every embedded signature;
    # /tw warns for absent timestamps. Exit code 2 (warnings) also fails above.
    Invoke-ClerkSignTool $Config.SignTool @('verify', '/pa', '/all', '/tw', $Path)
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    Assert-ClerkPublisher $signature $Config.PublisherThumbprint
}

function Protect-ClerkExecutable($Config, [string]$Path) {
    $artifact = Get-Item -LiteralPath $Path -ErrorAction Stop
    if ($artifact -isnot [IO.FileInfo] -or $artifact.Extension -ine '.exe') {
        throw 'Authenticode release signing expects a staged Windows executable.'
    }
    # The SHA-1 thumbprint selects a certificate; the file and timestamp digests
    # are both SHA-256. Omit /a (automatic certificate selection) and /as
    # (add a second signature). Do not accept user-supplied native switches.
    Invoke-ClerkSignTool $Config.SignTool @(
        'sign', '/s', 'My', '/sha1', $Config.PublisherThumbprint,
        '/fd', 'SHA256', '/tr', $Config.TimestampUrl, '/td', 'SHA256', $artifact.FullName
    )
    Assert-ClerkAuthenticode $Config $artifact.FullName
}
