<#
.SYNOPSIS
  Standalone P0 test for runner-qt's own daemon (--daemon).
  No runner-qt Release needed. If no local runner-qt.exe is
  found next to the script, the latest successful Windows CI
  artifact is auto-downloaded via the gh CLI (or GH_TOKEN)
  into .\ci-exe\ and used. -ForceDownload always fetches
  fresh; -RunId <id> pins a run; -NoDownload disables.
  The released v0.23.59 exe does NOT contain --daemon; this
  script detects that case and reports it.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File .\p0-daemon-test.ps1
  powershell -ExecutionPolicy Bypass -File .\p0-daemon-test.ps1 -ForceDownload
  powershell -ExecutionPolicy Bypass -File .\p0-daemon-test.ps1 -Exe C:\path\runner-qt.exe -SkipPi
  Output: p0-test-<timestamp>\ folder + .zip next to the script
  (report.txt, events.jsonl, env.txt, daemon stderr/stdout if
  this script started the daemon, local-attach.log tail).
  Send the zip back for analysis.

  What it covers (real daemon, real ConPTY, named-pipe wire):
    connect-or-start daemon, HELLO/WELCOME, ping
    createShell cmd + input echo + output
    resize
    custom startup: cmd /k init.bat (native, no injection)
    OSC 7501 pi-subagents child record -> working/backgroundTasks
      (synthetic record emitted by a .bat; a real pi subagent
       run is NOT covered, it needs a prompt)
    createChat pi starts and produces output (no prompt sent)
    disconnect/reconnect: session retained, snapshot replay
    stop -> resume, rename, archive -> unarchive
  Not covered: GUI rendering, IME, cursor, notifications.

  Safety: only sessions created by this script are stopped /
  deleted. A daemon that was already running is left running.
  A daemon started by this script is shut down at the end
  unless -KeepDaemon is given.
#>
param(
    [string]$Exe = "",
    [switch]$SkipPi,
    [switch]$KeepDaemon,
    [string]$OutDir = "",
    # Auto-download the CI artifact exe when no local exe is found
    # (default on). -NoDownload disables; -ForceDownload always
    # fetches a fresh CI build even if a local exe exists.
    # -RunId pins a specific Actions run; otherwise the latest
    # successful "Windows CI" run on main is used.
    [switch]$NoDownload,
    [switch]$ForceDownload,
    [string]$RunId = ""
)

$ErrorActionPreference = "Continue"

# ---------------- output / report scaffolding ----------------
$stamp = Get-Date -Format "yyyyMMdd-HHmmss"
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
if (-not $OutDir) { $OutDir = Join-Path $scriptDir "p0-test-$stamp" }
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$script:ReportLines = New-Object System.Collections.ArrayList
$script:Results = New-Object System.Collections.ArrayList
$script:EventsPath = Join-Path $OutDir "events.jsonl"
"" | Set-Content -Encoding ascii $script:EventsPath

function Log([string]$msg) {
    $line = "[{0}] {1}" -f (Get-Date -Format "HH:mm:ss.fff"), $msg
    Write-Host $line
    [void]$script:ReportLines.Add($line)
}
function Add-Result([string]$name, [string]$status, [string]$detail) {
    [void]$script:Results.Add([pscustomobject]@{ Name = $name; Status = $status; Detail = $detail })
    Log ("{0,-4} {1} -- {2}" -f $status, $name, $detail)
}
function Save-Report {
    $path = Join-Path $OutDir "report.txt"
    $lines = @()
    $lines += "runner-qt own-daemon P0 standalone test  $stamp"
    $lines += ""
    $lines += "== results =="
    foreach ($r in $script:Results) {
        $lines += ("{0,-4} {1} -- {2}" -f $r.Status, $r.Name, $r.Detail)
    }
    $pass = @($script:Results | Where-Object { $_.Status -eq "PASS" }).Count
    $fail = @($script:Results | Where-Object { $_.Status -eq "FAIL" }).Count
    $skip = @($script:Results | Where-Object { $_.Status -eq "SKIP" }).Count
    $lines += ""
    $lines += "summary: PASS=$pass FAIL=$fail SKIP=$skip"
    $lines += ""
    $lines += "== log =="
    $lines += $script:ReportLines
    $lines | Set-Content -Encoding utf8 $path
}

# ---------------- pipe name (daemon_platform.rs) ----------------
function Get-PipeShortName {
    $homePath = $env:USERPROFILE
    if (-not $homePath) { $homePath = $env:HOME }
    if (-not $homePath) { $homePath = "" }
    $normalized = ($homePath -replace "\\", "/").TrimEnd("/")
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $bytes = [System.Text.Encoding]::UTF8.GetBytes($normalized)
    $digest = $sha.ComputeHash($bytes)
    $hex = -join ($digest[0..5] | ForEach-Object { $_.ToString("x2") })
    return "syrr.RunnerQt.daemon.$hex"
}

