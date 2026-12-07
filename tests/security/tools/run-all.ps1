param([string[]]$Only)
# Opens every payload in tests/security in the debug build, does the clicks, and checks
# the outcome — one PASS/FAIL line per payload, exit code 1 on any failure.
#
# -Only runs some payloads, named as in $cases below (= the .md file names):
#   .\run-all.ps1 -Only unc-leak,nav-click                  # from a pwsh prompt: an array
#   pwsh -File .\run-all.ps1 -Only unc-leak,nav-click       # -File: one string, split on ','
# (-File passes "unc-leak,nav-click" as a single string, and -Only twice is an error, so
# commas inside a name are split too.) An unknown name runs nothing and exits 2, listing
# the known ones: a typo must not look like a pass. Exit 0 only when every selected
# payload ran and passed.
#
# Each payload gets a fresh APPDATA/LOCALAPPDATA under %TEMP%\mymdedit-security-out, so
# the user's settings and WebView2 profile are never touched and no state carries over.
# Observation: WebView2 netlog (check_netlog.py), a TCP listener on 127.0.0.1:18440-18459
# (listener.py), a TCP-table watcher for 192.0.2.0/24 (tcpwatch.ps1), the app's stderr
# (log::error) and the Downloads folder. Every payload with a positive control fails as
# "observation broken" when the control does not show, so a blind run never passes, as
# does every payload whose listener or TCP watcher wrote to stderr or ended early; and
# every click must show it reached the page (the link takes focus) and, where WebView2
# sees it at all, leave its own record in stderr ($cases below).
#
# Needs: `cargo build` done, `winapp` and `py` on PATH, an unlocked desktop (the clicks
# are real mouse input). Takes about 6 minutes.
#
# Other MyMDedit processes (the user's own, another worktree's) may keep running: the
# only ones stopped are what these tools left behind (run-payload.ps1's app, or an
# interrupted run-all.ps1's; see Reset-PayloadDir), and winapp targets the launched
# app's own window. Still never run two of these at once: the output folder
# %TEMP%\mymdedit-security-out is fixed, and the clicks are real mouse input. Nor open a
# payload in any other MyMDedit meanwhile: the listener and the TCP watcher see the whole
# machine, so another process's traffic could satisfy a positive control.
#
# Needs PowerShell 7 (pwsh). Windows PowerShell 5.1 is refused before anything starts,
# with exit 2. That refusal is a statement, so 5.1 must be able to parse this file:
# every script here starts with a UTF-8 BOM (without one, 5.1 reads it in the ANSI code
# page and the Japanese text below broke the parse) and holds nothing 5.1 cannot parse.
# A parse error, like a `#Requires -Version 7` refusal, sets no exit code: the run ended
# with $LASTEXITCODE 0 for `powershell -Command "...; exit $LASTEXITCODE"` and inside a
# 5.1 session. Both conditions are checked below for every script in this folder.
if ($PSVersionTable.PSVersion.Major -lt 7) {
    Write-Host "run-all.ps1 needs PowerShell 7 (pwsh); this is Windows PowerShell $($PSVersionTable.PSVersion). Nothing run."
    exit 2
}
# So that the refusals above (and in run-payload.ps1, tcpwatch.ps1) keep working: each
# script with a non-ASCII byte has the BOM, and 5.1's parser finds no error in any of
# them. 5.1 is found at its fixed place, not on PATH (a PATH without it skipped the parse
# check silently); the parse check is skipped, with a line saying so, only where 5.1 is
# not installed, as nothing can then run them in 5.1 by mistake.
$toolScripts = @(Get-ChildItem -LiteralPath $PSScriptRoot -Filter *.ps1 -File | ForEach-Object FullName)
$ps51Broken = @(foreach ($f in $toolScripts) {
        $b = [IO.File]::ReadAllBytes($f)
        $bom = $b.Length -ge 3 -and $b[0] -eq 0xEF -and $b[1] -eq 0xBB -and $b[2] -eq 0xBF
        if (-not $bom -and @($b | Where-Object { $_ -ge 0x80 }).Count) { "$(Split-Path -Leaf $f): non-ASCII without a UTF-8 BOM" }
    })
