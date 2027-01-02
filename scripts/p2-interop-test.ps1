<#
.SYNOPSIS
  P2 interop test prep for runner-qt's own companion
  client/host. Companion to p0-daemon-test.ps1 (which
  covers the local own daemon only) and
  docs/protocol/06-p2-interop-test.md (the full two-machine
  + Runner15 checklist this script implements the
  automatable half of).

  Roles:
    -Role Client (default): run on the client machine.
      Talks to the local own daemon over its named pipe
      (same wire as p0-daemon-test.ps1) and drives the
      P2 companion client with rq JSON commands addressed
      host=<fingerprint>: setRemoteBackend own,
      refreshNodes (directory), pair (PIN, relay only),
      connect, overview, fetchCatalog, createShell,
      openSession/attach, input echo + latency samples,
      resize/takeControl, createChat pi, stop/resume,
      rename, archive (chat), disconnect/reconnect +
      snapshot replay. Only sessions this script created
      are stopped/archived/deleted.
    -Role Host: run on the host machine. Collects env,
      checks the own daemon pipe + direct listen port,
      then (with -Guided) walks the operator through
      enrollment/PIN/companion settings, pairing approval,
      Runner15 and sleep/wake steps with timestamps.
    -Role CollectOnly: env + log collection + report zip,
      no pipe commands except an optional ping.

  Direct vs relay: there is no script-level route-force
  command. Isolate the route by network/host config
  (see 06 doc: relay-only = direct disabled or LAN
  unreachable; direct-only = WAN/hub unreachable after
  pairing + endpoint learning), re-run per route with
  -Label relay / -Label direct, and pass -ExpectRoute
  so the script FAILs if the welcome/hostState route is
  not the one under test.

.EXAMPLE
  # Client, relay route, pair first if needed (PIN prompted,
  # never logged), guided Runner15/GUI steps interleaved:
  powershell -ExecutionPolicy Bypass -File .\p2-interop-test.ps1 `
      -HostName HP -Label relay -ExpectRoute relay -Pair -Guided

  # Client, direct route (same host, WAN off / hub blocked):
  powershell -ExecutionPolicy Bypass -File .\p2-interop-test.ps1 `
      -HostFingerprint "300c 9c96 03b9 2a4b 39ed" `
      -Label direct -ExpectRoute lan

  # Host machine, while the client runs the above:
  powershell -ExecutionPolicy Bypass -File .\p2-interop-test.ps1 `
      -Role Host -Label relay -Guided

  Output: p2-test-<role>-<label>-<timestamp>\ folder + .zip
  next to the script (report.txt, checklist.md, env.txt,
  events.jsonl redacted, timings in report, log tails).
  Send the zip(s) back: one per machine per route.

  Safety / redaction:
    - identity-store.json is NEVER read or collected
      (it holds plaintext secrets); only existence, size
      and mtime are recorded.
    - PIN is prompted as a secure string, sent once in
      the pair command, cleared, and redacted from every
      log/event line. Credential-shaped strings (rhc_...)
      and pairing-link k= secrets are redacted too.
    - A daemon already running is left running. A daemon
      started by -StartDaemon is also left running
      (shutdown would kill its sessions); its pid is in
      the report. Stop it from Settings if wanted.
    - Close the runner-qt GUI on the client machine, or
      set its remote backend to own first: script + GUI
      both attached is fine for script-created sessions,
      but a GUI still on delegate means two clients and
      duplicate notifications/controller fights on
      GUI-opened sessions.
#>
param(
    [ValidateSet("Client", "Host", "CollectOnly")]
    [string]$Role = "Client",
    # Target host: fingerprint (grouped or compact hex)
    # wins; otherwise a unique directory name match.
    [string]$HostFingerprint = "",
    [string]$HostName = "",
    # Free-form run label baked into the output name:
    # relay / direct / hp-relay / ios15-host ...
    [string]$Label = "run",
    # lan | tailscale | relay | "" (record only)
    [string]$ExpectRoute = "",
    [switch]$Pair,
    [switch]$Guided,
    [switch]$SkipPi,
    [switch]$SkipCatalog,
    [int]$LatencySamples = 5,
    # Seconds to wait for an idle-ping latency event
    # (companion ping fires after ~15 s idle). 0 = skip.
    [int]$LatencyWaitSec = 0,
    [string]$Exe = "",
    [switch]$StartDaemon,
    # Host role: direct listen port to probe locally.
    [int]$DirectPort = 41920,
    [string]$OutDir = ""
)

$ErrorActionPreference = "Continue"

# ---------------- output / report scaffolding ----------------
$stamp = Get-Date -Format "yyyyMMdd-HHmmss"
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$safeLabel = ($Label -replace "[^A-Za-z0-9._-]", "-")
if (-not $OutDir) {
    $OutDir = Join-Path $scriptDir ("p2-test-{0}-{1}-{2}" -f $Role.ToLower(), $safeLabel, $stamp)
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$script:ReportLines = New-Object System.Collections.ArrayList
$script:Results = New-Object System.Collections.ArrayList
$script:Timings = New-Object System.Collections.ArrayList
$script:GuidedAnswers = New-Object System.Collections.ArrayList
$script:EventsPath = Join-Path $OutDir "events.jsonl"
"" | Set-Content -Encoding ascii $script:EventsPath

function Protect-Text([string]$Text) {
    if (-not $Text) { return $Text }
    $t = $Text -replace "rhc_[A-Za-z0-9_-]+", "rhc_<redacted>"
    $t = $t -replace '("pin"\s*:\s*")[^"]*(")', '$1<redacted>$2'
    $t = $t -replace "([?&]k=)[^&\s""]+", '$1<redacted>'
    $t = $t -replace "(deviceCode[^A-Za-z0-9_-]+)[A-Za-z0-9_-]{8,}", '$1<redacted>'
    return $t
}
function Log([string]$msg) {
    $line = "[{0}] {1}" -f (Get-Date -Format "HH:mm:ss.fff"), (Protect-Text $msg)
    Write-Host $line
    [void]$script:ReportLines.Add($line)
}
function Add-Result([string]$name, [string]$status, [string]$detail) {
    [void]$script:Results.Add([pscustomobject]@{ Name = $name; Status = $status; Detail = (Protect-Text $detail) })
    Log ("{0,-4} {1} -- {2}" -f $status, $name, $detail)
}
function Add-Timing([string]$name, [double]$ms, [string]$detail) {
    [void]$script:Timings.Add([pscustomobject]@{ Name = $name; Ms = [math]::Round($ms, 1); Detail = $detail })
    Log ("TIME {0} {1}ms {2}" -f $name, [math]::Round($ms, 1), $detail)
}
function Ask-Guided([string]$id, [string]$prompt) {
    # Guided manual step: operator does it in GUI / on
    # Runner15, answers y (pass) / n (fail) / s (skip)
    # plus an optional note. Recorded in checklist.md and
    # as a result row. Non-guided runs just log the step;
    # the checklist file still carries it as a checkbox.
    if (-not $Guided) {
        Log "GUIDED (not asked, see checklist.md) $id -- $prompt"
        return
    }
    Write-Host ""
    Write-Host "== MANUAL STEP $id =="
    Write-Host $prompt
    $answer = ""
    try { $answer = Read-Host "Result [y=pass / n=fail / s=skip]" } catch { $answer = "s" }
    $note = ""
    try { $note = Read-Host "Note (optional, Enter to skip)" } catch { }
    $status = switch -Regex ($answer.Trim().ToLower()) {
        "^y" { "PASS" }
        "^n" { "FAIL" }
        default { "SKIP" }
    }
    [void]$script:GuidedAnswers.Add([pscustomobject]@{
        Id = $id; Status = $status; Note = (Protect-Text $note)
        At = (Get-Date -Format "HH:mm:ss") })
    Add-Result "guided-$id" $status $note
}

# ---------------- pipe wire (same as p0 script) ----------------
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
    # Log a redacted copy; the wire copy is untouched.
    Log ("CMD " + ($Obj | ConvertTo-Json -Compress -Depth 8))
    Send-Json $script:Client 5 $Obj
}
function Send-RemoteInput {
    param([string]$HostFp, [string]$Session, [string]$Text)
    # Remote INPUT frames encode session as
    # "host<US>session" (own_client input_key).
    $key = $HostFp + [char]0x1f + $Session
    $idBytes = [System.Text.Encoding]::UTF8.GetBytes($key)
    $data = [System.Text.Encoding]::UTF8.GetBytes($Text)
    $payload = New-Object byte[] (2 + $idBytes.Length + $data.Length)
    [BitConverter]::GetBytes([uint16]$idBytes.Length).CopyTo($payload, 0)
    $idBytes.CopyTo($payload, 2)
    $data.CopyTo($payload, 2 + $idBytes.Length)
    Send-Frame $script:Client 13 $payload
}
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