# ---------------- frame codec ----------------
# Frame: u32 LE length (= payload + 1), u8 kind, payload.
# HELLO=1 WELCOME=2 CMD=5 EVENT=7 INPUT=13 (daemon_platform.rs)
$script:Client = $null

function New-Client {
    param([string]$PipeName, [int]$TimeoutMs)
    $stream = New-Object System.IO.Pipes.NamedPipeClientStream(
        ".", $PipeName,
        [System.IO.Pipes.PipeDirection]::InOut,
        [System.IO.Pipes.PipeOptions]::Asynchronous)
    $stream.Connect($TimeoutMs)
    return @{
        Stream  = $stream
        Buffer  = New-Object System.Collections.Generic.List[byte]
        Pending = $null
        Chunk   = New-Object byte[] 65536
    }
}
function Send-Frame {
    param($Client, [int]$Kind, [byte[]]$Payload)
    $len = $Payload.Length + 1
    $bytes = New-Object byte[] ($len + 4)
    [BitConverter]::GetBytes([uint32]$len).CopyTo($bytes, 0)
    $bytes[4] = [byte]$Kind
    if ($Payload.Length -gt 0) { $Payload.CopyTo($bytes, 5) }
    $Client.Stream.Write($bytes, 0, $bytes.Length)
    $Client.Stream.Flush()
}
function Send-Json {
    param($Client, [int]$Kind, $Obj)
    $json = $Obj | ConvertTo-Json -Compress -Depth 8
    Send-Frame $Client $Kind ([System.Text.Encoding]::UTF8.GetBytes($json))
}
function Send-Cmd {
    param($Obj)
    if (-not $Obj.ContainsKey("host")) { $Obj["host"] = "local" }
    Log ("CMD " + ($Obj | ConvertTo-Json -Compress -Depth 8))
    Send-Json $script:Client 5 $Obj
}
function Send-Input {
    param([string]$Session, [string]$Text)
    $idBytes = [System.Text.Encoding]::UTF8.GetBytes($Session)
    $data = [System.Text.Encoding]::UTF8.GetBytes($Text)
    $payload = New-Object byte[] (2 + $idBytes.Length + $data.Length)
    [BitConverter]::GetBytes([uint16]$idBytes.Length).CopyTo($payload, 0)
    $idBytes.CopyTo($payload, 2)
    $data.CopyTo($payload, 2 + $idBytes.Length)
    Send-Frame $script:Client 13 $payload
}
# Returns @{Kind; Payload} or $null on timeout. Throws on disconnect.
function Read-Frame {
    param($Client, [int]$TimeoutMs)
    $deadline = [DateTime]::UtcNow.AddMilliseconds($TimeoutMs)
    while ($true) {
        if ($Client.Buffer.Count -ge 4) {
            $len = [BitConverter]::ToUInt32($Client.Buffer.GetRange(0, 4).ToArray(), 0)
            if ($len -lt 1 -or $len -gt 67108864) { throw "invalid frame length $len" }
            if ($Client.Buffer.Count -ge 4 + $len) {
                $kind = $Client.Buffer[4]
                $payload = $Client.Buffer.GetRange(5, $len - 1).ToArray()
                $Client.Buffer.RemoveRange(0, 4 + $len)
                return @{ Kind = [int]$kind; Payload = $payload }
            }
        }
        $remain = [int]($deadline - [DateTime]::UtcNow).TotalMilliseconds
        if ($remain -le 0) { return $null }
        if (-not $Client.Pending) {
            $Client.Pending = $Client.Stream.BeginRead(
                $Client.Chunk, 0, $Client.Chunk.Length, $null, $null)
        }
        if (-not $Client.Pending.AsyncWaitHandle.WaitOne($remain)) { return $null }
        $n = $Client.Stream.EndRead($Client.Pending)
        $Client.Pending = $null
        if ($n -le 0) { throw "daemon disconnected" }
        $Client.Buffer.AddRange([byte[]]$Client.Chunk[0..($n - 1)])
    }
}

# ---------------- event state / waiting ----------------
$script:OutputText = @{}      # session -> accumulated decoded output
$script:LastOverview = $null  # overview object (sessions map etc.)
$script:Welcome = $null

