# Installs one test package, runs it without administrator rights as a real user
# would, and checks from outside it what really changed.
# Only setup problems fail the run: a "no" in the table is a finding.
param([Parameter(Mandatory)][string]$Variant, [Parameter(Mandatory)][string]$Dir)
$ErrorActionPreference = 'Stop'
if (-not $env:GITHUB_ACTIONS) { throw 'This changes the proxy setting and a policy. Run it on GitHub only.' }

$inet = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Internet Settings'
$policy = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WcmSvc\GroupPolicy'
$rows = New-Object System.Collections.ArrayList

# Reports go where the user can write without administrator rights.
$reports = New-Item -ItemType Directory -Force "$env:USERPROFILE\probe-reports"
$logon = if ((Get-Process -Id $PID).SessionId) { 'Interactive' } else { 'S4U' }

function Invoke-Loose([string[]]$Action) {
  $report = "$reports\$([guid]::NewGuid()).txt"
  & $loose $report @Action | Out-Host
  Write-Host "  $(Get-Content $report)"
}
# A scheduled task at "Limited" run level gets the user's normal token.
function Start-App([string[]]$Action) {
  $name = "probe-$([guid]::NewGuid())"
  $report = "$reports\$name.txt"
  $do = New-ScheduledTaskAction -Execute 'cmd.exe' -Argument "/c `"`"$app`" `"$report`" $($Action -join ' ')`""
  $who = New-ScheduledTaskPrincipal -UserId "$env:USERDOMAIN\$env:USERNAME" -LogonType $logon -RunLevel Limited
  Register-ScheduledTask -TaskName $name -Action $do -Principal $who | Out-Null
  Start-ScheduledTask $name
  $report
}
function Receive-App([string]$Report) {
  $text = $null
  foreach ($try in 1..80) {
    if (Test-Path $Report) { $text = Get-Content $Report -ErrorAction SilentlyContinue }
    if ($text) { break }
    Start-Sleep -Milliseconds 500
  }
  if (-not $text) { $text = 'no answer in 40 seconds' }
  Write-Host "  $text"
  "$text"
}
function Invoke-App([string[]]$Action) { Receive-App (Start-App $Action) }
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
Invoke-Loose @('set-proxy', '127.0.0.1:18100')
if ((Get-Proxy) -ne '127.0.0.1:18100') { throw 'control failed: unpackaged proxy change not seen' }
Invoke-Loose @('clear-proxy')
if ((Get-Proxy) -ne 'off') { throw 'control failed: unpackaged proxy reset not seen' }

$id = Invoke-App @('identity')
if ($id -notmatch 'Magicianhax\.dualnet\.Probe') { throw "not running as a package: $id" }
if ($id -notmatch 'administrator=false') { throw "still has administrator rights: $id" }

$own = 'HKCU:\Software\dualnet-probe'
$said = Invoke-App @('set-own-key')
if ($said -notmatch 'written') { throw "control failed: $said" }
$shared = Test-Path $own
Add-Row 'Control: an ordinary setting is visible to other programs' $shared "expected: no for basic, yes for unvirtualized"

$said = Invoke-App @('set-proxy', '127.0.0.1:18101')
$seen = Get-Proxy
Add-Row 'Change the Windows proxy' ($seen -eq '127.0.0.1:18101') "outside sees $seen; $said"
# Start from a real change, so that "restored" cannot pass by doing nothing.
Invoke-Loose @('set-proxy', '127.0.0.1:18101')
[void](Invoke-App @('clear-proxy'))
$seen = Get-Proxy
Add-Row 'Restore the Windows proxy' ($seen -eq 'off') "outside sees $seen"
Invoke-Loose @('clear-proxy')

Clear-Policy
$said = Invoke-App @('set-policy')
Add-Row 'Set the Wi-Fi policy directly' (Test-Policy) $said
Clear-Policy
$said = Invoke-App @('set-policy-elevated')
Add-Row 'Set the Wi-Fi policy via reg.exe as administrator' (Test-Policy) $said
Clear-Policy

$said = Invoke-App @('pin-socket')
Add-Row 'Send traffic through a chosen adapter' ($said -match 'connected through') $said

$serving = Start-App @('serve', '18103')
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
[void](Receive-App $serving)

Get-AppxPackage Magicianhax.dualnet.Probe | Remove-AppxPackage
Add-Row 'Uninstall removes the app' (-not (Test-Path $app)) ''

$os = Get-CimInstance Win32_OperatingSystem
$system = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System'
$uac = if ((Get-ItemProperty $system).EnableLUA) { 'on' } else { 'off' }
$prompt = (Get-ItemProperty $system).ConsentPromptBehaviorAdmin
$title = "$Variant package on $($os.Caption) $($os.Version) $env:PROCESSOR_ARCHITECTURE, UAC $uac, prompt level $prompt, $logon"
Write-Host "RESULT == $title"
$rows | ForEach-Object { Write-Host ("RESULT {0,-4} {1}" -f $_.Works, $_.Check) }
$md = @("### $title", '', '| Check | Works | Detail |', '| --- | --- | --- |')
$md += $rows | ForEach-Object { "| $($_.Check) | $($_.Works) | $($_.Detail -replace '\|', '/') |" }
$md -join "`n" | Out-File $env:GITHUB_STEP_SUMMARY -Append -Encoding utf8
