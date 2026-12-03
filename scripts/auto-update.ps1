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

    Kontrak ARGUMENT juga identik dengan versi shell: `--nama nilai`, bukan
    `-Nama`. Aplikasi Rust mengirim daftar argumen yang sama untuk Linux,
    macOS dan Windows, jadi kedua helper harus menerima itu.

    URUTAN PENTING: pada mode --apply, aplikasi (proses --wait-pid) harus
    KELUAR dulu sebelum helper mengunduh apa pun. File .exe yang sedang
    berjalan dikunci oleh Windows, jadi binary hanya bisa diganti setelah
    prosesnya selesai. Karena aplikasi sudah keluar, semua jalur keluar
    (sukses maupun gagal) harus menjalankan ulang aplikasi.

    Exit code: 0 sukses, 10 update tersedia (mode --check), 1 error.
#>
[CmdletBinding()]
param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]] $ScriptArgs
)

$ErrorActionPreference = 'Stop'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

# ---------------------------------------------------------------- arg parsing
# The argument contract is identical to the shell helper: --name value.
# One mode flag decides check vs apply, exactly like CHECK_ONLY in the shell
# helper. Two separate flags would let `--apply` still run the check path.
$CheckOnly = $true
$DryRun = $false
$CurrentVersion = $env:GDB_CURRENT_VERSION
$Repo = $(if ($env:GDB_UPDATE_REPO) { $env:GDB_UPDATE_REPO } else { 'sufehmi/gdrive-backup' })
$ManifestUrl = $env:GDB_UPDATE_MANIFEST_URL
$AssetUrl = $env:GDB_UPDATE_ASSET_URL
$AssetName = ''
$ChecksumsUrl = $env:GDB_UPDATE_CHECKSUMS_URL
$Tag = $env:GDB_UPDATE_TAG
$InstallDir = $env:GDB_INSTALL_DIR
$RestartPath = $env:GDB_RESTART_PATH
$WaitPid = $(if ($env:GDB_WAIT_PID) { [int]$env:GDB_WAIT_PID } else { 0 })
$StatusFile = $(if ($env:GDB_STATUS_FILE) {
    $env:GDB_STATUS_FILE
} else {
    Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'gdrive-backup\update-last.txt'
})

$script:LatestVersion = ''
$script:CurrentVersion = $CurrentVersion
$script:UpdateAvailable = 'false'
$script:Message = ''
$script:ApplyMode = $false

function Write-Log([string]$m) { Write-Host "[auto-update] $m" }
function Write-Out([string]$m) { Write-Output $m }

# ---------------------------------------------------------------- status file
function Write-Status([string]$status) {
    try {
        $dir = Split-Path -Parent $script:StatusFile
        if (-not (Test-Path $dir)) {
            New-Item -ItemType Directory -Path $dir -Force | Out-Null
        }
        @(
            "status=$status"
            "latest_version=$script:LatestVersion"
            "current_version=$script:CurrentVersion"
            "update_available=$script:UpdateAvailable"
            "message=$script:Message"
        ) | Out-File -FilePath $script:StatusFile -Encoding utf8
    } catch { }
}

# Every exit path goes through Finish(): it writes the status file and, in
# apply mode, restarts the application. The application has already exited by
# that point (the helper waited for it), so the user must never be left
# without a running application.
function Finish([int]$code, [string]$status) {
    Write-Status $status
    if ($script:ApplyMode) { Restart-App }
    exit $code
}

function Stop-WithError([string]$m) {
    Write-Out 'status=error'
    Write-Out "latest_version=$script:LatestVersion"
    Write-Out "current_version=$script:CurrentVersion"
    Write-Out 'update_available=false'
    Write-Out 'asset_url='
    Write-Out 'sha256='
    Write-Out "message=$m"
    Write-Log "ERROR: $m"
    Finish 1 'error'
}

function Restart-App {
    if (-not $RestartPath -or -not (Test-Path $RestartPath)) { return }
    try {
        Start-Process -FilePath $RestartPath -ErrorAction Stop
        Write-Log "menjalankan ulang $RestartPath"
    } catch {
        Write-Log "gagal menjalankan ulang $RestartPath : $($_.Exception.Message)"
    }
}