# ---------------- event state ----------------
$script:OutputText = @{}        # "host|session" -> text
$script:SnapshotText = @{}      # "host|session" -> last snapshot text
$script:OverviewByHost = @{}    # host -> overview object
$script:LastNodes = $null
$script:WelcomeByHost = @{}
$script:HostStateByHost = @{}
$script:Welcome = $null         # daemon pipe welcome

function Record-Event {
    param($Ev)
    $copy = $Ev | ConvertTo-Json -Compress -Depth 10 | ConvertFrom-Json
    if ($copy.PSObject.Properties["data"] -and $copy.data -is [string]) {
        try {
            $raw = [Convert]::FromBase64String([string]$copy.data)
            $text = [System.Text.Encoding]::UTF8.GetString($raw)
            $preview = ($text -replace "[^\x20-\x7E\r\n\t]", ".")
            if ($preview.Length -gt 300) { $preview = $preview.Substring(0, 300) + "..." }
            $copy.data = "<$($raw.Length) bytes> $preview"
            $key = "{0}|{1}" -f $Ev.host, $Ev.session
            if ($Ev.event -eq "output") {
                if (-not $script:OutputText.ContainsKey($key)) { $script:OutputText[$key] = "" }
                $script:OutputText[$key] += $text
                if ($script:OutputText[$key].Length -gt 400000) {
                    $script:OutputText[$key] = $script:OutputText[$key].Substring(200000)
                }
            }
            if ($Ev.event -eq "snapshot") { $script:SnapshotText[$key] = $text }
        } catch { $copy.data = "<undecodable>" }
    }
    (Protect-Text ($copy | ConvertTo-Json -Compress -Depth 10)) |
        Add-Content -Encoding utf8 $script:EventsPath
    switch ($Ev.event) {
        "overview"  { $script:OverviewByHost[[string]$Ev.host] = $Ev.overview }
        "nodes"     { $script:LastNodes = $Ev }
        "welcome"   { if ($Ev.host -and $Ev.host -ne "local") { $script:WelcomeByHost[[string]$Ev.host] = $Ev } }
        "hostState" { $script:HostStateByHost[[string]$Ev.host] = $Ev }
    }
    if ($Ev.event -eq "error") {
        Log ("EVENT error host={0} tag={1} code={2} session={3} message={4}" -f `
            $Ev.host, $Ev.tag, $Ev.code, $Ev.session, $Ev.message)
    }
}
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
        if (& $Predicate $ev) { return $true }
    }
    Log "timeout waiting for $What"
    return $false
}
# Pump events for a fixed window (latency/idle observation).
function Pump-For {
    param([int]$TimeoutMs, [string]$What)
    [void](Wait-For { param($ev) $false } $TimeoutMs $What)
}
function Connect-Daemon {
    param([string]$PipeName, [int]$TimeoutMs)
    $client = New-Client $PipeName $TimeoutMs
    Send-Json $client 1 @{ client = "p2-interop-test"; version = "p2-interop-test"; protocol = 1 }
    $frame = Read-Frame $client 5000
    if (-not $frame -or $frame.Kind -ne 2) {
        $client.Stream.Dispose()
        throw "no WELCOME from daemon"
    }
    $script:Welcome = [System.Text.Encoding]::UTF8.GetString($frame.Payload) | ConvertFrom-Json
    $script:Client = $client
    [void](Wait-For { param($ev) $ev -and $ev.event -eq "overview" -and $ev.host -eq "local" } 5000 "initial local overview")
    return $true
}
function Get-RemoteSession {
    param([string]$HostFp, [string]$Session)
    $ov = $script:OverviewByHost[$HostFp]
    if (-not $ov -or -not $ov.sessions) { return $null }
    if ($ov.sessions -is [System.Array]) {
        return @($ov.sessions | Where-Object { $_.id -eq $Session -or $_.session -eq $Session }) | Select-Object -First 1
    }
    $prop = $ov.sessions.PSObject.Properties[$Session]
    if ($prop) { return $prop.Value }
    return $null
}
function Test-Archived {
    param([string]$HostFp, [string]$Session)
    $ov = $script:OverviewByHost[$HostFp]
    if (-not $ov) { return $false }
    if ($ov.archived) {
        if (@($ov.archived | Where-Object { $_.session -eq $Session -or $_.id -eq $Session }).Count -ge 1) { return $true }
    }
    $info = Get-RemoteSession $HostFp $Session
    if (-not $info) { return $true }   # gone from sessions = archived/closed
    return ($info.status -eq "archived")
}
function Format-Fingerprint([string]$Fp) {
    $compact = ($Fp -replace "[^0-9a-fA-F]", "").ToLower()
    if ($compact.Length -ne 20) { return $Fp.Trim() }
    return (($compact -split "(....)" | Where-Object { $_ }) -join " ")
}

# ---------------- environment collection ----------------
function Collect-Env {
    $lines = @()
    $lines += "date: $(Get-Date -Format o)"
    $lines += "role: $Role label: $Label expectRoute: $ExpectRoute"
    $lines += "computer: $env:COMPUTERNAME user: $env:USERNAME"
    $lines += "os: $([Environment]::OSVersion.VersionString)"
    $lines += "powershell: $($PSVersionTable.PSVersion)"
    $lines += "pipe: \\.\pipe\$(Get-PipeShortName)"
    foreach ($name in @("RQ_COMPANION", "RQ_COMPANION_DIRECT", "RQ_IDENTITY_DIR")) {
        $v = [Environment]::GetEnvironmentVariable($name)
        $lines += "env $name`: $(if ($v) { $v } else { '(unset)' })"
    }
    $piCmd = Get-Command pi -ErrorAction SilentlyContinue
    $lines += "pi: $(if ($piCmd) { $piCmd.Source } else { 'NOT FOUND in PATH' })"
    try {
        $addrs = Get-NetIPAddress -AddressFamily IPv4 -ErrorAction Stop |
            Where-Object { $_.IPAddress -notlike "169.254.*" } |
            ForEach-Object { "$($_.InterfaceAlias)=$($_.IPAddress)/$($_.PrefixLength)" }
        $lines += "ipv4: $($addrs -join '; ')"
    } catch { $lines += "ipv4: (Get-NetIPAddress failed: $($_.Exception.Message))" }
    try {
        $procs = Get-Process runner-qt -ErrorAction Stop |
            ForEach-Object { "pid=$($_.Id) start=$($_.StartTime.ToString('o')) path=$($_.Path)" }
        $lines += "runner-qt processes: $($procs -join '; ')"
    } catch { $lines += "runner-qt processes: none found" }
    try {
        $listen = Get-NetTCPConnection -State Listen -ErrorAction Stop |
            Where-Object { $_.LocalPort -eq $DirectPort } |
            ForEach-Object { "$($_.LocalAddress):$($_.LocalPort) pid=$($_.OwningProcess)" }
        $lines += "direct port $DirectPort listening: $(if ($listen) { $listen -join '; ' } else { 'no' })"
    } catch { $lines += "direct port $DirectPort listening: (query failed: $($_.Exception.Message))" }

    # Exe identity: both machines should run the same CI
    # artifact; hash is the cross-machine comparison key.
    $exePath = $Exe
    if (-not $exePath) {
        foreach ($cand in @((Join-Path $scriptDir "runner-qt.exe"),
                            (Join-Path (Get-Location) "runner-qt.exe"),
                            (Join-Path $scriptDir "ci-exe\runner-qt.exe"))) {
            if (Test-Path $cand) { $exePath = $cand; break }
        }
    }
    if ($exePath -and (Test-Path $exePath)) {
        $exePath = (Resolve-Path $exePath).Path
        $lines += "exe: $exePath"
        $lines += "exe sha256: $((Get-FileHash $exePath -Algorithm SHA256).Hash.ToLower())"
        $lines += "exe size: $((Get-Item $exePath).Length) modified: $((Get-Item $exePath).LastWriteTime.ToString('o'))"
        $script:ResolvedExe = $exePath
    } else {
        $lines += "exe: NOT FOUND next to script (pass -Exe; hash unverified)"
    }

    $appData = $env:APPDATA
    $statePath = Join-Path $appData "RunnerQt\state.json"
    if (Test-Path $statePath) {
        try {
            $st = Get-Content $statePath -Raw | ConvertFrom-Json
            $lines += "state.json: backend=$($st.backend) remote_backend=$($st.remote_backend) local_enabled=$($st.local_enabled) companion_enabled=$($st.companion_enabled) companion_direct=$($st.companion_direct)"
        } catch { $lines += "state.json: present but unparsable ($($_.Exception.Message))" }
    } else { $lines += "state.json: absent (defaults: official/official, companion off)" }

    $storeDir = if ($env:RQ_IDENTITY_DIR) { $env:RQ_IDENTITY_DIR } else { Join-Path $appData "RunnerQt" }
    $lines += "identity dir: $storeDir"
    # NEVER read identity-store.json: plaintext secrets.
    foreach ($name in @("identity-store.json", "identity-store.json.bak",
                        "remote-computers.json", "sessions.json")) {
        $p = Join-Path $storeDir $name
        if (Test-Path $p) {
            $item = Get-Item $p
            $lines += "$name`: present size=$($item.Length) modified=$($item.LastWriteTime.ToString('o'))"
        } else { $lines += "$name`: absent" }
    }
    $rcPath = Join-Path $storeDir "remote-computers.json"
    if (Test-Path $rcPath) {
        try {
            $rc = Get-Content $rcPath -Raw | ConvertFrom-Json
            foreach ($row in @($rc.computers)) {
                $lan = if ($row.lan.endpoint) { "$($row.lan.endpoint.address):$($row.lan.endpoint.port) auto=$($row.lan.autoLearned)" } else { "-" }
                $ts  = if ($row.tailscale.endpoint) { "$($row.tailscale.endpoint.address):$($row.tailscale.endpoint.port) auto=$($row.tailscale.autoLearned)" } else { "-" }
                $lines += "remote-computer: fp=$($row.fingerprint) name=$($row.name) lan=$lan tailscale=$ts relayHostId=$($row.relayHostId) routeOverride=$(if ($row.routeOverride) { ($row.routeOverride.order -join '>') } else { '-' })"
            }
        } catch { $lines += "remote-computers.json: unparsable ($($_.Exception.Message))" }
    }
    $sessPath = Join-Path $storeDir "sessions.json"
    if (Test-Path $sessPath) {
        try {
            $sess = Get-Content $sessPath -Raw | ConvertFrom-Json
            $lines += "sessions.json: $(@($sess.sessions).Count) persisted session rows (titles/cwd not collected)"
        } catch { $lines += "sessions.json: unparsable ($($_.Exception.Message))" }
    }
    return $lines
}
function Collect-Logs([string]$Suffix) {
    $attachLog = Join-Path $env:APPDATA "syrr\RunnerQt\local-attach.log"
    if (Test-Path $attachLog) {
        Get-Content $attachLog -Tail 300 | ForEach-Object { Protect-Text $_ } |
            Set-Content -Encoding utf8 (Join-Path $OutDir "local-attach-tail$Suffix.log")
        Log "collected local-attach.log tail ($Suffix)"
    }
}

# ---------------- checklist file ----------------
function Write-Checklist {
    $path = Join-Path $OutDir "checklist.md"
    $lines = @()
    $lines += "# P2 interop checklist -- $Role / $Label / $stamp"
    $lines += ""
    $lines += "Full procedure: docs/protocol/06-p2-interop-test.md."
    $lines += "Tick each box or record the guided answer; a box left"
    $lines += "unticked is UNVERIFIED, not passed."
    $lines += ""
    $lines += "## Setup (both machines)"
    $lines += "- [ ] Same CI artifact exe on both machines (sha256 in env.txt matches)"
    $lines += "- [ ] Host: own daemon running, companion enabled, direct address set or relay-only noted"
    $lines += "- [ ] Host: enrolled (relay runs) / not enrolled (direct-only runs), PIN set on host (value never written here)"
    $lines += "- [ ] Client: GUI closed or remote backend = own; delegate baseline noted separately"
    $lines += "- [ ] Route isolation for this run recorded (relay-only / direct-only / race) + ExpectRoute"
    $lines += ""
    $lines += "## Client automated (script results in report.txt)"
    foreach ($n in @("directory", "pair-or-connect", "welcome-route", "overview",
                     "catalog", "createShell", "attach-snapshot", "input-output",
                     "resize-takeControl", "createChat-pi", "stop-resume",
                     "rename", "archive", "disconnect-reconnect", "latency")) {
        $lines += "- [ ] $n"
    }
    $lines += ""
    $lines += "## Manual GUI (client machine)"
    $lines += "- [ ] Node list: host name/online/paired/route/latency correct, no duplicate self node"
    $lines += "- [ ] Open remote cmd + pi tabs: rendering, IME, paste, Ctrl+C, selection/copy"
    $lines += "- [ ] Controller banner when host GUI / phone takes size; take-back works"
    $lines += "- [ ] Status colours + notifications: working/needsYou/idle, no duplicates vs delegate"
    $lines += "- [ ] HP directory: node open + new-session picker/catalog timing (see 06 doc HP section)"
    $lines += ""
    $lines += "## Runner15 iOS (against own host, then official host if available)"
    $lines += "- [ ] Pair by PIN over relay (link pairing: record result, host-side may reject)"
    $lines += "- [ ] Overview: sessions/status match host GUI; empty missions/projects noted as degradation"
    $lines += "- [ ] Attach pi + cmd: snapshot correct (alt-screen redraw noted), input, resize/rotate"
    $lines += "- [ ] Create pi/cmd from phone, stop/resume/archive from phone"
    $lines += "- [ ] Airplane-mode disconnect, reconnect: overview + reattach, no duplicate sessions"
    $lines += "- [ ] Notifications on status change; badge clears after viewing"
    $lines += ""
    $lines += "## Disconnect / lifecycle"
    $lines += "- [ ] Client network drop (Wi-Fi off 30 s) -> reconnect, sessions retained, snapshot replay"
    $lines += "- [ ] Host sleep/wake -> presence + channel recovery, timing noted"
    $lines += "- [ ] Host daemon restart -> client reconnects; local sessions listed stopped/resumable"
    $lines += "- [ ] Client GUI exit/reopen -> tabs restore, remote reattach, no controller fight"
    $lines += "- [ ] Wrong PIN once -> wrongPin, then correct PIN still pairs (do NOT test 5x lockout casually)"
    $lines += "- [ ] Unpair on client -> needsPin again; host trust row remains (revoke on host if UI exists)"
    $lines += ""
    if ($script:GuidedAnswers.Count -gt 0) {
        $lines += "## Guided answers recorded by script"
        foreach ($g in $script:GuidedAnswers) {
            $lines += "- $($g.At) $($g.Id): $($g.Status) $($g.Note)"
        }
        $lines += ""
    }
    $lines | Set-Content -Encoding utf8 $path
}
function Save-Report {
    $path = Join-Path $OutDir "report.txt"
    $lines = @()
    $lines += "runner-qt P2 interop test  role=$Role label=$Label  $stamp"
    $lines += ""
    $lines += "== results =="
    foreach ($r in $script:Results) { $lines += ("{0,-4} {1} -- {2}" -f $r.Status, $r.Name, $r.Detail) }
    $pass = @($script:Results | Where-Object { $_.Status -eq "PASS" }).Count
    $fail = @($script:Results | Where-Object { $_.Status -eq "FAIL" }).Count
    $skip = @($script:Results | Where-Object { $_.Status -eq "SKIP" }).Count
    $lines += ""
    $lines += "summary: PASS=$pass FAIL=$fail SKIP=$skip"
    if ($script:Timings.Count -gt 0) {
        $lines += ""
        $lines += "== timings (ms) =="
        foreach ($t in $script:Timings) { $lines += ("{0} {1} {2}" -f $t.Name, $t.Ms, $t.Detail) }
    }
    $lines += ""
    $lines += "== log =="
    $lines += $script:ReportLines
    $lines | Set-Content -Encoding utf8 $path
    return $fail
}

# ---------------- main ----------------
$pipeName = Get-PipeShortName
$envLines = Collect-Env
$envLines | Set-Content -Encoding utf8 (Join-Path $OutDir "env.txt")
$envLines | ForEach-Object { Log $_ }
Collect-Logs "-start"

$created = @()   # @{Id; Kind} remote sessions created here
$hostFp = ""
$daemonProc = $null
$exitCode = 0

try {
    if ($Role -eq "CollectOnly") {
        Add-Result "collect-only" "PASS" "env + logs collected; no pipe commands sent"
        Ask-Guided "collect-note" "Note anything unusual about this machine/run in the note field."
    }
    else {
        # ---- connect to local own daemon (connect-or-start) ----
        $connected = $false
        try { $connected = Connect-Daemon $pipeName 1500 } catch { Log "no daemon answering yet: $($_.Exception.Message)" }
        if (-not $connected -and $StartDaemon) {
            if (-not $script:ResolvedExe) {
                Add-Result "daemon-start" "FAIL" "-StartDaemon given but no exe found; pass -Exe"
                throw "no exe"
            }
            Log "starting daemon: $($script:ResolvedExe) --daemon (left running afterwards)"
            $daemonProc = Start-Process -FilePath $script:ResolvedExe -ArgumentList "--daemon" -PassThru `
                -WindowStyle Hidden `
                -RedirectStandardOutput (Join-Path $OutDir "daemon-stdout.log") `
                -RedirectStandardError (Join-Path $OutDir "daemon-stderr.log")
            $deadline = [DateTime]::UtcNow.AddSeconds(10)
            while (-not $connected -and [DateTime]::UtcNow -lt $deadline) {
                if ($daemonProc.HasExited) { break }
                Start-Sleep -Milliseconds 300
                try { $connected = Connect-Daemon $pipeName 1000 } catch { }
            }
        }
        if (-not $connected) {
            Add-Result "daemon-connect" "FAIL" "own daemon pipe did not answer. Start runner-qt (own backend) or re-run with -StartDaemon -Exe <path>. Note: companion/remote settings are read at daemon start; restart the daemon after changing them."
            throw "daemon not reachable"
        }
        Add-Result "daemon-connect" "PASS" ("welcome pid={0} version={1} versionMismatch={2} startedByScript={3}" -f `
            $script:Welcome.pid, $script:Welcome.version, $script:Welcome.versionMismatch, [bool]$daemonProc)
        Send-Cmd @{ cmd = "ping"; host = "local" }
        $ok = Wait-For { param($ev) $ev -and $ev.event -eq "result" -and $ev.tag -eq "ping" } 5000 "ping result"
        if ($ok) { Add-Result "ping" "PASS" "local daemon ping" } else { Add-Result "ping" "FAIL" "no ping result" }
    }

    if ($Role -eq "Host") {
        $localOv = $script:OverviewByHost["local"]
        $count = 0
        if ($localOv -and $localOv.sessions) {
            $count = if ($localOv.sessions -is [System.Array]) { @($localOv.sessions).Count }
                     else { @($localOv.sessions.PSObject.Properties).Count }
        }
        Add-Result "host-local-overview" "PASS" "local sessions visible to companion host: $count"
        try {
            $tcp = New-Object System.Net.Sockets.TcpClient
            $iar = $tcp.BeginConnect("127.0.0.1", $DirectPort, $null, $null)
            $open = $iar.AsyncWaitHandle.WaitOne(1500) -and $tcp.Connected
            $tcp.Close()
            if ($open) { Add-Result "host-direct-listen" "PASS" "127.0.0.1:$DirectPort accepts TCP (bind address may still be LAN-only; check env.txt)" }
            else { Add-Result "host-direct-listen" "SKIP" "127.0.0.1:$DirectPort not reachable; direct may be off or bound to a LAN/Tailscale address only" }
        } catch { Add-Result "host-direct-listen" "SKIP" "probe failed: $($_.Exception.Message)" }
        Ask-Guided "host-settings" "In Settings -> account confirm: companion host enabled, direct address as intended for this run, enrollment state (enrolled account/host name or not enrolled), PIN set. Note the values (NOT the PIN)."
        Ask-Guided "host-firewall" "If Windows Firewall prompted for runner-qt, note allow/deny and network profile. No prompt is also a result."
        Ask-Guided "host-pair-approve" "While the client pairs/connects: does this host show the new device / connection? Note device name shown."
        Ask-Guided "host-runner15" "Runner15: pair/connect to THIS host, overview, attach pi+cmd, input, rotate/resize, create+stop a session, airplane-mode reconnect. Note each failure verbatim."
        Ask-Guided "host-sleep-wake" "Sleep this host 1 min, wake it. Note time for client/phone to show online again and whether attach recovered."
        Ask-Guided "host-daemon-restart" "Restart the own daemon (Settings). Note client reconnect behaviour and local session list (stopped/resumable expected)."
    }

    if ($Role -eq "Client") {
        # ---- start own companion client in the daemon ----
        Send-Cmd @{ cmd = "setRemoteBackend"; host = ""; backend = "own" }
        $script:backendError = ""
        $ok = Wait-For { param($ev)
            if ($ev -and $ev.event -eq "result" -and $ev.tag -eq "setRemoteBackend") { return $true }
            if ($ev -and $ev.event -eq "error" -and $ev.tag -eq "setRemoteBackend") {
                $script:backendError = [string]$ev.message; return $true }
            return $false } 10000 "setRemoteBackend result"
        if ($ok -and -not $script:backendError) {
            Add-Result "setRemoteBackend-own" "PASS" "daemon companion client running (runtime switch; persisted GUI setting unchanged)"
        } else {
            Add-Result "setRemoteBackend-own" "FAIL" "could not start own remote backend: $script:backendError"
            throw "remote backend unavailable"
        }

        # ---- directory ----
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        Send-Cmd @{ cmd = "refreshNodes"; host = "" }
        $ok = Wait-For { param($ev) $ev -and $ev.event -eq "nodes" } 30000 "nodes directory"
        $sw.Stop()
        if (-not $ok) {
            Add-Result "directory" "FAIL" "no nodes event in 30s (enrollment credential missing? hub unreachable? see events.jsonl)"
            throw "no directory"
        }
        Add-Timing "directory-refresh" $sw.Elapsed.TotalMilliseconds "refreshNodes -> nodes"
        $nodes = $script:LastNodes
        $hosts = @($nodes.hosts)
        Log ("directory: {0} hosts, stale={1}, selfId={2}, remoteState={3}, account={4}" -f `
            $hosts.Count, $nodes.stale, $nodes.selfId, $nodes.remoteState, $nodes.username)
        foreach ($h in $hosts) {
            Log ("  host fp={0} name={1} online={2} paired={3} self={4} routes={5} active={6} state={7} latencyMs={8}" -f `
                $h.id, $h.name, $h.online, $h.paired, $h.self, `
                (@($h.availableRoutes) -join ","), $h.activeRoute, $h.connectionState, $h.latencyMs)
        }
        $target = $null
        if ($HostFingerprint) {
            $want = Format-Fingerprint $HostFingerprint
            $target = @($hosts | Where-Object { (Format-Fingerprint $_.id) -eq $want }) | Select-Object -First 1
        } elseif ($HostName) {
            $matches = @($hosts | Where-Object { $_.name -eq $HostName })
            if ($matches.Count -ne 1) { $matches = @($hosts | Where-Object { $_.name -like "*$HostName*" }) }
            if ($matches.Count -eq 1) { $target = $matches[0] }
            elseif ($matches.Count -gt 1) { Log "host name '$HostName' matches $($matches.Count) rows; pass -HostFingerprint" }
        } elseif ($hosts.Count -eq 1) { $target = $hosts[0] }
        if (-not $target) {
            Add-Result "directory" "FAIL" "target host not uniquely found (pass -HostFingerprint or -HostName; rows logged above)"
            throw "target not found"
        }
        $hostFp = Format-Fingerprint $target.id
        Add-Result "directory" "PASS" ("target {0} fp={1} online={2} paired={3} routes={4} stale={5}" -f `
            $target.name, $hostFp, $target.online, $target.paired, (@($target.availableRoutes) -join ","), $nodes.stale)
        if ($target.self) { Log "WARNING: target is the self row; interop against self proves little" }

        # ---- pair (PIN, relay only) or connect ----
        $needPair = -not $target.paired
        if ($needPair -and -not $Pair) {
            Add-Result "pair-or-connect" "FAIL" "host not paired and -Pair not given; re-run with -Pair (PIN set on host, relay route required for PIN)"
            throw "not paired"
        }
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        if ($needPair) {
            $secure = Read-Host "Enter host pairing PIN (6 digits, not logged)" -AsSecureString
            $bstr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure)
            $pin = [Runtime.InteropServices.Marshal]::PtrToStringBSTR($bstr)
            [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($bstr)
            try { Send-Cmd @{ cmd = "pair"; host = $hostFp; pin = $pin } }
            finally { $pin = $null }
            $script:pairError = ""
            $ok = Wait-For { param($ev)
                if ($ev -and $ev.event -eq "paired" -and $ev.host -eq $hostFp) { return $true }
                if ($ev -and $ev.event -eq "error" -and $ev.host -eq $hostFp) {
                    $script:pairError = "{0}: {1}" -f $ev.code, $ev.message; return $true }
                return $false } 60000 "paired event"
            $sw.Stop()
            if ($ok -and -not $script:pairError) {
                Add-Timing "pair-pin" $sw.Elapsed.TotalMilliseconds "pair command -> paired"
                Add-Result "pair-or-connect" "PASS" "PIN pairing succeeded (relay)"
            } else {
                Add-Result "pair-or-connect" "FAIL" "pairing failed: $script:pairError (wrongPin/noPin/pinLocked/unknownDevice meanings in 06 doc; do not retry PIN in a loop, 5 failures lock)"
                throw "pairing failed"
            }
        } else {
            Send-Cmd @{ cmd = "connect"; host = $hostFp }
            $script:connectError = ""
            $ok = Wait-For { param($ev)
                if ($ev -and $ev.event -eq "welcome" -and $ev.host -eq $hostFp) { return $true }
                if ($ev -and $ev.event -eq "hostState" -and $ev.host -eq $hostFp -and $ev.state -eq "needsPin") {
                    $script:connectError = "needsPin: $($ev.message)"; return $true }
                if ($ev -and $ev.event -eq "error" -and $ev.host -eq $hostFp -and $ev.code -in @("unknownDevice","unauthenticated","notPaired","noCredential")) {
                    $script:connectError = "{0}: {1}" -f $ev.code, $ev.message; return $true }
                return $false } 60000 "welcome"
            $sw.Stop()
            if ($ok -and -not $script:connectError) {
                Add-Timing "connect" $sw.Elapsed.TotalMilliseconds "connect command -> welcome"
                Add-Result "pair-or-connect" "PASS" "IK reconnect succeeded"
            } else {
                Add-Result "pair-or-connect" "FAIL" "connect failed: $script:connectError (re-run with -Pair if needsPin/unknownDevice)"
                throw "connect failed"
            }
        }

        # Welcome may trail the paired event; wait briefly.
        if (-not $script:WelcomeByHost.ContainsKey($hostFp)) {
            [void](Wait-For { param($ev) $ev -and $ev.event -eq "welcome" -and $ev.host -eq $hostFp } 15000 "welcome after pair")
        }
        $welcome = $script:WelcomeByHost[$hostFp]
        if ($welcome) {
            $route = [string]$welcome.route
            Log ("welcome: name={0} runnerVersion={1} platform={2} route={3} connectMs={4} features={5}" -f `
                $welcome.name, $welcome.runnerVersion, $welcome.platform, $route, $welcome.connectMs, (@($welcome.features) -join ","))
            if ($welcome.connectMs) { Add-Timing "welcome-connectMs" ([double]$welcome.connectMs) "driver-reported connect time, route=$route" }
            if ($ExpectRoute -and $route -ne $ExpectRoute) {
                Add-Result "welcome-route" "FAIL" "expected route $ExpectRoute but connected via $route; route isolation for this run is wrong, results below do not prove $ExpectRoute"
            } else {
                Add-Result "welcome-route" "PASS" "route=$route features=$(@($welcome.features).Count)"
            }
        } else {
            Add-Result "welcome-route" "FAIL" "no welcome event for target host"
        }

        # ---- overview ----
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        $ok = Wait-For { param($ev)
            $script:OverviewByHost.ContainsKey($hostFp) } 30000 "remote overview"
        $sw.Stop()
        if ($ok) {
            $ov = $script:OverviewByHost[$hostFp]
            $sessCount = if ($ov.sessions -is [System.Array]) { @($ov.sessions).Count }
                         elseif ($ov.sessions) { @($ov.sessions.PSObject.Properties).Count } else { 0 }
            Add-Timing "overview" $sw.Elapsed.TotalMilliseconds "welcome -> overview present"
            Add-Result "overview" "PASS" ("sessions={0} tabs={1} projects={2} missions={3} archived={4}" -f `
                $sessCount, @($ov.tabs).Count, @($ov.projects).Count, @($ov.missions).Count, @($ov.archived).Count)
        } else { Add-Result "overview" "FAIL" "no remote overview in 30s" }

        # ---- catalog (official hosts yes; own host advertises none) ----
        if ($SkipCatalog) { Add-Result "catalog" "SKIP" "-SkipCatalog given" }
        else {
            $sw = [System.Diagnostics.Stopwatch]::StartNew()
            Send-Cmd @{ cmd = "fetchCatalog"; host = $hostFp }
            $script:catalogError = ""; $script:catalogRuntimes = ""
            $ok = Wait-For { param($ev)
                if ($ev -and $ev.event -eq "hostCatalog" -and $ev.host -eq $hostFp) {
                    $script:catalogRuntimes = (@($ev.runtimes) | ForEach-Object { "$($_.name):avail=$($_.available),enabled=$($_.enabled)" }) -join "; "
                    return $true }
                if ($ev -and $ev.event -eq "error" -and $ev.host -eq $hostFp -and $ev.tag -eq "catalog") {
                    $script:catalogError = "{0}: {1}" -f $ev.code, $ev.message; return $true }
                return $false } 30000 "hostCatalog"
            $sw.Stop()
            if ($ok -and -not $script:catalogError) {
                Add-Timing "catalog" $sw.Elapsed.TotalMilliseconds "fetchCatalog -> hostCatalog"
                Add-Result "catalog" "PASS" $script:catalogRuntimes
            } elseif ($script:catalogError -match "unknownRequest|featureMissing|not.*advertis") {
                Add-Result "catalog" "SKIP" "host does not advertise catalog (expected for own host): $script:catalogError"
            } else {
                Add-Result "catalog" "FAIL" "catalog failed/timeout: $script:catalogError"
            }
        }

        # ---- createShell + attach + input/output + latency ----
        $cmdId = $null
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        Send-Cmd @{ cmd = "createShell"; host = $hostFp; cols = 100; rows = 30 }
        $ok = Wait-For { param($ev)
            if ($ev -and $ev.event -eq "result" -and $ev.host -eq $hostFp -and $ev.tag -eq "startShell") {
                $script:cmdIdTmp = [string]$(if ($ev.result.session) { $ev.result.session } else { $ev.result.id }); return $true }
            if ($ev -and $ev.event -eq "error" -and $ev.host -eq $hostFp -and $ev.tag -eq "startShell") {
                $script:cmdIdTmp = ""; return $true }
            return $false } 30000 "createShell result"
        $sw.Stop(); $cmdId = $script:cmdIdTmp
        if ($ok -and $cmdId) {
            $created += @{ Id = $cmdId; Kind = "shell" }
            Add-Timing "createShell" $sw.Elapsed.TotalMilliseconds "createShell -> result"
            Add-Result "createShell" "PASS" "remote shell session=$cmdId"
        } else {
            Add-Result "createShell" "FAIL" "no remote shell session id (see events.jsonl)"
            throw "cannot continue without remote shell"
        }
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        Send-Cmd @{ cmd = "openSession"; host = $hostFp; session = $cmdId; cols = 100; rows = 30 }
        $ok = Wait-For { param($ev) $ev -and $ev.event -eq "snapshot" -and $ev.host -eq $hostFp -and $ev.session -eq $cmdId } 30000 "attach snapshot"
        $sw.Stop()
        if ($ok) {
            Add-Timing "attach-snapshot" $sw.Elapsed.TotalMilliseconds "openSession -> snapshot"
            Add-Result "attach-snapshot" "PASS" "snapshot received for remote shell"
        } else { Add-Result "attach-snapshot" "FAIL" "no snapshot in 30s" }

        # Input/output proof that cannot false-pass on input
        # echo: ask the shell to compute a sum; only real
        # output contains the sum. Try cmd, PowerShell and
        # POSIX spellings in turn (remote default shell
        # differs own vs official host).
        $key = "$hostFp|$cmdId"
        $echoOk = $false; $echoHow = ""
        $probes = @(
            @{ How = "cmd set /a"; Line = "set /a {0}+{1}`r`n" },
            @{ How = "pwsh echo ()"; Line = "echo ({0}+{1})`r`n" },
            @{ How = "posix echo `$(( ))"; Line = "echo `$(({0}+{1}))`r`n" }
        )
        foreach ($probe in $probes) {
            $a = Get-Random -Minimum 20000 -Maximum 40000
            $b = Get-Random -Minimum 20000 -Maximum 40000
            $sum = [string]($a + $b)
            Send-RemoteInput $hostFp $cmdId ($probe.Line -f $a, $b)
            $ok = Wait-For { param($ev)
                $script:OutputText.ContainsKey($key) -and $script:OutputText[$key].Contains($sum) } 8000 "echo sum $($probe.How)"
            if ($ok) { $echoOk = $true; $echoHow = $probe.How; break }
        }
        if ($echoOk) { Add-Result "input-output" "PASS" "computed sum seen in remote output via $echoHow" }
        else { Add-Result "input-output" "FAIL" "no computed sum in remote output (input path, attach gating, or shell kind; see events.jsonl)" }

        if ($echoOk -and $LatencySamples -gt 0) {
            $samples = @()
            for ($i = 0; $i -lt $LatencySamples; $i++) {
                $a = Get-Random -Minimum 20000 -Maximum 40000
                $b = Get-Random -Minimum 20000 -Maximum 40000
                $sum = [string]($a + $b)
                $line = switch ($echoHow) {
                    "cmd set /a" { "set /a {0}+{1}`r`n" -f $a, $b }
                    "pwsh echo ()" { "echo ({0}+{1})`r`n" -f $a, $b }
                    default { "echo `$(({0}+{1}))`r`n" -f $a, $b }
                }
                $sw = [System.Diagnostics.Stopwatch]::StartNew()
                Send-RemoteInput $hostFp $cmdId $line
                $ok = Wait-For { param($ev)
                    $script:OutputText.ContainsKey($key) -and $script:OutputText[$key].Contains($sum) } 10000 "latency sample $i"
                $sw.Stop()
                if ($ok) { $samples += $sw.Elapsed.TotalMilliseconds }
                else { Log "latency sample $i timed out" }
            }
            if ($samples.Count -gt 0) {
                $sorted = @($samples | Sort-Object)
                $median = $sorted[[int][math]::Floor($sorted.Count / 2)]
                Add-Timing "input-echo-median" $median ("n={0} min={1} max={2} route={3}" -f `
                    $samples.Count, [math]::Round($sorted[0],1), [math]::Round($sorted[-1],1), $welcome.route)
                Add-Result "latency" "PASS" ("input->output median {0}ms over {1} samples (includes shell compute + PTY; compare relay vs direct runs)" -f [math]::Round($median,1), $samples.Count)
            } else { Add-Result "latency" "FAIL" "all latency samples timed out" }
        } else { Add-Result "latency" "SKIP" "no working echo probe or -LatencySamples 0" }

        # ---- resize / takeControl ----
        Send-Cmd @{ cmd = "resize"; host = $hostFp; session = $cmdId; cols = 120; rows = 40 }
        $ok = Wait-For { param($ev)
            $ev -and $ev.event -eq "resized" -and $ev.host -eq $hostFp -and $ev.session -eq $cmdId -and $ev.cols -eq 120 -and $ev.rows -eq 40 } 15000 "resized 120x40"
        $resizeOk = $ok
        Send-Cmd @{ cmd = "takeControl"; host = $hostFp; session = $cmdId; cols = 110; rows = 35 }
        $script:controllerKind = ""
        $ok = Wait-For { param($ev)
            if ($ev -and $ev.event -eq "resized" -and $ev.host -eq $hostFp -and $ev.session -eq $cmdId -and $ev.cols -eq 110) {
                $script:controllerKind = [string]$ev.controller.kind; return $true }
            return $false } 15000 "takeControl resized"
        if ($resizeOk -and $ok) {
            Add-Result "resize-takeControl" "PASS" "viewport resize + takeControl resized, controller=$script:controllerKind"
        } else {
            Add-Result "resize-takeControl" "FAIL" "resizeOk=$resizeOk takeControlOk=$ok controller=$script:controllerKind"
        }
        Ask-Guided "gui-controller" "In the client GUI open this host: node route/latency shown? Open a remote tab, check rendering/IME/paste/Ctrl+C. If the host GUI or phone is attached to the same session, check the controller banner and take-back."

        # ---- createChat pi (no prompt sent) ----
        $piId = $null
        if ($SkipPi) { Add-Result "createChat-pi" "SKIP" "-SkipPi given" }
        else {
            $sw = [System.Diagnostics.Stopwatch]::StartNew()
            Send-Cmd @{ cmd = "createChat"; host = $hostFp; runtime = "pi"; cols = 100; rows = 30 }
            $ok = Wait-For { param($ev)
                if ($ev -and $ev.event -eq "result" -and $ev.host -eq $hostFp -and $ev.tag -eq "startChat") {
                    $script:piIdTmp = [string]$(if ($ev.result.session) { $ev.result.session } else { $ev.result.id }); return $true }
                if ($ev -and $ev.event -eq "error" -and $ev.host -eq $hostFp -and $ev.tag -eq "startChat") {
                    $script:piIdTmp = ""; return $true }
                return $false } 30000 "createChat result"
            $sw.Stop(); $piId = $script:piIdTmp
            if ($ok -and $piId) {
                $created += @{ Id = $piId; Kind = "chat" }
                Add-Timing "createChat-pi" $sw.Elapsed.TotalMilliseconds "createChat -> result"
                Send-Cmd @{ cmd = "openSession"; host = $hostFp; session = $piId; cols = 100; rows = 30 }
                $piKey = "$hostFp|$piId"
                $ok2 = Wait-For { param($ev)
                    ($script:OutputText.ContainsKey($piKey) -and $script:OutputText[$piKey].Length -gt 0) -or
                    ($script:SnapshotText.ContainsKey($piKey) -and $script:SnapshotText[$piKey].Length -gt 0)
                    } 30000 "pi first output/snapshot"
                $info = Get-RemoteSession $hostFp $piId
                if ($ok2) { Add-Result "createChat-pi" "PASS" "remote pi session=$piId produced output, status=$(if ($info) { $info.status } else { '?' }) (no prompt sent)" }
                else { Add-Result "createChat-pi" "FAIL" "remote pi session=$piId no output in 30s" }
            } else { Add-Result "createChat-pi" "FAIL" "createChat pi failed (spawn error in events.jsonl)" }
        }
        Ask-Guided "gui-pi-prompt" "Optional, costs a real pi turn: send a short prompt to the remote pi session from GUI or phone, watch working->idle status + notification on this machine. Skip if not wanted."

        # ---- stop / resume (shell) ----
        Send-Cmd @{ cmd = "stopSession"; host = $hostFp; session = $cmdId }
        $ok = Wait-For { param($ev)
            $info = Get-RemoteSession $hostFp $cmdId
            ($info -and $info.status -eq "stopped") -or
            ($ev -and $ev.event -eq "closed" -and $ev.host -eq $hostFp -and $ev.session -eq $cmdId)
            } 20000 "shell stopped"
        $stopOk = $ok
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        Send-Cmd @{ cmd = "resumeSession"; host = $hostFp; session = $cmdId; cols = 100; rows = 30 }
        $ok = Wait-For { param($ev)
            $ev -and $ev.event -eq "result" -and $ev.host -eq $hostFp -and $ev.tag -eq "resume" } 20000 "resume result"
        $sw.Stop()
        if ($stopOk -and $ok) {
            Add-Timing "resume" $sw.Elapsed.TotalMilliseconds "resumeSession -> result"
            Send-Cmd @{ cmd = "openSession"; host = $hostFp; session = $cmdId; cols = 100; rows = 30 }
            [void](Wait-For { param($ev) $ev -and $ev.event -eq "snapshot" -and $ev.host -eq $hostFp -and $ev.session -eq $cmdId } 15000 "resume snapshot")
            Add-Result "stop-resume" "PASS" "remote shell stopped and resumed"
        } else { Add-Result "stop-resume" "FAIL" "stopOk=$stopOk resumeOk=$ok" }

        # ---- rename + archive ----
        $newTitle = "p2-test-$stamp"
        Send-Cmd @{ cmd = "renameSession"; host = $hostFp; session = $cmdId; name = $newTitle }
        $ok = Wait-For { param($ev)
            $info = Get-RemoteSession $hostFp $cmdId
            $info -and $info.title -eq $newTitle } 15000 "rename in overview"
        if ($ok) { Add-Result "rename" "PASS" "title updated in remote overview" }
        else { Add-Result "rename" "SKIP" "title not reflected in overview (host may keep titles local-only; check GUI/host before calling it a failure)" }

        if ($piId) {
            Send-Cmd @{ cmd = "stopSession"; host = $hostFp; session = $piId }
            Pump-For 2000 "pi stop settle"
            Send-Cmd @{ cmd = "deleteChat"; host = $hostFp; session = $piId; kind = "chat" }
            $script:archiveError = ""
            $ok = Wait-For { param($ev)
                if ($ev -and $ev.event -eq "error" -and $ev.host -eq $hostFp -and $ev.tag -eq "archive") {
                    $script:archiveError = "{0}: {1}" -f $ev.code, $ev.message; return $true }
                return (Test-Archived $hostFp $piId) } 20000 "pi archived"
            if ($ok -and -not $script:archiveError) {
                Add-Result "archive" "PASS" "remote pi chat archived (gone from sessions or in archived list)"
                $created = @($created | Where-Object { $_.Id -ne $piId })
            } else { Add-Result "archive" "FAIL" "archive failed: $script:archiveError" }
        } else { Add-Result "archive" "SKIP" "no pi chat created; shell delete is close, not archive" }

        # ---- disconnect / reconnect + replay ----
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        Send-Cmd @{ cmd = "disconnect"; host = $hostFp }
        Pump-For 3000 "disconnect settle"
        Send-Cmd @{ cmd = "connect"; host = $hostFp }
        $script:WelcomeByHost.Remove($hostFp)
        $ok = Wait-For { param($ev) $ev -and $ev.event -eq "welcome" -and $ev.host -eq $hostFp } 60000 "reconnect welcome"
        $sw.Stop()
        if ($ok) {
            $route2 = [string]$script:WelcomeByHost[$hostFp].route
            Add-Timing "disconnect-reconnect" $sw.Elapsed.TotalMilliseconds "disconnect -> welcome route=$route2"
            Send-Cmd @{ cmd = "openSession"; host = $hostFp; session = $cmdId; cols = 100; rows = 30 }
            $ok2 = Wait-For { param($ev) $ev -and $ev.event -eq "snapshot" -and $ev.host -eq $hostFp -and $ev.session -eq $cmdId } 30000 "reattach snapshot"
            if ($ok2) { Add-Result "disconnect-reconnect" "PASS" "reconnected via $route2, reattach snapshot received (full snapshot expected from own host: no terminalResume)" }
            else { Add-Result "disconnect-reconnect" "FAIL" "reconnected via $route2 but no reattach snapshot" }
        } else { Add-Result "disconnect-reconnect" "FAIL" "no welcome after disconnect/connect in 60s" }

        if ($LatencyWaitSec -gt 0) {
            Log "waiting up to ${LatencyWaitSec}s idle for companion ping latency event..."
            $script:latencyEvent = $null
            $ok = Wait-For { param($ev)
                if ($ev -and $ev.event -eq "latency" -and $ev.host -eq $hostFp) {
                    $script:latencyEvent = $ev; return $true }
                return $false } ($LatencyWaitSec * 1000) "latency event"
            if ($ok) { Add-Result "latency-event" "PASS" ("route={0} rttMs={1} ewmaMs={2}" -f $script:latencyEvent.route, $script:latencyEvent.rttMs, $script:latencyEvent.latencyMs) }
            else { Add-Result "latency-event" "SKIP" "no latency event in ${LatencyWaitSec}s (idle ping ~15s; traffic resets it)" }
        }

        Ask-Guided "hp-directory" "HP scenario (skip if target is not HP): in GUI open the HP node, then new-session picker; time node overview + catalog/directory listing, compare with delegate baseline. Note any timeout verbatim and seconds waited."
        Ask-Guided "network-drop" "Turn Wi-Fi off (or unplug) 30 s, restore. Note reconnect time, route after, session/tab state, duplicate notifications."
        Ask-Guided "runner15-client" "Runner15 against the same host while this client is connected: overview, attach same pi/cmd, controller behaviour, input from phone seen here."
        Ask-Guided "delegate-compare" "Switch GUI remote backend back to delegate (official) for the same host: overview/status/notifications compared, no duplicates, tabs intact. Switch back to own if continuing."
    }
}
catch {
    Log "FATAL: $($_.Exception.Message)"
}
finally {
    if ($script:Client -and $hostFp) {
        foreach ($entry in $created) {
            try {
                Send-Cmd @{ cmd = "stopSession"; host = $hostFp; session = $entry.Id }
                Send-Cmd @{ cmd = "deleteChat"; host = $hostFp; session = $entry.Id; kind = $entry.Kind }
            } catch { }
        }
        Pump-For 2000 "cleanup settle"
        Log "cleanup sent for script-created remote sessions only; host connection left up"
    }
    if ($script:Client) { try { $script:Client.Stream.Dispose() } catch { } }
    if ($daemonProc) { Log "daemon started by script left running, pid=$($daemonProc.Id) (stop from Settings if wanted; shutdown kills its sessions)" }
    Collect-Logs "-end"
    Write-Checklist
    $failCount = Save-Report
    $zip = "$OutDir.zip"
    try {
        Compress-Archive -Path $OutDir -DestinationPath $zip -Force
        Write-Host ""
        Write-Host "Done. Send this zip back: $zip"
    } catch {
        Write-Host "Done. Zip failed ($($_.Exception.Message)); send folder: $OutDir"
    }
    Get-Content (Join-Path $OutDir "report.txt") | Select-Object -First 40
    if ($failCount -gt 0) { $exitCode = 1 }
}
exit $exitCode
