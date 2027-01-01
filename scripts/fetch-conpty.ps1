# Puts Microsoft's ConPTY beside herdr-core.exe: <Dest>\conpty\conpty.dll and
# <Dest>\conpty\x64\OpenConsole.exe. Windows' own ConPTY swallows the answers
# hc gives programs (7501, DA), so hc ships this one. Pinned and checked.
param([Parameter(Mandatory)][string]$Dest)
$ErrorActionPreference = "Stop"
$version = "1.25.261218001"
$url = "https://github.com/microsoft/terminal/releases/download/v1.25.3521.0/Microsoft.Windows.Console.ConPTY.$version.nupkg"
$sha = @{
    nupkg = "f0e5278a08569c35e7dc132d8f49b25b2e12cd943098c5dc94415f48b5242036"
    "runtimes/win-x64/native/conpty.dll" = "0942fb3251d93a0da10fdb14a67addd841ed884fa2e3198edebcf11a226d6a12"
    "build/native/runtimes/x64/OpenConsole.exe" = "df8593637a0609b291633c5652bdf887b3d7375c2e68194f56a6593525744980"
}
function Check($path, $want) {
    # .NET, not Get-FileHash: that one fails when PowerShell 7 starts 5.1.
    $stream = [IO.File]::OpenRead($path)
    try { $got = -join ([Security.Cryptography.SHA256]::Create().ComputeHash($stream) | ForEach-Object { $_.ToString("x2") }) } finally { $stream.Close() }
    if ($got -ne $want) { throw "$path`: sha256 $got, expected $want" }
}
$work = Join-Path ([IO.Path]::GetTempPath()) "hc-conpty-$version"
$zip = "$work.zip"
if (-not (Test-Path $zip)) {
    Invoke-WebRequest -UseBasicParsing $url -OutFile "$zip.part"
    Move-Item -Force "$zip.part" $zip
}
Check $zip $sha.nupkg
if (Test-Path $work) { Remove-Item -Recurse -Force $work }
Expand-Archive $zip $work
New-Item -ItemType Directory -Force "$Dest\conpty\x64" | Out-Null
foreach ($pair in @(("runtimes/win-x64/native/conpty.dll", "conpty\conpty.dll"), ("build/native/runtimes/x64/OpenConsole.exe", "conpty\x64\OpenConsole.exe"))) {
    Check (Join-Path $work $pair[0]) $sha[$pair[0]]
    Copy-Item -Force (Join-Path $work $pair[0]) (Join-Path $Dest $pair[1])
}
Remove-Item -Recurse -Force $work
"ConPTY $version in $Dest\conpty"
