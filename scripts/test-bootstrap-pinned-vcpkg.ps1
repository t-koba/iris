$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') { throw 'offline fallback test requires an x64 Windows runner' }
if ([string]::IsNullOrWhiteSpace($env:RUNNER_TEMP)) { throw 'RUNNER_TEMP is required for the offline fallback test' }
if (Get-Command Invoke-WebRequest -CommandType Function -ErrorAction SilentlyContinue) {
    throw 'refusing to replace a preexisting Invoke-WebRequest function'
}
if (Get-Alias Invoke-WebRequest -ErrorAction SilentlyContinue) {
    throw 'refusing to shadow an Invoke-WebRequest alias in the offline fallback test'
}

$originalInstallationRoot = $env:VCPKG_INSTALLATION_ROOT
$testRoot = Join-Path $env:RUNNER_TEMP ("iris-vcpkg-fallback-test-" + [guid]::NewGuid().ToString('N'))
$helperRoot = Join-Path $testRoot 'helper'
$runnerRoot = Join-Path $testRoot 'runner-with-mismatched-metadata'
$requestStubInstalled = $false

try {
    $null = New-Item -ItemType Directory -Force -Path $helperRoot
    $fixtureSource = Join-Path $testRoot 'vcpkg-fixture.cs'
    $fixtureExe = Join-Path $testRoot 'vcpkg.exe'
    $compiler = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
    if (!(Test-Path -LiteralPath $compiler -PathType Leaf)) {
        throw "offline vcpkg fallback fixture compiler is missing: $compiler"
    }

    $source = @'
using System;
internal static class VcpkgFixture
{
    private static int Main(string[] args)
    {
        if (args.Length != 2 || args[0] != "version" || args[1] != "--disable-metrics")
        {
            Console.Error.WriteLine("unexpected vcpkg fixture arguments");
            return 2;
        }
        Console.WriteLine("vcpkg package management program version 2099-12-31");
        return 0;
    }
}
'@
    [IO.File]::WriteAllText($fixtureSource, $source, [Text.UTF8Encoding]::new($false))
    & $compiler /nologo /target:exe /platform:x64 "/out:$fixtureExe" $fixtureSource
    if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath $fixtureExe -PathType Leaf)) {
        throw 'could not compile the temporary vcpkg fallback fixture'
    }

    # Give a temporary copy of the production bootstrap code a synthetic pin
    # matching this generated executable; never depend on the runner's vcpkg.
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'bootstrap-pinned-vcpkg.ps1') `
        -Destination (Join-Path $helperRoot 'bootstrap-pinned-vcpkg.ps1')
    $tag = '2099-12-31'
    $fixtureUri = "https://github.com/microsoft/vcpkg-tool/releases/download/$tag/vcpkg.exe"
    $fixtureFile = Get-Item -LiteralPath $fixtureExe
    $fixturePin = @{
        release_tag = $tag
        release_asset = $fixtureUri
        windows_x64 = @{
            asset = 'vcpkg.exe'
            bytes = [long]$fixtureFile.Length
            sha256 = (Get-FileHash -LiteralPath $fixtureExe -Algorithm SHA256).Hash.ToLowerInvariant()
        }
    }
    [IO.File]::WriteAllText(
        (Join-Path $helperRoot 'vcpkg-tool-pins.json'),
        (ConvertTo-Json -InputObject $fixturePin -Depth 4),
        [Text.UTF8Encoding]::new($false))
    $bootstrap = Join-Path $helperRoot 'bootstrap-pinned-vcpkg.ps1'

    # The mismatch forces the real helper through its download branch. The stub
    # refuses all URLs except the synthetic, exact fixture asset above.
    $null = New-Item -ItemType Directory -Force -Path (Join-Path $runnerRoot 'scripts')
    [IO.File]::WriteAllText(
        (Join-Path $runnerRoot 'scripts/vcpkg-tool-metadata.txt'),
        "VCPKG_TOOL_RELEASE_TAG=2099-01-01`n",
        [Text.UTF8Encoding]::new($false))
    $global:IrisVcpkgFallbackSource = $fixtureExe
    $global:IrisVcpkgFallbackUri = $fixtureUri
    $global:IrisVcpkgFallbackMode = 'valid'
    $global:IrisVcpkgFallbackRequests = 0
    function global:Invoke-WebRequest {
        param([string]$Uri, [string]$OutFile, [int]$TimeoutSec)
        $global:IrisVcpkgFallbackRequests++
        if ($Uri -cne $global:IrisVcpkgFallbackUri -or $TimeoutSec -ne 120) {
            throw 'unexpected request in offline vcpkg fallback test'
        }
        if ($global:IrisVcpkgFallbackMode -eq 'timeout-once' -and $global:IrisVcpkgFallbackRequests -eq 1) {
            throw [System.Threading.Tasks.TaskCanceledException]::new(
                'The request was canceled due to the configured HttpClient.Timeout of 120 seconds elapsing.')
        }
        if ($global:IrisVcpkgFallbackMode -eq 'valid' -or $global:IrisVcpkgFallbackMode -eq 'timeout-once') {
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
            "VCPKG_TOOL_RELEASE_TAG=$tag`n",
            [Text.UTF8Encoding]::new($false))
        $root
    }

    $env:VCPKG_INSTALLATION_ROOT = $runnerRoot
    $validRoot = New-PinnedCheckout 'valid-download'
    & $bootstrap -Root $validRoot -Retries '0' -RetryDelaySeconds '0'
    if ($global:IrisVcpkgFallbackRequests -ne 1) { throw 'valid fallback did not issue exactly one stubbed request' }
    $validExe = Join-Path $validRoot 'vcpkg.exe'
    if (!(Test-Path -LiteralPath $validExe -PathType Leaf) -or
        (Get-Item -LiteralPath $validExe).Length -ne [long]$fixturePin.windows_x64.bytes -or
        (Get-FileHash -LiteralPath $validExe -Algorithm SHA256).Hash -ine [string]$fixturePin.windows_x64.sha256) {
        throw 'valid fallback did not install the exact fixture bytes'
    }
    if (Test-Path -LiteralPath (Join-Path $validRoot 'vcpkg.exe.download')) {
        throw 'valid fallback left a temporary download behind'
    }

    $global:IrisVcpkgFallbackMode = 'timeout-once'
    $global:IrisVcpkgFallbackRequests = 0
    $retryRoot = New-PinnedCheckout 'retry-download'
    & $bootstrap -Root $retryRoot -Retries '1' -RetryDelaySeconds '0'
    if ($global:IrisVcpkgFallbackRequests -ne 2) { throw 'transient timeout did not retry exactly once' }
    $retryExe = Join-Path $retryRoot 'vcpkg.exe'
    if (!(Test-Path -LiteralPath $retryExe -PathType Leaf) -or
        (Get-Item -LiteralPath $retryExe).Length -ne [long]$fixturePin.windows_x64.bytes -or
        (Get-FileHash -LiteralPath $retryExe -Algorithm SHA256).Hash -ine [string]$fixturePin.windows_x64.sha256) {
        throw 'timeout retry did not install the exact fixture bytes'
    }
    if (Test-Path -LiteralPath (Join-Path $retryRoot 'vcpkg.exe.download')) {
        throw 'timeout retry left a temporary download behind'
    }

    $global:IrisVcpkgFallbackMode = 'corrupt'
    $global:IrisVcpkgFallbackRequests = 0
    $corruptRoot = New-PinnedCheckout 'corrupt-download'
    $failedClosed = $false
    try {
        & $bootstrap -Root $corruptRoot -Retries '1' -RetryDelaySeconds '0'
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

    Write-Host 'Offline pinned vcpkg fallback retried one timeout, verified exact bytes, and rejected corrupt bytes with cleanup'
} finally {
    if ($null -eq $originalInstallationRoot) {
        Remove-Item Env:VCPKG_INSTALLATION_ROOT -ErrorAction SilentlyContinue
    } else {
        $env:VCPKG_INSTALLATION_ROOT = $originalInstallationRoot
    }
    if ($requestStubInstalled) { Remove-Item Function:\global:Invoke-WebRequest -ErrorAction SilentlyContinue }
    Remove-Variable IrisVcpkgFallbackSource, IrisVcpkgFallbackUri, IrisVcpkgFallbackMode, IrisVcpkgFallbackRequests -Scope Global -ErrorAction SilentlyContinue
    for ($attempt = 1; $attempt -le 5 -and (Test-Path -LiteralPath $testRoot); $attempt++) {
        try {
            Remove-Item -LiteralPath $testRoot -Recurse -Force -ErrorAction Stop
        } catch {
            if (!(Test-Path -LiteralPath $testRoot)) { break }
            if ($attempt -eq 5) { throw }
            Start-Sleep -Milliseconds (100 * $attempt)
            continue
        }
        if (Test-Path -LiteralPath $testRoot) {
            if ($attempt -eq 5) {
                throw 'could not remove synthetic vcpkg test root after 5 attempts'
            }
            Start-Sleep -Milliseconds (100 * $attempt)
        }
    }
}