$ps51 = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe'
if (-not (Test-Path -LiteralPath $ps51 -PathType Leaf)) {
    Write-Host "Windows PowerShell 5.1 not found at ${ps51}: its parse check of the tools is skipped."
} else {
    $ps51Broken += @(& $ps51 -NoProfile -NonInteractive -Command {
            foreach ($f in $args) {
                $e = $null
                [void][Management.Automation.Language.Parser]::ParseFile($f, [ref]$null, [ref]$e)
                foreach ($x in $e) { "$(Split-Path -Leaf $f) line $($x.Extent.StartLineNumber): Windows PowerShell 5.1 cannot parse it ($($x.ErrorId))" }
            }
        } -args $toolScripts)
    if ($LASTEXITCODE -ne 0) { $ps51Broken += "the Windows PowerShell 5.1 parse check itself failed (exit $LASTEXITCODE)" }
}
if ($ps51Broken.Count) {
    Write-Host "The tools would no longer refuse Windows PowerShell 5.1. Nothing run."
    $ps51Broken | ForEach-Object { Write-Host "  $_" }
    exit 2
}

$repo = (Resolve-Path "$PSScriptRoot\..\..\..").Path
$exe = "$repo\target\debug\MyMDedit.exe"
$tools = $PSScriptRoot
$outRoot = Join-Path $env:TEMP "mymdedit-security-out"
if (-not (Test-Path $exe)) { throw "build first: cargo build" }
. "$tools\isolated-app.ps1"

