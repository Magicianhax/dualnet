# Runs the real programs like a person would and checks what Windows sees.
# It changes the proxy setting and a policy, so it only runs on GitHub.
param([Parameter(Mandatory)][string]$Dir, [Parameter(Mandatory)][string]$Pictures)
$ErrorActionPreference = 'Stop'
if (-not $env:GITHUB_ACTIONS) { throw 'This changes Windows settings. Run it on GitHub only.' }
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Drawing, System.Windows.Forms
Add-Type -Namespace Win -Name Api -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr window, IntPtr hdc, uint flags);
[DllImport("user32.dll")] public static extern bool PostMessage(IntPtr window, uint message, IntPtr w, IntPtr l);
[DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindow(string type, IntPtr anyName);
'@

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
# The window as Windows shows it, even when something covers it.
function Get-Picture {
  $w = Get-Window
  $area = $w.Current.BoundingRectangle
  $image = New-Object Drawing.Bitmap([int]$area.Width, [int]$area.Height)
  $canvas = [Drawing.Graphics]::FromImage($image)
  $hdc = $canvas.GetHdc()
  [void][Win.Api]::PrintWindow([IntPtr]$w.Current.NativeWindowHandle, $hdc, 2)
  $canvas.ReleaseHdc($hdc)
  $image
}
function Save-Window([string]$Name) { (Get-Picture).Save("$((Resolve-Path $Pictures).Path)\$Name.png") }
# The colour at a point inside a control, such as "0AAC23".
function Get-Color([string]$Control, [int]$X, [int]$Y) {
  $w = (Get-Window).Current.BoundingRectangle
  $c = (Get-Control $Control).Current.BoundingRectangle
  $pixel = (Get-Picture).GetPixel([int]($c.X - $w.X) + $X, [int]($c.Y - $w.Y) + $Y)
  '{0:X2}{1:X2}{2:X2}' -f $pixel.R, $pixel.G, $pixel.B
}
function Test-SwitchDrawn([bool]$On) {
  # The knob is white and sits on the right when on. The other side shows the colour.
  if ($On) { (Get-Color 'dualnet' 14 16) -eq '0AAC23' -and (Get-Color 'dualnet' 36 16) -eq 'FFFFFF' }
  else { (Get-Color 'dualnet' 36 16) -in 'C8C8C8', '3D3D3D' -and (Get-Color 'dualnet' 14 16) -eq 'FFFFFF' }
}
function Test-BoxDrawn([bool]$Ticked) {
  $blue = (Get-Color 'Start with Windows' 12 7) -in '257DE0', '338CED'
  $blue -eq $Ticked -and (Get-Color 'Start with Windows' 4 12) -notin 'FFFFFF', '191919'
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
Save-Window 'on'
Test-That 'the switch is drawn as on' { Test-SwitchDrawn $true }
Test-That 'the checkbox is drawn empty' { Test-BoxDrawn $false }
Test-That 'a 50 MB download arrives whole' { ($job | Wait-Job -Timeout 25 | Receive-Job) -eq '50000000' } 1

$second = Start-Process $app -PassThru
Test-That 'a second start leaves only one running' { $second.HasExited -and -not $process.HasExited }

Invoke-Control 'dualnet'
Test-That 'the switch turns it off' { -not (Test-Checked 'dualnet') }
Test-That 'the proxy setting is back' { (Get-Proxy) -eq 'off' }
Test-That 'nothing listens any more' { -not (Get-NetTCPConnection -LocalPort 8080 -State Listen -ErrorAction SilentlyContinue) }
Test-That 'the switch is drawn as off' { Test-SwitchDrawn $false }
Save-Window 'off'
Invoke-Control 'dualnet'
Test-That 'the switch turns it on again' { (Get-Proxy) -eq '127.0.0.1:8080' }

Invoke-Control 'Start with Windows'
Test-That 'Start with Windows adds an entry' { (Get-ItemProperty $run).dualnet -eq "`"$app`" --tray" }
Test-That 'and is drawn ticked' { Test-BoxDrawn $true }
Save-Window 'ticked'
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

# The tray menu. Windows gives no way to click another program's tray icon, so
# this sends the message that a right-click on it would.
Set-Content "$data\settings.json" '{"enabled": true}'
$process = Start-Process $app '--tray' -PassThru
Test-That 'it is on again' { (Get-Proxy) -eq '127.0.0.1:8080' }
$window = [Win.Api]::FindWindow('dualnet.tray', [IntPtr]::Zero)
[void][Win.Api]::PostMessage($window, 0x8001, [IntPtr]1, [IntPtr]0x205)
Test-That 'the tray menu opens' { [Win.Api]::FindWindow('#32768', [IntPtr]::Zero) -ne [IntPtr]::Zero }
$menu = [Windows.Automation.AutomationElement]::FromHandle([Win.Api]::FindWindow('#32768', [IntPtr]::Zero))
$items = $menu.FindAll('Descendants', [Windows.Automation.Condition]::TrueCondition)
Write-Host "       it offers: $(($items | ForEach-Object { $_.Current.Name } | Where-Object { $_ }) -join ', ')"
# By keyboard, because a click would land on whatever covers the menu: up from
# nothing selects the last entry, Quit.
foreach ($key in 0x26, 0x0D) { [void][Win.Api]::PostMessage($window, 0x100, [IntPtr]$key, [IntPtr]0) }
Test-That 'Quit ends it' { $process.HasExited }
if (-not $process.HasExited) {
  $open = [Win.Api]::FindWindow('#32768', [IntPtr]::Zero) -ne [IntPtr]::Zero
  $process.Refresh()
  Write-Host "       menu still open: $open, responding: $($process.Responding), proxy: $(Get-Proxy)"
}
Test-That 'and puts the proxy setting back' { (Get-Proxy) -eq 'off' }
if (-not $process.HasExited) { Stop-Process -Id $process.Id -Force; & $cli off } # keep the next checks separate

$process = Start-Process $cli '--port 9123 --no-sysproxy' -PassThru -WindowStyle Hidden
Test-That 'the terminal version works on another port' { Test-Fetch 'http://127.0.0.1:9123' 'https://example.com/' } 20
Test-That 'and leaves the proxy setting alone' { (Get-Proxy) -eq 'off' }
Stop-Process -Id $process.Id -Force

if (Test-Path "$data\app.log") { Write-Host '== app.log'; Get-Content "$data\app.log" }
if ($failed) { throw "$failed checks failed" }
