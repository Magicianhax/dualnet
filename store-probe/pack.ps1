# Builds two signed test packages: "basic" and "unvirtualized", which also asks
# Windows not to redirect the app's registry writes into a private copy.
param(
  [Parameter(Mandatory)][string]$Exe,
  [Parameter(Mandatory)][string]$Out,
  [Parameter(Mandatory)][string]$Staging
)
$ErrorActionPreference = 'Stop'
$makeappx = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\10.*\x64\makeappx.exe" |
  Sort-Object FullName | Select-Object -Last 1
$signtool = Join-Path $makeappx.DirectoryName 'signtool.exe'
New-Item -ItemType Directory -Force $Out | Out-Null

# Throwaway certificate: the private key never leaves this machine.
$cert = New-SelfSignedCertificate -Type Custom -Subject 'CN=dualnet-probe' -KeyUsage DigitalSignature `
  -CertStoreLocation Cert:\CurrentUser\My -NotAfter (Get-Date).AddDays(7) `
  -TextExtension '2.5.29.37={text}1.3.6.1.5.5.7.3.3', '2.5.29.19={text}'
Export-Certificate -Cert $cert -FilePath "$Out\probe.cer" | Out-Null

$manifest = Get-Content "$PSScriptRoot\AppxManifest.xml" -Raw
foreach ($variant in 'basic', 'unvirtualized') {
  $layout = Join-Path $Staging $variant
  New-Item -ItemType Directory -Force "$layout\Assets" | Out-Null
  Copy-Item $Exe $layout
  Copy-Item "$PSScriptRoot\Assets\*.png" "$layout\Assets"
  $xml = $manifest
  if ($variant -eq 'unvirtualized') {
    $xml = $xml.Replace('<!-- unvirtualized: property -->',
      '<desktop6:RegistryWriteVirtualization>disabled</desktop6:RegistryWriteVirtualization>')
    $xml = $xml.Replace('<!-- unvirtualized: capability -->',
      '<rescap:Capability Name="unvirtualizedResources" />')
  }
  [IO.File]::WriteAllText("$layout\AppxManifest.xml", $xml)
  & $makeappx.FullName pack /o /d $layout /p "$Out\$variant.msix"
  if ($LASTEXITCODE) { throw "makeappx failed for $variant" }
  & $signtool sign /fd SHA256 /sha1 $cert.Thumbprint "$Out\$variant.msix"
  if ($LASTEXITCODE) { throw "signtool failed for $variant" }
}
Copy-Item $Exe $Out
