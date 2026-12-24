param(
    [Parameter(Mandatory=$true)][string]$WebView2Directory,
    [Parameter(Mandatory=$true)][string]$Destination
)
$ErrorActionPreference = 'Stop'
$directory = (Resolve-Path -LiteralPath $WebView2Directory).ProviderPath
$output = [IO.Path]::GetFullPath($Destination)
if ($output -notmatch '^[A-Za-z]:[\\/]' -or (Test-Path -LiteralPath $output)) {
    throw 'Choose a new, empty local destination.'
}
$compiler = Join-Path $env:SystemRoot 'Microsoft.NET/Framework64/v4.0.30319/csc.exe'
$core = Join-Path $directory 'Microsoft.Web.WebView2.Core.dll'
$loader = Join-Path $directory 'WebView2Loader.dll'
# Microsoft WebView2 1.0.2903.40, x64, bundled with Visual Studio 2022.
# The build consumes local reference assemblies, never downloads a runtime.
if ((Get-FileHash -LiteralPath $core).Hash -ne '88A3B62F45225A811CDB85DF6DFD95C2BFF9A0E43E3B04F813B125EACA56CC9F' -or
    (Get-FileHash -LiteralPath $loader).Hash -ne '462B36FD1BE6CA9F7563466A89E57C41EF4A4DEF3E0A84FA885D203AEA4A3AAF') {
    throw 'WebView2 reference files do not match the reviewed x64 build.'
}
[void][IO.Directory]::CreateDirectory($output)
$hostPath = Join-Path $output 'SunbirdPlayer.exe'
$testPath = Join-Path $output 'PolicyTests.exe'
$flags = @('/nologo', '/platform:x64', '/optimize+', '/warnaserror+', '/codepage:65001',
    '/reference:System.Windows.Forms.dll', '/reference:System.Drawing.dll', "/reference:$core")
$source = Join-Path $PSScriptRoot 'Program.cs'
& $compiler @flags /target:winexe "/out:$hostPath" $source
if ($LASTEXITCODE -ne 0) { throw 'Player build failed.' }
& $compiler @flags /target:exe /main:PolicyTests "/out:$testPath" $source (Join-Path $PSScriptRoot 'PolicyTests.cs')
if ($LASTEXITCODE -ne 0) { throw 'Policy test build failed.' }
Copy-Item -LiteralPath $core,$loader -Destination $output
& $testPath
if ($LASTEXITCODE -ne 0) { throw 'Offline policy test failed.' }
Remove-Item -LiteralPath $testPath
$sha = [Security.Cryptography.SHA256]::Create()
try {
    [byte[]]$hashes = foreach ($name in 'SunbirdPlayer.exe','Microsoft.Web.WebView2.Core.dll','WebView2Loader.dll') {
        $sha.ComputeHash([IO.File]::ReadAllBytes((Join-Path $output $name)))
    }
    $env:SUNBIRD_OFFICIAL_PLAYER_SHA256 = ([BitConverter]::ToString($sha.ComputeHash($hashes))).Replace('-', '')
    Write-Output "SUNBIRD_OFFICIAL_PLAYER_SHA256=$env:SUNBIRD_OFFICIAL_PLAYER_SHA256"
} finally {
    $sha.Dispose()
}
