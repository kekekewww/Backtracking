$ErrorActionPreference = 'Stop'
function CheckHash($path, $expected) {
    $actual = (Get-FileHash $path).Hash.ToLowerInvariant()
    if ($actual -ne $expected) { throw "Unexpected hash for $path" }
    Write-Output "$actual  $path"
}
function Install($setup, $dir) {
    $process = Start-Process $setup -ArgumentList "/S /VST3=0 /CLAP=0 /D=$dir" -PassThru -Wait
    if ($process.ExitCode -ne 0) { throw "Setup exit $($process.ExitCode)" }
}
function Launch($exe) {
    $process = Start-Process $exe -PassThru
    if ($process.WaitForExit(12000)) { throw "Desktop exited early: $($process.ExitCode)" }
    Write-Output "Desktop process alive after 12 seconds: $($process.Path)"
    Stop-Process -Id $process.Id -Force
    $process.WaitForExit()
}
$old = Join-Path $env:RUNNER_TEMP 'Backtracking-0.2.1-Setup.exe'
$url = 'https://github.com/kekekewww/Backtracking/releases/download/v0.2.1/Backtracking-0.2.1-Windows-x64-Setup.exe'
Invoke-WebRequest $url -OutFile $old
CheckHash $old '6d2c45d586aec141da5647dd9800e39c9188072600ee254c2b5f6a2e40acd372'
$dir = Join-Path $env:RUNNER_TEMP 'BT-Migration'
Install $old $dir
$exe = Join-Path $dir Backtracking.exe
Get-Content "$dir/BUILD-INFO.txt"
if ((Get-Content "$dir/BUILD-INFO.txt" -Raw) -notmatch 'Setup 0\.2\.1') { throw 'Wrong old install' }
$data = Join-Path $env:LOCALAPPDATA Backtracking
$updates = New-Item -ItemType Directory -Force "$data/Updates"
$policy = "$updates/policy.json"
[IO.File]::WriteAllText($policy,'{"mode":"manual","skipped":"0.2.0"}')
$testDir = New-Item -ItemType Directory -Force "$data/addon-data/migration-probe"
$userFile = "$testDir/user-note.txt"
[IO.File]::WriteAllText($userFile,'Backtracking migration sentinel v0.2.1')
$policySHA = (Get-FileHash $policy).Hash
$dataSHA = (Get-FileHash $userFile).Hash
function CheckState {
    CheckHash $policy $policySHA
    CheckHash $userFile $dataSHA
    if ((Get-Content $policy -Raw | ConvertFrom-Json).mode -ne 'manual') { throw 'Mode changed' }
}
CheckState
Launch $exe
CheckState
$setup = Resolve-Path candidates/*Setup.exe
CheckHash $setup '8a10fb06bd17a306a4325705acd8e380538876a5b668e816d2385acafbb30837'
Install $setup $dir
CheckHash $exe '69c7c8a4292fd7bce3eda2f2ba054af10141d5eb9b3ee725cd5afe3db00d0479'
Get-Content "$dir/BUILD-INFO.txt"
if ((Get-Content "$dir/BUILD-INFO.txt" -Raw) -notmatch 'd7ae0618af7b9dda2ed0503e2f480886190dd568') { throw 'Unexpected candidate' }
CheckState
foreach ($n in 1..2) { Launch $exe; CheckState }
Write-Output 'PASS native in-place migration of seeded policy and user file'