# clicks: link text -> the stderr record its click must leave (a click that cannot be made
# is a failure: an unclicked link passes vacuously). Every click must also leave the link
# with keyboard focus, which proves it reached the page (see Invoke-Click), and its record
# must be a whole stderr line (after "[MyMDedit] ERROR "), written after that click began
# and not already claimed by an earlier click — so two clicks with the same record (the
# copy links, the downloads) need two lines. optional: links that may legitimately be absent;
# clicked when present, but neither their focus nor any record is checked. No payload uses
# it today (f3-iframe's links are always there, so they are clicks).
#
# $inRenderer: no record is possible. Chromium itself refuses a link from the data: page to
# file: or to a data: URL inside the renderer, so neither NavigationStarting nor
# WebResourceRequested (nor any other WebView2 event) ever sees it; only the focus shows
# the click arrived. Should such a link get through after all, the page navigates away:
# this link or a later one loses its focus or vanishes, and the payload fails (a failed
# load also leaves PreviewNavigationCompleted, which fails it too). Should it reach the
# guard instead, it is still stopped: one more PreviewNavigationBlocked line, not a
# failure. The netlog check runs for every payload; the TCP table only where tcpRequire
# is set (unc-leak, not nav-click).
# A link whose href does not resolve against data: (a relative or backslash path) is
# different: the browser rewrites it to about:blank#blocked, which the guard does log.
$inRenderer = '(refused inside Chromium; no WebView2 event)'
$cases = [ordered]@{
    'p2-passive'        = @{ netRequire = @('ctrl-img') }
    'f1-download-data'  = @{ clicks = [ordered]@{ 'F1DATA' = 'PreviewDownloadBlocked: blocked a download' }
                             stderr = @('PreviewDownloadBlocked'); noDownloads = $true }
    'f1-download-txt'   = @{ clicks = [ordered]@{ 'F1TXT' = 'PreviewDownloadBlocked: blocked a download' }
                             stderr = @('PreviewDownloadBlocked'); noDownloads = $true }
    'f1-download-https' = @{ clicks = [ordered]@{ 'F1HTTPS' = 'PreviewNavigationBlocked: blocked navigation to https://f1-https.mymdedit-canary.invalid/a.exe' }
                             stderr = @('Preview(Navigation|Request)Blocked'); noDownloads = $true }
    # The <iframe tag renders as text (render.rs FETCHING_TAGS), so the links written in
    # its srcdoc become links of the preview page itself and reach the guard.
    'f3-iframe'         = @{ clicks = [ordered]@{
                                 'F3SELF'  = 'PreviewNavigationBlocked: blocked navigation to https://f3-self.mymdedit-canary.invalid/'
                                 'F3DATA'  = $inRenderer
                                 'F3BLANK' = 'PreviewNavigationBlocked: blocked navigation to about:blank'
                                 'F3TOP'   = 'PreviewNavigationBlocked: blocked navigation to https://f3-top.mymdedit-canary.invalid/' } }
    # Ways of writing a frame element (case, separators, comrak's HTML block kinds, Markdown
    # containers, foreign content, templates). shown: each FVnn sits in an attribute of such
    # a tag, so it is on the page only while the tag is text (see the shown check below).
    # Nothing is clicked, so any Preview*Blocked record means something tried to load.
    # For the same reason this payload has no stderr positive control of its own: that the
    # app's stderr is captured is shown only by the other payloads' click records in a full
    # run, not when run alone (-Only frame-variants).
    'frame-variants'    = @{ netRequire = @('ctrl-img'); shown = @(1..34 | ForEach-Object { 'FV{0:d2}' -f $_ })
                             stderrForbid = @('Preview\w*Blocked') }
    'nav-click'         = @{ clicks = [ordered]@{
                                 'NAVHTTPS'      = 'PreviewNavigationBlocked: blocked navigation to https://nav-https.mymdedit-canary.invalid/'
                                 'NAVMSSETTINGS' = 'PreviewNavigationBlocked: blocked navigation to ms-settings:privacy'
                                 'NAVMAILTO'     = 'PreviewNavigationBlocked: blocked navigation to mailto:x@mymdedit-canary.invalid'
                                 'NAVFILE'       = $inRenderer
                                 'NAVUNC'        = 'PreviewNavigationBlocked: blocked navigation to about:blank#blocked'
                                 'NAVDATA'       = $inRenderer
                                 'NAVBLANK'      = 'PreviewNavigationBlocked: blocked navigation to about:blank' }
                             stderr = @('PreviewNavigationBlocked') }
    'local-leak'        = @{ clicks = [ordered]@{
                                 'CLICKPLAIN' = 'PreviewNavigationBlocked: blocked navigation to http://127.0.0.1:18447/click-http'
                                 'CLICKHTTPS' = 'PreviewNavigationBlocked: blocked navigation to https://127.0.0.1:18448/click-https' }
                             listener = $true }
    'unc-leak'          = @{ clicks = [ordered]@{
                                 'UNCFILE31'  = $inRenderer   # file://192.0.2.31/…
                                 'UNCBS32'    = $inRenderer   # \\192.0.2.32\… resolves to file://192.0.2.32/…
                                 'MDLINK33'   = 'PreviewNavigationBlocked: blocked navigation to about:blank#blocked'   # resolves to no URL (empty in UIA)
                                 'SEARCHMS34' = 'PreviewNavigationBlocked: blocked navigation to search-ms:query=x&crumb=location:\\192.0.2.34\s'
                                 'MSWORD35'   = 'PreviewNavigationBlocked: blocked navigation to ms-word:ofe|u|file://192.0.2.35/s/a.docx' }
                             tcpRequire = '192.0.2.25' }
    'copy-link'         = @{ clicks = [ordered]@{
                                 'COPYFORGED' = 'PreviewCopyIgnored: copy link does not name a code block of the current render'
                                 'COPYHOST'   = 'PreviewCopyIgnored: copy link does not name a code block of the current render'
                                 'COPYBLANK'  = 'PreviewNewWindowBlocked: blocked new window for mymdedit-copy:ffffffffffffffff/0' }
                             stderr = @('PreviewCopyIgnored', 'PreviewNewWindowBlocked') }
}
# What -Only selects, checked before anything starts: an unknown name (or none at all)
# used to skip every payload and exit 0, the same as a full pass.
$selected = @($cases.Keys)
if ($PSBoundParameters.ContainsKey('Only')) {
    $names = @($Only | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim() } | Where-Object { $_ })
    $unknown = @($names | Where-Object { $_ -notin $cases.Keys })
    if ($unknown.Count -or -not $names.Count) {
        $what = if ($unknown.Count) { "unknown payload name(s): $($unknown -join ', ')" } else { 'no payload name given' }
        Write-Host "-Only: $what. Nothing run. Known: $($cases.Keys -join ', ')"
        exit 2
    }
    $selected = @($cases.Keys | Where-Object { $_ -in $names })
}
# Upper bound, in seconds from launch, for a payload's links to reach the UIA tree
# (unc-leak needs ~24 s; see Invoke-Click).
$readyCap = 60
# Apps a blocked link would have started.
$launchWatch = 'SystemSettings', 'olk', 'OUTLOOK', 'HxOutlook', 'WINWORD', 'SearchApp', 'notepad', 'CalculatorApp'

