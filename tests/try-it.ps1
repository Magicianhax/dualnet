# Runs the real programs like a person would and checks what Windows sees.
# It changes the proxy setting and a policy, so it only runs on GitHub.
param([Parameter(Mandatory)][string]$Dir, [Parameter(Mandatory)][string]$Pictures)
$ErrorActionPreference = 'Stop'
if (-not $env:GITHUB_ACTIONS) { throw 'This changes Windows settings. Run it on GitHub only.' }
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Drawing, System.Windows.Forms

$app = (Resolve-Path "$Dir\dualnet.exe").Path
$cli = (Resolve-Path "$Dir\dualnet-cli.exe").Path
$data = "$env:LOCALAPPDATA\dualnet"
$inet = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Internet Settings'
$run = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$policy = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WcmSvc\GroupPolicy'
New-Item -ItemType Directory -Force $Pictures | Out-Null
$failed = 0

function Test-That([string]$What, [scriptblock]$Check, [int]$Seconds = 10) {
  $until = (Get-Date).AddSeconds($Seconds)
  do {
    $ok = try { [bool](& $Check) } catch { $false }
    if (-not $ok) { Start-Sleep -Milliseconds 200 }
  } until ($ok -or (Get-Date) -gt $until)
  Write-Host "$(if ($ok) { 'ok    ' } else { 'FAILED' }) $What"
  if (-not $ok) { $script:failed++ }
}
function Get-Proxy {
  $p = Get-ItemProperty $inet
  if ($p.ProxyEnable) { "$($p.ProxyServer)" } else { 'off' }
}
function Get-Window {
  $byName = New-Object Windows.Automation.PropertyCondition([Windows.Automation.AutomationElement]::ClassNameProperty, 'dualnet.tray')
  [Windows.Automation.AutomationElement]::RootElement.FindFirst('Children', $byName)
}
function Get-Control([string]$Name) {
  $byType = New-Object Windows.Automation.PropertyCondition([Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::CheckBox)
  (Get-Window).FindAll('Children', $byType) | Where-Object { $_.Current.Name -eq $Name }
}
function Invoke-Control([string]$Name) {
  (Get-Control $Name).GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern).Toggle()
}
function Test-Checked([string]$Name) {
  (Get-Control $Name).GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern).Current.ToggleState -eq 'On'
}
function Save-Screen([string]$Name) {
  $area = [Windows.Forms.SystemInformation]::VirtualScreen
  $image = New-Object Drawing.Bitmap($area.Width, $area.Height)
  [Drawing.Graphics]::FromImage($image).CopyFromScreen($area.Location, [Drawing.Point]::Empty, $area.Size)
  $image.Save("$((Resolve-Path $Pictures).Path)\$Name.png")
}
function Test-Fetch([string]$Proxy, [string]$Url) {
  $code = curl.exe -s -o NUL -w '%{http_code}' --max-time 15 -x $Proxy $Url
  $code -eq '200'
}

Write-Host "== $((Get-CimInstance Win32_OperatingSystem).Caption) $env:PROCESSOR_ARCHITECTURE"
Test-That 'the proxy setting starts off' { (Get-Proxy) -eq 'off' }

$process = Start-Process $app -PassThru
Test-That 'the window opens' { -not (Get-Window).Current.IsOffscreen }
Test-That 'it switches on by itself the first time' { Test-Checked 'dualnet' }
Test-That 'Windows uses it as the proxy' { (Get-Proxy) -eq '127.0.0.1:8080' }
Test-That 'the Wi-Fi policy is set' { (Get-ItemProperty $policy).fMinimizeConnections -eq 0 } 20
Start-Sleep 4 # the link is checked by then
Test-That 'HTTPS works through it' { Test-Fetch 'http://127.0.0.1:8080' 'https://example.com/' }
Test-That 'plain HTTP works through it' { Test-Fetch 'http://127.0.0.1:8080' 'http://example.com/' }
Test-That 'SOCKS5 works through it' { Test-Fetch 'socks5h://127.0.0.1:8080' 'https://example.com/' }
$job = Start-Job { curl.exe -s -o NUL -w '%{size_download}' --max-time 20 -x http://127.0.0.1:8080 'https://speed.cloudflare.com/__down?bytes=50000000' }
Start-Sleep 3
Save-Screen 'on'
Test-That 'a 50 MB download arrives whole' { ($job | Wait-Job -Timeout 25 | Receive-Job) -eq '50000000' } 1

$second = Start-Process $app -PassThru
Test-That 'a second start leaves only one running' { $second.HasExited -and -not $process.HasExited }

Invoke-Control 'dualnet'
Test-That 'the switch turns it off' { -not (Test-Checked 'dualnet') }
Test-That 'the proxy setting is back' { (Get-Proxy) -eq 'off' }
Test-That 'nothing listens any more' { -not (Get-NetTCPConnection -LocalPort 8080 -State Listen -ErrorAction SilentlyContinue) }
Save-Screen 'off'
Invoke-Control 'dualnet'
Test-That 'the switch turns it on again' { (Get-Proxy) -eq '127.0.0.1:8080' }

Invoke-Control 'Start with Windows'
Test-That 'Start with Windows adds an entry' { (Get-ItemProperty $run).dualnet -eq "`"$app`" --tray" }
Invoke-Control 'Start with Windows'
Test-That 'and removes it' { $null -eq (Get-ItemProperty $run).dualnet }

(Get-Window).GetCurrentPattern([Windows.Automation.WindowPattern]::Pattern).Close()
Test-That 'closing the window keeps it running' { -not $process.HasExited -and (Get-Proxy) -eq '127.0.0.1:8080' }
Start-Sleep 1
Test-That 'and hides it' { $null -eq (Get-Window) -or (Get-Window).Current.IsOffscreen }

$memory = [math]::Round((Get-Process -Id $process.Id).PrivateMemorySize64 / 1MB, 1)
Write-Host "       it uses $memory MB of memory"

Stop-Process -Id $process.Id -Force
$process.WaitForExit()
Test-That 'a crash leaves the proxy setting behind' { (Get-Proxy) -eq '127.0.0.1:8080' }
& $cli off
Test-That '"dualnet-cli off" cleans that up' { (Get-Proxy) -eq 'off' }

$process = Start-Process $app '--tray' -PassThru
Test-That 'it starts in the tray and switches on' { (Get-Proxy) -eq '127.0.0.1:8080' }
Test-That 'without showing the window' { $null -eq (Get-Window) -or (Get-Window).Current.IsOffscreen }
Stop-Process -Id $process.Id -Force
$process.WaitForExit()
Set-Content "$data\settings.json" '{"enabled": false}'
$process = Start-Process $app '--tray' -PassThru
Test-That 'the next start cleans up after a crash, even when off' { (Get-Proxy) -eq 'off' }
Stop-Process -Id $process.Id -Force
$process.WaitForExit()

$process = Start-Process $cli '--port 9123 --no-sysproxy' -PassThru -WindowStyle Hidden
Test-That 'the terminal version works on another port' { Test-Fetch 'http://127.0.0.1:9123' 'https://example.com/' } 20
Test-That 'and leaves the proxy setting alone' { (Get-Proxy) -eq 'off' }
Stop-Process -Id $process.Id -Force

if (Test-Path "$data\app.log") { Write-Host '== app.log'; Get-Content "$data\app.log" }
if ($failed) { throw "$failed checks failed" }
