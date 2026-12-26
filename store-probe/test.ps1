# Installs one test package and checks, from outside it, what really changed.
# Only setup problems fail the run: a "no" in the table is a finding.
param([Parameter(Mandatory)][string]$Variant, [Parameter(Mandatory)][string]$Dir)
$ErrorActionPreference = 'Stop'
if (-not $env:GITHUB_ACTIONS) { throw 'This changes the proxy setting and a policy. Run it on GitHub only.' }

$inet = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Internet Settings'
$policy = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WcmSvc\GroupPolicy'
$rows = New-Object System.Collections.ArrayList

function Invoke-Probe([string]$Exe, [string[]]$Action) {
  $report = Join-Path $env:RUNNER_TEMP "$([guid]::NewGuid()).txt"
  & $Exe $report @Action | Out-Host
  $text = if (Test-Path $report) { (Get-Content $report) -join ' / ' } else { 'no report' }
  Write-Host "  $text"
  $text
}
function Add-Row([string]$Check, [bool]$Works, [string]$Detail) {
  $word = if ($Works) { 'yes' } else { 'no' }
  [void]$rows.Add([pscustomobject]@{ Check = $Check; Works = $word; Detail = $Detail })
}
function Get-Proxy {
  $p = Get-ItemProperty $inet
  if ($p.ProxyEnable) { "$($p.ProxyServer)" } else { 'off' }
}
function Test-Policy {
  $value = (Get-ItemProperty $policy -ErrorAction SilentlyContinue).fMinimizeConnections
  $null -ne $value -and $value -eq 0
}
function Clear-Policy { Remove-ItemProperty $policy fMinimizeConnections -ErrorAction SilentlyContinue }

Import-Certificate "$Dir\probe.cer" -CertStoreLocation Cert:\LocalMachine\TrustedPeople | Out-Null
Add-AppxPackage "$Dir\$Variant.msix"
$loose = "$Dir\dualnet-probe.exe"
$app = "$env:LOCALAPPDATA\Microsoft\WindowsApps\dualnet-probe.exe"
if (-not (Test-Path $app)) { throw 'the installed app has no command alias' }

# The checks themselves have to work outside a package, or a "no" means nothing.
[void](Invoke-Probe $loose @('set-proxy', '127.0.0.1:18100'))
if ((Get-Proxy) -ne '127.0.0.1:18100') { throw 'control failed: unpackaged proxy change not seen' }
[void](Invoke-Probe $loose @('clear-proxy'))
if ((Get-Proxy) -ne 'off') { throw 'control failed: unpackaged proxy reset not seen' }

$id = Invoke-Probe $app @('identity')
if ($id -notmatch 'Magicianhax\.dualnet\.Probe') { throw "not running as a package: $id" }

$said = Invoke-Probe $app @('set-proxy', '127.0.0.1:18101')
$seen = Get-Proxy
Add-Row 'Change the Windows proxy' ($seen -eq '127.0.0.1:18101') "outside sees $seen; $said"
# Start from a real change, so that "restored" cannot pass by doing nothing.
[void](Invoke-Probe $loose @('set-proxy', '127.0.0.1:18101'))
[void](Invoke-Probe $app @('clear-proxy'))
$seen = Get-Proxy
Add-Row 'Restore the Windows proxy' ($seen -eq 'off') "outside sees $seen"
[void](Invoke-Probe $loose @('clear-proxy'))

$said = Invoke-Probe $app @('breakaway', 'set-proxy', '127.0.0.1:18102')
$seen = Get-Proxy
Add-Row 'Change the proxy via a helper outside the package' ($seen -eq '127.0.0.1:18102') "outside sees $seen; $said"
[void](Invoke-Probe $loose @('set-proxy', '127.0.0.1:18102'))
[void](Invoke-Probe $app @('breakaway', 'clear-proxy'))
$seen = Get-Proxy
Add-Row 'Restore the proxy via that helper' ($seen -eq 'off') "outside sees $seen"
[void](Invoke-Probe $loose @('clear-proxy'))

Clear-Policy
$said = Invoke-Probe $app @('set-policy')
Add-Row 'Set the Wi-Fi policy directly' (Test-Policy) $said
Clear-Policy
$said = Invoke-Probe $app @('set-policy-elevated')
Add-Row 'Set the Wi-Fi policy via reg.exe as administrator' (Test-Policy) $said
Clear-Policy

$said = Invoke-Probe $app @('pin-socket')
Add-Row 'Send traffic through a chosen adapter' ($said -match 'connected through') $said

$job = Start-Job { param($exe, $report) & $exe $report serve 18103 } -ArgumentList $app, "$env:RUNNER_TEMP\serve.txt"
$answer = ''
foreach ($try in 1..30) {
  try {
    $client = New-Object Net.Sockets.TcpClient('127.0.0.1', 18103)
    $answer = (New-Object IO.StreamReader($client.GetStream())).ReadToEnd()
    $client.Close()
    break
  } catch { Start-Sleep -Milliseconds 300 }
}
Add-Row 'Other programs can reach the proxy' ($answer -eq 'ok') "answer: $answer"
$job | Wait-Job -Timeout 25 | Out-Null
$job | Remove-Job -Force

Get-AppxPackage Magicianhax.dualnet.Probe | Remove-AppxPackage
Add-Row 'Uninstall removes the app' (-not (Test-Path $app)) ''

$os = Get-CimInstance Win32_OperatingSystem
$system = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System'
$uac = if ((Get-ItemProperty $system).EnableLUA) { 'on' } else { 'off' }
$title = "$Variant package on $($os.Caption) $($os.Version) $env:PROCESSOR_ARCHITECTURE, UAC $uac"
Write-Host "RESULT == $title"
$rows | ForEach-Object { Write-Host ("RESULT {0,-4} {1}" -f $_.Works, $_.Check) }
$md = @("### $title", '', '| Check | Works | Detail |', '| --- | --- | --- |')
$md += $rows | ForEach-Object { "| $($_.Check) | $($_.Works) | $($_.Detail -replace '\|', '/') |" }
$md -join "`n" | Out-File $env:GITHUB_STEP_SUMMARY -Append -Encoding utf8