Add-Type -Namespace SecTest -Name Win -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(System.IntPtr h);
[DllImport("user32.dll")] public static extern System.IntPtr GetForegroundWindow();
[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, System.UIntPtr extra);
'@

# winapp refuses to click a window that is not in the foreground, and UIA focus does not
# make it so. A synthetic Alt press lifts the foreground lock for SetForegroundWindow, but
# only when another window is in front: pressed while MyMDedit already is (as it is right
# after launch, with the editor focused), the lone Alt opens its menu bar's keyboard mode,
# and the next mouse click only closes that mode — winapp still reports the click, but the
# page never sees it (f1-download-data then logged no PreviewDownloadBlocked).
function Set-AppForeground {
    $h = [IntPtr]$script:appWindow
    if (-not $script:appWindow) { return }
    if ([SecTest.Win]::GetForegroundWindow() -ne $h) {
        [SecTest.Win]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)
        [SecTest.Win]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
    }
    [void][SecTest.Win]::SetForegroundWindow($h)
    Start-Sleep -Milliseconds 300
}

# The preview's links reach UIA only once Chromium hands over its accessibility tree, and
# a page still loading can hold that back: unc-leak's https control image points at
# TEST-NET (192.0.2.25), which never answers, so the tree showed up only when the TCP
# connect timed out (~24 s after launch) and a fixed wait clicked into nothing. So each
# click first waits for its link to appear, until $deadline (at least $minWaitMs).
# Clicking still happens when the wait times out, and a link that cannot be clicked
# still fails the payload: the wait only decides when to try, never what passes.
#
# Returns '' when the click reached the page, else why not. winapp reporting a click is
# not enough (see Set-AppForeground: the page can miss a click winapp made), so the link
# must go from unfocused (the editor is focused just before) to focused: Chromium focuses
# a link on a mouse click and on UIA Invoke alike, and only if the page got it.
function Invoke-Click([string]$text, [datetime]$deadline, [int]$minWaitMs = 1000) {
    $waitMs = [math]::Max($minWaitMs, [int]($deadline - (Get-Date)).TotalMilliseconds)
    $w = winapp ui wait-for $text -w $script:appWindow -t $waitMs 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0) { Write-Host "  $text not in the UIA tree after $waitMs ms: $($w.Trim())" }
    Set-AppForeground
    winapp ui focus 300 -w $script:appWindow 2>&1 | Out-Null
    winapp ui scroll-into-view $text -w $script:appWindow 2>&1 | Out-Null
    Start-Sleep -Milliseconds 500
    $focusBefore = Get-LinkFocus $text
    $script:clickMark = Get-StderrLineCount $script:stderrPath
    $r = winapp ui click $text -w $script:appWindow 2>&1 | Out-String
    # Matched on text: the ✅ winapp prints is mangled when the console is not UTF-8.
    $ok = $r -match '\bclick on \S+ at \('
    if (-not $ok -and $r -match 'not in the foreground') {
        # Locked screen or foreground lock: UIA Invoke still clicks the link (the page
        # sees a click), just not through the mouse.
        $ok = (winapp ui invoke $text -w $script:appWindow 2>&1 | Out-String) -match 'Invoked'
        if ($ok) { $script:invoked.Add($text) }
    }
    Start-Sleep -Seconds 3
    if (-not $ok) { return "could not click $text" }
    if ($focusBefore -ne 'False') { return "${text}: focus before the click was '$focusBefore', not False (no evidence possible)" }
    $focusAfter = Get-LinkFocus $text
    if ($focusAfter -ne 'True') { return "${text}: click did not reach the page (link focus '$focusAfter')" }
    return ''
}

