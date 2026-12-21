<#
.SYNOPSIS
  End-to-end smoke test on one Windows machine: signaling server + agent +
  headless viewer, all on 127.0.0.1. Used by CI and for remote testing.

.EXAMPLE
  ./scripts/windows-smoke.ps1                      # default (GPU pipeline if available)
  ./scripts/windows-smoke.ps1 -AgentArgs --no-gpu  # force the CPU pipeline
#>
param(
    [string[]]$AgentArgs = @(),
    [int]$Seconds = 10,
    [string]$BinDir = "target\x86_64-pc-windows-msvc\release",
    [int]$Port = 18080
)
$ErrorActionPreference = "Stop"
Set-Location (Split-Path -Parent $PSScriptRoot)

$logs = "smoke-logs"
New-Item -ItemType Directory -Force $logs | Out-Null
$tag = if ($AgentArgs.Count) { ($AgentArgs -join "_") -replace '[^\w]', '' } else { "default" }
$url = "ws://127.0.0.1:$Port"
$id = "123123123"
$password = "ci-smoke-password"

$env:PORT = "$Port"
$env:HOST = "127.0.0.1"
$sig = Start-Process node -ArgumentList "dist/main.js" -WorkingDirectory "services/signaling" `
    -PassThru -NoNewWindow `
    -RedirectStandardOutput "$logs\signaling-$tag.log" -RedirectStandardError "$logs\signaling-$tag.err"
Start-Sleep -Seconds 2

$env:VV_UNATTENDED_PASSWORD = $password
$agentArgsAll = @("--server", $url, "--id", $id) + $AgentArgs
$agent = Start-Process "$BinDir\vv-agent.exe" -ArgumentList $agentArgsAll `
    -PassThru -NoNewWindow `
    -RedirectStandardOutput "$logs\agent-$tag.log" -RedirectStandardError "$logs\agent-$tag.err"
Start-Sleep -Seconds 3

# Clipboard sharing rides along. The viewer shares $toAgent when it connects;
# a background job checks that it reached this machine's clipboard and then
# copies $toViewer, which the agent has to share back. The result is reported
# below but is not part of the exit code: whether a CI runner has a usable
# clipboard is not something this script controls.
$toAgent = "vv-smoke viewer to agent $tag"
$toViewer = "vv-smoke agent to viewer $tag"
$clipFile = Join-Path (Get-Location) "$logs\clipboard-$tag.txt"
$clipJob = $null
try {
    $env:VV_SMOKE_CLIPBOARD = $toAgent
    $clipJob = Start-Job -ArgumentList $toViewer, $clipFile -ScriptBlock {
        param($text, $out)
        Start-Sleep -Seconds 5
        "$(Get-Clipboard -Raw)" | Out-File -FilePath $out -Encoding utf8
        Set-Clipboard -Value $text
    }
} catch {
    Write-Host "==== clipboard check not started: $_"
}

Write-Host "==== headless viewer ($tag)"
& "$BinDir\examples\headless_viewer.exe" $url $id $password $Seconds 2>&1 |
    Where-Object { $_ -notmatch 'OpenH264' } | Tee-Object -FilePath "$logs\viewer-$tag.log"
$code = $LASTEXITCODE

try {
    if ($clipJob) {
        Wait-Job $clipJob -Timeout 15 | Out-Null
        Receive-Job $clipJob 2>&1 | ForEach-Object { Write-Host "clipboard job: $_" }
        Remove-Job $clipJob -Force
    }
    $atAgent = if (Test-Path $clipFile) { "$(Get-Content $clipFile -Raw)".Trim() } else { "" }
    $viewerLog = "$(Get-Content "$logs\viewer-$tag.log" -Raw)"
    $okToAgent = $atAgent -eq $toAgent
    $okToViewer = $viewerLog.Contains("clipboard from agent: $toViewer")
    Write-Host "==== clipboard viewer->agent: $(if ($okToAgent) { 'OK' } else { "FAILED (found '$atAgent')" })"
    Write-Host "==== clipboard agent->viewer: $(if ($okToViewer) { 'OK' } else { 'FAILED' })"
    if (-not ($okToAgent -and $okToViewer)) {
        Write-Host "::warning::clipboard sharing check failed ($tag); see the smoke logs"
    }
} catch {
    Write-Host "==== clipboard check could not run: $_"
}

Start-Sleep -Seconds 1
Stop-Process -Id $agent.Id -Force -ErrorAction SilentlyContinue
Stop-Process -Id $sig.Id -Force -ErrorAction SilentlyContinue

Write-Host "==== agent log ($tag)"
Get-Content "$logs\agent-$tag.log" -Tail 40 | Where-Object { $_ -notmatch 'OpenH264' }
Get-Content "$logs\agent-$tag.err" -Tail 20
Write-Host "==== exit code: $code"
exit $code