function Get-DefaultAssetName {
    # PROCESSOR_ARCHITECTURE reports x86 when a 32-bit PowerShell runs on a
    # 64-bit OS, so prefer PROCESSOR_ARCHITEW6432 when it is present.
    $arch = $env:PROCESSOR_ARCHITECTURE
    if ($env:PROCESSOR_ARCHITEW6432) { $arch = $env:PROCESSOR_ARCHITEW6432 }
    $a = switch ($arch) {
        'ARM64' { 'aarch64' }
        'AMD64' { 'x86_64' }
        default { 'x86_64' }
    }
    "gdrive-backup-windows-$a.zip"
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
        if ($url -like 'file://*') {
            # A file:// URL carries a Windows drive letter ("file:///C:/x"),
            # which is not a valid path. Let the URI parser normalise it.
            return [IO.File]::ReadAllText(([Uri]$url).LocalPath)
        }
        (Invoke-WebRequest -Uri $url -UseBasicParsing -TimeoutSec 60).Content
    } catch {
        return $null
    }
}

function Get-File([string]$url, [string]$dest) {
    # Invoke-WebRequest does not understand file:// URLs, so a local test
    # asset must be copied instead. The shell helper gets this for free from
    # curl; the Windows helper needs it explicitly.
    if ($url -like 'file://*') {
        Copy-Item -LiteralPath ([Uri]$url).LocalPath -Destination $dest -Force -ErrorAction Stop
        return
    }
    Invoke-WebRequest -Uri $url -OutFile $dest -UseBasicParsing -TimeoutSec 300
}

$i = 0
while ($i -lt $ScriptArgs.Count) {
    $arg = $ScriptArgs[$i]
    $needsValue = $true
    switch ($arg) {
        '--check'   { $CheckOnly = $true;  $needsValue = $false }
        '--apply'   { $CheckOnly = $false; $needsValue = $false }
        '--dry-run' { $DryRun = $true; $needsValue = $false }
        default {
            switch ($arg) {
                '--current-version' { $CurrentVersion = $ScriptArgs[$i + 1] }
                '--repo'            { $Repo = $ScriptArgs[$i + 1] }
                '--manifest-url'    { $ManifestUrl = $ScriptArgs[$i + 1] }
                '--asset-url'       { $AssetUrl = $ScriptArgs[$i + 1] }
                '--asset-name'      { $AssetName = $ScriptArgs[$i + 1] }
                '--checksums-url'   { $ChecksumsUrl = $ScriptArgs[$i + 1] }
                '--tag'             { $Tag = $ScriptArgs[$i + 1] }
                '--install-dir'     { $InstallDir = $ScriptArgs[$i + 1] }
                '--wait-pid'        { $WaitPid = [int]$ScriptArgs[$i + 1] }
                '--restart'         { $RestartPath = $ScriptArgs[$i + 1] }
                default {
                    Write-Host "argumen tidak dikenal: $arg" -ForegroundColor Red
                    $script:Message = "argumen tidak dikenal: $arg"
                    Finish 1 'error'
                }
            }
        }
    }
    if ($needsValue) { $i += 2 } else { $i += 1 }
}
$script:CurrentVersion = $CurrentVersion
$script:ApplyMode = -not $CheckOnly

# Tunggu aplikasi keluar SEBELUM mengunduh/menimpa apa pun. File .exe yang
# sedang berjalan dikunci oleh Windows dan tidak dapat ditimpa.
if ($script:ApplyMode) {
    if ($WaitPid -gt 0) {
        Write-Log "menunggu proses $WaitPid keluar..."
        try {
            $p = Get-Process -Id $WaitPid -ErrorAction SilentlyContinue
            if ($p) { $p.WaitForExit(60000) | Out-Null }
        } catch { }
        if (Get-Process -Id $WaitPid -ErrorAction SilentlyContinue) {
            Stop-WithError "proses $WaitPid tidak keluar dalam 60 detik"
        }
    }
}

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
    $script:Message = 'aplikasi already versi terbaru'
    Write-Out 'status=up_to_date'
    Write-Out "latest_version=$($script:LatestVersion)"
    Write-Out "current_version=$($script:CurrentVersion)"
    Write-Out 'update_available=false'
    Write-Out 'asset_url='
    Write-Out 'sha256='
    Write-Out "message=$($script:Message)"
    Finish 0 'up_to_date'
}