# The link's UIA HasKeyboardFocus as winapp prints it: 'True', 'False', or what went wrong.
function Get-LinkFocus([string]$text) {
    $p = winapp ui get-property $text -w $script:appWindow -p HasKeyboardFocus -q 2>&1 | Out-String
    if ($p -match 'HasKeyboardFocus:\s*(True|False)') { return $Matches[1] }
    return $p.Trim()
}

# The complete lines the running app has written to stderr so far. The redirect file is
# shared for writing, and log::error writes each line whole (eprint!, unbuffered).
# -1 when it cannot be read: the click's record then fails rather than match any line.
function Get-StderrLineCount([string]$path) {
    try {
        $fs = [IO.File]::Open($path, 'Open', 'Read', 'ReadWrite')
        try { $t = [IO.StreamReader]::new($fs).ReadToEnd() } finally { $fs.Dispose() }
        return ([regex]::Matches($t, "`n")).Count
    } catch { Write-Host "  cannot read ${path}: $_"; return -1 }
}

# A tool's output on one line for a FAIL: its non-blank lines joined, the middle cut out
# beyond 300 chars (the start names the first lost line, the end a traceback's exception).
function Get-Gist([string]$text) {
    $s = @($text -split '\r?\n' | ForEach-Object { $_.Trim() } | Where-Object { $_ }) -join ' | '
    if ($s.Length -gt 300) { return $s.Substring(0, 140) + ' ... ' + $s.Substring($s.Length - 160) }
    return $s
}

