# Install nodewatch from the latest GitHub Release (Windows x86_64).
# Usage: irm https://raw.githubusercontent.com/Patel230/nodewatch/main/install.ps1 | iex
$ErrorActionPreference = 'Stop'
$zip = Join-Path $env:TEMP 'nodewatch-windows-x86_64.zip'
$sumFile = Join-Path $env:TEMP 'nodewatch-windows-x86_64.zip.sha256'
Invoke-WebRequest -Uri 'https://github.com/Patel230/nodewatch/releases/latest/download/nodewatch-windows-x86_64.zip' -OutFile $zip
Invoke-WebRequest -Uri 'https://github.com/Patel230/nodewatch/releases/latest/download/nodewatch-windows-x86_64.zip.sha256' -OutFile $sumFile
# Verify before installing: the release publishes a .sha256 sidecar.
$expected = (Get-Content $sumFile -Raw).Trim() -split '\s+' | Select-Object -First 1
$actual = (Get-FileHash -Path $zip -Algorithm SHA256).Hash.ToLower()
if ($actual -ne $expected.ToLower()) {
    throw "checksum mismatch: expected $expected, got $actual"
}
$dest = Join-Path $env:LOCALAPPDATA 'Programs\nodewatch'
New-Item -ItemType Directory -Force -Path $dest | Out-Null
Expand-Archive -Path $zip -DestinationPath $dest -Force
# Persist the user PATH, not just this session.
$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
if (-not $userPath.Split(';') -contains $dest) {
    [Environment]::SetEnvironmentVariable('Path', "$dest;$userPath", 'User')
}
$env:Path = "$dest;$env:Path"
& "$dest\nodewatch.exe" --version
Write-Host "installed nodewatch -> $dest\nodewatch.exe"
