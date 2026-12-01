$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

$pin = Get-Content -LiteralPath (Join-Path $PSScriptRoot 'vcpkg-tool-pins.json') -Raw | ConvertFrom-Json
$bootstrap = Join-Path $PSScriptRoot 'bootstrap-pinned-vcpkg.ps1'
$sourceRoot = $env:VCPKG_INSTALLATION_ROOT
if ([string]::IsNullOrWhiteSpace($sourceRoot)) { throw 'VCPKG_INSTALLATION_ROOT is required for the offline fallback test' }
$sourceExe = Join-Path $sourceRoot 'vcpkg.exe'
if (!(Test-Path -LiteralPath $sourceExe -PathType Leaf)) { throw "pinned fallback test source is missing: $sourceExe" }
if ((Get-Item -LiteralPath $sourceExe).Length -ne [long]$pin.windows_x64.bytes -or
    (Get-FileHash -LiteralPath $sourceExe -Algorithm SHA256).Hash -ine [string]$pin.windows_x64.sha256) {
    throw 'runner vcpkg.exe does not match the pinned fallback test source'
}
if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') { throw 'offline fallback test requires the pinned x64 vcpkg asset' }
if ([string]::IsNullOrWhiteSpace($env:RUNNER_TEMP)) { throw 'RUNNER_TEMP is required for the offline fallback test' }

$versionLines = @(& $sourceExe version --disable-metrics)
if ($LASTEXITCODE -ne 0) { throw 'pinned fallback test source version command failed' }
$banner = 'vcpkg package management program version '
$versions = @($versionLines | Where-Object { $_ -like "$banner*" })
$expectedVersion = "\A$([regex]::Escape($banner))$([regex]::Escape([string]$pin.release_tag))(?:-[0-9a-f]{40})?[ \t]*\z"
if ($versions.Count -ne 1 -or $versions[0] -cnotmatch $expectedVersion) {
    throw 'runner vcpkg.exe version does not match the pinned fallback test source'
}

if (Get-Command Invoke-WebRequest -CommandType Function -ErrorAction SilentlyContinue) {
    throw 'refusing to replace a preexisting Invoke-WebRequest function'
}
if (Get-Alias Invoke-WebRequest -ErrorAction SilentlyContinue) {
    throw 'refusing to shadow an Invoke-WebRequest alias in the offline fallback test'
}
$originalInstallationRoot = $env:VCPKG_INSTALLATION_ROOT
$testRoot = Join-Path $env:RUNNER_TEMP ("iris-vcpkg-fallback-test-" + [guid]::NewGuid().ToString('N'))
$runnerRoot = Join-Path $testRoot 'runner-with-mismatched-metadata'
$requestStubInstalled = $false

try {
    $null = New-Item -ItemType Directory -Force -Path (Join-Path $runnerRoot 'scripts')
    [IO.File]::WriteAllText(
        (Join-Path $runnerRoot 'scripts/vcpkg-tool-metadata.txt'),
        "VCPKG_TOOL_RELEASE_TAG=2099-01-01`n",
        [Text.UTF8Encoding]::new($false))

    # The helper sees a deliberately mismatched runner and a no-network download stub.
    $global:IrisVcpkgFallbackSource = $sourceExe
    $global:IrisVcpkgFallbackUri = [string]$pin.release_asset
    $global:IrisVcpkgFallbackMode = 'valid'
    $global:IrisVcpkgFallbackRequests = 0
    function global:Invoke-WebRequest {
        param([string]$Uri, [string]$OutFile, [int]$TimeoutSec)
        $global:IrisVcpkgFallbackRequests++
        if ($Uri -cne $global:IrisVcpkgFallbackUri -or $TimeoutSec -ne 120) {
            throw 'unexpected request in offline vcpkg fallback test'
        }
        if ($global:IrisVcpkgFallbackMode -eq 'valid') {
            Copy-Item -LiteralPath $global:IrisVcpkgFallbackSource -Destination $OutFile -Force
        } else {
            [IO.File]::WriteAllText($OutFile, 'not the pinned vcpkg executable')
        }
    }
    $requestStubInstalled = $true
    if ((Get-Command Invoke-WebRequest).CommandType -ne 'Function') {
        throw 'offline vcpkg fallback request stub is not active'
    }

    function New-PinnedCheckout([string]$Name) {
        $root = Join-Path $testRoot $Name
        $scripts = Join-Path $root 'scripts'
        $null = New-Item -ItemType Directory -Force -Path $scripts
        [IO.File]::WriteAllText(
            (Join-Path $scripts 'vcpkg-tool-metadata.txt'),
            "VCPKG_TOOL_RELEASE_TAG=$($pin.release_tag)`n",
            [Text.UTF8Encoding]::new($false))
        $root
    }

    $env:VCPKG_INSTALLATION_ROOT = $runnerRoot
    $validRoot = New-PinnedCheckout 'valid-download'
    & $bootstrap -Root $validRoot -Retries '0' -RetryDelaySeconds '0'
    if ($global:IrisVcpkgFallbackRequests -ne 1) { throw 'valid fallback did not issue exactly one stubbed request' }
    $validExe = Join-Path $validRoot 'vcpkg.exe'
    if (!(Test-Path -LiteralPath $validExe -PathType Leaf) -or
        (Get-Item -LiteralPath $validExe).Length -ne [long]$pin.windows_x64.bytes -or
        (Get-FileHash -LiteralPath $validExe -Algorithm SHA256).Hash -ine [string]$pin.windows_x64.sha256) {
        throw 'valid fallback did not install the pinned executable bytes'
    }
    if (Test-Path -LiteralPath (Join-Path $validRoot 'vcpkg.exe.download')) {
        throw 'valid fallback left a temporary download behind'
    }

    $global:IrisVcpkgFallbackMode = 'corrupt'
    $global:IrisVcpkgFallbackRequests = 0
    $corruptRoot = New-PinnedCheckout 'corrupt-download'
    $failedClosed = $false
    try {
        & $bootstrap -Root $corruptRoot -Retries '0' -RetryDelaySeconds '0'
    } catch {
        if ($_.Exception.Message -notmatch 'pinned vcpkg download failed') { throw }
        $failedClosed = $true
    }
    if (!$failedClosed -or $global:IrisVcpkgFallbackRequests -ne 1) {
        throw 'corrupt fallback payload was not rejected'
    }
    if (Test-Path -LiteralPath (Join-Path $corruptRoot 'vcpkg.exe')) {
        throw 'corrupt fallback payload reached the executable path'
    }
    if (Test-Path -LiteralPath (Join-Path $corruptRoot 'vcpkg.exe.download')) {
        throw 'corrupt fallback payload was not removed'
    }

    Write-Host 'Offline pinned vcpkg fallback accepted exact bytes and rejected corrupt bytes with cleanup'
} finally {
    if ($null -eq $originalInstallationRoot) {
        Remove-Item Env:VCPKG_INSTALLATION_ROOT -ErrorAction SilentlyContinue
    } else {
        $env:VCPKG_INSTALLATION_ROOT = $originalInstallationRoot
    }
    if ($requestStubInstalled) { Remove-Item Function:\global:Invoke-WebRequest -ErrorAction SilentlyContinue }
    Remove-Variable IrisVcpkgFallbackSource, IrisVcpkgFallbackUri, IrisVcpkgFallbackMode, IrisVcpkgFallbackRequests -Scope Global -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $testRoot) { Remove-Item -LiteralPath $testRoot -Recurse -Force }
}