function Record-Event {
    param($Ev)
    # events.jsonl: full event, but output/snapshot data replaced
    # by length + printable preview to keep the file readable.
    $copy = $Ev | ConvertTo-Json -Compress -Depth 8 | ConvertFrom-Json
    if ($copy.PSObject.Properties["data"]) {
        try {
            $raw = [Convert]::FromBase64String([string]$copy.data)
            $text = [System.Text.Encoding]::UTF8.GetString($raw)
            $preview = ($text -replace "[^\x20-\x7E\r\n\t]", ".")
            if ($preview.Length -gt 300) { $preview = $preview.Substring(0, 300) + "..." }
            $copy.data = "<$($raw.Length) bytes> $preview"
            if ($Ev.event -eq "output") {
                $sid = [string]$Ev.session
                if (-not $script:OutputText.ContainsKey($sid)) { $script:OutputText[$sid] = "" }
                $script:OutputText[$sid] += $text
                if ($script:OutputText[$sid].Length -gt 400000) {
                    $script:OutputText[$sid] = $script:OutputText[$sid].Substring(200000)
                }
            }
        } catch { $copy.data = "<undecodable>" }
    }
    ($copy | ConvertTo-Json -Compress -Depth 8) |
        Add-Content -Encoding utf8 $script:EventsPath
    if ($Ev.event -eq "overview") { $script:LastOverview = $Ev.overview }
}
function Get-SessionInfo {
    param([string]$Session)
    if (-not $script:LastOverview) { return $null }
    $prop = $script:LastOverview.sessions.PSObject.Properties[$Session]
    if ($prop) { return $prop.Value }
    return $null
}
# Pump events until $Predicate (scriptblock taking $Ev, may be
# $null on first check) returns true, or timeout. Returns bool.
function Wait-For {
    param([scriptblock]$Predicate, [int]$TimeoutMs, [string]$What)
    if (& $Predicate $null) { return $true }
    $deadline = [DateTime]::UtcNow.AddMilliseconds($TimeoutMs)
    while ([DateTime]::UtcNow -lt $deadline) {
        $remain = [int]($deadline - [DateTime]::UtcNow).TotalMilliseconds
        $frame = Read-Frame $script:Client $remain
        if (-not $frame) { break }
        if ($frame.Kind -ne 7) {
            Log "unexpected frame kind $($frame.Kind) while waiting for $What"
            continue
        }
        $ev = [System.Text.Encoding]::UTF8.GetString($frame.Payload) | ConvertFrom-Json
        Record-Event $ev
        if ($ev.event -eq "error") {
            Log ("EVENT error tag={0} session={1} message={2}" -f $ev.tag, $ev.session, $ev.message)
        }
        if (& $Predicate $ev) { return $true }
    }
    Log "timeout waiting for $What"
    return $false
}
function Connect-Daemon {
    param([string]$PipeName, [int]$TimeoutMs)
    $client = New-Client $PipeName $TimeoutMs
    Send-Json $client 1 @{ client = "p0-test"; version = "p0-test"; protocol = 1 }
    $frame = Read-Frame $client 5000
    if (-not $frame -or $frame.Kind -ne 2) {
        $client.Stream.Dispose()
        throw "no WELCOME from daemon"
    }
    $script:Welcome = [System.Text.Encoding]::UTF8.GetString($frame.Payload) | ConvertFrom-Json
    $script:Client = $client
    # Initial overview follows WELCOME.
    [void](Wait-For { param($ev) $ev -and $ev.event -eq "overview" } 5000 "initial overview")
    return $true
}

