param(
    [Parameter(Mandatory)][string]$Root,
    [string]$Retries = '0',
    [string]$RetryDelaySeconds = '0'
)

$ErrorActionPreference = 'Stop'
# Inspect native exit codes ourselves so the runner probe can fall back and
# download failures can be classified by their diagnostic output.
$PSNativeCommandUseErrorActionPreference = $false

if ($Retries -notmatch '^[0-9]+$') { throw 'vcpkg bootstrap retries must be a non-negative integer' }
if ($RetryDelaySeconds -notmatch '^[0-9]+$') { throw 'vcpkg bootstrap retry delay must be a non-negative integer' }
$retryCount = [int]$Retries
$retryDelay = [int]$RetryDelaySeconds

$Root = (Resolve-Path -LiteralPath $Root).Path
$metadataPath = 'scripts/vcpkg-tool-metadata.txt'
$pinnedMetadata = Join-Path $Root $metadataPath
$releaseLines = @(Get-Content -LiteralPath $pinnedMetadata | Where-Object { $_ -cmatch '^VCPKG_TOOL_RELEASE_TAG=' })
if ($releaseLines.Count -ne 1 -or $releaseLines[0] -cnotmatch '\AVCPKG_TOOL_RELEASE_TAG=([0-9]{4}-[0-9]{2}-[0-9]{2})\z') {
    throw "expected one YYYY-MM-DD VCPKG_TOOL_RELEASE_TAG in $pinnedMetadata"
}
$tag = $Matches[1]
$null = [datetime]::ParseExact($tag, 'yyyy-MM-dd', [Globalization.CultureInfo]::InvariantCulture)
# The signed artifact attestation pins the executable bytes, not just its release tag.
$pinnedMetadataHash = (Get-FileHash -LiteralPath $pinnedMetadata -Algorithm SHA256).Hash
$toolPinPath = Join-Path $PSScriptRoot 'vcpkg-tool-pins.json'
$toolPin = Get-Content -LiteralPath $toolPinPath -Raw | ConvertFrom-Json
if ($toolPin.release_tag -cne $tag -or $toolPin.windows_x64.asset -cne 'vcpkg.exe') {
    throw "vcpkg executable pin does not match release $tag"
}
$releaseAsset = [uri]$toolPin.release_asset
if ($releaseAsset.Scheme -cne 'https' -or $releaseAsset.Host -cne 'github.com' -or
    $releaseAsset.AbsolutePath -cne "/microsoft/vcpkg-tool/releases/download/$tag/vcpkg.exe") {
    throw "invalid pinned vcpkg release asset URL: $releaseAsset"
}
$expectedExeHash = [string]$toolPin.windows_x64.sha256
$expectedExeBytes = [long]$toolPin.windows_x64.bytes
if ($expectedExeHash -cnotmatch '\A[0-9a-f]{64}\z' -or $expectedExeBytes -le 0) {
    throw "invalid Windows x64 vcpkg executable pin in $toolPinPath"
}
$exe = Join-Path $Root 'vcpkg.exe'

function Assert-PinnedToolBytes([string]$Executable) {
    if (!(Test-Path -LiteralPath $Executable -PathType Leaf)) { throw "vcpkg.exe missing: $Executable" }
    $file = Get-Item -LiteralPath $Executable
    if ($file.Length -ne $expectedExeBytes) {
        throw "vcpkg.exe size mismatch ($($file.Length) != $expectedExeBytes): $Executable"
    }
    $hash = (Get-FileHash -LiteralPath $Executable -Algorithm SHA256).Hash
    if ($hash -ine $expectedExeHash) {
        throw "vcpkg.exe SHA-256 mismatch: $Executable"
    }
}

