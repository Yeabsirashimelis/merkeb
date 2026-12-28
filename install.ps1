# Installs the `merkeb` command on Windows.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -Command "irm https://raw.githubusercontent.com/Yeabsirashimelis/merkeb/master/install.ps1 | iex"
#
# Settings (environment variables):
#   MERKEB_INSTALL_DIR   where to put the program
#                      (default: %LOCALAPPDATA%\Programs\merkeb)
#   MERKEB_VERSION       install this version (e.g. 1.2.0) instead of the newest
#   MERKEB_RELEASES_URL  download from a mirror of the GitHub releases
#
# The download is checked against the SHA-256 published with the release.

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
    $from = if ($env:MERKEB_VERSION) { "$base/download/v" + $env:MERKEB_VERSION.TrimStart("v") } else { "$base/latest/download" }
    Invoke-WebRequest -UseBasicParsing -Uri "$from/$asset" -OutFile $archive
    Invoke-WebRequest -UseBasicParsing -Uri "$from/$asset.sha256" -OutFile "$archive.sha256"

    # A download that was cut short or changed on the way is not installed.
    $expected = ((Get-Content "$archive.sha256" -TotalCount 1) -split "\s+")[0]
    $actual = (Get-FileHash -Algorithm SHA256 -Path $archive).Hash
    if (-not $expected -or ($expected -ine $actual)) {
        throw "The download does not match its published checksum (expected $expected, got $actual). Nothing was installed."
    }

    tar -xzf $archive -C $tmp
    if ($LASTEXITCODE -ne 0) { throw "Could not unpack $asset." }
    $program = Join-Path $tmp "merkeb.exe"
    if (-not (Test-Path $program)) { throw "The downloaded archive does not contain merkeb.exe." }
    & $program --version | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "The downloaded merkeb.exe does not run on this machine. Nothing was installed." }

    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $target = Join-Path $dir "merkeb.exe"
    if (Test-Path $target) {
        # A running copy cannot be overwritten, but it can be moved aside.
        $old = Join-Path $dir "merkeb.old"
        Remove-Item $old -Force -ErrorAction SilentlyContinue
        Move-Item $target $old -Force
        try {
            Move-Item $program $target -Force
        }
        catch {
            # Never leave the computer without the program it had.
            Move-Item $old $target -Force
            throw
        }
    }
    else {
        Move-Item $program $target -Force
    }
}
finally {
    Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host "Installed $(& $target --version) to $target"

# The PATH as it is written, not as it reads once %NAMES% in it are filled
# in: writing the filled-in text back would freeze those for good.
$environment = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
$userPath = [string]$environment.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
$onPath = $userPath.Split(";") | Where-Object {
    [Environment]::ExpandEnvironmentVariables($_).TrimEnd("\") -ieq $dir.TrimEnd("\")
}
if (-not $onPath) {
    $newPath = ($userPath.TrimEnd(";") + ";" + $dir).TrimStart(";")
    # Kept as the kind of value it was; a new one may hold %NAMES%.
    $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
    if ($environment.GetValueNames() -contains "Path") { $kind = $environment.GetValueKind("Path") }
    $environment.SetValue("Path", $newPath, $kind)
    # Writing any variable through this call tells running programs that
    # the environment changed, which the registry alone does not.
    [Environment]::SetEnvironmentVariable("MERKEB_PATH_CHANGED", "1", "User")
    [Environment]::SetEnvironmentVariable("MERKEB_PATH_CHANGED", $null, "User")
    Write-Host ""
    Write-Host "Added $dir to your PATH. Open a new terminal to use the merkeb command."
}
$environment.Close()
Write-Host ""
Write-Host "Next: merkeb setup root@your-server   (installs merkeb on your server)"
