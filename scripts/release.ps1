# Builds the exe, the portable zip, the installer and SHA256SUMS.txt in dist.
# Needs Inno Setup 6 (winget install JRSoftware.InnoSetup).
param([string]$TargetDir)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$dist = Join-Path $root 'dist'
if (-not $TargetDir) { $TargetDir = Join-Path $root 'target' }
$version = [regex]::Match((Get-Content -Raw "$root\Cargo.toml"), '(?m)^version = "(.+)"').Groups[1].Value
$name = "FastFiles-$version-windows-x64"

# The compiler writes the paths of source files into the exe. Shorten them, so that
# they do not contain the name of the user.
$cargo = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { "$env:USERPROFILE\.cargo" }
$flags = '-Ctarget-feature=+crt-static', "--remap-path-prefix=$env:USERPROFILE=user",
    "--remap-path-prefix=$root=fastfiles", "--remap-path-prefix=$TargetDir=target", "--remap-path-prefix=$cargo=cargo"
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1f
$env:CARGO_TARGET_DIR = $TargetDir
Push-Location $root
try { cargo build --release --locked --bin fastfiles } finally { Pop-Location }
if ($LASTEXITCODE) { throw 'The build failed' }
$exe = Join-Path $TargetDir 'release\fastfiles.exe'

$bytes = [IO.File]::ReadAllBytes($exe)
foreach ($encoding in 'ASCII', 'Unicode') {
    $text = [Text.Encoding]::$encoding.GetString($bytes)
    if ($text -match ('[\\/]' + [regex]::Escape($env:USERNAME) + '[\\/]')) { throw 'The exe contains the name of the user' }
}

if (Test-Path $dist) { Remove-Item -Recurse -Force $dist }
$folder = Join-Path $dist 'FastFiles'
New-Item -ItemType Directory $folder | Out-Null
Copy-Item $exe $folder
Copy-Item "$root\LICENSE" "$folder\LICENSE.txt"
Copy-Item "$root\THIRD-PARTY-LICENSES.txt" $folder
Compress-Archive $folder "$dist\$name-portable.zip"
Remove-Item -Recurse -Force $folder

$iscc = "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe", "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" |
    Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) { throw 'Inno Setup 6 is missing' }
& $iscc /Qp "/DVersion=$version" "/DExe=$exe" "$root\installer\fastfiles.iss"
if ($LASTEXITCODE) { throw 'The installer failed' }

$sums = Get-ChildItem $dist -File | Sort-Object Name | ForEach-Object {
    "$((Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower())  $($_.Name)"
}
[IO.File]::WriteAllText("$dist\SHA256SUMS.txt", ($sums -join "`n") + "`n")
$sums
