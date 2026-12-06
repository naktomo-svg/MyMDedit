param([Parameter(Mandatory)][string]$Name)
# Launches MyMDedit on tests/security/$Name.md with a WebView2 netlog and stderr captured,
# all in %TEMP%\mymdedit-security-out\$Name (netlog.json, stderr.txt, stdout.txt). Like
# run-all.ps1, the app gets a fresh APPDATA/LOCALAPPDATA there (Roaming, Local), so the
# user's settings and WebView2 profile are never touched, and no other MyMDedit is stopped.
$repo = (Resolve-Path "$PSScriptRoot\..\..\..").Path
$exe = "$repo\target\debug\MyMDedit.exe"
if (-not (Test-Path $exe)) { throw "build first: cargo build" }
. "$PSScriptRoot\isolated-app.ps1"
$outRoot = Join-Path $env:TEMP "mymdedit-security-out"
$dir = Join-Path $outRoot $Name
$why = Reset-PayloadDir $exe $repo $outRoot $dir
if ($why) { throw "cleanup failed, not launching: $why" }
$p = Start-IsolatedApp $exe "$repo\tests\security\$Name.md" $dir "$dir\netlog.json"
$p.Id