# ---------------- auto-download CI exe ----------------
# GitHub Actions artifacts require authentication, so this uses
# the gh CLI (already logged in as the repo owner on dev machines).
# Without gh, set GH_TOKEN and the REST API path is used.
function Get-CIExe {
    param([string]$DestDir)
    $repo = "syrr/runner-qt"
    # Clean the download dir first: a previous run leaves
    # runner-qt-windows.zip behind and gh run download refuses
    # to extract over it ("openat runner-qt-windows.zip: file
    # exists", seen 2027-01-02 on rerun). Only ever delete the
    # dedicated ci-exe dir this script owns; for any other
    # destination remove just the known artifact files.
    if (Test-Path $DestDir) {
        $leaf = Split-Path -Leaf $DestDir.TrimEnd('\', '/')
        try {
            if ($leaf -eq "ci-exe") {
                Remove-Item -Recurse -Force $DestDir -ErrorAction Stop
            } else {
                foreach ($name in @("runner-qt-windows.zip", "artifact.zip",
                                    "runner-qt.exe", "runner-term.exe")) {
                    $stale = Join-Path $DestDir $name
                    if (Test-Path $stale) { Remove-Item -Force $stale -ErrorAction Stop }
                }
            }
            Log "cleaned previous CI download in $DestDir"
        } catch {
            Log "could not clean $DestDir ($($_.Exception.Message)); using a fresh dir"
            $DestDir = "$DestDir-$stamp-$(Get-Random -Maximum 99999)"
        }
        # Locked files (e.g. a daemon still running from the old
        # exe) can survive Remove-Item without throwing; if the
        # zip gh would extract over is still there, sidestep it.
        if (Test-Path (Join-Path $DestDir "runner-qt-windows.zip")) {
            Log "stale runner-qt-windows.zip still present; using a fresh dir"
            $DestDir = "$DestDir-$stamp-$(Get-Random -Maximum 99999)"
        }
    }
    New-Item -ItemType Directory -Force -Path $DestDir | Out-Null
    $gh = Get-Command gh -ErrorAction SilentlyContinue
    if ($gh) {
        $rid = $RunId
        if (-not $rid) {
            Log "finding latest successful Windows CI run via gh..."
            $json = & gh run list -R $repo --workflow "Windows CI" --branch main `
                --status success --limit 5 --json databaseId,headSha,createdAt 2>&1
            if ($LASTEXITCODE -ne 0) { Log "gh run list failed: $json"; return $null }
            $runs = $json | ConvertFrom-Json
            if (-not $runs -or $runs.Count -eq 0) { Log "no successful Windows CI run found"; return $null }
            $rid = [string]$runs[0].databaseId
            Log "latest successful run: $rid sha=$($runs[0].headSha) created=$($runs[0].createdAt)"
        }
        Log "downloading artifact runner-qt-windows from run $rid..."
        & gh run download $rid -R $repo -n runner-qt-windows -D $DestDir 2>&1 |
            ForEach-Object { Log "gh: $_" }
        if ($LASTEXITCODE -ne 0) { Log "gh run download failed (exit $LASTEXITCODE)"; return $null }
    } elseif ($env:GH_TOKEN -or $env:GITHUB_TOKEN) {
        $token = if ($env:GH_TOKEN) { $env:GH_TOKEN } else { $env:GITHUB_TOKEN }
        $headers = @{ Authorization = "Bearer $token"; "User-Agent" = "p0-daemon-test" }
        try {
            if ($RunId) {
                $arts = Invoke-RestMethod -Headers $headers `
                    -Uri "https://api.github.com/repos/$repo/actions/runs/$RunId/artifacts"
            } else {
                $arts = Invoke-RestMethod -Headers $headers `
                    -Uri "https://api.github.com/repos/$repo/actions/artifacts?name=runner-qt-windows&per_page=10"
            }
            $art = $arts.artifacts | Where-Object { -not $_.expired } | Select-Object -First 1
            if (-not $art) { Log "no unexpired runner-qt-windows artifact found"; return $null }
            Log "downloading artifact id=$($art.id) run=$($art.workflow_run.id) created=$($art.created_at)"
            Invoke-WebRequest -Headers $headers -Uri $art.archive_download_url `
                -OutFile (Join-Path $DestDir "artifact.zip")
            Expand-Archive -Path (Join-Path $DestDir "artifact.zip") -DestinationPath $DestDir -Force
        } catch {
            Log "artifact download via API failed: $($_.Exception.Message)"
            return $null
        }
    } else {
        Log "cannot auto-download: gh CLI not found and GH_TOKEN not set."
        Log "Install gh and run 'gh auth login', or download the artifact manually:"
        Log "  gh run download <run-id> -n runner-qt-windows -R $repo"
        return $null
    }
    # Artifact contains runner-qt-windows.zip; unzip it too.
    $inner = Get-ChildItem -Path $DestDir -Filter "runner-qt-windows.zip" -Recurse |
        Select-Object -First 1
    if ($inner) {
        Expand-Archive -Path $inner.FullName -DestinationPath $DestDir -Force
    }
    $found = Get-ChildItem -Path $DestDir -Filter "runner-qt.exe" -Recurse |
        Select-Object -First 1
    if ($found) { return $found.FullName }
    Log "download finished but runner-qt.exe not found under $DestDir"
    return $null
}

# ---------------- locate exe / environment ----------------
$pipeName = Get-PipeShortName
$envLines = @()
$envLines += "date: $(Get-Date -Format o)"
$envLines += "computer: $env:COMPUTERNAME user: $env:USERNAME"
$envLines += "os: $([Environment]::OSVersion.VersionString)"
$envLines += "powershell: $($PSVersionTable.PSVersion)"
$envLines += "pipe: \\.\pipe\$pipeName"
$piCmd = Get-Command pi -ErrorAction SilentlyContinue
if ($piCmd) { $envLines += "pi: $($piCmd.Source)" } else { $envLines += "pi: NOT FOUND in PATH" }

if (-not $Exe -and -not $ForceDownload) {
    foreach ($cand in @(
        (Join-Path $scriptDir "runner-qt.exe"),
        (Join-Path (Get-Location) "runner-qt.exe"),
        (Join-Path $scriptDir "dist\runner-qt.exe"))) {
        if (Test-Path $cand) { $Exe = $cand; break }
    }
}
if ((-not $Exe -or $ForceDownload) -and -not $NoDownload) {
    $ciDir = Join-Path $scriptDir "ci-exe"
    $downloaded = Get-CIExe $ciDir
    if ($downloaded) {
        $Exe = $downloaded
        $envLines += "exe source: CI artifact auto-downloaded to $ciDir"
    }
}
if ($Exe -and (Test-Path $Exe)) {
    $Exe = (Resolve-Path $Exe).Path
    $hash = (Get-FileHash $Exe -Algorithm SHA256).Hash.ToLower()
    $envLines += "exe: $Exe"
    $envLines += "exe sha256: $hash"
    $envLines += "exe size: $((Get-Item $Exe).Length)"
    $envLines += "exe modified: $((Get-Item $Exe).LastWriteTime.ToString('o'))"
} else {
    $envLines += "exe: NOT FOUND (pass -Exe or put script next to runner-qt.exe)"
}
$envLines | Set-Content -Encoding utf8 (Join-Path $OutDir "env.txt")
$envLines | ForEach-Object { Log $_ }

$daemonProc = $null
$startedDaemon = $false
$created = @()   # session ids created by this script
$marker = "P0TEST-" + (Get-Date -Format "HHmmss") + "-" + (Get-Random -Maximum 99999)
Log "marker: $marker"

try {
    # ---- T1 connect or start daemon ----
    $connected = $false
    try { $connected = Connect-Daemon $pipeName 1500 } catch { Log "no daemon answering yet: $($_.Exception.Message)" }
    if (-not $connected) {
        if (-not $Exe -or -not (Test-Path $Exe)) {
            Add-Result "daemon-start" "FAIL" "no daemon running and no exe found; download CI artifact runner-qt-windows, unzip, put script next to runner-qt.exe or pass -Exe"
            throw "no exe"
        }
        Log "starting daemon: $Exe --daemon"
        $daemonProc = Start-Process -FilePath $Exe -ArgumentList "--daemon" -PassThru `
            -WindowStyle Hidden `
            -RedirectStandardOutput (Join-Path $OutDir "daemon-stdout.log") `
            -RedirectStandardError (Join-Path $OutDir "daemon-stderr.log")
        $startedDaemon = $true
        $deadline = [DateTime]::UtcNow.AddSeconds(10)
        while (-not $connected -and [DateTime]::UtcNow -lt $deadline) {
            if ($daemonProc.HasExited) { break }
            Start-Sleep -Milliseconds 300
            try { $connected = Connect-Daemon $pipeName 1000 } catch { }
        }
        if (-not $connected) {
            $exited = $daemonProc.HasExited
            if (-not $exited) { Stop-Process -Id $daemonProc.Id -Force -ErrorAction SilentlyContinue }
            Add-Result "daemon-start" "FAIL" "pipe never answered in 10s (process exited=$exited, killed if still running). Likely the exe predates --daemon (e.g. released v0.23.59); use a CI artifact exe."
            throw "daemon did not start"
        }
    }
    Add-Result "daemon-connect" "PASS" ("welcome pid={0} version={1} host={2} exe={3} startedByScript={4}" -f `
        $script:Welcome.pid, $script:Welcome.version, $script:Welcome.host, $script:Welcome.exe, $startedDaemon)

    # ---- T2 ping ----
    Send-Cmd @{ cmd = "ping" }
    $ok = Wait-For { param($ev) $ev -and $ev.event -eq "result" -and $ev.tag -eq "ping" } 5000 "ping result"
    if ($ok) { Add-Result "ping" "PASS" "result tag=ping" }
    else { Add-Result "ping" "FAIL" "no ping result" }

    # ---- T3 createShell cmd + echo ----
    $cmdId = $null
    Send-Cmd @{ cmd = "createShell"; label = "p0-cmd"; cols = 100; rows = 30 }
    $ok = Wait-For { param($ev)
        if ($ev -and $ev.event -eq "result" -and $ev.tag -eq "startShell") {
            $script:cmdIdTmp = [string]$ev.result.session; return $true
        }
        if ($ev -and $ev.event -eq "error" -and $ev.tag -eq "startShell") {
            $script:cmdIdTmp = ""; return $true
        }
        return $false } 10000 "createShell result"
    $cmdId = $script:cmdIdTmp
    if ($ok -and $cmdId) {
        $created += @{ Id = $cmdId; Kind = "shell" }
        Add-Result "createShell-cmd" "PASS" "session=$cmdId"
    } else {
        Add-Result "createShell-cmd" "FAIL" "no session id (see events.jsonl error)"
        throw "cannot continue without cmd session"
    }
    Send-Cmd @{ cmd = "openSession"; session = $cmdId; cols = 100; rows = 30 }
    $ok = Wait-For { param($ev) $ev -and $ev.event -eq "snapshot" -and $ev.session -eq $cmdId } 5000 "snapshot"
    if ($ok) { Add-Result "openSession-snapshot" "PASS" "snapshot received" }
    else { Add-Result "openSession-snapshot" "FAIL" "no snapshot" }

    # Marker via two env vars: the full marker never appears in
    # any typed line, so it cannot leak into PTY output through
    # input echo or the window-title OSC (Clink/cmd put the
    # command in the title; a caret-escaped marker still showed
    # up there plain and false-passed this test on 2027-01-02
    # while real output bypassed the PTY). Only the expanded
    # echo output line contains the marker.
    $markerA = $marker.Substring(0, 6)
    $markerB = $marker.Substring(6)
    Send-Input $cmdId "set P0M1=$markerA`r`n"
    Send-Input $cmdId "set P0M2=$markerB`r`n"
    Send-Input $cmdId "echo %P0M1%%P0M2%`r`n"
    $ok = Wait-For { param($ev)
        $script:OutputText.ContainsKey($cmdId) -and $script:OutputText[$cmdId].Contains($marker) } 10000 "echo marker output"
    if ($ok) { Add-Result "cmd-input-output" "PASS" "marker seen in PTY output" }
    else { Add-Result "cmd-input-output" "FAIL" "marker not seen in output within 10s" }

    # ---- T4 resize ----
    Send-Cmd @{ cmd = "resize"; session = $cmdId; cols = 120; rows = 40 }
    $ok = Wait-For { param($ev)
        $ev -and $ev.event -eq "resized" -and $ev.session -eq $cmdId -and $ev.cols -eq 120 -and $ev.rows -eq 40 } 5000 "resized event"
    if ($ok) { Add-Result "resize" "PASS" "resized 120x40" }
    else { Add-Result "resize" "FAIL" "no resized event 120x40" }

    # ---- T5 custom startup init.bat ----
    $workDir = Join-Path $OutDir "work"
    New-Item -ItemType Directory -Force -Path $workDir | Out-Null
    $initMarker = "P0INIT-" + $marker
    @("@echo off", "echo $initMarker", "echo CWD=%CD%") |
        Set-Content -Encoding ascii (Join-Path $workDir "init.bat")
    $initId = $null
    Send-Cmd @{ cmd = "createShell"; label = "p0-init"; program = "cmd";
                args = @("/k", "init.bat"); cwd = $workDir; cols = 100; rows = 30 }
    $ok = Wait-For { param($ev)
        if ($ev -and $ev.event -eq "result" -and $ev.tag -eq "startShell" -and $ev.result.session -ne $cmdId) {
            $script:initIdTmp = [string]$ev.result.session; return $true
        }
        if ($ev -and $ev.event -eq "error" -and $ev.tag -eq "startShell") {
            $script:initIdTmp = ""; return $true
        }
        return $false } 10000 "createShell init.bat result"
    $initId = $script:initIdTmp
    if ($ok -and $initId) {
        $created += @{ Id = $initId; Kind = "shell" }
        Send-Cmd @{ cmd = "openSession"; session = $initId; cols = 100; rows = 30 }
        $ok2 = Wait-For { param($ev)
            ($script:OutputText.ContainsKey($initId) -and $script:OutputText[$initId].Contains($initMarker)) -or
            ($ev -and $ev.event -eq "snapshot" -and $ev.session -eq $initId -and
             [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String([string]$ev.data)).Contains($initMarker))
            } 10000 "init.bat marker"
        if ($ok2) { Add-Result "custom-init-bat" "PASS" "cmd /k init.bat ran natively, marker + cwd in output/snapshot (session=$initId)" }
        else { Add-Result "custom-init-bat" "FAIL" "init.bat marker not seen (session=$initId)" }
    } else {
        Add-Result "custom-init-bat" "FAIL" "createShell cmd /k init.bat failed (see events.jsonl)"
    }

    # ---- T6 OSC 7501 subagent child (synthetic, via .bat) ----
    $esc = [char]27; $bel = [char]7
    $oscOn = "@echo off`r`necho ${esc}]7501;state=idle:app=pi${bel}${esc}]7501;state=working:app=pi-subagents:id=subagents/p0test${bel}`r`n"
    $oscOff = "@echo off`r`necho ${esc}]7501;state=done:app=pi-subagents:id=subagents/p0test${bel}`r`n"
    [System.IO.File]::WriteAllText((Join-Path $workDir "osc-on.bat"), $oscOn, [System.Text.Encoding]::ASCII)
    [System.IO.File]::WriteAllText((Join-Path $workDir "osc-off.bat"), $oscOff, [System.Text.Encoding]::ASCII)
    Send-Input $cmdId ("`"$workDir\osc-on.bat`"`r`n")
    $ok = Wait-For { param($ev)
        $info = Get-SessionInfo $cmdId
        $info -and $info.status -eq "working" -and $info.backgroundTasks -ge 1 } 10000 "osc child working"
    if ($ok) { Add-Result "osc-subagent-child" "PASS" "idle root + pi-subagents child -> working, backgroundTasks>=1" }
    else { Add-Result "osc-subagent-child" "FAIL" "status/backgroundTasks did not lift (see overview in events.jsonl; if daemon-stdout.log contains the OSC text, child output bypassed the PTY -- STARTF_USESTDHANDLES regression)" }
    Send-Input $cmdId ("`"$workDir\osc-off.bat`"`r`n")
    $ok = Wait-For { param($ev)
        $info = Get-SessionInfo $cmdId
        $info -and $info.status -eq "idle" -and $info.backgroundTasks -eq 0 } 10000 "osc child done"
    if ($ok) { Add-Result "osc-subagent-done" "PASS" "child done -> idle, backgroundTasks=0" }
    else { Add-Result "osc-subagent-done" "FAIL" "did not return to idle" }

    # ---- T7 pi starts (no prompt) ----
    $piId = $null
    if ($SkipPi) {
        Add-Result "createChat-pi" "SKIP" "-SkipPi given"
    } elseif (-not $piCmd) {
        Add-Result "createChat-pi" "SKIP" "pi not found in PATH on this machine"
    } else {
        Send-Cmd @{ cmd = "createChat"; runtime = "pi"; label = "p0-pi"; cols = 100; rows = 30 }
        $ok = Wait-For { param($ev)
            if ($ev -and $ev.event -eq "result" -and $ev.tag -eq "startChat") {
                $script:piIdTmp = [string]$ev.result.session; return $true
            }
            if ($ev -and $ev.event -eq "error" -and $ev.tag -eq "startChat") {
                $script:piIdTmp = ""; return $true
            }
            return $false } 15000 "createChat pi result"
        $piId = $script:piIdTmp
        if ($ok -and $piId) {
            $created += @{ Id = $piId; Kind = "chat" }
            Send-Cmd @{ cmd = "openSession"; session = $piId; cols = 100; rows = 30 }
            $script:piSnapshotBytes = 0
            $script:piError = ""
            $ok2 = Wait-For { param($ev)
                if ($ev -and $ev.event -eq "snapshot" -and $ev.session -eq $piId) {
                    try { $script:piSnapshotBytes = [Convert]::FromBase64String([string]$ev.data).Length } catch { }
                }
                # Spawn failure (e.g. bare .ps1, os error 193)
                # arrives as an immediate error event: fail
                # fast with its message instead of reporting
                # "no output in 25s".
                if ($ev -and $ev.event -eq "error" -and $ev.session -eq $piId) {
                    $script:piError = [string]$ev.message
                    return $true
                }
                ($script:OutputText.ContainsKey($piId) -and $script:OutputText[$piId].Length -gt 0) -or
                $script:piSnapshotBytes -gt 0
                } 25000 "pi first output"
            $info = Get-SessionInfo $piId
            $status = if ($info) { $info.status } else { "?" }
            if ($script:piError) {
                Add-Result "createChat-pi" "FAIL" "pi session=$piId spawn error: $script:piError"
            } elseif ($ok2 -and ($script:piSnapshotBytes -gt 0 -or $script:OutputText.ContainsKey($piId))) {
                Add-Result "createChat-pi" "PASS" "pi session=$piId produced output (snapshotBytes=$script:piSnapshotBytes), status=$status (no prompt sent; real subagent run not covered)"
            } else {
                Add-Result "createChat-pi" "FAIL" "pi session=$piId no output in 25s, status=$status"
            }
        } else {
            Add-Result "createChat-pi" "FAIL" "createChat pi failed (spawn error in events.jsonl)"
        }
    }

    # ---- T8 disconnect / reconnect retain + replay ----
    Log "disconnecting (simulates GUI exit); sessions must be retained"
    $script:Client.Stream.Dispose()
    $script:Client = $null
    Start-Sleep -Milliseconds 800
    $ok = $false
    try { $ok = Connect-Daemon $pipeName 5000 } catch { Log "reconnect failed: $($_.Exception.Message)" }
    if ($ok) {
        $info = Get-SessionInfo $cmdId
        if ($info -and $info.status -ne "stopped") {
            Add-Result "retain-after-disconnect" "PASS" "cmd session still present, status=$($info.status)"
        } else {
            Add-Result "retain-after-disconnect" "FAIL" "cmd session missing/stopped after reconnect"
        }
        Send-Cmd @{ cmd = "openSession"; session = $cmdId; cols = 100; rows = 30 }
        $ok2 = Wait-For { param($ev)
            $ev -and $ev.event -eq "snapshot" -and $ev.session -eq $cmdId -and
            [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String([string]$ev.data)).Contains($marker)
            } 5000 "snapshot replay marker"
        if ($ok2) { Add-Result "snapshot-replay" "PASS" "reattach snapshot contains earlier marker" }
        else { Add-Result "snapshot-replay" "FAIL" "snapshot missing marker" }
    } else {
        Add-Result "retain-after-disconnect" "FAIL" "could not reconnect to daemon"
        throw "reconnect failed"
    }

    # ---- T9 stop -> resume ----
    Send-Cmd @{ cmd = "stopSession"; session = $cmdId }
    $ok = Wait-For { param($ev)
        $info = Get-SessionInfo $cmdId
        $info -and $info.status -eq "stopped" } 10000 "stopped status"
    if ($ok) { Add-Result "stop" "PASS" "status=stopped" }
    else { Add-Result "stop" "FAIL" "status did not become stopped" }
    Send-Cmd @{ cmd = "resumeSession"; session = $cmdId; cols = 100; rows = 30 }
    $ok = Wait-For { param($ev)
        $ev -and $ev.event -eq "result" -and $ev.tag -eq "resume" } 10000 "resume result"
    if ($ok) {
        Send-Cmd @{ cmd = "openSession"; session = $cmdId; cols = 100; rows = 30 }
        $marker2 = $marker + "-R"
        # Same env-var marker trick as T3 (fresh process: the
        # vars from before stop/resume are gone).
        Send-Input $cmdId "set P0M1=$markerA`r`n"
        Send-Input $cmdId "set P0M2=$markerB`r`n"
        Send-Input $cmdId "echo %P0M1%%P0M2%-R`r`n"
        $ok2 = Wait-For { param($ev)
            $script:OutputText.ContainsKey($cmdId) -and $script:OutputText[$cmdId].Contains($marker2) } 10000 "resume echo"
        if ($ok2) { Add-Result "resume" "PASS" "resumed and echo works" }
        else { Add-Result "resume" "FAIL" "resumed but echo marker not seen" }
    } else { Add-Result "resume" "FAIL" "no resume result" }

    # ---- T10 rename + archive/unarchive (init session) ----
    if ($initId) {
        Send-Cmd @{ cmd = "renameSession"; session = $initId; name = "p0-renamed" }
        $ok = Wait-For { param($ev)
            $info = Get-SessionInfo $initId
            $info -and $info.title -eq "p0-renamed" } 5000 "rename"
        if ($ok) { Add-Result "rename" "PASS" "title updated" }
        else { Add-Result "rename" "FAIL" "title not updated" }
        Send-Cmd @{ cmd = "archiveSession"; session = $initId }
        $ok = Wait-For { param($ev)
            $script:LastOverview -and @($script:LastOverview.archived | Where-Object { $_.session -eq $initId }).Count -ge 1 } 5000 "archived"
        if ($ok) { Add-Result "archive" "PASS" "in archived list" }
        else { Add-Result "archive" "FAIL" "not in archived list" }
        Send-Cmd @{ cmd = "unarchiveSession"; session = $initId }
        $ok = Wait-For { param($ev)
            $info = Get-SessionInfo $initId
            $info -and $info.status -eq "stopped" } 5000 "unarchived"
        if ($ok) { Add-Result "unarchive" "PASS" "back in sessions, stopped" }
        else { Add-Result "unarchive" "FAIL" "not back as stopped" }
    }
}
catch {
    Log "FATAL: $($_.Exception.Message)"
}
finally {
    # ---- cleanup: only sessions this script created ----
    if ($script:Client) {
        foreach ($entry in $created) {
            try {
                Send-Cmd @{ cmd = "stopSession"; session = $entry.Id }
                if ($entry.Kind -eq "shell") {
                    Send-Cmd @{ cmd = "deleteChat"; session = $entry.Id; kind = "shell" }
                } else {
                    Send-Cmd @{ cmd = "archiveSession"; session = $entry.Id }
                }
            } catch { }
        }
        Start-Sleep -Milliseconds 500
        if ($startedDaemon -and -not $KeepDaemon) {
            try {
                Log "shutting down daemon started by this script"
                Send-Cmd @{ cmd = "shutdown" }
                [void](Wait-For { param($ev) $ev -and $ev.event -eq "result" -and $ev.tag -eq "shutdown" } 5000 "shutdown result")
            } catch { Log "shutdown failed: $($_.Exception.Message)" }
        } elseif ($startedDaemon) {
            Log "daemon left running (-KeepDaemon), pid=$($script:Welcome.pid)"
        } else {
            Log "daemon was already running; left untouched"
        }
        try { $script:Client.Stream.Dispose() } catch { }
    }
    if ($daemonProc) {
        Start-Sleep -Milliseconds 500
        $daemonProc.Refresh()
        Log "daemon process exited=$($daemonProc.HasExited)"
    }
    # Collect existing qt diagnostic log tail if present.
    $attachLog = Join-Path $env:APPDATA "syrr\RunnerQt\local-attach.log"
    if (Test-Path $attachLog) {
        Get-Content $attachLog -Tail 200 |
            Set-Content -Encoding utf8 (Join-Path $OutDir "local-attach-tail.log")
        Log "collected local-attach.log tail"
    }
    Save-Report
    $zip = "$OutDir.zip"
    try {
        Compress-Archive -Path $OutDir -DestinationPath $zip -Force
        Write-Host ""
        Write-Host "Done. Send this zip back: $zip"
    } catch {
        Write-Host "Done. Zip failed ($($_.Exception.Message)); send folder: $OutDir"
    }
    Get-Content (Join-Path $OutDir "report.txt") | Select-Object -First 30
}
