<#
.SYNOPSIS
    gDrive-Backup - auto-update helper (Windows).

.DESCRIPTION
    Mirror dari scripts/auto-update.sh (Linux/macOS). Kontrak output WAJIB
    identik supaya sisi Rust mem-parsing keduanya dengan parser yang sama:

      status=ok|up_to_date|update_available|updated|error
      latest_version=<semver>
      current_version=<semver>
      update_available=<true|false>
      asset_url=<url>
      sha256=<hex>
      message=<text>

    Exit code: 0 sukses, 10 update tersedia (mode --check), 1 error.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File auto-update.ps1 --check
#>
[CmdletBinding()]
param(
    [switch] $Check,
    [switch] $Apply,
    [string] $CurrentVersion = $env:GDB_CURRENT_VERSION,
    [string] $Repo           = $(if ($env:GDB_UPDATE_REPO) { $env:GDB_UPDATE_REPO } else { 'sufehmi/gdrive-backup' }),
    [string] $ManifestUrl    = $env:GDB_UPDATE_MANIFEST_URL,
    [string] $AssetUrl       = $env:GDB_UPDATE_ASSET_URL,
    [string] $AssetName      = '',
    [string] $ChecksumsUrl   = $env:GDB_UPDATE_CHECKSUMS_URL,
    [string] $Tag            = $env:GDB_UPDATE_TAG,
    [string] $InstallDir     = $env:GDB_INSTALL_DIR,
    [string] $RestartPath    = $env:GDB_RESTART_PATH,
    [int]    $WaitPid        = $(if ($env:GDB_WAIT_PID) { [int]$env:GDB_WAIT_PID } else { 0 }),
    [switch] $DryRun
)

$ErrorActionPreference = 'Stop'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

function Write-Log([string]$m) { Write-Host "[auto-update] $m" }
function Write-Out([string]$m) { Write-Output $m }

function Stop-WithError([string]$m) {
    Write-Out 'status=error'
    Write-Out "latest_version=$script:LatestVersion"
    Write-Out "current_version=$script:CurrentVersion"
    Write-Out 'update_available=false'
    Write-Out 'asset_url='
    Write-Out 'sha256='
    Write-Out "message=$m"
    Write-Log "ERROR: $m"
    exit 1
}

function Get-DefaultAssetName {
    $arch = switch ($env:PROCESSOR_ARCHITECTURE) {
        'ARM64' { 'aarch64' }
        'x86'   { 'x86' }
        default { 'x86_64' }
    }
    "gdrive-backup-windows-$arch.zip"
}

function Get-VersionCmp([string]$a, [string]$b) {
    $pa = @($a -split '\.' | ForEach-Object { [int]($_ -replace '[^0-9].*$', '') })
    $pb = @($b -split '\.' | ForEach-Object { [int]($_ -replace '[^0-9].*$', '') })
    $n = [Math]::Max($pa.Count, $pb.Count)
    for ($i = 0; $i -lt $n; $i++) {
        $x = if ($i -lt $pa.Count) { $pa[$i] } else { 0 }
        $y = if ($i -lt $pb.Count) { $pb[$i] } else { 0 }
        if ($x -gt $y) { return 1 }
        if ($x -lt $y) { return -1 }
    }
    return 0
}

function Get-Text([string]$url) {
    try {
        (Invoke-WebRequest -Uri $url -UseBasicParsing -TimeoutSec 60).Content
    } catch {
        $null
    }
}

$script:LatestVersion = ''
$script:CurrentVersion = $CurrentVersion

# ------------------------------------------------------------------- manifest
if (-not $ManifestUrl) {
    $ManifestUrl = "https://raw.githubusercontent.com/$Repo/master/auto-update.txt"
}
$text = Get-Text $ManifestUrl
if (-not $text) {
    $alt = "https://raw.githubusercontent.com/$Repo/main/auto-update.txt"
    $text = Get-Text $alt
    if (-not $text) { Stop-WithError "manifest versi terbaru tidak dapat diakses ($ManifestUrl / $alt)" }
}

$line = ($text -split "`r?`n" | Where-Object { $_ -notmatch '^\s*(#|$)' } | Select-Object -First 1)
if ($line -and $line -match '(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.]+)?)') {
    $script:LatestVersion = $Matches[1]
}
if (-not $script:LatestVersion) { Stop-WithError 'versi terbaru tidak ditemukan di manifest' }

if (-not $script:CurrentVersion) { $script:CurrentVersion = '0.0.0' }

$cmp = Get-VersionCmp $script:LatestVersion $script:CurrentVersion
if ($cmp -le 0) {
    Write-Out 'status=up_to_date'
    Write-Out "latest_version=$($script:LatestVersion)"
    Write-Out "current_version=$($script:CurrentVersion)"
    Write-Out 'update_available=false'
    Write-Out 'asset_url='
    Write-Out 'sha256='
    Write-Out 'message=aplikasi sudah versi terbaru'
    exit 0
}

