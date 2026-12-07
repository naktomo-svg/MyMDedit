param([Parameter(Mandatory)][string]$Name)
# Launches MyMDedit on tests/security/$Name.md with a WebView2 netlog and stderr captured,
# all in %TEMP%\mymdedit-security-out\$Name (netlog.json, stderr.txt, stdout.txt). Like
# run-all.ps1, the app gets a fresh APPDATA/LOCALAPPDATA there (Roaming, Local), so the
# user's settings and WebView2 profile are never touched, and no other MyMDedit is stopped.
#
# $Name must be one of the payload files in tests/security (the .md file name without
# .md; README.md is not a payload). Anything else launches nothing and exits 2, listing
# the known names: a typo used to start the app on a missing file and exit 0, and a name
# holding a path (..\) put the output folder, which is emptied before each launch,
# outside mymdedit-security-out.
#
# Needs PowerShell 7 (pwsh): Windows PowerShell 5.1 is refused with exit 2, as in
# run-all.ps1 (see there for why this file starts with a UTF-8 BOM).
if ($PSVersionTable.PSVersion.Major -lt 7) {
    Write-Host "run-payload.ps1 needs PowerShell 7 (pwsh); this is Windows PowerShell $($PSVersionTable.PSVersion). Nothing launched."
    exit 2
}
$repo = (Resolve-Path "$PSScriptRoot\..\..\..").Path
$known = @(Get-ChildItem -LiteralPath "$repo\tests\security" -File |
        Where-Object { $_.Extension -eq '.md' -and $_.Name -ne 'README.md' } | ForEach-Object BaseName | Sort-Object)
$match = @($known | Where-Object { $_ -eq $Name })
if (-not $match.Count) {
    Write-Host "unknown payload name: '$Name'. Nothing launched. Known: $($known -join ', ')"
    exit 2
}
$Name = $match[0]
$exe = "$repo\target\debug\MyMDedit.exe"
if (-not (Test-Path $exe)) { throw "build first: cargo build" }
. "$PSScriptRoot\isolated-app.ps1"
$outRoot = Join-Path $env:TEMP "mymdedit-security-out"
$dir = Join-Path $outRoot $Name
$why = Reset-PayloadDir $exe $repo $outRoot $dir
if ($why) { throw "cleanup failed, not launching: $why" }
$p = Start-IsolatedApp $exe "$repo\tests\security\$Name.md" $dir "$dir\netlog.json"
$p.Id
