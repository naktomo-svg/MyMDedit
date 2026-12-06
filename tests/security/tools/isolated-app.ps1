# Dot-sourced by run-all.ps1 and run-payload.ps1: start and stop the app under test
# without touching any other MyMDedit (the user's own, or another worktree's) or the
# user's settings and WebView2 profile.

# Stops what an earlier, interrupted run of these tools left running: only processes of
# this checkout's exe ($Exe, compared by full path) that were opened on a payload of this
# checkout (command line naming $Repo\tests\security\). Any other MyMDedit is left alone.
# Then waits for the WebView2 browser processes of the tools' profiles (user data folders
# under $OutRoot, which only these tools use) to exit, so their folders can be removed.
# A new launch never needs that wait for its browser arguments: each launch gets a fresh
# profile, and WebView2 shares a browser process only within one user data folder.
function Stop-OwnApp([string]$Exe, [string]$Repo, [string]$OutRoot) {
    $exePath = [IO.Path]::GetFullPath($Exe)
    $payloads = [IO.Path]::GetFullPath("$Repo\tests\security") + '\'
    $own = @(Get-CimInstance Win32_Process -Filter "Name = 'MyMDedit.exe'" -ErrorAction SilentlyContinue |
            Where-Object { $_.ExecutablePath -and $_.ExecutablePath -ieq $exePath -and $_.CommandLine -and
                $_.CommandLine.IndexOf($payloads, [StringComparison]::OrdinalIgnoreCase) -ge 0 })
    foreach ($p in $own) {
        Write-Host "  stopping leftover MyMDedit $($p.ProcessId) ($($p.CommandLine))"
        Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
    }
    $root = [IO.Path]::GetFullPath($OutRoot)
    $until = (Get-Date).AddSeconds(15)
    while ((Get-Date) -lt $until) {
        $browsers = @(Get-CimInstance Win32_Process -Filter "Name = 'msedgewebview2.exe'" -ErrorAction SilentlyContinue |
                Where-Object { $_.CommandLine -and $_.CommandLine.IndexOf($root, [StringComparison]::OrdinalIgnoreCase) -ge 0 })
        $apps = @($own | Where-Object { Get-Process -Id $_.ProcessId -ErrorAction SilentlyContinue })
        if (-not $browsers -and -not $apps) { return }
        Start-Sleep -Milliseconds 500
    }
    Write-Host "  WebView2 processes under $root still running after 15 s"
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