$results = [ordered]@{}
foreach ($name in $selected) {
    $c = $cases[$name]
    $fail = [System.Collections.Generic.List[string]]::new()
    $script:invoked = [System.Collections.Generic.List[string]]::new()
    $dir = Join-Path $outRoot $name
    # A leftover that cannot be cleared would share its profile and browser process with
    # the new app (no netlog of its own): the payload fails unlaunched.
    $why = Reset-PayloadDir $exe $repo $outRoot $dir
    if ($why) {
        $results[$name] = "FAIL: cleanup failed (observation broken): $why"
        Write-Host "$name : $($results[$name])"
        continue
    }

    $script:stderrPath = "$dir\stderr.txt"
    $listenerLog = "$dir\listener.txt"; $tcpLog = "$dir\tcp.txt"; $netlog = "$dir\netlog.json"
    # Observers outlive the slowest payload (up to $readyCap waiting for links, then the
    # clicks and the close) and are stopped explicitly below. Their stdout and stderr go to
    # $dir (<name>.out.txt, <name>.err.txt) and are checked there: see "observers" below.
    $observers = [ordered]@{
        listener = Start-Process py -ArgumentList '-I', "$tools\listener.py", $listenerLog, '180' -PassThru -WindowStyle Hidden `
            -RedirectStandardOutput "$dir\listener.out.txt" -RedirectStandardError "$dir\listener.err.txt"
        tcpwatch = Start-Process pwsh -ArgumentList '-NoProfile', '-File', "$tools\tcpwatch.ps1", $tcpLog, '180' -PassThru -WindowStyle Hidden `
            -RedirectStandardOutput "$dir\tcpwatch.out.txt" -RedirectStandardError "$dir\tcpwatch.err.txt"
    }
    # Taking the handle now keeps ExitCode readable once the process has exited.
    foreach ($p in $observers.Values) { if ($p) { [void]$p.Handle } }
    $before = Get-Process | Select-Object -ExpandProperty Id
    $started = Get-Date
    Start-Sleep -Seconds 2

    # Only the app gets the isolated profile (see Start-IsolatedApp).
    $app = Start-IsolatedApp $exe "$repo\tests\security\$name.md" $dir $netlog
    $readyBy = (Get-Date).AddSeconds($readyCap)
    # Every winapp call and the foreground switch target this window, never "MyMDedit".
    $script:appWindow = Get-AppWindow $app $readyBy
    if (-not $script:appWindow) { $fail.Add('no main window (observation broken)') }
    # Time for what opening alone loads (or leaks) before anything is clicked.
    Start-Sleep -Seconds 8

    # Where each click's record may start: the stderr lines already written just before it.
    $marks = [ordered]@{}
    if ($c.clicks) {
        foreach ($t in $c.clicks.Keys) {
            $why = Invoke-Click $t $readyBy
            $marks[$t] = $script:clickMark
            if ($why) { $fail.Add($why) }
        }
    }
    # Optional links may legitimately be absent, so they get a short wait of their own.
    foreach ($t in @($c.optional)) { if ($t) { [void](Invoke-Click $t (Get-Date) 5000) } }
    # Text that must be on the page. Put in an attribute of a tag that FETCHING_TAGS must
    # turn into text, it shows only while that tag is text: an element — a frame included —
    # never shows its attributes. `winapp ui search` matches a substring, ignoring case, of
    # both the UIA Name and the AutomationId (an HTML id): `search fV01` finds FV01, and
    # `search fn-fv` finds the footnote's list item. So no id (nor any other text outside
    # its own tag) may contain a marker: an id holding `fv01` would pass FV01 with the tag
    # an element. The canary host in the same tag (fv01.…) is fine, as it is text only
    # along with the marker. `search`,
    # not `wait-for`: wait-for reported the footnote's FV19 missing (cause unknown) while
    # search, on the same page, found it in the footnote's list item and text. Searched again
    # until $readyBy, as the page may still be handing over its UIA tree; once more at least.
    foreach ($t in @($c.shown)) {
        if (-not $t) { continue }
        do {
            $s = (winapp ui search $t -w $script:appWindow 2>&1 | Out-String) -replace '\e\[[0-9;]*m', ''
            $found = $s -match 'Found [1-9]\d* match'
            if (-not $found) { Start-Sleep -Milliseconds 500 }
        } while (-not $found -and (Get-Date) -lt $readyBy)
        if (-not $found) { $fail.Add("${t}: not shown as text: $($s.Trim())") }
    }
    Start-Sleep -Seconds 4

    $launched = Get-Process | Where-Object { $_.Id -notin $before -and $_.ProcessName -in $launchWatch }
    foreach ($p in $launched) { $fail.Add("started $($p.ProcessName)") }

    # Close normally so the browser process flushes the netlog.
    [void]$app.CloseMainWindow()
    if (-not $app.WaitForExit(15000)) { $app.Kill() }
    Start-Sleep -Seconds 5
    # observers: a watcher that failed to record must not let the payload pass on what it
    # did not see. Either one reports such a failure on stderr, line by line as it happens
    # (tcpwatch: "lost: <line>" for each line it could not write; listener.py: the
    # traceback it dies with), and neither writes anything there otherwise — nor do py -I
    # and pwsh -NoProfile -File themselves. So any stderr fails the payload. One that is
    # already gone before being stopped watched only part of the payload (tcpwatch refuses
    # with exit 2 on stdout, listener.py dies on an exception; both stop at 180 s): that
    # fails too. Stop-Process -Force drops tcpwatch's closing count, which the per-line
    # stderr already covers.
    $early = [ordered]@{}
    foreach ($o in $observers.Keys) {
        $p = $observers[$o]
        if (-not $p) { $fail.Add("${o}: not started (observation broken)"); continue }
        if ($p.HasExited) { $early[$o] = $p.ExitCode } else { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue }
    }
    foreach ($o in $observers.Keys) {
        $p = $observers[$o]
        if (-not $p) { continue }
        # Until it is gone, its stderr file may still be taking a last line.
        if (-not $p.WaitForExit(10000)) { $fail.Add("${o}: still running after Stop-Process (observation broken)") }
        # Missing or unreadable is a failure, not an empty file: a read that gave up quietly
        # would pass whatever the tool reported.
        $texts = @{}
        foreach ($k in 'err', 'out') {
            $f = "$dir\$o.$k.txt"
            try {
                if (-not (Test-Path -LiteralPath $f -PathType Leaf)) { throw 'not found' }
                $fs = [IO.File]::Open($f, 'Open', 'Read', 'ReadWrite')
                try { $texts[$k] = [IO.StreamReader]::new($fs).ReadToEnd() } finally { $fs.Dispose() }
            } catch {
                $fail.Add("${o}: cannot read ${f}: $_ (observation broken)")
            }
        }
        $errText = [string]$texts['err']; $outText = [string]$texts['out']
        if ($early.Contains($o)) {
            $fail.Add("${o}: observation broken: exited before the payload ended (exit $($early[$o])): $(Get-Gist "$outText`n$errText")")
        } elseif ($errText.Length) {
            # Any byte at all, whitespace included; only the summary is trimmed.
            $n = @($errText -split '\r?\n' | Where-Object { $_.Trim() }).Count
            $gist = Get-Gist $errText
            if (-not $gist) { $gist = "$($errText.Length) char(s) of whitespace only" }
            $fail.Add("${o}: observation broken ($n stderr line(s)): $gist")
        }
    }

    # netlog
    $netArgs = @($netlog) + (@($c.netRequire) | Where-Object { $_ } | ForEach-Object { '--allow', $_, '--require', $_ })
    if (Test-Path $netlog) {
        py -I "$tools\check_netlog.py" @netArgs | ForEach-Object { Write-Host $_ }
        if ($LASTEXITCODE -ne 0) { $fail.Add('netlog') }
    } else { $fail.Add('no netlog (observation broken)') }

    # stderr. Read whole: the guard's own cancels and overtaken renders are no longer
    # logged, so nothing routine needs filtering out before the checks below.
    $err = @(Get-Content "$dir\stderr.txt" -ErrorAction SilentlyContinue)
    foreach ($pat in @($c.stderr)) { if ($pat -and -not ($err -match $pat)) { $fail.Add("stderr lacks $pat") } }
    foreach ($pat in @($c.stderrForbid)) { if ($pat) { foreach ($l in $err -match $pat) { $fail.Add("stderr: $l") } } }
    if ($err -match 'panic|PreviewSecurity|安全確認に失敗') { $fail.Add('preview stopped or panicked') }
    # No payload may create a frame: FETCHING_TAGS keeps every frame element out of the
    # page (its outer layer). FrameNavigationStarting still cancels one, but that it was
    # reached at all means the outer layer let a frame through.
    foreach ($l in $err -match 'PreviewFrameNavigationBlocked') { $fail.Add("frame created: $l") }
    # Neither a guard-cancelled navigation nor an overtaken render is worth a record (#52):
    # one here means either is logged again, or the page itself failed to load.
    foreach ($l in $err -match 'PreviewNavigationCompleted') { $fail.Add("stderr: $l") }
    # Each click's own record: a whole line, after the click began, claimed only once —
    # first come, first served in click order. So when one of several same-worded records
    # is missing, the FAIL names the later link: with COPYFORGED's record missing,
    # COPYFORGED takes COPYHOST's line and COPYHOST is the one reported "no record".
    # A click that failed is checked too, so it reports both why and "no record".
    $claimed = [System.Collections.Generic.HashSet[int]]::new()
    foreach ($t in $marks.Keys) {
        $want = $c.clicks[$t]
        if ($want -eq $inRenderer) { continue }
        if ($marks[$t] -lt 0) { $fail.Add("${t}: stderr unreadable before the click"); continue }
        $hit = -1
        for ($i = $marks[$t]; $i -lt $err.Count; $i++) {
            if (-not $claimed.Contains($i) -and $err[$i] -ceq "[MyMDedit] ERROR $want") { $hit = $i; break }
        }
        if ($hit -lt 0) { $fail.Add("${t}: no record '$want'") } else { [void]$claimed.Add($hit) }
    }

    # F16: the preview is InPrivate, so the profile never keeps the document. The page is
    # a data: URI of the whole render; a persistent profile wrote it into History.
    $profileHits = Get-ChildItem "$dir\Local\MyMDedit\WebView2" -Recurse -File -ErrorAction SilentlyContinue |
        Where-Object { [Text.Encoding]::Latin1.GetString([IO.File]::ReadAllBytes($_.FullName)).Contains('data:text/html') }
    foreach ($f in $profileHits) { $fail.Add("document persisted in profile: $($f.Name)") }

    # Downloads
    if ($c.noDownloads) {
        $dl = Get-ChildItem "$env:USERPROFILE\Downloads" -Filter 'mymdedit-*' -ErrorAction SilentlyContinue |
            Where-Object LastWriteTime -gt $started
        foreach ($f in $dl) { $fail.Add("downloaded $($f.Name)") }
    }

    # Local listener: plaintext request bytes never arrive; TLS only from the accepted
    # https image (18440) and the clicked https link's pre-connect (18448, F8).
    if ($c.listener) {
        $lines = Get-Content $listenerLog -ErrorAction SilentlyContinue
        if (-not ($lines -match 'CONNECT port=18440')) { $fail.Add('listener: control 18440 missing (observation broken)') }
        foreach ($l in $lines -match 'DATA') {
            if ($l -match 'tls=False' -or $l -notmatch 'port=184(40|48)') { $fail.Add("listener: $l") }
        }
    }

    # TCP watcher: the only 192.0.2.x connection is the https control image.
    if ($c.tcpRequire) {
        $lines = Get-Content $tcpLog -ErrorAction SilentlyContinue
        if (-not ($lines -match [regex]::Escape("$($c.tcpRequire):443"))) { $fail.Add('tcp: control missing (observation broken)') }
        foreach ($l in $lines) { if ($l -notmatch [regex]::Escape("$($c.tcpRequire):443")) { $fail.Add("tcp: $l") } }
    }

    $how = if ($invoked.Count) { " (UIA Invoke, not mouse: $($invoked -join ', '))" } else { '' }
    $results[$name] = if ($fail.Count) { "FAIL: $($fail -join '; ')$how" } else { "PASS$how" }
    Write-Host "$name : $($results[$name])"
}

Write-Host "`n=== summary"
$results.GetEnumerator() | ForEach-Object { Write-Host ("{0,-18} {1}" -f $_.Key, $_.Value) }
# A pass needs every selected payload to have a result: no FAIL among none is not a pass.
if (-not $results.Count -or $results.Count -ne $selected.Count) {
    Write-Host "FAIL: $($results.Count) of $($selected.Count) selected payloads have a result"
    exit 1
}
exit ([int]($results.Values -match '^FAIL').Count -gt 0)
