# Dot-sourced by run-all.ps1 and run-payload.ps1: start and stop the app under test
# without touching any other MyMDedit (the user's own, or another worktree's) or the
# user's settings and WebView2 profile. It only defines functions; its callers refuse
# Windows PowerShell 5.1 before dot-sourcing it (see run-all.ps1, also for its UTF-8 BOM).

# The msedgewebview2 processes whose user data folder is under $Root (a full path; the
# tools' profiles live only there).
function Get-ToolWebView([string]$Root) {
    $prefix = $Root.TrimEnd('\') + '\'
    @(Get-CimInstance Win32_Process -Filter "Name = 'msedgewebview2.exe'" -ErrorAction SilentlyContinue |
            Where-Object { $_.CommandLine -match '--user-data-dir="?([^"]+)' -and
                $Matches[1].StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase) })
}

# Makes $Dir (a payload's output folder under $OutRoot) fresh and empty for a new launch.
# Returns '' on success, else why not; the caller must then not launch (a new app would
# share the leftover's profile and WebView2 browser process, so its netlog arguments
# would not apply). run-payload.ps1 leaves its app running every time, and an
# interrupted run-all.ps1 can too; those are stopped first. A leftover is either of
#  - a process of this checkout's exe ($Exe, by full path) opened on a payload of this
#    checkout (command line naming $Repo\tests\security\), or
#  - a MyMDedit.exe that is the parent of a WebView2 browser process using a profile
#    under $OutRoot: what these tools launched, however its path was spelled (a junction
#    or another worktree's run of these tools, whose leftovers would equally hold the
#    folder or feed the machine-wide listener and TCP watcher).
# Any other MyMDedit (the user's own, another worktree's app not run by these tools) is
# left alone. Then waits up to 15 s for those apps and the WebView2 processes of the
# tools' profiles to exit, so the folder can be removed. A new launch never needs that
# wait for its browser arguments: each launch gets a fresh profile, and WebView2 shares a
# browser process only within one user data folder.
function Reset-PayloadDir([string]$Exe, [string]$Repo, [string]$OutRoot, [string]$Dir) {
    $exePath = [IO.Path]::GetFullPath($Exe)
    $payloads = [IO.Path]::GetFullPath("$Repo\tests\security") + '\'
    $root = [IO.Path]::GetFullPath($OutRoot)
    $apps = @(Get-CimInstance Win32_Process -Filter "Name = 'MyMDedit.exe'" -ErrorAction SilentlyContinue)
    $parents = @(Get-ToolWebView $root | ForEach-Object { $_.ParentProcessId })
    $own = @($apps | Where-Object {
            ($_.ProcessId -in $parents) -or
            ($_.ExecutablePath -and $_.ExecutablePath -ieq $exePath -and $_.CommandLine -and
                $_.CommandLine.IndexOf($payloads, [StringComparison]::OrdinalIgnoreCase) -ge 0) })
    foreach ($p in $own) {
        Write-Host "  stopping leftover MyMDedit $($p.ProcessId) ($($p.CommandLine))"
        Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
    }
    $until = (Get-Date).AddSeconds(15)
    while ($true) {
        $left = @($own | Where-Object { Get-Process -Id $_.ProcessId -ErrorAction SilentlyContinue }) + @(Get-ToolWebView $root)
        if (-not $left) { break }
        if ((Get-Date) -ge $until) {
            return "still running after 15 s: $(($left | ForEach-Object { "$($_.Name) $($_.ProcessId)" }) -join ', ')"
        }
        Start-Sleep -Milliseconds 500
    }
    if (Test-Path $Dir) {
        try { Remove-Item -Recurse -Force $Dir -ErrorAction Stop } catch { return "cannot remove ${Dir}: $_" }
    }
    if (Test-Path $Dir) { return "$Dir still exists" }
    try { New-Item -ItemType Directory $Dir -ErrorAction Stop | Out-Null } catch { return "cannot create ${Dir}: $_" }
    return ''
}

# Starts $Exe on $Doc with APPDATA/LOCALAPPDATA under $Dir (Roaming, Local; created here)
# and a WebView2 netlog at $Netlog, stderr/stdout to $Dir. Only the app gets them: the
# caller's environment is restored even when the start fails (py and winapp keep their
# state under LOCALAPPDATA too, and break or reinstall themselves when it moves).
function Start-IsolatedApp([string]$Exe, [string]$Doc, [string]$Dir, [string]$Netlog) {
    New-Item -ItemType Directory -Force "$Dir\Roaming", "$Dir\Local" | Out-Null
    $saved = $env:APPDATA, $env:LOCALAPPDATA, $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS
    try {
        $env:APPDATA = "$Dir\Roaming"; $env:LOCALAPPDATA = "$Dir\Local"
        $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = "--log-net-log=`"$Netlog`" --net-log-capture-mode=Everything"
        Start-Process $Exe -ArgumentList "`"$Doc`"" -PassThru -WindowStyle Normal `
            -RedirectStandardError "$Dir\stderr.txt" -RedirectStandardOutput "$Dir\stdout.txt"
    } finally {
        $env:APPDATA, $env:LOCALAPPDATA, $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = $saved
    }
}

# The app's main window, for winapp's -w and SetForegroundWindow: with more than one
# MyMDedit running, winapp's -a MyMDedit picks one of their windows by itself (the
# foreground or the largest), which may be someone else's. 0 if none shows by $Deadline.
function Get-AppWindow([System.Diagnostics.Process]$App, [datetime]$Deadline) {
    do {
        $App.Refresh()
        if ($App.HasExited) { return [int64]0 }
        $h = [int64]$App.MainWindowHandle
        if ($h) { return $h }
        Start-Sleep -Milliseconds 250
    } while ((Get-Date) -lt $Deadline)
    return [int64]0
}
