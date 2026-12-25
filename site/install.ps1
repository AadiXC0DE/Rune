# Installs rune.exe from a published release, after checking it against the
# release's SHA256SUMS.
#
#   irm https://rune.heyaadi.com/install.ps1 | iex
#
# Settings: $env:RUNE_VERSION (default: the latest release),
# $env:RUNE_INSTALL_DIR (default: $env:LOCALAPPDATA\Programs\rune),
# $env:RUNE_INSTALL_FORCE=1 (replace another program called rune in that
# directory) and $env:RUNE_NO_MODIFY_PATH=1 (print the PATH command instead of
# adding the directory to the user's PATH).
#
# The script runs in a block of its own: piped into iex, what it sets would otherwise
# stay set in the window it was started in.
& {
$ErrorActionPreference = 'Stop'

# Run as a file, a failure exits 1. Piped into iex, exit would close the
# window the user typed in, so the failure is thrown instead.
$RunAsFile = [bool] $PSCommandPath
function Stop-Install([string] $Message) {
    if ($RunAsFile) {
        [Console]::Error.WriteLine("rune: $Message")
        exit 1
    }
    throw "rune: $Message"
}

$BaseUrl = if ($env:RUNE_INSTALL_BASE_URL) { $env:RUNE_INSTALL_BASE_URL } else { 'https://github.com/AadiXC0DE/Rune/releases' }
$Dir = if ($env:RUNE_INSTALL_DIR) { $env:RUNE_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\rune' }
$Arch = if ($env:RUNE_INSTALL_ARCH) { $env:RUNE_INSTALL_ARCH } else { $env:PROCESSOR_ARCHITECTURE }
$Build = if ($env:RUNE_INSTALL_OS_BUILD) { [int] $env:RUNE_INSTALL_OS_BUILD } else { [Environment]::OSVersion.Version.Build }
# Windows 11, build 22000 and later, runs x64 programs on ARM; Windows 10 does not.
if ($Arch -eq 'ARM64' -and $Build -ge 22000) {
    Write-Output 'rune: no ARM64 build yet; installing the x64 one, which Windows runs in emulation'
} elseif ($Arch -ne 'AMD64') {
    Stop-Install "no release for Windows $Arch"
}
$Target = 'x86_64-pc-windows-msvc'

# Other programs are called rune too. Every rune of ours holds the address of its
# repository; it is looked for in the file, so that no unknown program is started.
function Test-OurRune([string] $Path) {
    try {
        [IO.File]::ReadAllText($Path, [Text.Encoding]::GetEncoding(28591)).Contains('AadiXC0DE/Rune')
    } catch {
        $false
    }
}

$Installed = Join-Path $Dir 'rune.exe'
if ((Test-Path -LiteralPath $Installed) -and ($env:RUNE_INSTALL_FORCE -ne '1') -and -not (Test-OurRune $Installed)) {
    Stop-Install ("$Installed is another program called rune; nothing was installed`n" +
        "to keep it, put this one in another directory: `$env:RUNE_INSTALL_DIR = '<path>'`n" +
        "to replace it: `$env:RUNE_INSTALL_FORCE = '1'`n" +
        'then run the install command again')
}

# The default address is fetched over TLS 1.2, which Windows PowerShell 5.1 does
# not always offer by itself.
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$Version = $env:RUNE_VERSION
if (-not $Version) {
    try {
        $Request = [Net.WebRequest]::Create("$BaseUrl/latest")
        $Request.AllowAutoRedirect = $true
        $Response = $Request.GetResponse()
        $Version = $Response.ResponseUri.Segments[-1]
        $Response.Close()
    } catch {
        Stop-Install "could not find the latest release at $BaseUrl/latest"
    }
}
$Version = $Version.TrimStart('v')

$Archive = "rune-$Version-$Target.zip"
$Work = Join-Path ([IO.Path]::GetTempPath()) ("rune-install-" + [Guid]::NewGuid())
New-Item -ItemType Directory -Path $Work | Out-Null
try {
    $ArchivePath = Join-Path $Work $Archive
    $SumsPath = Join-Path $Work 'SHA256SUMS'
    try {
        Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/download/v$Version/$Archive" -OutFile $ArchivePath
        Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/download/v$Version/SHA256SUMS" -OutFile $SumsPath
    } catch {
        Stop-Install "could not download $Archive for version $Version"
    }

    $Expected = $null
    foreach ($Line in Get-Content -Path $SumsPath) {
        $Fields = $Line -split '\s+', 2
        if ($Fields.Count -eq 2 -and $Fields[1].TrimStart('*') -eq $Archive) {
            $Expected = $Fields[0].ToLowerInvariant()
            break
        }
    }
    $Actual = (Get-FileHash -Algorithm SHA256 -Path $ArchivePath).Hash.ToLowerInvariant()
    if (-not $Expected -or $Expected -ne $Actual) {
        Stop-Install "checksum mismatch for $Archive; nothing was installed"
    }

    $Unpacked = Join-Path $Work 'unpacked'
    Expand-Archive -Path $ArchivePath -DestinationPath $Unpacked
    $Binary = Join-Path $Unpacked 'rune.exe'
    if (-not (Test-Path -PathType Leaf $Binary)) {
        Stop-Install "$Archive holds no rune.exe; nothing was installed"
    }

    try {
        New-Item -ItemType Directory -Force -Path $Dir | Out-Null
        $Staged = Join-Path $Dir ".rune.new.$PID.exe"
        Copy-Item -Path $Binary -Destination $Staged -Force
        Move-Item -Path $Staged -Destination $Installed -Force
    } catch {
        Stop-Install "cannot write to $Dir; choose a directory you own with RUNE_INSTALL_DIR"
    }
} finally {
    Remove-Item -Recurse -Force -Path $Work -ErrorAction SilentlyContinue
}

Write-Output "installed rune $Version to $Installed"
# What `rune` starts now, when that is another program.
$Other = Get-Command rune -CommandType Application -ErrorAction SilentlyContinue |
    Select-Object -First 1 -ExpandProperty Source
if ($Other -and ($Other -ne $Installed) -and -not (Test-OurRune $Other)) {
    Write-Output "rune: PATH also has another program called rune, $Other; the directory that comes first in PATH decides which one starts"
}
# Put the directory on the user's PATH, for new windows, and on this session's,
# so `rune` works in the window that ran the install. RUNE_NO_MODIFY_PATH=1
# leaves both alone and prints the command instead.
$UserPath = [Environment]::GetEnvironmentVariable('Path', 'User')
$Entries = @(($UserPath -split ';') | Where-Object { $_ } | ForEach-Object { $_.TrimEnd('\') })
if ($Entries -notcontains $Dir.TrimEnd('\')) {
    if ($env:RUNE_NO_MODIFY_PATH -eq '1') {
        Write-Output "add it to PATH: [Environment]::SetEnvironmentVariable('Path', '$Dir;' + [Environment]::GetEnvironmentVariable('Path', 'User'), 'User')"
    } else {
        $NewPath = if ($UserPath) { "$Dir;$UserPath" } else { $Dir }
        [Environment]::SetEnvironmentVariable('Path', $NewPath, 'User')
        Write-Output "added $Dir to your PATH"
    }
}
if (($env:RUNE_NO_MODIFY_PATH -ne '1') -and ((($env:Path -split ';') | ForEach-Object { $_.TrimEnd('\') }) -notcontains $Dir.TrimEnd('\'))) {
    $env:Path = "$Dir;$env:Path"
}
Write-Output 'next: rune'
Write-Output 'uninstall: rune uninstall'
}