function Get-PinnedToolVersion([string]$Executable) {
    if (!(Test-Path -LiteralPath $Executable -PathType Leaf)) { throw "vcpkg.exe missing: $Executable" }
    $output = & $Executable version --disable-metrics
    if ($LASTEXITCODE -ne 0) { throw "vcpkg version failed (exit $LASTEXITCODE): $Executable" }
    # vcpkg prints a named version line, optionally with a Git revision suffix.
    $banner = 'vcpkg package management program version '
    $versions = @($output | Where-Object { $_ -like "$banner*" })
    if ($versions.Count -ne 1 -or $versions[0] -cnotmatch "\A$banner$([regex]::Escape($tag))(?:-[0-9a-f]{10})?[ \t]*\z") {
        throw "expected vcpkg release $tag, got '$($versions -join '; ')': $Executable"
    }
    $versions[0]
}

function Test-DownloadTimeout([System.Exception]$Exception) {
    while ($Exception) {
        if ($Exception -is [System.Net.WebException] -and
            $Exception.Status -eq [System.Net.WebExceptionStatus]::Timeout) { return $true }
        if ($Exception -is [System.Threading.Tasks.TaskCanceledException] -and
            $Exception.Message -match '(?i)(?:timeout|timed out)') { return $true }
        if ($Exception.Message -match '(?i)WinHttpReceiveResponse' -and
            $Exception.Message -match '(?i)(?:timed out|0x00002EE2)') { return $true }
        $Exception = $Exception.InnerException
    }
    return $false
}

$runnerExe = $null
try {
    if ([string]::IsNullOrWhiteSpace($env:VCPKG_INSTALLATION_ROOT)) { throw 'VCPKG_INSTALLATION_ROOT is not set' }
    $runnerRoot = (Resolve-Path -LiteralPath $env:VCPKG_INSTALLATION_ROOT).Path
    if ($runnerRoot -eq $Root) { throw 'runner and pinned vcpkg roots must be separate' }
    $runnerMetadata = Join-Path $runnerRoot $metadataPath
    if ((Get-FileHash -LiteralPath $runnerMetadata -Algorithm SHA256).Hash -ne $pinnedMetadataHash) {
        throw 'runner vcpkg tool metadata SHA-256 does not match the pinned checkout'
    }
    $candidate = Join-Path $runnerRoot 'vcpkg.exe'
    Assert-PinnedToolBytes $candidate
    Get-PinnedToolVersion $candidate | Out-Null
    $runnerExe = $candidate
} catch {
    Write-Host "Skipping runner vcpkg: $($_.Exception.Message); using the pinned release download instead"
}

if ($runnerExe) {
    Copy-Item -LiteralPath $runnerExe -Destination $exe -Force
    Write-Host 'Copied byte-verified runner vcpkg.exe into the pinned checkout'
} else {
    if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') {
        throw "pinned Windows vcpkg asset is x64; unsupported processor architecture '$env:PROCESSOR_ARCHITECTURE'"
    }
    $downloadPath = Join-Path $Root 'vcpkg.exe.download'
    try {
        for ($attempt = 0; ; $attempt++) {
            if (Test-Path -LiteralPath $downloadPath) { Remove-Item -LiteralPath $downloadPath -Force }
            try {
                Invoke-WebRequest -Uri $releaseAsset.AbsoluteUri -OutFile $downloadPath -TimeoutSec 120
                Assert-PinnedToolBytes $downloadPath
                Move-Item -LiteralPath $downloadPath -Destination $exe -Force
                break
            } catch {
                $downloadTimeout = Test-DownloadTimeout $_.Exception
                if (!$downloadTimeout -or $attempt -ge $retryCount) {
                    throw "pinned vcpkg download failed: $($_.Exception.Message)"
                }
                Write-Host "Retrying pinned vcpkg download after the observed timeout ($($attempt + 1)/$retryCount retries used)"
                Start-Sleep -Seconds $retryDelay
            }
        }
    } finally {
        if (Test-Path -LiteralPath $downloadPath) { Remove-Item -LiteralPath $downloadPath -Force }
    }
}

Assert-PinnedToolBytes $exe
Write-Host (Get-PinnedToolVersion $exe)