if (-not $AssetUrl) {
    if (-not $AssetName) { $AssetName = Get-DefaultAssetName }
    if (-not $Tag) { $Tag = "v$($script:LatestVersion)" }
    $AssetUrl = "https://github.com/$Repo/releases/download/$Tag/$AssetName"
}
if (-not $Tag) { $Tag = "v$($script:LatestVersion)" }
if (-not $ChecksumsUrl) { $ChecksumsUrl = "https://github.com/$Repo/releases/download/$Tag/checksums.txt" }

if ($CheckOnly) {
    $script:Message = "versi $($script:LatestVersion) tersedia"
    $script:UpdateAvailable = 'true'
    Write-Out 'status=update_available'
    Write-Out "latest_version=$($script:LatestVersion)"
    Write-Out "current_version=$($script:CurrentVersion)"
    Write-Out 'update_available=true'
    Write-Out "asset_url=$AssetUrl"
    Write-Out 'sha256='
    Write-Out "message=$($script:Message)"
    Write-Status 'update_available'
    exit 10
}

# ------------------------------------------------------------------- unduh
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("gdrive-backup-update-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp -Force | Out-Null

try {
    $archive = Join-Path $tmp 'asset.zip'
    Write-Log "mengunduh $AssetUrl"
    try {
        Get-File $AssetUrl $archive
    } catch {
        Stop-WithError "gagal mengunduh asset: $AssetUrl"
    }

    $actualSha = (Get-FileHash -Path $archive -Algorithm SHA256).Hash.ToLower()

    $checksumText = Get-Text $ChecksumsUrl
    if (-not $checksumText) { Stop-WithError "checksums.txt tidak dapat diunduh ($ChecksumsUrl)" }
    $baseName = if ($AssetName) { $AssetName } else { Split-Path $AssetUrl -Leaf }
    $expected = ($checksumText -split "`r?`n" | Where-Object { $_ -like "*$baseName*" } | Select-Object -First 1)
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

    if (-not $InstallDir) { $InstallDir = Split-Path -Parent $MyInvocation.MyCommand.Path }
    $destBin = Join-Path $InstallDir 'gdrive-backup.exe'

    if ($DryRun) {
        $script:Message = "dry-run: akan memasang ke $destBin"
        Write-Out 'status=ok'
        Write-Out "latest_version=$($script:LatestVersion)"
        Write-Out "current_version=$($script:CurrentVersion)"
        Write-Out 'update_available=true'
        Write-Out "asset_url=$AssetUrl"
        Write-Out "sha256=$actualSha"
        Write-Out "message=$($script:Message)"
        Finish 0 'ok'
    }

    try {
        if (-not (Test-Path $InstallDir)) {
            New-Item -ItemType Directory -Path $InstallDir -Force -ErrorAction Stop | Out-Null
        }
        if (Test-Path $destBin) { Copy-Item $destBin "$destBin.bak" -Force -ErrorAction SilentlyContinue }
        # A running executable cannot be overwritten on Windows: move it aside
        # first, then place the new binary in its place.
        if (Test-Path $destBin) {
            Remove-Item "$destBin.old" -Force -ErrorAction SilentlyContinue
            Move-Item $destBin "$destBin.old" -Force -ErrorAction SilentlyContinue
        }
        Copy-Item $newBin.FullName $destBin -Force -ErrorAction Stop
    } catch {
        Stop-WithError "gagal memasang binary ke $destBin : $($_.Exception.Message)"
    }
    Write-Log "terpasang: $destBin (v$($script:LatestVersion))"

    $script:Message = "update selesai ke versi $($script:LatestVersion)"
    Write-Out 'status=updated'
    Write-Out "latest_version=$($script:LatestVersion)"
    Write-Out "current_version=$($script:CurrentVersion)"
    Write-Out 'update_available=false'
    Write-Out "asset_url=$AssetUrl"
    Write-Out "sha256=$actualSha"
    Write-Out "message=$($script:Message)"
    Finish 0 'updated'
} finally {
    Remove-Item -Path $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
