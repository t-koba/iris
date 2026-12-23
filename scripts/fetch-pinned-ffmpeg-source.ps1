param(
    [Parameter(Mandatory)][string]$Destination,
    [string]$Retries = '3',
    [string]$RetryDelaySeconds = '10'
)

$ErrorActionPreference = 'Stop'
# Native exit codes are inspected explicitly so a failed download or gpg run
# is reported with its own diagnostic instead of a generic pipeline error.
$PSNativeCommandUseErrorActionPreference = $false

if ($Retries -notmatch '^[1-9][0-9]*$') { throw 'FFmpeg source fetch retries must be a positive integer' }
if ($RetryDelaySeconds -notmatch '^[0-9]+$') { throw 'FFmpeg source fetch retry delay must be a non-negative integer' }
$retryCount = [int]$Retries
$retryDelay = [int]$RetryDelaySeconds

if ([string]::IsNullOrWhiteSpace($env:RUNNER_TEMP)) { throw 'RUNNER_TEMP is not set' }

$pin = & python3 (Join-Path $PSScriptRoot 'windows-ffmpeg-source.py') plan | ConvertFrom-Json
if ($LASTEXITCODE -ne 0 -or $null -eq $pin) { throw 'FFmpeg source pin could not be read' }
# The version gate is the approval point: a pin change must be deliberate.
if ($pin.version -ne '8.1.4') { throw "unapproved FFmpeg version: $($pin.version)" }

New-Item -ItemType Directory -Force -Path $Destination | Out-Null
# GnuPG reads a drive-qualified path as a key resource URL on Windows, so
# every path it sees is workspace-relative.
$gpgDir = "build/validation/gpg"
New-Item -ItemType Directory -Force -Path $gpgDir | Out-Null
$archiveName = "ffmpeg-$($pin.version).tar.xz"
$archive = Join-Path $env:RUNNER_TEMP $archiveName
$asc = "$archive.asc"
$gpgArchive = "$gpgDir/$archiveName"
$gpgAsc = "$gpgDir/$archiveName.asc"
$key = "$gpgDir/ffmpeg-key.asc"
$gpgHome = "$gpgDir/home"
New-Item -ItemType Directory -Force -Path $gpgHome | Out-Null

function Get-PinnedFile([string]$Uri, [string]$OutFile) {
    for ($attempt = 1; ; $attempt++) {
        try {
            Invoke-WebRequest -Uri $Uri -OutFile $OutFile -UseBasicParsing
            return
        } catch {
            if ($attempt -ge $retryCount) { throw }
            Write-Host "download failed (attempt $attempt of $retryCount), retrying: $Uri"
            Start-Sleep -Seconds ($retryDelay * $attempt)
        }
    }
}

Get-PinnedFile $pin.url $archive
Get-PinnedFile $pin.signature_url $asc
Get-PinnedFile $pin.key_url $key
Copy-Item -LiteralPath $archive -Destination $gpgArchive -Force
Copy-Item -LiteralPath $asc -Destination $gpgAsc -Force

# gpg produces a machine-readable status file consumed by the shared verifier.
$status = "$gpgDir/status.txt"
& gpg --homedir $gpgHome --batch --import $key
if ($LASTEXITCODE -ne 0) { throw 'FFmpeg signing key import failed' }
& gpg --homedir $gpgHome --batch --status-file $status --verify $gpgAsc $gpgArchive
if ($LASTEXITCODE -ne 0) { throw 'FFmpeg signature verification failed' }
& python3 (Join-Path $PSScriptRoot 'windows-ffmpeg-source.py') stage $archive $status $Destination
if ($LASTEXITCODE -ne 0) { throw 'FFmpeg source staging failed' }