if (-not $AssetUrl) {
    if (-not $AssetName) { $AssetName = Get-DefaultAssetName }
    if (-not $Tag) { $Tag = "v$($script:LatestVersion)" }
    $AssetUrl = "https://github.com/$Repo/releases/download/$Tag/$AssetName"
}
if (-not $Tag) { $Tag = "v$($script:LatestVersion)" }
if (-not $ChecksumsUrl) { $ChecksumsUrl = "https://github.com/$Repo/releases/download/$Tag/checksums.txt" }

if ($Check) {
    Write-Out 'status=update_available'
    Write-Out "latest_version=$($script:LatestVersion)"
    Write-Out "current_version=$($script:CurrentVersion)"
    Write-Out 'update_available=true'
    Write-Out "asset_url=$AssetUrl"
    Write-Out 'sha256='
    Write-Out "message=versi $($script:LatestVersion) tersedia"
    exit 10
}

# ------------------------------------------------------------------ unduh
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("gdrive-backup-update-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp -Force | Out-Null

try {
    $archive = Join-Path $tmp 'asset.zip'
    Write-Log "mengunduh $AssetUrl"
    try {
        Invoke-WebRequest -Uri $AssetUrl -OutFile $archive -UseBasicParsing -TimeoutSec 300
    } catch {
        Stop-WithError "gagal mengunduh asset: $AssetUrl"
    }

    $actualSha = (Get-FileHash -Path $archive -Algorithm SHA256).Hash.ToLower()

    $checksumFile = Join-Path $tmp 'checksums.txt'
    if (-not (Get-Text $ChecksumsUrl)) { Stop-WithError "checksums.txt tidak dapat diunduh ($ChecksumsUrl)" }
    $checks = Get-Text $ChecksumsUrl | Out-File -Encoding utf8 $checksumFile
    $baseName = if ($AssetName) { $AssetName } else { Split-Path $AssetUrl -Leaf }
    $expected = (Get-Content $checksumFile | Where-Object { $_ -like "*$baseName*" } | Select-Object -First 1)
    if (-not $expected) { Stop-WithError "checksums.txt tidak memuat entri untuk $baseName" }
    $expectedSha = ($expected -split '\s+')[0].ToLower()
    if ($expectedSha -ne $actualSha) {
        Stop-WithError "checksum tidak cocok (harapan $expectedSha, aktual $actualSha)"
    }
    Write-Log "checksum terverifikasi: $actualSha"

    $extractDir = Join-Path $tmp 'x'
    Expand-Archive -Path $archive -DestinationPath $extractDir -Force
    $newBin = Get-ChildItem -Path $extractDir -Recurse -File -Filter 'gdrive-backup.exe' | Select-Object -First 1
    if (-not $newBin) { Stop-WithError "binary 'gdrive-backup.exe' tidak ditemukan di dalam arsip" }

    # tunggu proses aplikasi keluar sebelum mengganti binary yang sedang jalan
    if ($WaitPid -gt 0) {
        Write-Log "menunggu proses $WaitPid keluar..."
        try {
            $p = Get-Process -Id $WaitPid -ErrorAction SilentlyContinue
            if ($p) { $p.WaitForExit(60000) | Out-Null }
        } catch { }
    }

    if (-not $InstallDir) { $InstallDir = Split-Path -Parent $MyInvocation.MyCommand.Path }
    $destBin = Join-Path $InstallDir 'gdrive-backup.exe'

    if ($DryRun) {
        Write-Out 'status=ok'
        Write-Out "latest_version=$($script:LatestVersion)"
        Write-Out "current_version=$($script:CurrentVersion)"
        Write-Out 'update_available=true'
        Write-Out "asset_url=$AssetUrl"
        Write-Out "sha256=$actualSha"
        Write-Out "message=dry-run: akan memasang ke $destBin"
        exit 0
    }

    if (Test-Path $destBin) { Copy-Item $destBin "$destBin.bak" -Force -ErrorAction SilentlyContinue }
    try {
        if (-not (Test-Path $InstallDir)) {
            New-Item -ItemType Directory -Path $InstallDir -Force -ErrorAction Stop | Out-Null
        }
        Copy-Item $newBin.FullName $destBin -Force -ErrorAction Stop
    } catch {
        Stop-WithError "gagal memasang binary ke $destBin : $($_.Exception.Message)"
    }
    Write-Log "terpasang: $destBin (v$($script:LatestVersion))"

    if ($RestartPath -and (Test-Path $RestartPath)) {
        Write-Log "menjalankan ulang $RestartPath"
        Start-Process -FilePath $RestartPath -ErrorAction SilentlyContinue
    }

    Write-Out 'status=updated'
    Write-Out "latest_version=$($script:LatestVersion)"
    Write-Out "current_version=$($script:CurrentVersion)"
    Write-Out 'update_available=false'
    Write-Out "asset_url=$AssetUrl"
    Write-Out "sha256=$actualSha"
    Write-Out "message=update selesai ke versi $($script:LatestVersion)"
    exit 0
} finally {
    Remove-Item -Path $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
