param(
    [Parameter(Mandatory)][string]$Root,
    [string]$Retries = '0',
    [string]$RetryDelaySeconds = '0'
)

$ErrorActionPreference = 'Stop'
# Inspect native exit codes ourselves so the runner probe can fall back and
# bootstrap failures can be classified by their diagnostic output.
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
$pinnedMetadataHash = (Get-FileHash -LiteralPath $pinnedMetadata -Algorithm SHA256).Hash
$exe = Join-Path $Root 'vcpkg.exe'

function Get-PinnedToolVersion([string]$Executable) {
    if (!(Test-Path -LiteralPath $Executable -PathType Leaf)) { throw "vcpkg.exe missing: $Executable" }
    $output = & $Executable version --disable-metrics
    if ($LASTEXITCODE -ne 0) { throw "vcpkg version failed (exit $LASTEXITCODE): $Executable" }
    # vcpkg prints a named version line, optionally with a Git revision suffix.
    $banner = 'vcpkg package management program version '
    $versions = @($output | Where-Object { $_ -like "$banner*" })
    if ($versions.Count -ne 1 -or $versions[0] -notmatch "\A$banner$([regex]::Escape($tag))(?:-[A-Za-z0-9]+)?[ \t]*\z") {
        throw "expected vcpkg release $tag, got '$($versions -join '; ')': $Executable"
    }
    $versions[0]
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
    Get-PinnedToolVersion $candidate | Out-Null
    $runnerExe = $candidate
} catch {
    Write-Host "Skipping runner vcpkg: $($_.Exception.Message); using the pinned bootstrap instead"
}

if ($runnerExe) {
    Copy-Item -LiteralPath $runnerExe -Destination $exe -Force
    Write-Host 'Copied matching runner vcpkg.exe into the pinned checkout'
} else {
    $bootstrap = Join-Path $Root 'bootstrap-vcpkg.bat'
    if (!(Test-Path -LiteralPath $bootstrap -PathType Leaf)) { throw "bootstrap-vcpkg.bat missing: $bootstrap" }
    for ($attempt = 0; ; $attempt++) {
        $bootstrapOutput = & $bootstrap 2>&1
        $bootstrapExit = $LASTEXITCODE
        $bootstrapOutput | ForEach-Object { Write-Host $_ }
        if ($bootstrapExit -eq 0) { break }
        $diagnostic = ($bootstrapOutput | ForEach-Object { "$_" }) -join ' '
        $downloadTimeout = $diagnostic -match '(?i)Downloading .*vcpkg(?:-arm64)?\.exe' -and
                           $diagnostic -match '(?i)WinHttpReceiveResponse' -and
                           $diagnostic -match '(?i)(?:timed out|0x00002EE2)'
        if (!$downloadTimeout -or $attempt -ge $retryCount) {
            throw "pinned vcpkg bootstrap failed: $bootstrapExit"
        }
        Write-Host "Retrying pinned vcpkg bootstrap after the observed WinHTTP download timeout ($($attempt + 1)/$retryCount retries used)"
        Start-Sleep -Seconds $retryDelay
    }
}

Write-Host (Get-PinnedToolVersion $exe)
