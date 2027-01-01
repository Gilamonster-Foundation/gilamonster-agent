$ErrorActionPreference = 'Stop'

# Portable install: download the Windows release zip and unpack it into the
# package's tools directory. Chocolatey puts a shim on the PATH for each .exe it
# finds there, which only gila.exe and gila-headless.exe should get.
# @VERSION@ / @SHA256_WINDOWS_X64@ are substituted by the release workflow at
# pack time.
$toolsDir = Split-Path -Parent $MyInvocation.MyCommand.Definition

$packageArgs = @{
  packageName    = 'gila'
  unzipLocation  = $toolsDir
  url64bit       = 'https://github.com/Gilamonster-Foundation/gilamonster-agent/releases/download/v@VERSION@/gilamonster-agent-v@VERSION@-windows-x86_64.zip'
  checksum64     = '@SHA256_WINDOWS_X64@'
  checksumType64 = 'sha256'
}

Install-ChocolateyZipPackage @packageArgs

# gila's own tools include names such as ls.exe and bash.exe.
Get-ChildItem -Path $toolsDir -Recurse -Filter *.exe |
  Where-Object { $_.Name -notin 'gila.exe', 'gila-headless.exe' } |
  ForEach-Object { New-Item -ItemType File -Force -Path "$($_.FullName).ignore" | Out-Null }
