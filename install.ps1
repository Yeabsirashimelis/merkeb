# Installs the `merkeb` command on Windows.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -Command "irm https://raw.githubusercontent.com/Yeabsirashimelis/merkeb/master/install.ps1 | iex"
#
# Settings (environment variables):
#   MERKEB_INSTALL_DIR   where to put the program
#                      (default: %LOCALAPPDATA%\Programs\merkeb)
#   MERKEB_RELEASES_URL  download from a mirror of the GitHub releases

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

$base = if ($env:MERKEB_RELEASES_URL) { $env:MERKEB_RELEASES_URL } else { "https://github.com/Yeabsirashimelis/merkeb/releases" }
$base = $base.TrimEnd("/")
$dir = if ($env:MERKEB_INSTALL_DIR) { $env:MERKEB_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\merkeb" }
$asset = "merkeb-windows-x86_64.tar.gz"

if (-not [Environment]::Is64BitOperatingSystem) {
    throw "merkeb needs 64-bit Windows."
}
if (-not (Get-Command tar -ErrorAction SilentlyContinue)) {
    throw "The tar command is missing. It is part of Windows 10 version 1803 and later."
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("merkeb-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
try {
    Write-Host "Downloading $asset"
    $archive = Join-Path $tmp $asset
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -UseBasicParsing -Uri "$base/latest/download/$asset" -OutFile $archive

    tar -xzf $archive -C $tmp
    if ($LASTEXITCODE -ne 0) { throw "Could not unpack $asset." }
    $program = Join-Path $tmp "merkeb.exe"
    if (-not (Test-Path $program)) { throw "The downloaded archive does not contain merkeb.exe." }

    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $target = Join-Path $dir "merkeb.exe"
    if (Test-Path $target) {
        # A running copy cannot be overwritten, but it can be moved aside.
        $old = Join-Path $dir "merkeb.old"
        Remove-Item $old -Force -ErrorAction SilentlyContinue
        Move-Item $target $old -Force
    }
    Move-Item $program $target -Force
}
finally {
    Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host "Installed $(& $target --version) to $target"

$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (-not $userPath) { $userPath = "" }
$onPath = $userPath.Split(";") | Where-Object { $_.TrimEnd("\") -ieq $dir.TrimEnd("\") }
if (-not $onPath) {
    [Environment]::SetEnvironmentVariable("Path", ($userPath.TrimEnd(";") + ";" + $dir).TrimStart(";"), "User")
    Write-Host ""
    Write-Host "Added $dir to your PATH. Open a new terminal to use the merkeb command."
}
Write-Host ""
Write-Host "Next: merkeb setup root@your-server   (installs merkeb on your server)"
