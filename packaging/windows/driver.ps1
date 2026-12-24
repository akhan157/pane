# Gets the driver for extra screens as its maker published it, and says in which folder it is.
$ErrorActionPreference = "Stop"
$version = "26.12.3"
$hash = "9238068C6288E05445381E7BFB111D71E1A554D44F5F9293D5156D181C83C066"
$dir = "$PSScriptRoot\..\..\target\driver-$version"
if (!(Test-Path "$dir\publisher.cer")) {
    $zip = "$env:TEMP\pane-driver-$version.zip"
    Invoke-WebRequest -UseBasicParsing -OutFile $zip "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/download/$version/VirtualDisplayDriver-x64.Driver.Only.zip"
    if ((Get-FileHash $zip).Hash -ne $hash) { throw "The driver is not the one that was checked" }
    Expand-Archive -Force $zip $dir
    Remove-Item $zip, "$dir\vdd_settings.xml"
    $signature = Get-AuthenticodeSignature "$dir\MttVDD.cat"
    if ($signature.Status -ne "Valid") { throw "The driver is not signed" }
    [IO.File]::WriteAllBytes("$((Resolve-Path $dir).Path)\publisher.cer", $signature.SignerCertificate.RawData)
}
Copy-Item "$PSScriptRoot\driver-license.txt" "$dir\LICENSE.txt"
(Resolve-Path $dir).Path
