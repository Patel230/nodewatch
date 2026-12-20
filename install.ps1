# Install nodewatch from the latest GitHub Release (Windows x86_64).
# Usage: irm https://raw.githubusercontent.com/Patel230/nodewatch/master/install.ps1 | iex
$ErrorActionPreference = 'Stop'
$zip = Join-Path $env:TEMP 'nodewatch-windows-x86_64.zip'
Invoke-WebRequest -Uri 'https://github.com/Patel230/nodewatch/releases/latest/download/nodewatch-windows-x86_64.zip' -OutFile $zip
$dest = Join-Path $env:LOCALAPPDATA 'Programs\nodewatch'
New-Item -ItemType Directory -Force -Path $dest | Out-Null
Expand-Archive -Path $zip -DestinationPath $dest -Force
$env:Path = "$dest;$env:Path"
Write-Host "installed nodewatch -> $dest\nodewatch.exe"
