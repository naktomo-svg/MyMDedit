param([Parameter(Mandatory)][string]$Out, [Parameter(Mandatory)][int]$Seconds)
# Polls the TCP table in a tight loop and logs each new connection to 192.0.2.0/24
# (TEST-NET-1, the SMB/WebDAV canaries in unc-leak.md). An SMB attempt shows up as a
# SynSent to 192.0.2.N:445 that lingers, since nothing answers. No admin rights needed,
# unlike the DNS cache or Process Monitor.
#
# $Out's folder must exist: a missing one used to fail each Add-Content (a non-terminating
# error) while the watch went on and exited 0 with nothing recorded. It now exits 2 up
# front. A write that fails later (an antivirus lock, say) is retried a few times; if it
# still fails, the line goes to stderr, the watch goes on (later connections are still
# recorded), and the exit code is 1 at the end, so a lost line never ends as a clean 0.
#
# Needs PowerShell 7 (pwsh): Windows PowerShell 5.1 is refused with exit 2, as in
# run-all.ps1 (see there for why this file starts with a UTF-8 BOM).
if ($PSVersionTable.PSVersion.Major -lt 7) {
    Write-Host "tcpwatch.ps1 needs PowerShell 7 (pwsh); this is Windows PowerShell $($PSVersionTable.PSVersion). Nothing watched."
    exit 2
}
$parent = Split-Path -Parent $Out
if ($parent -and -not (Test-Path -LiteralPath $parent -PathType Container)) {
    Write-Host "output folder not found: $parent. Nothing watched."
    exit 2
}
$props = [System.Net.NetworkInformation.IPGlobalProperties]::GetIPGlobalProperties()
$seen = @{}
$failed = 0
$end = (Get-Date).AddSeconds($Seconds)
while ((Get-Date) -lt $end) {
    foreach ($c in $props.GetActiveTcpConnections()) {
        if ($c.RemoteEndPoint.Address.ToString().StartsWith('192.0.2.')) {
            $k = "$($c.LocalEndPoint)->$($c.RemoteEndPoint)"
            if (-not $seen.ContainsKey($k)) {
                $seen[$k] = 1
                $line = "$(Get-Date -Format HH:mm:ss.fff) $($c.RemoteEndPoint) $($c.State)"
                $err = $null
                foreach ($try in 1..3) {
                    try { Add-Content -LiteralPath $Out -Value $line -ErrorAction Stop; $err = $null; break }
                    catch { $err = $_; Start-Sleep -Milliseconds 100 }
                }
                if ($err) {
                    $failed++
                    [Console]::Error.WriteLine("tcpwatch: cannot write to ${Out}: $err; lost: $line")
                }
            }
        }
    }
}
if ($failed) {
    [Console]::Error.WriteLine("tcpwatch: $failed line(s) not written to $Out")
    exit 1
}
