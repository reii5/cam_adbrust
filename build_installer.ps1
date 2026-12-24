$ErrorActionPreference = 'Stop'

$projectRoot = $PSScriptRoot
$setupScript = Join-Path $projectRoot 'installer\setup.iss'
$outputDir = Join-Path $projectRoot 'dist_installer'
$outputFile = Join-Path $outputDir 'cam_adb_setup.exe'

function Find-Iscc {
    $cmd = Get-Command 'ISCC.exe' -ErrorAction SilentlyContinue
    if ($cmd) {
        return $cmd.Source
    }

    $candidates = @(
        (Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'),
        (Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe'),
        (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe')
    )
    foreach ($path in $candidates) {
        if ($path -and (Test-Path -LiteralPath $path)) {
            return $path
        }
    }
    return $null
}

$iscc = Find-Iscc
if (-not $iscc) {
    Write-Host 'ISCC.exe (Inno Setup Compiler) tidak ditemukan.' -ForegroundColor Red
    Write-Host 'Silakan instal terlebih dahulu dengan perintah:' -ForegroundColor Yellow
    Write-Host '  winget install JRSoftware.InnoSetup' -ForegroundColor Cyan
    exit 1
}

if (-not (Test-Path -LiteralPath $setupScript)) {
    Write-Host "File konfigurasi tidak ditemukan: $setupScript" -ForegroundColor Red
    exit 1
}

New-Item -ItemType Directory -Path $outputDir -Force | Out-Null

Write-Host "Menggunakan ISCC: $iscc"
Write-Host "Mengompilasi: $setupScript"
& $iscc $setupScript
if ($LASTEXITCODE -ne 0) {
    Write-Host "Kompilasi installer gagal (exit code: $LASTEXITCODE)." -ForegroundColor Red
    exit $LASTEXITCODE
}

if (Test-Path -LiteralPath $outputFile) {
    $info = Get-Item -LiteralPath $outputFile
    Write-Host ("Installer berhasil dibuat: {0} ({1:N0} byte)" -f $info.FullName, $info.Length) -ForegroundColor Green
} else {
    Write-Host "Kompilasi selesai, tetapi file output tidak ditemukan: $outputFile" -ForegroundColor Yellow
}
